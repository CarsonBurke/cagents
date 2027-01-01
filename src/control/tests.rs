use super::*;
use crate::model::{BootId, HostIncarnation, HostSessionId, LaunchRecipe, TerminalContinuity};
use std::{collections::BTreeMap, io::Write};

/// The first part comes only after the device has read the whole file, however
/// large it is; no later part has that to wait for.
#[test]
fn a_device_gets_time_to_hash_a_file_before_its_first_part() {
    use crate::device_service::{Operation, file_download::PartRequest};
    let part = |offset| {
        device_operation_patience(&Operation::ReadFilePart(PartRequest {
            download: uuid::Uuid::new_v4(),
            root: "/".into(),
            path: "/device/disk.img".into(),
            offset,
        }))
    };
    // 40 GB at the 40 MB/s of a memory card.
    assert!(part(0) >= Duration::from_secs(40_000 / 40));
    assert_eq!(part(1), DEVICE_OPERATION_DEADLINE);
    assert_eq!(
        device_operation_patience(&Operation::AccountsRead),
        DEVICE_OPERATION_DEADLINE
    );
}

/// A client reads an update source's frames as that source wrote them,
/// and leaves its decode scope however the read ends.
#[test]
fn a_source_frame_is_read_in_its_protocol_and_the_scope_always_ends() {
    use crate::chat::{ChangeKind, FileChange, LineOrigin};
    use crate::terminal_ipc::{
        PATCH_LINE_ORIGIN, decoding_before, decoding_from, read_frame, write_frame,
    };
    let older = PATCH_LINE_ORIGIN - 1;
    let mut frame = Vec::new();
    write_frame(&mut frame, &("a.rs", ChangeKind::Updated, "+b\n")).unwrap();
    let read = |mut frame: &[u8]| decoding_from(older, || read_frame::<FileChange>(&mut frame));
    let whole = read(&frame).unwrap().unwrap();
    assert_eq!(whole.lines, LineOrigin::Excerpt);
    assert!(!decoding_before(PATCH_LINE_ORIGIN));
    // A frame cut short fails partway through decoding it.
    let cut = &frame[..frame.len() - 1];
    assert!(read(cut).is_err());
    assert!(!decoding_before(PATCH_LINE_ORIGIN));
    let mut garbage = Vec::new();
    write_frame(&mut garbage, &[0xffu8; 3]).unwrap();
    assert!(read(&garbage).is_err());
    assert!(!decoding_before(PATCH_LINE_ORIGIN));
}

/// A client writes its requests to an update source as that source reads
/// them, and to a current daemon in full.
#[test]
fn a_request_is_written_in_the_sources_protocol() {
    use crate::chat::Launch;
    use crate::terminal_ipc::{DRAFT_MODEL_IN_LAUNCH, PROTOCOL_VERSION, decoding_from, read_frame};
    let launch = Launch {
        provider: crate::agent::Provider::Codex,
        recipe: crate::model::LaunchRecipe {
            program: "codex".into(),
            arguments: Vec::new(),
            working_directory: "/work".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: Some(Box::new(crate::model::ChatDraftModel {
            session: crate::model::TerminalId::new(),
            provider: crate::agent::Provider::Codex,
            model: Some("gpt".into()),
            reasoning: None,
        })),
    };
    let older = DRAFT_MODEL_IN_LAUNCH - 1;
    let mut frame = Vec::new();
    super::write_frame_for(older, &mut frame, &launch).unwrap();
    let read: Launch = decoding_from(older, || read_frame(&mut frame.as_slice()))
        .unwrap()
        .unwrap();
    assert_eq!(read.draft_model, None);
    assert_eq!(read.recipe, launch.recipe);
    let mut frame = Vec::new();
    super::write_frame_for(PROTOCOL_VERSION, &mut frame, &launch).unwrap();
    let read: Launch = read_frame(&mut frame.as_slice()).unwrap().unwrap();
    assert_eq!(read, launch);
}

#[test]
fn a_reply_timeout_reads_as_the_budget_it_was_given() {
    use std::time::Duration;
    let timeout = |budget| ControlError::ReplyTimeout {
        timeout: budget,
        error: super::FrameError::Io(std::io::ErrorKind::TimedOut.into()),
    };
    // What remained of a five second deadline.
    assert_eq!(
        timeout(Duration::from_nanos(4_999_918_217)).to_string(),
        "the background service did not answer within 5 s"
    );
    assert_eq!(
        timeout(Duration::from_secs(30)).to_string(),
        "the background service did not answer within 30 s"
    );
    assert_eq!(
        timeout(Duration::from_millis(250)).to_string(),
        "the background service did not answer within 0.2 s"
    );
}

/// An older daemon, device or update says it of the daemon, and a notice may
/// begin with it. A device that was reached gets an explanation of its own.
#[test]
fn an_unanswered_request_is_known_by_its_words_whichever_version_said_it() {
    let now = super::unanswered(std::time::Duration::from_secs(5));
    for message in [
        now.as_str(),
        "The background service did not answer within 5 s.",
        "the daemon did not answer within 5 s",
        "Couldn't view agents.\nThe daemon did not answer within 30 s",
    ] {
        assert!(super::says_unanswered(message), "{message}");
    }
    for message in [
        "Claude Code did not answer within 30 seconds",
        "build-host was reached over SSH, but its cagents daemon did not answer within 30 seconds.",
        "the daemon closed the connection before responding",
    ] {
        assert!(!super::says_unanswered(message), "{message}");
    }
}

/// Only a request the daemon may have read can have been carried out.
#[test]
fn a_request_without_an_answer_may_have_been_carried_out() {
    use std::io::ErrorKind;
    let frame = |kind: ErrorKind| super::FrameError::Io(kind.into());
    for lost in [
        ControlError::ReplyTimeout {
            timeout: std::time::Duration::from_secs(30),
            error: frame(ErrorKind::TimedOut),
        },
        ControlError::ConnectionClosed,
        ControlError::Frame(frame(ErrorKind::ConnectionReset)),
    ] {
        assert!(lost.may_have_been_carried_out(), "{lost:?}");
    }
    for settled in [
        ControlError::Connect(ErrorKind::ConnectionRefused.into()),
        ControlError::NotSent(Box::new(ControlError::ConnectionClosed)),
        ControlError::Remote {
            code: ProtocolErrorCode::InvalidRequest,
            message: "no".into(),
            retryable: false,
        },
    ] {
        assert!(!settled.may_have_been_carried_out(), "{settled:?}");
    }
}

/// The operating system's words say nothing about what became of a request.
#[test]
fn a_lost_connection_is_told_in_a_sentence() {
    use std::io::ErrorKind;
    let frame = |kind: ErrorKind| ControlError::Frame(super::FrameError::Io(kind.into()));
    for (lost, told) in [
        (
            frame(ErrorKind::ConnectionReset),
            "The background service went away before it answered",
        ),
        (
            ControlError::Unacknowledged(Box::new(ControlError::ConnectionClosed)),
            "The background service went away before it answered",
        ),
        (
            ControlError::NotSent(Box::new(frame(ErrorKind::BrokenPipe))),
            "The background service went away before it got this",
        ),
        (
            ControlError::Connect(ErrorKind::ConnectionRefused.into()),
            "The background service isn't running, or isn't ready to answer yet",
        ),
    ] {
        assert_eq!(lost.told(), told, "{lost:?}");
    }
    let refusal = ControlError::Remote {
        code: ProtocolErrorCode::InvalidRequest,
        message: "There is no such run.".into(),
        retryable: false,
    };
    assert_eq!(refusal.told(), "There is no such run.");
}

/// A daemon that leaves can refuse a connection before it reads what it asks.
#[test]
fn a_refusal_in_place_of_a_greeting_says_that_the_daemon_leaves() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: None,
                proof: proof("session", "boot", "incarnation"),
                message: ServerMessage::Error(ProtocolError::daemon_shutdown_committed()),
            },
        )
        .unwrap();
    });
    let refused = ControlClient::from_stream(client_stream).err().unwrap();
    assert!(refused.is_daemon_changing(), "{refused:?}");
    server.join().unwrap();
}

#[test]
fn timeout_classification_unwraps_unsent_requests() {
    use std::{io::ErrorKind, time::Duration};
    let reply_timeout = || ControlError::ReplyTimeout {
        timeout: Duration::from_secs(5),
        error: super::FrameError::Io(ErrorKind::TimedOut.into()),
    };
    let timed_out_frame = || ControlError::Frame(super::FrameError::Io(ErrorKind::TimedOut.into()));

    for timeout in [
        reply_timeout(),
        ControlError::NotSent(Box::new(reply_timeout())),
        ControlError::NotSent(Box::new(ControlError::NotSent(Box::new(reply_timeout())))),
        ControlError::NotSent(Box::new(timed_out_frame())),
        ControlError::WaitTimeout {
            terminal_id: crate::model::TerminalId::new(),
            text: "ready".into(),
        },
        ControlError::SnapshotTimeout {
            phase: "reading",
            budget: Duration::from_secs(5),
        },
        ControlError::TerminalListTimeout,
        timed_out_frame(),
    ] {
        assert!(is_timeout_error(&timeout), "{timeout:?}");
    }

    for non_timeout in [
        ControlError::ConnectionClosed,
        ControlError::NotSent(Box::new(ControlError::ConnectionClosed)),
        ControlError::Frame(super::FrameError::Io(ErrorKind::ConnectionReset.into())),
        ControlError::NotSent(Box::new(ControlError::Frame(super::FrameError::Io(
            ErrorKind::BrokenPipe.into(),
        )))),
    ] {
        assert!(!is_timeout_error(&non_timeout), "{non_timeout:?}");
    }
}

/// A poll that gives up before the wait it is part of ends that wait early,
/// as one that ran its whole time. A read of its own must still end.
#[test]
fn a_poll_for_messages_lasts_as_long_as_the_wait_it_is_part_of() {
    use crate::agent_execution::{
        Operation,
        mailbox::{Inbox, Receipt},
    };
    let peek = Operation::PeekInbox(Inbox {
        all: false,
        replies_to: None,
    });
    assert_eq!(super::agent_client::operation_budget(&peek, true), None);
    assert_eq!(
        super::agent_client::operation_budget(&peek, false),
        Some(super::AGENT_SUBMIT_TIMEOUT)
    );
    // The messages have arrived by then; a late receipt only repeats them.
    let receipt = Operation::AcknowledgeInbox(Receipt { ids: Vec::new() });
    assert_eq!(
        super::agent_client::operation_budget(&receipt, true),
        Some(super::AGENT_SUBMIT_TIMEOUT)
    );
}

/// The daemon waits for the provider to confirm an interrupt or an answer, for
/// longer than an ordinary reply may take.
#[test]
fn an_interrupt_or_answer_has_as_long_as_a_prompt() {
    use crate::agent_execution::{Control, Operation};
    let agent = crate::model::AgentId::new();
    for command in [
        Control::Interrupt {
            including_subagents: true,
        },
        Control::Answer {
            request_id: "request".into(),
            action: "allow".into(),
            answers: Vec::new(),
        },
    ] {
        let operation = Operation::Control { agent, command };
        assert_eq!(
            super::agent_client::operation_budget(&operation, false),
            Some(super::AGENT_SUBMIT_TIMEOUT)
        );
    }
}

#[test]
fn require_empty_is_one_guarded_request_and_never_a_list_then_force() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let peer_proof = proof("session", "boot", "incarnation");
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
        )
        .unwrap();
        let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(
            request.request,
            ClientRequest::ShutdownV1 {
                version: SHUTDOWN_VERSION,
                operation: ShutdownOperation::Stop {
                    require_empty: true,
                    expected_generation: Some(9)
                },
            }
        );
        write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: peer_proof,
                message: ServerMessage::Response {
                    response: ServerResponse::ShutdownOutcome(ShutdownOutcome::EmptyRequired {
                        current_count: 1,
                    }),
                },
            },
        )
        .unwrap();
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none()
        );
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    assert_eq!(
        client.shutdown_with_policy(true, Some(9)).unwrap(),
        ShutdownOutcome::EmptyRequired { current_count: 1 }
    );
    drop(client);
    server.join().unwrap();
}

#[test]
fn update_source_confirm_preserves_every_shutdown_outcome() {
    for protocol in crate::update::source::protocols() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("source", "boot", "incarnation");
        let capability = ShutdownCapability {
            proof: pinned.clone(),
            token: "reviewed-inventory".into(),
            inventory_generation: 9,
            live_terminals: 2,
            background_subagents: 0,
            background_identity: String::new(),
            expires_at_unix_ms: i64::MAX,
        };
        let outcomes = vec![
            ShutdownOutcome::InventoryChanged { current_count: 3 },
            ShutdownOutcome::Expired,
            ShutdownOutcome::InvalidCapability,
            ShutdownOutcome::AlreadyShuttingDown,
            ShutdownOutcome::DaemonRestarted,
            ShutdownOutcome::EmptyRequired { current_count: 2 },
            ShutdownOutcome::ConfirmationRequired { current_count: 2 },
            ShutdownOutcome::Accepted {
                live_terminals_before: 2,
                termination_requested: true,
            },
        ];
        let responses = outcomes.clone();
        let expected_capability = capability.clone();
        let server = thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(connect.version, protocol);
            let mut connected = connected_envelope(1, pinned.clone(), pinned.clone());
            connected.version = protocol;
            write_frame(&mut server_stream, &connected).unwrap();
            for outcome in responses {
                let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(request.version, protocol);
                assert_eq!(
                    request.request,
                    ClientRequest::ShutdownV1 {
                        version: SHUTDOWN_VERSION,
                        operation: ShutdownOperation::Confirm {
                            capability: expected_capability.clone(),
                        },
                    }
                );
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: protocol,
                        request_id: Some(request.request_id),
                        proof: pinned.clone(),
                        message: ServerMessage::Response {
                            response: ServerResponse::ShutdownOutcome(outcome),
                        },
                    },
                )
                .unwrap();
            }
        });
        let mut client = ControlClient::from_stream_at_source_protocol(
            client_stream,
            Instant::now() + Duration::from_secs(5),
            protocol,
        )
        .unwrap();
        for outcome in outcomes {
            assert_eq!(
                client.confirm_shutdown(capability.clone()).unwrap(),
                outcome
            );
        }
        server.join().unwrap();
    }
}

#[path = "handshake_deadline_tests.rs"]
mod handshake_deadline_tests;

fn saturated_control_listener(path: &Path) -> (std::os::unix::net::UnixListener, Vec<UnixStream>) {
    let listener = crate::descriptor::bind(path).unwrap();
    assert_eq!(
        unsafe { libc::listen(listener.as_raw_fd(), crate::descriptor::ONE_PENDING_BACKLOG) },
        0
    );
    let pending = vec![connect_control_socket(path, Duration::from_millis(100)).unwrap()];
    (listener, pending)
}

#[test]
fn control_socket_backlog_pressure_times_out_without_replacing_the_endpoint() {
    use std::os::unix::fs::MetadataExt;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("daemon.sock");
    let (_listener, _pending) = saturated_control_listener(&path);
    let before = std::fs::symlink_metadata(&path).unwrap();
    let start = Instant::now();
    let error = connect_control_socket(&path, Duration::from_millis(50)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(start.elapsed() >= Duration::from_millis(50));
    assert!(start.elapsed() < Duration::from_secs(2));
    let after = std::fs::symlink_metadata(&path).unwrap();
    assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
}

#[test]
fn control_socket_retry_connects_and_handshakes_when_the_backlog_drains() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("daemon.sock");
    let (listener, pending) = saturated_control_listener(&path);
    let expected = proof("backlog-session", "backlog-boot", "backlog-incarnation");
    let response_proof = expected.clone();
    let server = thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        let accept = || {
            assert!(
                crate::descriptor::wait_for_activity(
                    std::os::fd::AsFd::as_fd(&listener),
                    libc::POLLIN,
                    Some(Instant::now() + Duration::from_secs(2)),
                )
                .unwrap(),
                "owned fixture connection must arrive"
            );
            crate::descriptor::accept(&listener).unwrap()
        };
        for _ in 0..pending.len() {
            drop(accept());
        }
        let (mut stream, _) = accept();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(matches!(request.request, ClientRequest::Connect { .. }));
        write_frame(
            &mut stream,
            &connected_envelope(request.request_id, response_proof.clone(), response_proof),
        )
        .unwrap();
    });
    let client = ControlClient::connect(&path).unwrap();
    assert_eq!(client.proof(), &expected);
    assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
    assert_eq!(client.stream.write_timeout().unwrap(), Some(IO_TIMEOUT));
    drop(client);
    server.join().unwrap();
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "Darwin cannot shut down a listener another descriptor still holds"
)]
fn control_socket_connection_preserves_missing_and_refused_error_classification() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("daemon.sock");
    assert_eq!(
        connect_control_socket(&path, Duration::from_secs(1))
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    let listener = crate::descriptor::bind(&path).unwrap();
    // A forked child can retain this socket description until it execs.
    // Keep that interleaving present while checking the refused endpoint.
    let inherited_listener = listener.try_clone().unwrap();
    crate::daemon::shut_down_test_listener(listener);
    assert_eq!(
        connect_control_socket(&path, Duration::from_secs(1))
            .unwrap_err()
            .kind(),
        io::ErrorKind::ConnectionRefused
    );
    drop(inherited_listener);
}

fn proof(session: &str, boot: &str, incarnation: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new(session),
        boot_id: BootId::new(boot),
        host_incarnation: HostIncarnation::new(incarnation),
    }
}

fn connected_envelope(
    request_id: u64,
    envelope_proof: HostSessionProof,
    response_proof: HostSessionProof,
) -> ServerEnvelope {
    ServerEnvelope {
        version: PROTOCOL_VERSION,
        request_id: Some(request_id),
        proof: envelope_proof,
        message: ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: response_proof,
                resumed: Vec::new(),
            },
        },
    }
}

#[test]
fn warm_startup_handshake_skips_deadline_estimation() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let pinned = proof("session", "boot", "incarnation");
    write_frame(
        &mut server,
        &connected_envelope(1, pinned.clone(), pinned.clone()),
    )
    .unwrap();

    let client = ControlClient::from_stream_with_startup_deadline(client, || {
        panic!("a warm hello must not read the upgrade checkpoint")
    })
    .unwrap();
    assert_eq!(client.proof(), &pinned);
    let request: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
    assert!(matches!(request.request, ClientRequest::Connect { .. }));
}
/// A connection kept across a wait stops reading as quiet once its daemon
/// announces its shutdown or closes it, without asking it anything.
#[test]
fn a_kept_connection_is_quiet_only_while_its_daemon_serves_it() {
    fn handshaken() -> (ControlClient, UnixStream) {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            let proof = proof("session", "boot", "incarnation");
            write_frame(
                &mut server_stream,
                &connected_envelope(connect.request_id, proof.clone(), proof),
            )
            .unwrap();
            server_stream
        });
        let client = ControlClient::from_stream(client_stream).unwrap();
        (client, server.join().unwrap())
    }

    // An ordinary exit queues its shutdown notice and closes only once
    // that is delivered, so the connection is still open meanwhile.
    let (client, mut server_stream) = handshaken();
    assert!(client.is_quiet(), "a serving daemon keeps it quiet");
    write_frame(
        &mut server_stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: None,
            proof: proof("session", "boot", "incarnation"),
            message: ServerMessage::HostShuttingDown,
        },
    )
    .unwrap();
    assert!(!client.is_quiet(), "a shutting-down daemon");
    server_stream.shutdown(std::net::Shutdown::Both).unwrap();
    assert!(!client.is_quiet(), "a daemon that exited after its notice");

    // A crash closes the connection with nothing said. Shut the socket
    // itself down: a test process forking concurrently can briefly hold
    // a duplicate of the descriptor, which would keep a bare drop from
    // closing the connection.
    let (client, server_stream) = handshaken();
    assert!(client.is_quiet());
    server_stream.shutdown(std::net::Shutdown::Both).unwrap();
    drop(server_stream);
    assert!(!client.is_quiet(), "a crashed daemon");
}

#[test]
fn handshake_pins_complete_matching_proof_and_correlates_requests() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let expected = proof("session", "boot", "incarnation");
    let server_proof = expected.clone();
    let server = thread::spawn(move || {
        let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(connect.version, PROTOCOL_VERSION);
        assert_eq!(connect.request_id, 1);
        assert_eq!(connect.proof, None);
        assert!(matches!(
            connect.request,
            ClientRequest::Connect {
                expected_host: None,
                ref resume
            } if resume.is_empty()
        ));
        write_frame(
            &mut server_stream,
            &connected_envelope(1, server_proof.clone(), server_proof.clone()),
        )
        .unwrap();

        let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(list.request_id, 2);
        assert_eq!(list.proof.as_ref(), Some(&server_proof));
        assert_eq!(list.request, ClientRequest::ListPage { after: None });
        write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(2),
                proof: server_proof,
                message: ServerMessage::Response {
                    response: ServerResponse::ListedPage {
                        terminals: Vec::new(),
                        complete: true,
                    },
                },
            },
        )
        .unwrap();
    });

    let mut client = ControlClient::from_stream(client_stream).unwrap();
    assert_eq!(client.proof(), &expected);
    assert!(client.list().unwrap().is_empty());
    server.join().unwrap();
}

#[test]
fn listing_reads_each_page_after_the_last_and_refuses_one_that_does_not_advance() {
    let recipe = || LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: "/".into(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    };
    let mut terminals = (0..3)
        .map(|_| TerminalDescriptor::relaunchable(TerminalId::new(), recipe(), None))
        .collect::<Vec<_>>();
    terminals.sort_by_key(|terminal| terminal.session.id);
    let id = |index: usize| terminals[index].session.id;
    // Each case: the pages the daemon answers with, the `after` it must be
    // asked for each, and what the listing then returns.
    let cases = [
        (
            vec![
                (vec![terminals[0].clone(), terminals[1].clone()], false),
                (vec![terminals[2].clone()], true),
            ],
            vec![None, Some(id(1))],
            Some(terminals.clone()),
        ),
        // An empty page that claims more follows would never end.
        (
            vec![(vec![terminals[0].clone()], false), (Vec::new(), false)],
            vec![None, Some(id(0))],
            None,
        ),
        // So would a page that goes back to an identity already read.
        (
            vec![
                (vec![terminals[1].clone()], false),
                (vec![terminals[0].clone()], true),
            ],
            vec![None, Some(id(1))],
            None,
        ),
    ];
    for (pages, expected_after, listed) in cases {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let server_proof = pinned.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, server_proof.clone(), server_proof.clone()),
            )
            .unwrap();
            let mut asked = Vec::new();
            for (terminals, complete) in pages {
                let page: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                let ClientRequest::ListPage { after } = page.request else {
                    panic!("expected a page request, got {:?}", page.request);
                };
                asked.push(after);
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(page.request_id),
                        proof: server_proof.clone(),
                        message: ServerMessage::Response {
                            response: ServerResponse::ListedPage {
                                terminals,
                                complete,
                            },
                        },
                    },
                )
                .unwrap();
            }
            asked
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        match (client.list(), listed) {
            (Ok(inventory), Some(expected)) => assert_eq!(inventory, expected),
            (Err(ControlError::StalledListPage), None) => {}
            (result, expected) => panic!("listed {result:?}, expected {expected:?}"),
        }
        assert_eq!(server.join().unwrap(), expected_after);
    }
}

#[test]
fn listing_restarts_after_an_inventory_change_and_discards_partial_rows() {
    let id = TerminalId::new();
    let terminal =
        TerminalDescriptor::relaunchable(id, LaunchRecipe::shell("/".into()).unwrap(), None);
    for recovers in [true, false] {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let terminal = terminal.clone();
        thread::scope(|scope| {
            scope.spawn(move || {
                let handshake: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(handshake.request_id, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let answer = |stream: &mut UnixStream, after, message| {
                    let request: ClientEnvelope = read_frame(stream).unwrap().unwrap();
                    assert_eq!(request.request, ClientRequest::ListPage { after });
                    write_frame(
                        stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(request.request_id),
                            proof: pinned.clone(),
                            message,
                        },
                    )
                    .unwrap();
                };
                for _ in 0..if recovers { 1 } else { 3 } {
                    answer(
                        &mut server_stream,
                        None,
                        ServerMessage::Response {
                            response: ServerResponse::ListedPage {
                                terminals: vec![terminal.clone()],
                                complete: false,
                            },
                        },
                    );
                    answer(
                        &mut server_stream,
                        Some(id),
                        ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::NotAdmitted,
                            crate::terminal_ipc::TERMINAL_INVENTORY_CHANGED,
                            true,
                        )),
                    );
                }
                if recovers {
                    answer(
                        &mut server_stream,
                        None,
                        ServerMessage::Response {
                            response: ServerResponse::ListedPage {
                                terminals: Vec::new(),
                                complete: true,
                            },
                        },
                    );
                }
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            if recovers {
                assert!(client.list().unwrap().is_empty());
            } else {
                assert!(matches!(
                    client.list(),
                    Err(ControlError::Remote {
                        code: ProtocolErrorCode::NotAdmitted,
                        ..
                    }),
                ));
            }
        });
    }
}

#[test]
fn listing_spends_the_same_deadline_across_a_restart() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let pinned = proof("session", "boot", "incarnation");
    let root = tempfile::tempdir().unwrap();
    let terminal_id = TerminalId::new();
    let terminal = TerminalDescriptor::relaunchable(
        terminal_id,
        LaunchRecipe::shell(root.path().canonicalize().unwrap()).unwrap(),
        None,
    );
    thread::scope(|scope| {
        let (result_sent, result_observed) = std::sync::mpsc::channel();
        let peer = scope.spawn(move || {
            let request: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
            write_frame(
                &mut server,
                &connected_envelope(request.request_id, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let page: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
            assert_eq!(page.request, ClientRequest::ListPage { after: None });
            write_frame(
                &mut server,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(page.request_id),
                    proof: pinned.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::ListedPage {
                            terminals: vec![terminal],
                            complete: false,
                        },
                    },
                },
            )
            .unwrap();
            let page: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
            assert_eq!(
                page.request,
                ClientRequest::ListPage {
                    after: Some(terminal_id)
                }
            );
            write_frame(
                &mut server,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(page.request_id),
                    proof: pinned,
                    message: ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::NotAdmitted,
                        crate::terminal_ipc::TERMINAL_INVENTORY_CHANGED,
                        true,
                    )),
                },
            )
            .unwrap();
            let restarted: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
            assert_eq!(restarted.request, ClientRequest::ListPage { after: None });
            // The retry spends what remains of the original budget.
            result_observed
                .recv_timeout(Duration::from_secs(4))
                .unwrap();
        });
        let mut client = ControlClient::from_stream(client).unwrap();
        let budget = Duration::from_secs(2);
        let result = client.list_until(Instant::now() + budget);
        result_sent.send(()).unwrap();
        drop(client);
        peer.join().unwrap();
        assert!(
            matches!(result, Err(ControlError::TerminalListTimeout)),
            "{result:?}"
        );
    });
}

#[test]
fn update_source_client_speaks_and_requires_the_sources_own_protocol() {
    for source in crate::update::source::protocols() {
        if source == PROTOCOL_VERSION {
            continue;
        }
        for answered in [source, PROTOCOL_VERSION] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let expected = proof("session", "boot", "incarnation");
            let server_proof = expected.clone();
            let server = thread::spawn(move || {
                let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(connect.version, source);
                let mut connected =
                    connected_envelope(1, server_proof.clone(), server_proof.clone());
                connected.version = answered;
                write_frame(&mut server_stream, &connected).unwrap();
                if answered != source {
                    return;
                }
                let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(list.version, source);
                // A source from protocol 190 on lists in pages.
                let paged = source >= crate::terminal_ipc::LIST_PAGES_PROTOCOL;
                assert_eq!(
                    list.request,
                    if paged {
                        ClientRequest::ListPage { after: None }
                    } else {
                        ClientRequest::List
                    }
                );
                for version in [source, PROTOCOL_VERSION] {
                    let response = if paged {
                        ServerResponse::ListedPage {
                            terminals: Vec::new(),
                            complete: true,
                        }
                    } else {
                        ServerResponse::Listed {
                            terminals: Vec::new(),
                        }
                    };
                    write_frame(
                        &mut server_stream,
                        &ServerEnvelope {
                            version,
                            request_id: Some(list.request_id),
                            proof: server_proof.clone(),
                            message: ServerMessage::Response { response },
                        },
                    )
                    .unwrap();
                    if version == source {
                        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                    }
                }
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            let client =
                ControlClient::from_stream_at_source_protocol(client_stream, deadline, source);
            if answered != source {
                // A source that answers in another number is not the source
                // the update authenticated.
                assert!(matches!(
                    client,
                    Err(ControlError::UnsupportedVersion { actual }) if actual == answered
                ));
            } else {
                let mut client = client.unwrap();
                assert_eq!(client.protocol(), source);
                assert_eq!(client.proof(), &expected);
                assert!(client.list().unwrap().is_empty());
                assert!(matches!(
                    client.list(),
                    Err(ControlError::UnsupportedVersion { actual }) if actual == PROTOCOL_VERSION
                ));
            }
            server.join().unwrap();
        }
    }
}

#[test]
fn update_source_client_refuses_unlisted_protocols_before_handshake() {
    for protocol in [0, 77, 119, 127, PROTOCOL_VERSION + 1, u16::MAX] {
        let (client, _server) = UnixStream::pair().unwrap();
        assert!(matches!(ControlClient::from_stream_at_source_protocol(
            client, Instant::now() + Duration::from_secs(5), protocol),
            Err(ControlError::UnsupportedVersion { actual }) if actual == protocol));
    }
}

#[test]
fn handshake_rejects_versions_incomplete_proofs_mismatches_and_streaming() {
    let cases = [
        connected_envelope(
            1,
            proof("session", "boot", "incarnation"),
            proof("session", "boot", "incarnation"),
        ),
        connected_envelope(
            1,
            proof("", "boot", "incarnation"),
            proof("", "boot", "incarnation"),
        ),
        connected_envelope(
            1,
            proof("session", "boot", "incarnation"),
            proof("other", "boot", "incarnation"),
        ),
        ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(1),
            proof: proof("session", "boot", "incarnation"),
            message: ServerMessage::HostShuttingDown,
        },
    ];

    for (index, mut response) in cases.into_iter().enumerate() {
        if index == 0 {
            response.version = PROTOCOL_VERSION + 1;
        }
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(&mut server_stream, &response).unwrap();
        });
        let error = ControlClient::from_stream(client_stream).err().unwrap();
        assert!(matches!(
            (index, error),
            (0, ControlError::UnsupportedVersion { .. })
                | (1, ControlError::IncompleteProof)
                | (2, ControlError::ProofMismatch)
                | (3, ControlError::ConnectionClosed)
        ));
        server.join().unwrap();
    }
}

#[test]
fn handshake_rejects_missing_and_incorrect_request_ids() {
    for actual in [None, Some(0), Some(2)] {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            let peer_proof = proof("session", "boot", "incarnation");
            let mut response = connected_envelope(1, peer_proof.clone(), peer_proof);
            response.request_id = actual;
            write_frame(&mut server_stream, &response).unwrap();
        });
        assert!(matches!(
            ControlClient::from_stream(client_stream),
            Err(ControlError::RequestIdMismatch { expected: 1, actual: received })
                if received == actual
        ));
        server.join().unwrap();
    }
}

#[test]
fn handshake_rejects_each_incomplete_body_proof_field() {
    for incomplete in [
        proof("", "boot", "incarnation"),
        proof("session", "", "incarnation"),
        proof("session", "boot", ""),
    ] {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, proof("session", "boot", "incarnation"), incomplete),
            )
            .unwrap();
        });
        assert!(matches!(
            ControlClient::from_stream(client_stream),
            Err(ControlError::IncompleteProof)
        ));
        server.join().unwrap();
    }
}

#[test]
fn handshake_preserves_remote_and_unexpected_response_errors() {
    for remote_error in [false, true] {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            let peer_proof = proof("session", "boot", "incarnation");
            let mut response = connected_envelope(1, peer_proof.clone(), peer_proof);
            response.message = if remote_error {
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "refused",
                    true,
                ))
            } else {
                ServerMessage::Response {
                    response: ServerResponse::Accepted,
                }
            };
            write_frame(&mut server_stream, &response).unwrap();
        });
        let error = ControlClient::from_stream(client_stream).unwrap_err();
        if remote_error {
            assert!(matches!(
                error,
                ControlError::Remote {
                    code: ProtocolErrorCode::InvalidRequest,
                    ref message,
                    retryable: true,
                } if message == "refused"
            ));
        } else {
            assert!(matches!(
                error,
                ControlError::UnexpectedMessage {
                    expected: "the connect response",
                    actual: "response",
                }
            ));
        }
        server.join().unwrap();
    }
}

#[test]
fn handshake_reports_uncorrelated_capacity_only_when_requested() {
    for (policy, version, complete, code) in [
        (
            HandshakePolicy::ReportCapacity,
            PROTOCOL_VERSION,
            true,
            ProtocolErrorCode::QueueFull,
        ),
        (
            HandshakePolicy::Correlated(PROTOCOL_VERSION),
            PROTOCOL_VERSION,
            true,
            ProtocolErrorCode::QueueFull,
        ),
        (
            HandshakePolicy::ReportCapacity,
            PROTOCOL_VERSION + 1,
            true,
            ProtocolErrorCode::QueueFull,
        ),
        (
            HandshakePolicy::ReportCapacity,
            PROTOCOL_VERSION,
            false,
            ProtocolErrorCode::QueueFull,
        ),
        (
            HandshakePolicy::ReportCapacity,
            PROTOCOL_VERSION,
            true,
            ProtocolErrorCode::InvalidRequest,
        ),
    ] {
        let (client, mut daemon) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
            write_frame(
                &mut daemon,
                &ServerEnvelope {
                    version,
                    request_id: None,
                    proof: proof(if complete { "session" } else { "" }, "boot", "incarnation"),
                    message: ServerMessage::Error(ProtocolError::new(code, "refused", false)),
                },
            )
            .unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let error = ControlClient::from_stream_at(
            client,
            deadline,
            deadline,
            policy,
            None::<fn() -> Instant>,
        )
        .unwrap_err();
        match (policy, version, complete, code) {
            (
                HandshakePolicy::ReportCapacity,
                PROTOCOL_VERSION,
                true,
                ProtocolErrorCode::QueueFull,
            ) => {
                assert!(
                    matches!(error, ControlError::ConnectionRejected { code: ProtocolErrorCode::QueueFull, retryable: false, ref message } if message == "refused")
                );
            }
            (_, PROTOCOL_VERSION, _, _) => {
                assert!(matches!(
                    error,
                    ControlError::RequestIdMismatch {
                        expected: 1,
                        actual: None
                    }
                ));
            }
            _ => assert!(
                matches!(error, ControlError::UnsupportedVersion { actual } if actual == version)
            ),
        }
        server.join().unwrap();
    }
}

/// A command newer than the daemon greets it once more on the same connection,
/// in the daemon's protocol, and keeps to that.
#[test]
fn an_older_daemon_is_greeted_again_in_its_own_protocol() {
    let next = PROTOCOL_VERSION + 1;
    let (client, mut daemon) = UnixStream::pair().unwrap();
    let server = thread::spawn(move || {
        let proof = || proof("session", "boot", "incarnation");
        let greeting: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
        assert_eq!(greeting.version, next);
        write_frame(
            &mut daemon,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(greeting.request_id),
                proof: proof(),
                message: ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::UnsupportedVersion,
                    "refused",
                    false,
                )),
            },
        )
        .unwrap();
        let again: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
        assert_eq!(again.version, PROTOCOL_VERSION);
        assert!(matches!(again.request, ClientRequest::Connect { .. }));
        write_frame(
            &mut daemon,
            &connected_envelope(again.request_id, proof(), proof()),
        )
        .unwrap();
        let ordinary: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
        assert_eq!(ordinary.version, PROTOCOL_VERSION);
        assert!(ordinary.request_id > again.request_id);
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut client = ControlClient::from_stream_at(
        client,
        deadline,
        deadline,
        HandshakePolicy::Correlated(next),
        None::<fn() -> Instant>,
    )
    .unwrap();
    assert_eq!(client.protocol(), PROTOCOL_VERSION);
    client.list().unwrap_err();
    server.join().unwrap();
}

#[test]
fn pre_image_reference_daemon_revision_is_rejected_before_snapshot_or_prompt() {
    const {
        assert!(
            PROTOCOL_VERSION > 104,
            "image reference fields require matched positional peers"
        )
    };
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let server = thread::spawn(move || {
        let hello: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert!(matches!(hello.request, ClientRequest::Connect { .. }));
        let mut response = connected_envelope(
            1,
            proof("session", "boot", "incarnation"),
            proof("session", "boot", "incarnation"),
        );
        response.version = 104;
        write_frame(&mut server_stream, &response).unwrap();
    });
    assert!(matches!(
        ControlClient::from_stream(client_stream),
        Err(ControlError::UnsupportedVersion { actual: 104 })
    ));
    server.join().unwrap();
}

#[test]
fn request_ids_and_remote_errors_fail_closed() {
    for remote_error in [false, true] {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let server_proof = proof("session", "boot", "incarnation");
        let peer_proof = server_proof.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            let message = if remote_error {
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "no",
                    false,
                ))
            } else {
                ServerMessage::Response {
                    response: ServerResponse::ListedPage {
                        terminals: Vec::new(),
                        complete: true,
                    },
                }
            };
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(if remote_error { 2 } else { 99 }),
                    proof: peer_proof,
                    message,
                },
            )
            .unwrap();
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let error = client.list().unwrap_err();
        assert!(matches!(
            (remote_error, error),
            (false, ControlError::RequestIdMismatch { .. }) | (true, ControlError::Remote { .. })
        ));
        server.join().unwrap();
    }
}

#[test]
fn post_handshake_proof_changes_and_unsolicited_streams_fail_closed() {
    for malformed in 0..2 {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let peer_proof = pinned.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            let response = if malformed == 0 {
                ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(2),
                    proof: proof("different", "boot", "incarnation"),
                    message: ServerMessage::Response {
                        response: ServerResponse::ListedPage {
                            terminals: Vec::new(),
                            complete: true,
                        },
                    },
                }
            } else {
                ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: peer_proof,
                    message: ServerMessage::Redraw {
                        terminal_id: TerminalId::new(),
                        generation: 1,
                    },
                }
            };
            write_frame(&mut server_stream, &response).unwrap();
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let error = client.list().unwrap_err();
        assert!(matches!(
            (malformed, error),
            (0, ControlError::ProofMismatch)
                | (
                    1,
                    ControlError::UnexpectedMessage {
                        actual: "redraw",
                        ..
                    }
                )
        ));
        server.join().unwrap();
    }
}

#[test]
fn a_slow_spawn_returns_its_original_descriptor_and_keeps_inventory_edges() {
    check_spawn_replies(false);
}

#[test]
fn a_spawn_reads_queued_acknowledgement_and_replay_after_peer_shutdown() {
    check_spawn_replies(true);
}

fn check_spawn_replies(close_after_reply: bool) {
    let _budget = ordinary_budget::quick();
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let pinned = proof("session", "boot", "incarnation");
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: PathBuf::from("/tmp"),
        environment: BTreeMap::new(),
    };
    let session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: recipe.clone(),
            last_exit: None,
        },
    };
    let spawned = session.id;
    let elsewhere = TerminalId::new();
    let peer_proof = pinned.clone();
    let peer_recipe = recipe.clone();
    let peer_session = session.clone();
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
        )
        .unwrap();
        let watch: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert!(matches!(watch.request, ClientRequest::WatchTerminals));
        write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(watch.request_id),
                proof: peer_proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Accepted,
                },
            },
        )
        .unwrap();
        let spawn: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(
            spawn.request,
            ClientRequest::Spawn {
                session: peer_session,
                options: TerminalSpawnOptions::default(),
            }
        );
        assert_eq!(spawn.proof, Some(peer_proof.clone()));
        if !close_after_reply {
            // The holder can take longer than the ordinary RPC budget.
            thread::sleep(ordinary_budget::QUICK + Duration::from_millis(100));
        }
        let mut replies = Vec::new();
        for message in [
            ServerMessage::TerminalCreated {
                terminal: TerminalDescriptor::relaunchable(elsewhere, peer_recipe.clone(), None),
            },
            ServerMessage::Response {
                response: ServerResponse::Spawned {
                    terminal: TerminalDescriptor::relaunchable(spawned, peer_recipe, None),
                },
            },
            ServerMessage::Synchronized {
                terminal_id: spawned,
                generation: 0,
                event_sequence: 0,
            },
        ] {
            let request_id =
                matches!(message, ServerMessage::Response { .. }).then_some(spawn.request_id);
            write_frame(
                &mut replies,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id,
                    proof: peer_proof.clone(),
                    message,
                },
            )
            .unwrap();
        }
        // Queue the acknowledgement and replay in the same write before
        // closing, as a daemon can do at the end of an exchange.
        server_stream.write_all(&replies).unwrap();
        if close_after_reply {
            server_stream.shutdown(std::net::Shutdown::Both).unwrap();
            drop(server_stream);
        } else {
            assert!(
                read_frame::<ClientEnvelope>(&mut server_stream)
                    .unwrap()
                    .is_none()
            );
        }
    });

    let mut client = ControlClient::from_stream(client_stream).unwrap();
    client.watch_terminals().unwrap();
    let descriptor = client
        .spawn(session, TerminalSpawnOptions::default())
        .unwrap();
    assert_eq!(descriptor.session.id, spawned);
    assert_eq!(descriptor.session.launch, recipe);
    assert_eq!(
        client.next_created_terminal().unwrap().session.id,
        elsewhere
    );
    if close_after_reply {
        assert!(matches!(
            client.read_envelope(),
            Err(ControlError::ConnectionClosed)
        ));
    } else {
        assert_eq!(
            client.stream.read_timeout().unwrap(),
            Some(ordinary_budget::QUICK)
        );
        assert_eq!(
            client.stream.write_timeout().unwrap(),
            Some(ordinary_budget::QUICK)
        );
    }
    drop(client);
    server.join().unwrap();
}

#[test]
fn a_shared_terminal_may_take_as_long_to_start_as_a_spawned_one() {
    let _budget = ordinary_budget::quick();
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let pinned = proof("slow-shared-start", "boot", "incarnation");
    let recipe = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: "/".into(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    };
    let terminal = TerminalId::new();
    let server = thread::spawn(move || {
        let connect: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        write_frame(
            &mut peer,
            &connected_envelope(connect.request_id, pinned.clone(), pinned.clone()),
        )
        .unwrap();
        let complete: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        // The terminal can take longer to start than an ordinary reply.
        thread::sleep(ordinary_budget::QUICK + Duration::from_millis(100));
        for (request_id, message) in [
            (
                Some(complete.request_id),
                ServerMessage::Response {
                    response: ServerResponse::Spawned {
                        terminal: TerminalDescriptor::relaunchable(terminal, recipe, None),
                    },
                },
            ),
            (
                None,
                ServerMessage::Synchronized {
                    terminal_id: terminal,
                    generation: 0,
                    event_sequence: 0,
                },
            ),
        ] {
            let sent = write_frame(
                &mut peer,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id,
                    proof: pinned.clone(),
                    message,
                },
            );
            // A client that gave up reads nothing more.
            if sent.is_err() {
                return;
            }
        }
    });
    let mut client = ControlClient::from_stream(stream).unwrap();
    let started = client.complete_pending_terminal(
        crate::model::CardId::new(),
        terminal,
        TerminalSpawnOptions::default(),
    );
    drop(client);
    server.join().unwrap();
    assert_eq!(started.unwrap().session.id, terminal);
}

#[test]
fn pending_save_failure_keeps_its_stream_legal_during_recovery_reads() {
    for foreign in [false, true] {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let pinned = proof("pending-save-stream", "boot", "incarnation");
        let terminal = TerminalId::new();
        let server = thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            write_frame(
                &mut peer,
                &connected_envelope(connect.request_id, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let complete: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            assert!(
                matches!(complete.request, ClientRequest::CompletePendingTerminal { terminal_id, .. } if terminal_id == terminal)
            );
            write_frame(
                &mut peer,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(complete.request_id),
                    proof: pinned.clone(),
                    message: ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::Internal,
                        "fixture refused completion save",
                        false,
                    )),
                },
            )
            .unwrap();
            let list: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            assert!(matches!(
                list.request,
                ClientRequest::ListPage { after: None }
            ));
            // Publication succeeded before persistence failed. Its output
            // still arrives during the fallback's view/inventory reads.
            write_frame(
                &mut peer,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: pinned.clone(),
                    message: ServerMessage::Redraw {
                        terminal_id: if foreign { TerminalId::new() } else { terminal },
                        generation: 1,
                    },
                },
            )
            .unwrap();
            write_frame(
                &mut peer,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(list.request_id),
                    proof: pinned,
                    message: ServerMessage::Response {
                        response: ServerResponse::ListedPage {
                            terminals: vec![],
                            complete: true,
                        },
                    },
                },
            )
            .unwrap();
        });
        let mut client = ControlClient::from_stream(stream).unwrap();
        assert!(matches!(
            client.complete_pending_terminal(
                crate::model::CardId::new(),
                terminal,
                TerminalSpawnOptions::default()
            ),
            Err(ControlError::Remote {
                code: ProtocolErrorCode::Internal,
                ..
            })
        ));
        let result = client.list();
        if foreign {
            assert!(matches!(
                result,
                Err(ControlError::UnexpectedMessage { .. })
            ));
        } else {
            assert!(
                result.is_ok(),
                "published worker output interrupted its recovery read: {result:?}"
            );
        }
        server.join().unwrap();
    }
}

#[test]
fn requested_terminal_streams_do_not_break_later_rpc_or_accept_foreign_frames() {
    for invalid in ["unknown", "proof", "request-id"] {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        server_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        server_stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let pinned = proof("terminal-stream", "boot", "incarnation");
        let recipe = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: Vec::new(),
            working_directory: "/".into(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let terminal = TerminalDescriptor::relaunchable(TerminalId::new(), recipe, None);
        let session = terminal.session.clone();
        let expected = session.id;
        let server = thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(connect.request_id, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let spawn: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(
                matches!(spawn.request, ClientRequest::Spawn { session, .. } if session.id == expected)
            );
            for (request_id, message) in [
                (
                    Some(spawn.request_id),
                    ServerMessage::Response {
                        response: ServerResponse::Spawned {
                            terminal: terminal.clone(),
                        },
                    },
                ),
                (
                    None,
                    ServerMessage::Synchronized {
                        terminal_id: expected,
                        generation: 0,
                        event_sequence: 0,
                    },
                ),
            ] {
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: pinned.clone(),
                        message,
                    },
                )
                .unwrap();
            }
            let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(
                list.request,
                ClientRequest::ListPage { after: None }
            ));
            // These genuine terminal-stream message kinds remain legal
            // after the first attachment replay and during a later RPC.
            for message in [
                ServerMessage::Redraw {
                    terminal_id: expected,
                    generation: 1,
                },
                ServerMessage::Snapshot {
                    terminal_id: expected,
                    snapshot: TerminalSnapshot::full(&crate::terminal::RenderSnapshot::empty()),
                },
                ServerMessage::TerminalObserved {
                    terminal_id: expected,
                    epoch: 1,
                },
                ServerMessage::Event {
                    terminal_id: expected,
                    sequence: 1,
                    event: crate::terminal::ipc::WireTerminalEvent::Bell,
                },
                ServerMessage::Synchronized {
                    terminal_id: expected,
                    generation: 1,
                    event_sequence: 1,
                },
                ServerMessage::Response {
                    response: ServerResponse::ListedPage {
                        terminals: vec![terminal],
                        complete: true,
                    },
                },
            ] {
                let request_id =
                    matches!(message, ServerMessage::Response { .. }).then_some(list.request_id);
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: pinned.clone(),
                        message,
                    },
                )
                .unwrap();
            }
            let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(
                list.request,
                ClientRequest::ListPage { after: None }
            ));
            let mut envelope = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: None,
                proof: pinned,
                message: ServerMessage::Snapshot {
                    terminal_id: if invalid == "unknown" {
                        TerminalId::new()
                    } else {
                        expected
                    },
                    snapshot: TerminalSnapshot::full(&crate::terminal::RenderSnapshot::empty()),
                },
            };
            if invalid == "proof" {
                envelope.proof = proof("different", "boot", "incarnation");
            }
            if invalid == "request-id" {
                envelope.request_id = Some(list.request_id + 1);
            }
            write_frame(&mut server_stream, &envelope).unwrap();
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        assert_eq!(
            client
                .spawn(session, Default::default())
                .unwrap()
                .session
                .id,
            expected
        );
        assert_eq!(client.list().unwrap()[0].session.id, expected);
        let result = client.list();
        assert!(match invalid {
            "unknown" => matches!(
                result,
                Err(ControlError::UnexpectedMessage {
                    actual: "snapshot",
                    ..
                })
            ),
            "proof" => matches!(result, Err(ControlError::ProofMismatch)),
            "request-id" => matches!(result, Err(ControlError::RequestIdMismatch { .. })),
            _ => unreachable!(),
        });
        drop(client);
        server.join().unwrap();
    }
}

#[test]
fn update_captures_chat_history_once_and_detaches_before_the_stop() {
    let snapshot = captured_chat(Some("recorded"), Some("recorded")).unwrap();
    assert!(snapshot.ready);
    assert!(snapshot.busy);
}

/// A service answers with the name it has learned since a chat was saved.
#[test]
fn a_captured_chat_can_have_a_name_that_the_request_lacked() {
    assert!(captured_chat(None, Some("learned")).unwrap().ready);
    assert!(captured_chat(None, None).unwrap().ready);
    assert!(captured_chat(Some("recorded"), Some("another")).is_err());
    assert!(captured_chat(Some("recorded"), None).is_err());
}

/// What a client gets of a chat it asks for by the name `asked`, which its
/// service calls `named`.
fn captured_chat(
    asked: Option<&str>,
    named: Option<&str>,
) -> Result<crate::chat::Snapshot, ControlError> {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let pinned = proof("session", "boot", "incarnation");
    let session = crate::chat::Session {
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Codex,
            recipe: LaunchRecipe {
                program: "codex".into(),
                arguments: vec![],
                working_directory: "/work".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: asked.map(str::to_owned),
            draft_model: None,
        },
        proof: Some(pinned.clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    let peer_session = session.clone();
    let mut attached = session.clone();
    attached.launch.session_id = named.map(str::to_owned);
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, pinned.clone(), pinned.clone()),
        )
        .unwrap();
        let respond = |stream: &mut UnixStream, request_id, response| {
            write_frame(
                stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request_id),
                    proof: pinned.clone(),
                    message: ServerMessage::Response { response },
                },
            )
            .unwrap();
        };
        {
            let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                attach.request,
                ClientRequest::ChatAttach {
                    session: peer_session.clone()
                }
            );
            respond(
                &mut server_stream,
                attach.request_id,
                ServerResponse::ChatAttached {
                    session: attached,
                    snapshot: crate::chat::Snapshot {
                        ready: true,
                        busy: true,
                        ..Default::default()
                    },
                },
            );
            let detach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                detach.request,
                ClientRequest::ChatDetach {
                    chat_id: peer_session.id
                }
            );
            respond(
                &mut server_stream,
                detach.request_id,
                ServerResponse::Detached,
            );
        }
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let captured = client.capture_chat_snapshot(session);
    server.join().unwrap();
    captured
}

#[test]
fn reviewed_chat_close_distinguishes_attachment_changes_from_lost_replies() {
    for (exact_review, lose_reply) in [(false, false), (true, false), (true, true)] {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let source = crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: LaunchRecipe {
                    program: "fake-claude".into(),
                    arguments: vec![],
                    working_directory: "/work".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("reviewed".into()),
                draft_model: None,
            },
            proof: Some(pinned.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let mut replaced = source.clone();
        if !lose_reply {
            replaced.launch.session_id = Some("replacement".into());
        }
        let chat_id = source.id;
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(attach.request, ClientRequest::ChatAttach { .. }));
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(attach.request_id),
                    proof: pinned.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::ChatAttached {
                            session: replaced,
                            snapshot: Default::default(),
                        },
                    },
                },
            )
            .unwrap();
            let detach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                detach.request,
                if exact_review && !lose_reply {
                    ClientRequest::ChatDetach { chat_id }
                } else {
                    ClientRequest::ChatClose { chat_id }
                }
            );
            if lose_reply {
                return;
            }
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(detach.request_id),
                    proof: pinned,
                    message: ServerMessage::Response {
                        response: if exact_review {
                            ServerResponse::Detached
                        } else {
                            ServerResponse::ChatClosed {
                                chat_id,
                                snapshot: Default::default(),
                            }
                        },
                    },
                },
            )
            .unwrap();
            assert!(
                read_frame::<ClientEnvelope>(&mut server_stream)
                    .unwrap()
                    .is_none()
            );
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        if lose_reply {
            assert!(matches!(
                client.close_chat_with_snapshot_tracked(source),
                Err(ChatCloseError {
                    error: ControlError::ConnectionClosed,
                    sent: true,
                })
            ));
        } else if exact_review {
            assert!(matches!(
                client.close_chat_with_snapshot_tracked(source),
                Err(ChatCloseError {
                    error: ControlError::UnexpectedResponse { .. },
                    sent: false,
                })
            ));
        } else {
            client
                .close_chat(source)
                .expect("ordinary pane close accepts an authenticated resolved alias");
        }
        drop(client);
        server.join().unwrap();
    }
}

/// Closing a chat attaches this connection to it, and the interrupt the
/// close delivers is reported to every attached client before the answer.
/// Neither the close nor the requests after it may mistake that report for
/// a stray response; a chat this connection never attached still may not
/// interleave.
#[test]
fn closing_a_chat_survives_its_own_notifications_but_no_one_elses() {
    use crate::agent::ActivityState;

    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let pinned = proof("session", "boot", "incarnation");
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: PathBuf::from("/tmp"),
        environment: BTreeMap::new(),
    };
    let session = |id| crate::chat::Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id,
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Codex,
            recipe: recipe.clone(),
            session_id: None,
            draft_model: None,
        },
        proof: Some(pinned.clone()),
        terminal: None,
    };
    let [closed, refused, elsewhere] = [TerminalId::new(), TerminalId::new(), TerminalId::new()];
    let peer_proof = pinned.clone();
    let server = thread::spawn(move || {
        let send = |stream: &mut UnixStream, request_id, message| {
            write_frame(
                stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id,
                    proof: peer_proof.clone(),
                    message,
                },
            )
            .unwrap();
        };
        let respond = |stream: &mut UnixStream, request_id, response| {
            send(
                stream,
                Some(request_id),
                ServerMessage::Response { response },
            );
        };
        let activity = |chat_id, state: ActivityState| ServerMessage::ChatActivity {
            chat_id,
            state,
            generation: 1,
            background: None,
        };
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
        )
        .unwrap();

        // A close the daemon carries out.
        let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        let ClientRequest::ChatAttach { session } = attach.request else {
            panic!("expected an attachment, got {:?}", attach.request);
        };
        assert_eq!(session.id, closed);
        // Subscribed before the answer is queued, a working chat can
        // report ahead of it.
        send(
            &mut server_stream,
            None,
            activity(closed, ActivityState::Working),
        );
        send(
            &mut server_stream,
            None,
            ServerMessage::ChatQueueEnded {
                source: session.clone(),
                execution: uuid::Uuid::new_v4(),
                current: true,
            },
        );
        respond(
            &mut server_stream,
            attach.request_id,
            ServerResponse::ChatAttached {
                session,
                snapshot: crate::chat::Snapshot::default(),
            },
        );
        send(
            &mut server_stream,
            None,
            ServerMessage::ChatObserved {
                chat_id: closed,
                epoch: 1,
            },
        );
        let close: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(close.request, ClientRequest::ChatClose { chat_id: closed });
        send(
            &mut server_stream,
            None,
            activity(closed, ActivityState::Idle),
        );
        send(
            &mut server_stream,
            None,
            ServerMessage::ChatChanged { chat_id: closed },
        );
        respond(
            &mut server_stream,
            close.request_id,
            ServerResponse::ChatClosed {
                chat_id: closed,
                snapshot: crate::chat::Snapshot::default(),
            },
        );

        // A close the daemon refuses: the connection detaches instead.
        let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        let ClientRequest::ChatAttach { session } = attach.request else {
            panic!("expected an attachment, got {:?}", attach.request);
        };
        respond(
            &mut server_stream,
            attach.request_id,
            ServerResponse::ChatAttached {
                session,
                snapshot: crate::chat::Snapshot::default(),
            },
        );
        let close: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        send(
            &mut server_stream,
            None,
            activity(refused, ActivityState::Working),
        );
        send(
            &mut server_stream,
            Some(close.request_id),
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "The thread changed while its previous actor was closing.",
                false,
            )),
        );
        let detach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(
            detach.request,
            ClientRequest::ChatDetach { chat_id: refused }
        );
        send(
            &mut server_stream,
            None,
            activity(refused, ActivityState::Idle),
        );
        respond(
            &mut server_stream,
            detach.request_id,
            ServerResponse::Detached,
        );

        // A refused attachment subscribes nothing, so nothing is detached.
        let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        send(
            &mut server_stream,
            Some(attach.request_id),
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "Exact native chat not found; no replacement process was spawned",
                false,
            )),
        );

        // The connection stays in step for the next request, and a chat it
        // never attached cannot answer for it.
        let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(list.request, ClientRequest::ChatList);
        // The usage-limit pass read its subscribers before the close and the
        // detachment, and sends after both. An update from such a daemon
        // failed here once it had interrupted the conversation.
        for chat_id in [closed, refused] {
            send(
                &mut server_stream,
                None,
                ServerMessage::ChatLimit {
                    chat_id,
                    limit: None,
                },
            );
        }
        respond(
            &mut server_stream,
            list.request_id,
            ServerResponse::ChatListed {
                sessions: Vec::new(),
            },
        );
        let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        send(
            &mut server_stream,
            None,
            activity(elsewhere, ActivityState::Idle),
        );
        respond(
            &mut server_stream,
            list.request_id,
            ServerResponse::ChatListed {
                sessions: Vec::new(),
            },
        );
    });

    let mut client = ControlClient::from_stream(client_stream).unwrap();
    client.close_chat(session(closed)).unwrap();
    assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
    assert!(matches!(
        client.close_chat(session(refused)),
        Err(ControlError::Remote {
            code: ProtocolErrorCode::TerminalUnavailable,
            ..
        })
    ));
    assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
    assert!(matches!(
        client.close_chat(session(elsewhere)),
        Err(ControlError::Remote {
            code: ProtocolErrorCode::TerminalUnavailable,
            ..
        })
    ));
    assert!(!client.attached_chats.contains(&elsewhere));
    let foreign_queue = ServerMessage::ChatQueueEnded {
        source: session(elsewhere),
        execution: uuid::Uuid::new_v4(),
        current: true,
    };
    assert_eq!(client.absorb(foreign_queue.clone()), Some(foreign_queue));
    assert!(client.list_chats().unwrap().is_empty());
    assert!(matches!(
        client.list_chats(),
        Err(ControlError::UnexpectedMessage {
            actual: "chat_activity",
            ..
        })
    ));
    server.join().unwrap();
}

// Exercise the actual public client over framed sockets. A following List
// proves whether retirement incorrectly sent another Detach, without a
// timeout-based negative or accepting TerminalNotFound as success.
fn public_terminal_close_exchange(
    checked: bool,
    case: &str,
) -> Result<terminal::ipc::TerminalCloseResult, ControlError> {
    public_terminal_close_exchange_source(checked, case, false)
}

fn public_terminal_close_exchange_source(
    checked: bool,
    case: &str,
    source_checked: bool,
) -> Result<terminal::ipc::TerminalCloseResult, ControlError> {
    use terminal::ipc::TerminalCloseResult;
    // "late-closed" answers after the ordinary budget; keep that one short.
    let _budget = (case == "late-closed").then(ordinary_budget::quick);
    fn reply(
        stream: &mut UnixStream,
        pinned: &HostSessionProof,
        request_id: Option<u64>,
        message: ServerMessage,
    ) {
        write_frame(
            stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id,
                proof: pinned.clone(),
                message,
            },
        )
        .unwrap();
    }
    fn request(
        stream: &mut UnixStream,
        pinned: &HostSessionProof,
        expected_id: u64,
    ) -> ClientRequest {
        let envelope: ClientEnvelope = read_frame(stream).unwrap().unwrap();
        assert_eq!(envelope.version, PROTOCOL_VERSION);
        assert_eq!(envelope.request_id, expected_id);
        assert_eq!(envelope.proof.as_ref(), Some(pinned));
        envelope.request
    }
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    server_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    server_stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let pinned = proof("close-owner", "boot", "incarnation");
    let terminal = TerminalDescriptor::relaunchable(
        TerminalId::new(),
        LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: Vec::new(),
            working_directory: "/fixture".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        None,
    );
    let id = terminal.session.id;
    let source = terminal.session.clone();
    let basis = crate::workspace_model::views::TerminalRemovalBasis::Worker {
        owner: pinned.clone(),
        instance: uuid::Uuid::new_v4(),
    };
    let peer_source = source.clone();
    let peer_basis = basis.clone();
    let case = case.to_owned();
    let peer_case = case.clone();
    let server = thread::spawn(move || {
        let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert!(matches!(connect.request, ClientRequest::Connect { .. }));
        assert_eq!(connect.request_id, 1);
        assert_eq!(connect.proof, None);
        write_frame(
            &mut server_stream,
            &connected_envelope(1, pinned.clone(), pinned.clone()),
        )
        .unwrap();
        assert!(matches!(
            request(&mut server_stream, &pinned, 2),
            ClientRequest::Attach {
                terminal_id,
                after_generation: 0,
                after_event_sequence: 0,
            } if terminal_id == id
        ));
        if peer_case == "attach-missing" {
            reply(
                &mut server_stream,
                &pinned,
                Some(2),
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::TerminalNotFound,
                    "fixture terminal disappeared before Attach",
                    false,
                )),
            );
            assert_eq!(
                request(&mut server_stream, &pinned, 3),
                ClientRequest::ListPage { after: None }
            );
            reply(
                &mut server_stream,
                &pinned,
                Some(3),
                ServerMessage::Response {
                    response: ServerResponse::ListedPage {
                        terminals: vec![],
                        complete: true,
                    },
                },
            );
            return;
        }
        reply(
            &mut server_stream,
            &pinned,
            Some(2),
            ServerMessage::Response {
                response: ServerResponse::Attached { terminal },
            },
        );
        reply(
            &mut server_stream,
            &pinned,
            None,
            ServerMessage::Synchronized {
                terminal_id: id,
                generation: 0,
                event_sequence: 0,
            },
        );
        let close = request(&mut server_stream, &pinned, 3);
        assert_eq!(
            close,
            if source_checked {
                ClientRequest::CloseTerminalSource {
                    session: peer_source,
                    basis: peer_basis,
                    completed_only: false,
                    allow_active: false,
                    capture: None,
                }
            } else if checked {
                ClientRequest::CloseTerminalChecked {
                    terminal_id: id,
                    allow_active: false,
                }
            } else {
                ClientRequest::ShutdownTerminal { terminal_id: id }
            }
        );
        if peer_case == "disconnect" {
            return;
        }
        if peer_case == "late-closed" {
            thread::sleep(ordinary_budget::QUICK + Duration::from_millis(500));
        }
        let message = match peer_case.as_str() {
            "remote-error" => ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "original cleanup remains unconfirmed",
                true,
            )),
            _ if checked => ServerMessage::Response {
                response: ServerResponse::TerminalCloseChecked {
                    terminal_id: if peer_case == "wrong-terminal" {
                        TerminalId::new()
                    } else {
                        id
                    },
                    outcome: match peer_case.as_str() {
                        "active" => TerminalCloseResult::Active,
                        "unknown" => TerminalCloseResult::Unknown("original retained".into()),
                        _ => TerminalCloseResult::Closed,
                    },
                },
            },
            _ => ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
        };
        let mut envelope = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(3),
            proof: pinned.clone(),
            message,
        };
        match peer_case.as_str() {
            "wrong-proof" => envelope.proof = proof("foreign", "boot", "incarnation"),
            "wrong-version" => envelope.version += 1,
            "wrong-request" => envelope.request_id = Some(999),
            _ => {}
        }
        if source_checked {
            reply(
                &mut server_stream,
                &pinned,
                None,
                ServerMessage::Redraw {
                    terminal_id: id,
                    generation: 1,
                },
            );
        }
        write_frame(&mut server_stream, &envelope).unwrap();
        let mut next = 4;
        if !matches!(peer_case.as_str(), "closed" | "late-closed") {
            assert_eq!(
                request(&mut server_stream, &pinned, next),
                ClientRequest::Detach { terminal_id: id },
                "nonretired/failed close must still balance its attachment"
            );
            reply(
                &mut server_stream,
                &pinned,
                Some(next),
                if peer_case == "remote-error" {
                    // This second error must not replace the action error.
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::TerminalNotFound,
                        "detach found no terminal",
                        false,
                    ))
                } else {
                    ServerMessage::Response {
                        response: ServerResponse::Detached,
                    }
                },
            );
            next += 1;
        }
        assert_eq!(
            request(&mut server_stream, &pinned, next),
            ClientRequest::ListPage { after: None },
            "confirmed retirement must be followed by List, never Detach"
        );
        reply(
            &mut server_stream,
            &pinned,
            Some(next),
            ServerMessage::Response {
                response: ServerResponse::ListedPage {
                    terminals: Vec::new(),
                    complete: true,
                },
            },
        );
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let result = if source_checked {
        client.close_terminal_source(source, basis, false, false)
    } else if checked {
        client.close_terminal_checked(id, false)
    } else {
        client
            .close_terminal(id)
            .map(|()| TerminalCloseResult::Closed)
    };
    if case != "disconnect" {
        assert!(client.list().unwrap().is_empty());
    }
    server.join().unwrap();
    result
}

#[test]
fn source_checked_terminal_close_accepts_streaming_before_its_reply() {
    for case in ["closed", "active", "unknown", "remote-error"] {
        let result = public_terminal_close_exchange_source(true, case, true);
        assert_eq!(result.is_ok(), case != "remote-error", "{case}: {result:?}");
    }
    assert!(
        matches!(public_terminal_close_exchange_source(true, "attach-missing", true),
        Err(ControlError::Remote { code: ProtocolErrorCode::TerminalCloseSourceAbsent, message, retryable: false })
            if message == crate::terminal_ipc::TERMINAL_CLOSE_SOURCE_ABSENT)
    );
}

#[test]
fn confirmed_public_terminal_closes_do_not_detach_the_retired_id() {
    for checked in [false, true] {
        assert_eq!(
            public_terminal_close_exchange(checked, "closed").unwrap(),
            terminal::ipc::TerminalCloseResult::Closed
        );
    }
}

#[test]
fn terminal_snapshot_shares_one_deadline_from_attachment_through_detach() {
    #[derive(Clone, Copy, Debug)]
    enum Case {
        AttachRemote,
        HoldReplay,
        HoldVisibility,
        HoldCaptureReplay,
        HoldSnapshot,
        HoldAcknowledgement,
        HoldDetach,
        DetachRemote,
        Remote,
        InvalidMessage,
        LastWord,
        LastWordInReplay,
        ReplayBehindSync,
        Complete,
    }

    let _budget = ordinary_budget::quick();
    for case in [
        Case::AttachRemote,
        Case::HoldReplay,
        Case::HoldVisibility,
        Case::HoldCaptureReplay,
        Case::HoldSnapshot,
        Case::HoldAcknowledgement,
        Case::HoldDetach,
        Case::DetachRemote,
        Case::Remote,
        Case::InvalidMessage,
        Case::LastWord,
        Case::LastWordInReplay,
        Case::ReplayBehindSync,
        Case::Complete,
    ] {
        let terminal_id = TerminalId::new();
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        server_stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let server = thread::spawn(move || {
            let pinned = proof("snapshot", "boot", "incarnation");
            let expect = |stream: &mut UnixStream, expected| {
                let envelope: ClientEnvelope = read_frame(stream).unwrap().unwrap();
                assert_eq!(envelope.request, expected);
                envelope.request_id
            };
            let send = |stream: &mut UnixStream, request_id, message| {
                write_frame(
                    stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: pinned.clone(),
                        message,
                    },
                )
                .unwrap();
            };
            let reply = |stream: &mut UnixStream, request_id, response| {
                send(
                    stream,
                    Some(request_id),
                    ServerMessage::Response { response },
                );
            };
            let expect_disconnect = |stream: &mut UnixStream| {
                let timeout = if matches!(case, Case::HoldReplay | Case::HoldCaptureReplay) {
                    1600
                } else {
                    700
                };
                stream
                    .set_read_timeout(Some(Duration::from_millis(timeout)))
                    .unwrap();
                let next = read_frame::<ClientEnvelope>(stream);
                assert!(matches!(next, Ok(None)), "{case:?}: {next:?}");
            };
            let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(connect.request_id, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let attach = expect(
                &mut server_stream,
                ClientRequest::Attach {
                    terminal_id,
                    after_generation: SUPPRESS_GRID_REPLAY,
                    after_event_sequence: u64::MAX,
                },
            );
            if matches!(case, Case::AttachRemote) {
                send(
                    &mut server_stream,
                    Some(attach),
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::TerminalUnavailable,
                        "could not prepare replay",
                        true,
                    )),
                );
                expect_disconnect(&mut server_stream);
                return;
            }
            let terminal = TerminalDescriptor::relaunchable(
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
            reply(
                &mut server_stream,
                attach,
                ServerResponse::Attached {
                    terminal: terminal.clone(),
                },
            );
            if matches!(case, Case::HoldReplay) {
                expect_disconnect(&mut server_stream);
                return;
            }
            if matches!(case, Case::LastWordInReplay) {
                send(&mut server_stream, None, ServerMessage::HostShuttingDown);
                return;
            }
            if matches!(case, Case::HoldVisibility) {
                thread::sleep(Duration::from_millis(750));
            }
            send(
                &mut server_stream,
                None,
                ServerMessage::Synchronized {
                    terminal_id,
                    generation: 0,
                    event_sequence: 0,
                },
            );
            let visible = expect(
                &mut server_stream,
                ClientRequest::SetVisibility {
                    terminal_id,
                    visibility: TerminalVisibility::Visible,
                },
            );
            if matches!(case, Case::HoldVisibility) {
                expect_disconnect(&mut server_stream);
                return;
            }
            reply(&mut server_stream, visible, ServerResponse::Accepted);
            let capture = expect(
                &mut server_stream,
                ClientRequest::Attach {
                    terminal_id,
                    after_generation: 0,
                    after_event_sequence: u64::MAX,
                },
            );
            reply(
                &mut server_stream,
                capture,
                ServerResponse::Attached { terminal },
            );
            if matches!(case, Case::HoldCaptureReplay) {
                expect_disconnect(&mut server_stream);
                return;
            }
            if matches!(case, Case::ReplayBehindSync) {
                let render = crate::terminal::RenderSnapshot {
                    generation: 2,
                    ..crate::terminal::RenderSnapshot::empty()
                };
                send(
                    &mut server_stream,
                    None,
                    ServerMessage::Snapshot {
                        terminal_id,
                        snapshot: TerminalSnapshot::full(&render),
                    },
                );
            }
            send(
                &mut server_stream,
                None,
                ServerMessage::Synchronized {
                    terminal_id,
                    generation: if matches!(case, Case::ReplayBehindSync) {
                        3
                    } else {
                        0
                    },
                    event_sequence: 0,
                },
            );
            let read_snapshot = |stream: &mut UnixStream| {
                expect(
                    stream,
                    ClientRequest::Snapshot {
                        terminal_id,
                        after_generation: 0,
                    },
                )
            };
            let mut snapshot = read_snapshot(&mut server_stream);
            if matches!(case, Case::Remote) {
                send(
                    &mut server_stream,
                    Some(snapshot),
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::TerminalUnavailable,
                        "could not read terminal snapshot",
                        true,
                    )),
                );
                let detach = expect(&mut server_stream, ClientRequest::Detach { terminal_id });
                reply(&mut server_stream, detach, ServerResponse::Detached);
                let version = expect(&mut server_stream, ClientRequest::BuildInfo);
                reply(
                    &mut server_stream,
                    version,
                    ServerResponse::BuildInfo {
                        version: "test".into(),
                    },
                );
                return;
            }
            if matches!(case, Case::InvalidMessage | Case::LastWord) {
                let message = if matches!(case, Case::LastWord) {
                    ServerMessage::HostShuttingDown
                } else {
                    ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    }
                };
                send(&mut server_stream, None, message);
                expect_disconnect(&mut server_stream);
                return;
            }
            if matches!(case, Case::Complete) {
                reply(
                    &mut server_stream,
                    snapshot,
                    ServerResponse::Snapshot {
                        terminal_id,
                        snapshot: None,
                    },
                );
                snapshot = read_snapshot(&mut server_stream);
            }
            for sequence in 1..=3 {
                if matches!(
                    case,
                    Case::HoldSnapshot | Case::HoldAcknowledgement | Case::HoldDetach
                ) {
                    thread::sleep(Duration::from_millis(250));
                }
                send(
                    &mut server_stream,
                    None,
                    ServerMessage::Event {
                        terminal_id,
                        sequence,
                        event: crate::terminal::ipc::WireTerminalEvent::Bell,
                    },
                );
            }
            if !matches!(case, Case::HoldSnapshot) {
                let render = crate::terminal::RenderSnapshot {
                    generation: 3,
                    ..crate::terminal::RenderSnapshot::empty()
                };
                reply(
                    &mut server_stream,
                    snapshot,
                    ServerResponse::Snapshot {
                        terminal_id,
                        snapshot: Some(TerminalSnapshot::full(&render)),
                    },
                );
                let acknowledgement = expect(
                    &mut server_stream,
                    ClientRequest::AcknowledgeRedraw {
                        terminal_id,
                        generation: 3,
                    },
                );
                if !matches!(case, Case::HoldAcknowledgement) {
                    reply(
                        &mut server_stream,
                        acknowledgement,
                        ServerResponse::Accepted,
                    );
                    let detach = expect(&mut server_stream, ClientRequest::Detach { terminal_id });
                    if matches!(case, Case::DetachRemote) {
                        send(
                            &mut server_stream,
                            Some(detach),
                            ServerMessage::Error(ProtocolError::new(
                                ProtocolErrorCode::TerminalNotFound,
                                "terminal exited",
                                false,
                            )),
                        );
                    } else if !matches!(case, Case::HoldDetach) {
                        reply(&mut server_stream, detach, ServerResponse::Detached);
                        return;
                    }
                }
            }
            expect_disconnect(&mut server_stream);
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let result = client.snapshot(terminal_id);
        if matches!(case, Case::Remote) {
            assert_eq!(client.daemon_version().unwrap(), "test");
        }
        server.join().unwrap();
        match case {
            Case::AttachRemote => assert!(
                matches!(
                    result,
                    Err(ControlError::Remote { code: ProtocolErrorCode::TerminalUnavailable, ref message, retryable: true })
                        if message == "could not prepare replay"
                ),
                "{result:?}"
            ),
            Case::Complete | Case::HoldDetach | Case::DetachRemote | Case::ReplayBehindSync => {
                let snapshot = result.unwrap();
                assert_eq!(snapshot.terminal_id, terminal_id);
                assert_eq!(snapshot.generation, 3);
                assert_eq!(client.stream.read_timeout().unwrap(), Some(io_timeout()));
                assert_eq!(client.stream.write_timeout().unwrap(), Some(io_timeout()));
            }
            Case::Remote => assert!(
                matches!(
                    result,
                    Err(ControlError::Remote { code: ProtocolErrorCode::TerminalUnavailable, ref message, retryable: true })
                        if message == "could not read terminal snapshot"
                ),
                "{result:?}"
            ),
            Case::InvalidMessage => assert!(
                matches!(result, Err(ControlError::UnexpectedMessage { .. })),
                "{result:?}"
            ),
            Case::LastWord | Case::LastWordInReplay => assert!(
                matches!(result, Err(ControlError::ConnectionClosed)),
                "{result:?}"
            ),
            Case::HoldReplay
            | Case::HoldVisibility
            | Case::HoldCaptureReplay
            | Case::HoldSnapshot
            | Case::HoldAcknowledgement => {
                let expected_phase = match case {
                    Case::HoldReplay => "attaching to the terminal",
                    Case::HoldVisibility => "making the terminal visible",
                    Case::HoldCaptureReplay | Case::HoldSnapshot => "reading the terminal snapshot",
                    Case::HoldAcknowledgement => "acknowledging the terminal snapshot",
                    _ => unreachable!(),
                };
                let error = result.unwrap_err();
                assert!(
                    matches!(&error, ControlError::SnapshotTimeout { phase, budget }
                    if *phase == expected_phase && *budget == ordinary_budget::QUICK),
                    "{case:?}: {error:?}"
                );
                assert_eq!(
                    error.to_string(),
                    format!(
                        "This terminal couldn't be read within 1 s. Try again. (timed out {expected_phase})"
                    )
                );
            }
        }
    }
}

#[test]
fn terminal_snapshot_preserves_completed_results_at_the_deadline() {
    let deadline = Instant::now();
    let terminal_id = TerminalId::new();
    let snapshot = RenderedSnapshot::from_snapshot(
        terminal_id,
        TerminalSnapshot::full(&crate::terminal::RenderSnapshot::empty()),
    )
    .unwrap();
    let remote = ControlError::Remote {
        code: ProtocolErrorCode::TerminalUnavailable,
        message: "could not read terminal snapshot".into(),
        retryable: true,
    };
    let finish_poll = |result| {
        let now = std::cell::Cell::new(deadline - Duration::from_nanos(1));
        let mut result = Some(result);
        poll_snapshot_until(
            deadline,
            || now.get(),
            || {
                now.set(deadline);
                result.take().expect("no retry at the deadline")
            },
        )
    };

    let (stream, mut peer) = UnixStream::pair().unwrap();
    let pinned = proof("snapshot", "boot", "incarnation");
    write_frame(&mut peer, &connected_envelope(1, pinned.clone(), pinned)).unwrap();
    let mut client = ControlClient::from_stream(stream).unwrap();
    let _: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    client.terminal_streams.insert(terminal_id);
    let completed = finish_poll(Ok(Some(snapshot))).map(|value| value.unwrap());
    assert_eq!(
        client
            .finish_snapshot(terminal_id, deadline, completed)
            .unwrap()
            .terminal_id,
        terminal_id
    );
    assert!(read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none());
    assert!(matches!(
        finish_poll(Err(remote)),
        Err(ControlError::Remote { .. })
    ));
    assert!(matches!(
        finish_poll(Err(ControlError::ConnectionClosed)),
        Err(ControlError::ConnectionClosed)
    ));
    assert!(matches!(finish_poll(Ok(None)), Ok(None)));
}

#[test]
fn terminal_wait_cancels_unfinished_exchanges_and_preserves_an_observed_match() {
    use std::io::Read as _;

    #[derive(Clone, Copy, Debug)]
    enum Case {
        Attach,
        Replay,
        InvalidReplay,
        Snapshot,
        Acknowledge,
        Detach,
        Complete,
    }

    let _budget = ordinary_budget::quick();
    for case in [
        Case::Attach,
        Case::Replay,
        Case::InvalidReplay,
        Case::Snapshot,
        Case::Acknowledge,
        Case::Detach,
        Case::Complete,
    ] {
        let terminal_id = TerminalId::new();
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        server_stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let pinned = proof("slow-attach", "boot", "incarnation");
        let server = thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(connect.request_id, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let reply = |stream: &mut UnixStream, request_id, response| {
                write_frame(
                    stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request_id),
                        proof: pinned.clone(),
                        message: ServerMessage::Response { response },
                    },
                )
                .unwrap();
            };
            let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(
                attach.request,
                ClientRequest::Attach { terminal_id: id, .. } if id == terminal_id
            ));
            if !matches!(case, Case::Attach) {
                let recipe = LaunchRecipe {
                    program: "/bin/sh".into(),
                    arguments: Vec::new(),
                    working_directory: "/".into(),
                    environment: BTreeMap::new(),
                    unset_environment: Default::default(),
                };
                let terminal = TerminalDescriptor::relaunchable(terminal_id, recipe, None);
                reply(
                    &mut server_stream,
                    attach.request_id,
                    ServerResponse::Attached { terminal },
                );
            }
            if matches!(case, Case::InvalidReplay) {
                reply(
                    &mut server_stream,
                    attach.request_id,
                    ServerResponse::Accepted,
                );
            }
            if !matches!(case, Case::Attach | Case::Replay | Case::InvalidReplay) {
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: None,
                        proof: pinned.clone(),
                        message: ServerMessage::Synchronized {
                            terminal_id,
                            generation: 0,
                            event_sequence: 0,
                        },
                    },
                )
                .unwrap();
                let visible: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert!(matches!(visible.request, ClientRequest::SetVisibility {
                    terminal_id: id, visibility: TerminalVisibility::Visible
                } if id == terminal_id));
                reply(
                    &mut server_stream,
                    visible.request_id,
                    ServerResponse::Accepted,
                );
                let snapshot: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert!(matches!(snapshot.request, ClientRequest::Snapshot {
                    terminal_id: id, ..
                } if id == terminal_id));
                if matches!(case, Case::Snapshot) {
                    let redraw = ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: None,
                        proof: pinned.clone(),
                        message: ServerMessage::Redraw {
                            terminal_id,
                            generation: 1,
                        },
                    };
                    // Each frame arrives within a fresh per-read timeout. No
                    // snapshot reply arrives within the overall wait budget.
                    for _ in 0..30 {
                        if let Err(error) = write_frame(&mut server_stream, &redraw) {
                            assert!(matches!(error, FrameError::Io(error)
                                if matches!(error.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset)));
                            break;
                        }
                        thread::sleep(Duration::from_millis(40));
                    }
                } else {
                    reply(
                        &mut server_stream,
                        snapshot.request_id,
                        ServerResponse::Snapshot {
                            terminal_id,
                            snapshot: Some(TerminalSnapshot::full(
                                &crate::terminal::RenderSnapshot::empty(),
                            )),
                        },
                    );
                    let ack: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                    assert!(matches!(
                        ack.request,
                        ClientRequest::AcknowledgeRedraw { terminal_id: id, .. } if id == terminal_id
                    ));
                    if matches!(case, Case::Detach | Case::Complete) {
                        reply(&mut server_stream, ack.request_id, ServerResponse::Accepted);
                        let detach: ClientEnvelope =
                            read_frame(&mut server_stream).unwrap().unwrap();
                        assert!(matches!(
                            detach.request,
                            ClientRequest::Detach { terminal_id: id } if id == terminal_id
                        ));
                        if matches!(case, Case::Complete) {
                            reply(
                                &mut server_stream,
                                detach.request_id,
                                ServerResponse::Detached,
                            );
                            let list: ClientEnvelope =
                                read_frame(&mut server_stream).unwrap().unwrap();
                            assert_eq!(list.request, ClientRequest::ListPage { after: None });
                            reply(
                                &mut server_stream,
                                list.request_id,
                                ServerResponse::ListedPage {
                                    terminals: Vec::new(),
                                    complete: true,
                                },
                            );
                            return;
                        }
                    }
                }
            }
            // The client cancels the unfinished exchange, handing
            // attachment cleanup back to the daemon.
            assert_eq!(server_stream.read_to_end(&mut Vec::new()).unwrap(), 0);
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let knows_match = matches!(case, Case::Acknowledge | Case::Detach | Case::Complete);
        let needle = if knows_match { "" } else { "ready" };
        let start = Instant::now();
        let result = client.wait_for_text(terminal_id, needle, Duration::from_millis(250));
        let elapsed = start.elapsed();
        if matches!(case, Case::Complete) {
            assert_eq!(client.stream.read_timeout().unwrap(), Some(io_timeout()));
            assert_eq!(client.stream.write_timeout().unwrap(), Some(io_timeout()));
            assert!(client.list().unwrap().is_empty());
        }
        server.join().unwrap();
        assert!(
            elapsed < Duration::from_millis(850),
            "{case:?} used the ordinary I/O timeout: {elapsed:?}"
        );
        if knows_match {
            assert_eq!(result.unwrap().terminal_id, terminal_id);
        } else if matches!(case, Case::InvalidReplay) {
            assert!(
                matches!(result, Err(ControlError::RequestIdMismatch { .. })),
                "{case:?} should preserve the replay error: {result:?}"
            );
        } else {
            assert!(
                matches!(
                    result,
                    Err(ControlError::WaitTimeout { terminal_id: actual, .. }) if actual == terminal_id
                ),
                "{case:?} must respect the wait deadline: {result:?}"
            );
        }
    }
}

#[test]
fn window_claims_outlast_the_ordinary_reply_timeout() {
    let _budget = ordinary_budget::quick();
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let pinned = proof("presence-owner", "boot", "incarnation");
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, pinned.clone(), pinned.clone()),
        )
        .unwrap();
        let claim: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert!(matches!(
            claim.request,
            ClientRequest::NotificationPresence { .. }
        ));
        thread::sleep(ordinary_budget::QUICK + Duration::from_millis(500));
        write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(claim.request_id),
                proof: pinned,
                message: ServerMessage::Response {
                    response: ServerResponse::Accepted,
                },
            },
        )
        .unwrap();
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    client
        .notification_presence(crate::notifications::Presence {
            window: "window".into(),
            application: Default::default(),
            focused_target: None,
            sessions: Vec::new(),
            focused: None,
        })
        .unwrap();
    server.join().unwrap();
}

#[test]
fn live_terminal_closes_outlast_the_ordinary_reply_timeout() {
    for checked in [false, true] {
        assert_eq!(
            public_terminal_close_exchange(checked, "late-closed").unwrap(),
            terminal::ipc::TerminalCloseResult::Closed
        );
    }
}

#[test]
fn nonretired_public_terminal_closes_detach_and_preserve_the_original_outcome() {
    use terminal::ipc::TerminalCloseResult;
    assert_eq!(
        public_terminal_close_exchange(true, "active").unwrap(),
        TerminalCloseResult::Active
    );
    assert_eq!(
        public_terminal_close_exchange(true, "unknown").unwrap(),
        TerminalCloseResult::Unknown("original retained".into())
    );
    for checked in [false, true] {
        assert!(matches!(
            public_terminal_close_exchange(checked, "remote-error"),
            Err(ControlError::Remote { code: ProtocolErrorCode::TerminalUnavailable, message, retryable: true })
                if message == "original cleanup remains unconfirmed"
        ));
    }
}

#[test]
fn public_terminal_close_correlation_and_transport_errors_never_confirm_retirement() {
    for checked in [false, true] {
        for case in [
            "wrong-proof",
            "wrong-version",
            "wrong-request",
            "disconnect",
        ] {
            assert!(public_terminal_close_exchange(checked, case).is_err());
        }
    }
    assert!(matches!(
        public_terminal_close_exchange(true, "wrong-terminal"),
        Err(ControlError::UnexpectedResponse { .. })
    ));
}

#[test]
fn retained_chat_close_sends_exact_source_without_attaching_and_requires_receipt() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let pinned = proof("session", "boot", "incarnation");
    let session = crate::chat::Session {
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Codex,
            recipe: LaunchRecipe {
                program: "codex".into(),
                arguments: Vec::new(),
                working_directory: "/fixture".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into()),
            draft_model: None,
        },
        proof: Some(pinned.clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: crate::chat::NativeContinuity::Durable {
            provider_version: "0.157.1".into(),
        },
    };
    let expected = session.clone();
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, pinned.clone(), pinned.clone()),
        )
        .unwrap();
        for accepted in [false, true] {
            let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                request.request,
                ClientRequest::ChatCloseRetained {
                    session: expected.clone()
                }
            );
            thread::sleep(Duration::from_millis(50));
            let message = if accepted {
                ServerMessage::Response {
                    response: ServerResponse::Accepted,
                }
            } else {
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    "Owner teardown is unconfirmed",
                    true,
                ))
            };
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: pinned.clone(),
                    message,
                },
            )
            .unwrap();
        }
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    client
        .stream
        .set_read_timeout(Some(Duration::from_millis(10)))
        .unwrap();
    assert!(matches!(
        client.close_retained_chat(session.clone()),
        Err(ControlError::Remote { .. })
    ));
    assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
    client.close_retained_chat(session).unwrap();
    assert!(client.attached_chats.is_empty());
    assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
    server.join().unwrap();
}

#[test]
fn terminal_close_keeps_confirmed_completion_when_the_connection_ends() {
    for checked in [false, true] {
        for ending in ["detached", "shutdown", "eof", "closed-write"] {
            let (result, reusable) = terminal_close_completion_fixture(checked, "closed", ending);
            assert!(result.is_ok(), "{checked}/{ending}: {result:?}");
            assert_eq!(reusable, ending == "detached");
        }
    }
}

#[test]
fn terminal_close_preserves_unconfirmed_outcomes_and_other_detach_errors() {
    for outcome in ["active", "unknown", "refused"] {
        let (result, _) = terminal_close_completion_fixture(true, outcome, "eof");
        if outcome == "refused" {
            assert!(matches!(
                result,
                Err(ControlError::Remote {
                    code: ProtocolErrorCode::TerminalUnavailable,
                    ..
                })
            ));
        } else {
            assert!(result.is_err(), "{outcome} must not become confirmed Close");
        }
    }
    for ending in [
        "proof",
        "version",
        "request-id",
        "unexpected",
        "refused",
        "timeout",
        "malformed",
    ] {
        let (result, _) = terminal_close_completion_fixture(true, "active", ending);
        match ending {
            "proof" => assert!(matches!(result, Err(ControlError::ProofMismatch))),
            "version" => assert!(matches!(
                result,
                Err(ControlError::UnsupportedVersion { .. })
            )),
            "request-id" => assert!(matches!(
                result,
                Err(ControlError::RequestIdMismatch { .. })
            )),
            "unexpected" => assert!(matches!(
                result,
                Err(ControlError::UnexpectedResponse { .. })
            )),
            "refused" => assert!(matches!(
                result,
                Err(ControlError::Remote {
                    code: ProtocolErrorCode::QueueFull,
                    ..
                })
            )),
            "timeout" => assert!(matches!(result, Err(ControlError::ReplyTimeout { .. }))),
            "malformed" => assert!(matches!(
                result,
                Err(ControlError::Frame(FrameError::InvalidPayload(_)))
            )),
            _ => unreachable!(),
        }
    }
    let (result, _) = terminal_close_completion_fixture(false, "refused", "eof");
    assert!(matches!(
        result,
        Err(ControlError::Remote {
            code: ProtocolErrorCode::TerminalUnavailable,
            ..
        })
    ));
    let (result, _) = terminal_close_completion_fixture(false, "write", "eof");
    assert!(
        result.is_err(),
        "ordinary writes still require successful Detach"
    );
    for outcome in ["active", "unknown"] {
        let (result, _) = terminal_close_completion_fixture(true, outcome, "detached");
        assert!(result.is_ok(), "unchanged non-Closed result: {result:?}");
    }
}

/// A private framed peer exercises the public client, including attachment
/// replay and correlation. It starts no daemon, terminal or provider.
fn terminal_close_completion_fixture(
    checked: bool,
    outcome: &'static str,
    ending: &'static str,
) -> (Result<(), ControlError>, bool) {
    // The "timeout" ending waits out the ordinary budget; keep that short.
    let _budget = (ending == "timeout").then(ordinary_budget::quick);
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    server_stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    server_stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let pinned = proof("close-completion", "boot", "incarnation");
    let terminal = TerminalDescriptor::relaunchable(
        TerminalId::new(),
        LaunchRecipe::shell("/fixture".into()).unwrap(),
        None,
    );
    let id = terminal.session.id;
    let (release, wait) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(connect.request_id, pinned.clone(), pinned.clone()),
        )
        .unwrap();
        let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert!(
            matches!(attach.request, ClientRequest::Attach { terminal_id, .. } if terminal_id == id)
        );
        let send = |stream: &mut UnixStream, request_id, message| {
            write_frame(
                stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id,
                    proof: pinned.clone(),
                    message,
                },
            )
            .unwrap();
        };
        send(
            &mut server_stream,
            Some(attach.request_id),
            ServerMessage::Response {
                response: ServerResponse::Attached { terminal },
            },
        );
        send(
            &mut server_stream,
            None,
            ServerMessage::Synchronized {
                terminal_id: id,
                generation: 0,
                event_sequence: 0,
            },
        );
        let answer_list = |stream: &mut UnixStream| {
            let list: ClientEnvelope = read_frame(stream).unwrap().unwrap();
            assert_eq!(list.request, ClientRequest::ListPage { after: None });
            send(
                stream,
                Some(list.request_id),
                ServerMessage::Response {
                    response: ServerResponse::ListedPage {
                        terminals: Vec::new(),
                        complete: true,
                    },
                },
            );
        };
        let close: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert!(if outcome == "write" {
            matches!(close.request, ClientRequest::Input { terminal_id, ref bytes } if terminal_id == id && bytes == b"fixture")
        } else if checked {
            matches!(close.request, ClientRequest::CloseTerminalChecked { terminal_id, allow_active: true } if terminal_id == id)
        } else {
            matches!(close.request, ClientRequest::ShutdownTerminal { terminal_id } if terminal_id == id)
        });
        let message = if outcome == "refused" {
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "original close refused",
                true,
            ))
        } else if checked {
            ServerMessage::Response {
                response: ServerResponse::TerminalCloseChecked {
                    terminal_id: id,
                    outcome: match outcome {
                        "closed" => terminal::ipc::TerminalCloseResult::Closed,
                        "active" => terminal::ipc::TerminalCloseResult::Active,
                        "unknown" => terminal::ipc::TerminalCloseResult::Unknown(
                            "original custody remains".into(),
                        ),
                        _ => unreachable!(),
                    },
                },
            }
        } else {
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            }
        };
        if ending == "closed-write" {
            // Retire the peer's read direction before the client can
            // receive success and attempt Detach; keep writing that reply.
            server_stream.shutdown(std::net::Shutdown::Read).unwrap();
        }
        send(&mut server_stream, Some(close.request_id), message);
        if outcome == "closed" {
            // Confirmed retirement already removed this subscription, so
            // the client must not send Detach however the connection ends.
            match ending {
                "shutdown" => send(&mut server_stream, None, ServerMessage::HostShuttingDown),
                "detached" => answer_list(&mut server_stream),
                _ => {}
            }
            return;
        }
        let detach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(detach.request, ClientRequest::Detach { terminal_id: id });
        if ending == "eof" {
            return;
        }
        if ending == "timeout" {
            // A close's own deadline restores the ordinary budget before
            // this Detach.
            wait.recv_timeout(ordinary_budget::QUICK + Duration::from_secs(3))
                .unwrap();
            return;
        }
        if ending == "malformed" {
            server_stream.write_all(&[0, 0, 0, 1, 255]).unwrap();
            return;
        }
        let mut reply = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(detach.request_id),
            proof: pinned.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Detached,
            },
        };
        match ending {
            "shutdown" => {
                reply.request_id = None;
                reply.message = ServerMessage::HostShuttingDown;
            }
            "proof" => reply.proof = proof("replacement", "boot", "incarnation"),
            "version" => reply.version += 1,
            "request-id" => reply.request_id = Some(detach.request_id + 1),
            "unexpected" => {
                reply.message = ServerMessage::Response {
                    response: ServerResponse::Accepted,
                }
            }
            "refused" => {
                reply.message = ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::QueueFull,
                    "detach refused",
                    true,
                ))
            }
            "detached" => {}
            _ => unreachable!(),
        }
        write_frame(&mut server_stream, &reply).unwrap();
        if ending == "detached" {
            answer_list(&mut server_stream);
        }
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    if ending == "timeout" {
        client
            .stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
    }
    let result = if checked {
        client.close_terminal_checked(id, true).map(|actual| {
            assert_eq!(
                actual,
                match outcome {
                    "closed" => terminal::ipc::TerminalCloseResult::Closed,
                    "active" => terminal::ipc::TerminalCloseResult::Active,
                    "unknown" => terminal::ipc::TerminalCloseResult::Unknown(
                        "original custody remains".into()
                    ),
                    _ => unreachable!(),
                }
            );
        })
    } else if outcome == "write" {
        client.write(id, b"fixture".to_vec())
    } else {
        client.close_terminal(id)
    };
    if ending == "timeout" {
        release.send(()).unwrap();
    }
    let reusable = ending == "detached" && client.list().unwrap().is_empty();
    server.join().unwrap();
    (result, reusable)
}

#[test]
fn completed_terminal_release_allows_paired_actor_teardown() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let pinned = proof("session", "boot", "incarnation");
    let session = TerminalSession {
        id: TerminalId::new(),
        launch: LaunchRecipe::shell("/".into()).unwrap(),
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        },
    };
    let expected = session.clone();
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, pinned.clone(), pinned.clone()),
        )
        .unwrap();
        let close: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(
            close.request,
            ClientRequest::ReleaseCompletedTerminal {
                session: expected.clone(),
                allow_active: true,
            }
        );
        thread::sleep(Duration::from_millis(50));
        write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(close.request_id),
                proof: pinned,
                message: ServerMessage::Response {
                    response: ServerResponse::TerminalCloseChecked {
                        terminal_id: expected.id,
                        outcome: terminal::ipc::TerminalCloseResult::Closed,
                    },
                },
            },
        )
        .unwrap();
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    client
        .stream
        .set_read_timeout(Some(Duration::from_millis(10)))
        .unwrap();
    assert_eq!(
        client.release_completed_terminal(session, true).unwrap(),
        terminal::ipc::TerminalCloseResult::Closed,
    );
    assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
    server.join().unwrap();
}

#[test]
fn chat_close_deadline_bounds_notifications_and_restores_read_timeout() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let pinned = proof("session", "boot", "incarnation");
    let chat_id = TerminalId::new();
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, pinned.clone(), pinned.clone()),
        )
        .unwrap();
        let close: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(close.request, ClientRequest::ChatClose { chat_id });
        // Traffic continues longer than the complete request's budget.
        for _ in 0..100 {
            if write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: pinned.clone(),
                    message: ServerMessage::ChatChanged { chat_id },
                },
            )
            .is_err()
            {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    client.attached_chats.insert(chat_id);
    let started = Instant::now();
    let error = client
        .request_with_deadline(
            ClientRequest::ChatClose { chat_id },
            started + Duration::from_millis(100),
        )
        .unwrap_err();
    assert!(
        matches!(error, ControlError::ReplyTimeout { timeout, .. } if timeout <= Duration::from_millis(100))
    );
    // Sooner than the connection's own I/O timeout, which a request that
    // ignored its deadline would fall back to.
    assert!(started.elapsed() < IO_TIMEOUT);
    assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
    assert_eq!(client.stream.write_timeout().unwrap(), Some(IO_TIMEOUT));
    drop(client);
    server.join().unwrap();
}

fn preview_impact(pinned: HostSessionProof) -> crate::update::impact::DaemonImpact {
    crate::update::impact::DaemonImpact {
        capability: crate::terminal_ipc::ShutdownCapability {
            proof: pinned,
            token: "preview-only".into(),
            inventory_generation: 1,
            live_terminals: 0,
            background_subagents: 0,
            background_identity: String::new(),
            expires_at_unix_ms: 1,
        },
        policy: crate::update::impact::Policy::WhenIdle,
        sessions: Vec::new(),
        blockers: Vec::new(),
    }
}

#[test]
fn upgrade_impact_accepts_slow_preview_without_changing_normal_rpc_timeout() {
    let _budget = ordinary_budget::quick();
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let pinned = proof("session", "boot", "incarnation");
    let expected = preview_impact(pinned.clone());
    let response = expected.clone();
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, pinned.clone(), pinned.clone()),
        )
        .unwrap();
        let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(
            request.request,
            ClientRequest::UpgradeImpact {
                policy: crate::update::impact::Policy::WhenIdle
            }
        );
        assert_eq!(request.proof, Some(pinned.clone()));
        // This is deliberately beyond the ordinary RPC budget.
        thread::sleep(ordinary_budget::QUICK + Duration::from_millis(100));
        write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: pinned,
                message: ServerMessage::Response {
                    response: ServerResponse::UpgradeImpact(response),
                },
            },
        )
        .unwrap();
        // A preview never causes a checkpoint, replay or other operation.
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none()
        );
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    assert_eq!(
        client
            .upgrade_impact(crate::update::impact::Policy::WhenIdle)
            .unwrap(),
        expected
    );
    assert_eq!(
        client.stream.read_timeout().unwrap(),
        Some(ordinary_budget::QUICK)
    );
    assert_eq!(
        client.stream.write_timeout().unwrap(),
        Some(ordinary_budget::QUICK)
    );
    drop(client);
    server.join().unwrap();
}

#[test]
fn upgrade_preview_total_deadline_and_exact_reply_fences_are_preserved() {
    use std::io::Read as _;

    for case in 0..5 {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            let mut envelope = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: pinned.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::UpgradeImpact(preview_impact(pinned)),
                },
            };
            match case {
                0 => {
                    // Repeated valid unsolicited traffic cannot renew the operation.
                    envelope.request_id = None;
                    envelope.message = ServerMessage::NotificationsChanged;
                    for _ in 0..50 {
                        if write_frame(&mut server_stream, &envelope).is_err() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                1 => {
                    let bytes = postcard::to_stdvec(&envelope).unwrap();
                    server_stream
                        .write_all(&(bytes.len() as u32).to_be_bytes())
                        .unwrap();
                    for byte in bytes {
                        if server_stream.write_all(&[byte]).is_err() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                2 => {
                    envelope.request_id = Some(request.request_id + 1);
                    let _ = write_frame(&mut server_stream, &envelope);
                }
                3 => {
                    envelope.proof.host_incarnation = HostIncarnation::new("replacement");
                    let _ = write_frame(&mut server_stream, &envelope);
                }
                _ => return,
            }
            // Timing out with unread response bytes can reset a Unix
            // socket when the client closes it. Inspect the first byte
            // directly: even an incomplete replay must fail this guard,
            // rather than being hidden by a frame reader's later reset.
            let mut replay = [0];
            match server_stream.read(&mut replay) {
                Ok(0) => {}
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
                result => panic!("no automatic request replay (case {case}): {result:?}"),
            }
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let started = Instant::now();
        let error = client
            .upgrade_impact_with_deadline(
                crate::update::impact::Policy::WhenIdle,
                started + Duration::from_millis(80),
            )
            .unwrap_err();
        match case {
            0 | 1 => assert!(matches!(error, ControlError::ReplyTimeout { .. })),
            2 => assert!(matches!(error, ControlError::RequestIdMismatch { .. })),
            3 => assert!(matches!(error, ControlError::ProofMismatch)),
            _ => assert!(matches!(error, ControlError::ConnectionClosed)),
        }
        // Sooner than the connection's own I/O timeout, which a request that
        // ignored its deadline would fall back to.
        assert!(started.elapsed() < IO_TIMEOUT);
        assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
        assert_eq!(client.stream.write_timeout().unwrap(), Some(IO_TIMEOUT));
        drop(client);
        server.join().unwrap();
    }
}

#[test]
fn a_long_reply_deadline_reports_the_actual_budget() {
    // The deadline outlasts one ordinary budget but not two.
    const BUDGET: Duration = ordinary_budget::QUICK;
    const DEADLINE: Duration = Duration::from_millis(2100);
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let pinned = proof("session", "boot", "incarnation");
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, pinned.clone(), pinned),
        )
        .unwrap();
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        // No response: the client must enforce its complete deadline.
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none()
        );
    });
    // The reported budget tells the full deadline apart from a single
    // read's ordinary budget; a client that enforced neither never returns.
    let error = crate::test_timing::returns("a request with a long deadline", move || {
        let _budget = ordinary_budget::quick();
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        client
            .request_with_deadline(
                ClientRequest::ListPage { after: None },
                Instant::now() + DEADLINE,
            )
            .unwrap_err()
    });
    assert!(
        matches!(&error, ControlError::ReplyTimeout { timeout, .. } if *timeout > BUDGET && *timeout <= DEADLINE),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains("the background service did not answer within 2 s"),
        "{error}"
    );
    server.join().unwrap();
}

#[test]
fn request_deadline_bounds_a_full_socket_write_buffer() {
    let (mut client_stream, _held_server) = UnixStream::pair().unwrap();
    client_stream.set_nonblocking(true).unwrap();
    loop {
        match client_stream.write(&[0; 8192]) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("fill socket: {error}"),
        }
    }
    client_stream.set_nonblocking(false).unwrap();
    let started = Instant::now();
    let error = write_frame(
        &mut DeadlineWriter::new(&mut client_stream, started + Duration::from_millis(20)),
        &ClientRequest::Agent {
            authority: crate::agent_execution::Authority::default(),
            operation: crate::agent_execution::Operation::PeekInbox(
                crate::agent_execution::mailbox::Inbox {
                    all: false,
                    replies_to: None,
                },
            ),
        },
    )
    .unwrap_err();
    assert!(matches!(error, FrameError::Io(error)
        if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)));
    // Sooner than the connection's own I/O timeout, which a request that
    // ignored its deadline would fall back to.
    assert!(started.elapsed() < IO_TIMEOUT);
}

#[test]
fn response_deadline_bounds_partial_frame_reads() {
    let (mut client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let server = thread::spawn(move || {
        for byte in 100_u32.to_be_bytes().into_iter().chain([0; 100]) {
            if server_stream.write_all(&[byte]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    });
    let started = Instant::now();
    let error = read_frame::<ServerEnvelope>(&mut DeadlineReader::new(
        &mut client_stream,
        started + Duration::from_millis(100),
    ))
    .unwrap_err();
    assert!(matches!(error, FrameError::Io(error)
        if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)));
    // Sooner than the connection's own I/O timeout, which a request that
    // ignored its deadline would fall back to.
    assert!(started.elapsed() < IO_TIMEOUT);
    drop(client_stream);
    server.join().unwrap();
}

/// The daemon says why it is dropping a connection in an untagged error;
/// the request that error interrupts reports it rather than a stray frame.
#[test]
fn an_untagged_daemon_error_fails_the_pending_request_with_its_reason() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let pinned = proof("session", "boot", "incarnation");
    let peer_proof = pinned.clone();
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
        )
        .unwrap();
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: None,
                proof: peer_proof,
                message: ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::QueueFull,
                    "client delivery queue overflowed",
                    true,
                )),
            },
        )
        .unwrap();
    });

    let mut client = ControlClient::from_stream(client_stream).unwrap();
    assert!(matches!(
        client.list_chats(),
        Err(ControlError::ConnectionRejected {
            code: ProtocolErrorCode::QueueFull,
            retryable: true,
            ..
        })
    ));
    server.join().unwrap();
}

#[test]
fn an_older_daemon_is_sent_no_file_to_open() {
    // The newest released daemon this client still connects to.
    let protocol = crate::update::source::protocols()
        .filter(|&protocol| protocol < terminal::ipc::FILE_OPENS)
        .max()
        .expect("a released daemon from before file opens");
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let server = thread::spawn(move || {
        let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert!(matches!(connect.request, ClientRequest::Connect { .. }));
        let pinned = proof("session", "boot", "incarnation");
        let mut connected = connected_envelope(connect.request_id, pinned.clone(), pinned);
        connected.version = protocol;
        write_frame(&mut server_stream, &connected).unwrap();
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none(),
            "a daemon that can't read the request is sent none"
        );
    });
    let mut client = ControlClient::from_stream_at_source_protocol(
        client_stream,
        Instant::now() + Duration::from_secs(5),
        protocol,
    )
    .unwrap();
    let refused = client.open_file(crate::workspace_model::FileOpen {
        path: "/repo/src/lib.rs".into(),
        line: Some(3),
        channel: None,
    });
    assert!(matches!(
        refused,
        Err(ControlError::UnsupportedVersion { actual }) if actual == protocol
    ));
    drop(client);
    server.join().unwrap();
}

#[test]
fn a_slow_device_proof_renewal_succeeds_within_its_outer_deadline() {
    use crate::{
        agent_execution::{Lineage, permission::StatedCeiling},
        device_trust::{CAPABILITY_RENEWAL, Claim, SECRET_BYTES},
    };

    fn vouches(request: ClientRequest, _: Option<Instant>) -> Result<ServerResponse, ControlError> {
        let ClientRequest::SignDeviceChallenge { nonce, .. } = request else {
            panic!("expected SignDeviceChallenge, got {request:?}");
        };
        assert_eq!(nonce, [7; SECRET_BYTES]);
        Ok(ServerResponse::DeviceProof {
            peer: uuid::Uuid::nil(),
            claim: Claim {
                lineage: Lineage(TerminalId::new()),
                ceiling: StatedCeiling {
                    provider: None,
                    mode: None,
                },
            },
            proof: [8; SECRET_BYTES],
        })
    }

    let terminal_id = TerminalId::new();
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let pinned = proof("device", "boot", "incarnation");
    let delay = ordinary_budget::QUICK + Duration::from_millis(250);
    let server = thread::spawn(move || {
        let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(connect.request_id, pinned.clone(), pinned.clone()),
        )
        .unwrap();

        let challenge: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(challenge.request, ClientRequest::PeerChallenge);
        // Slower than one ordinary I/O budget, still within the caller's outer deadline.
        thread::sleep(delay);
        write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: None,
                proof: pinned.clone(),
                message: ServerMessage::Event {
                    terminal_id,
                    sequence: 1,
                    event: crate::terminal::ipc::WireTerminalEvent::Bell,
                },
            },
        )
        .unwrap();
        write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(challenge.request_id),
                proof: pinned.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::PeerChallenge {
                        nonce: [7; SECRET_BYTES],
                    },
                },
            },
        )
        .unwrap();

        let authenticate: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert!(matches!(
            authenticate.request,
            ClientRequest::PeerAuthenticate { .. }
        ));
        write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(authenticate.request_id),
                proof: pinned,
                message: ServerMessage::Response {
                    response: ServerResponse::PeerAuthenticated {
                        authority: Authority::session("peer-slow-renewed".into()),
                    },
                },
            },
        )
        .unwrap();
    });

    crate::test_timing::returns("a slow bounded device proof renewal", move || {
        let _budget = ordinary_budget::quick();
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        client.terminal_streams.insert(terminal_id);
        client.device_peer = Some(DevicePeer {
            capability: Authority::session("peer-first".into()),
            proved: Instant::now().checked_sub(CAPABILITY_RENEWAL).unwrap(),
            session: Authority::session("own-session".into()),
            device: "devx".into(),
        });
        let deadline = Instant::now() + ordinary_budget::QUICK * 4;
        let request = client
            .for_device_with(ClientRequest::List, vouches, Some(deadline))
            .unwrap();
        assert_eq!(request, ClientRequest::List);
        assert_eq!(
            client.device_peer.as_ref().unwrap().capability,
            Authority::session("peer-slow-renewed".into())
        );
        assert_eq!(client.stream.read_timeout().unwrap(), Some(io_timeout()));
        assert_eq!(client.stream.write_timeout().unwrap(), Some(io_timeout()));
    });
    server.join().unwrap();
}

#[test]
fn an_expired_device_proof_deadline_reports_a_reply_timeout_not_terminal_list() {
    use crate::device_trust::CAPABILITY_RENEWAL;

    let budget = Duration::from_millis(250);
    for via_request in [false, true] {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("device", "boot", "incarnation");
        let (finished, observed) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(connect.request_id, pinned.clone(), pinned),
            )
            .unwrap();
            let challenge: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(challenge.request, ClientRequest::PeerChallenge);
            // Hold the challenge unanswered until the client's deadline fires.
            observed
                .recv_timeout(crate::test_timing::EVENTUALLY)
                .unwrap();
        });

        let error = crate::test_timing::returns("an expired device proof renewal", move || {
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            client.device_peer = Some(DevicePeer {
                capability: Authority::session("peer-first".into()),
                proved: Instant::now().checked_sub(CAPABILITY_RENEWAL).unwrap(),
                session: Authority::session("own-session".into()),
                device: "devx".into(),
            });
            let deadline = Instant::now() + budget;
            let error = if via_request {
                client
                    .request_with_deadline(ClientRequest::List, deadline)
                    .unwrap_err()
            } else {
                client
                    .for_device_with(ClientRequest::List, sign_here, Some(deadline))
                    .unwrap_err()
            };
            assert!(client.device_peer.is_none());
            assert_eq!(client.stream.read_timeout().unwrap(), Some(io_timeout()));
            assert_eq!(client.stream.write_timeout().unwrap(), Some(io_timeout()));
            error
        });
        finished.send(()).unwrap();
        server.join().unwrap();

        assert!(
            matches!(&error, ControlError::ReplyTimeout { timeout, .. } if *timeout <= budget),
            "via_request={via_request}: expected ReplyTimeout within {budget:?}, got {error:?}"
        );
        let message = error.to_string();
        assert!(
            !message.contains("list of terminals"),
            "via_request={via_request}: misleading terminal list error: {message}"
        );
    }
}

#[cfg(feature = "ui")]
#[test]
fn a_timed_out_bounded_device_proof_does_not_mark_daemon_unresponsive() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_PROOF_HEALTH";

    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::Builder::new().prefix("dp-").tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let selector = thread::current().name().unwrap().to_owned();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &selector, "--nocapture"])
            .env_clear()
            .env(CHILD, "1")
            .env("CAGENTS_NO_START", "1")
            .env("HOME", &root)
            .env("XDG_RUNTIME_DIR", &root)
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
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = crate::descriptor::bind(&socket).unwrap();
    let pinned = proof("device", "boot", "incarnation");
    let (finished, observed) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        // First connection: leave PeerChallenge unanswered until the proof deadline expires.
        let (mut first, _) = listener.accept().unwrap();
        let connect: ClientEnvelope = read_frame(&mut first).unwrap().unwrap();
        write_frame(
            &mut first,
            &connected_envelope(connect.request_id, pinned.clone(), pinned.clone()),
        )
        .unwrap();
        let challenge: ClientEnvelope = read_frame(&mut first).unwrap().unwrap();
        assert_eq!(challenge.request, ClientRequest::PeerChallenge);
        observed
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .unwrap();
        drop(first);

        // Second connection: drop before replying so non-timeout proof failures still register.
        let (mut second, _) = listener.accept().unwrap();
        let connect: ClientEnvelope = read_frame(&mut second).unwrap().unwrap();
        write_frame(
            &mut second,
            &connected_envelope(connect.request_id, pinned.clone(), pinned),
        )
        .unwrap();
        let challenge: ClientEnvelope = read_frame(&mut second).unwrap().unwrap();
        assert_eq!(challenge.request, ClientRequest::PeerChallenge);
    });

    let budget = Duration::from_millis(200);
    let mut client = ControlClient::connect(&socket).unwrap();
    let error = client
        .device_proof_request(ClientRequest::PeerChallenge, Some(Instant::now() + budget))
        .unwrap_err();
    assert!(
        matches!(&error, ControlError::ReplyTimeout { timeout, .. } if *timeout <= budget),
        "expected ReplyTimeout within {budget:?}, got {error:?}"
    );
    assert_eq!(
        crate::daemon_health::current(),
        crate::daemon_health::State::Responsive
    );
    finished.send(()).unwrap();
    drop(client);

    let mut second = ControlClient::connect(&socket).unwrap();
    let closed = second
        .device_proof_request(
            ClientRequest::PeerChallenge,
            Some(Instant::now() + Duration::from_secs(2)),
        )
        .unwrap_err();
    assert!(
        closed.is_connection_closed(),
        "expected a closed proof connection, got {closed:?}"
    );
    assert!(
        matches!(
            crate::daemon_health::current(),
            crate::daemon_health::State::Unreachable { .. }
        ),
        "expected Unreachable after closed proof connection, got {:?}",
        crate::daemon_health::current()
    );
    drop(second);
    server.join().unwrap();
}

/// A request an older daemon has no encoding for is refused like one it turned
/// away: nothing reaches it, and the connection serves the next request.
/// Anything that retries a failed connection would otherwise hold the same
/// request forever, with every later one behind it.
#[test]
fn a_request_naming_a_provider_the_daemon_predates_is_refused_and_the_next_one_is_served() {
    use crate::{
        agent::Provider,
        terminal_ipc::{MISTRAL_VIBE, OPENCODE},
    };
    // The newest released daemon this client still connects to.
    let protocol = crate::update::source::protocols()
        .filter(|&protocol| protocol < OPENCODE.min(MISTRAL_VIBE))
        .max()
        .expect("a released daemon from before these providers");
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let server = thread::spawn(move || {
        let pinned = proof("session", "boot", "incarnation");
        let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        let mut connected = connected_envelope(connect.request_id, pinned.clone(), pinned.clone());
        connected.version = protocol;
        write_frame(&mut server_stream, &connected).unwrap();
        let next: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(next.request, ClientRequest::ProviderStatus);
        write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: protocol,
                request_id: Some(next.request_id),
                proof: pinned,
                message: ServerMessage::Response {
                    response: ServerResponse::ProviderStatus(Vec::new()),
                },
            },
        )
        .unwrap();
    });
    let mut client = ControlClient::from_stream_at_source_protocol(
        client_stream,
        Instant::now() + Duration::from_secs(5),
        protocol,
    )
    .unwrap();
    for provider in [Provider::OpenCode, Provider::Vibe] {
        let refused = client.provider_update(provider);
        assert!(
            matches!(
                &refused,
                Err(ControlError::Remote {
                    code: ProtocolErrorCode::InvalidRequest,
                    retryable: false,
                    ..
                })
            ),
            "{provider:?}: {refused:?}"
        );
    }
    assert!(client.provider_status().unwrap().is_empty());
    drop(client);
    server.join().unwrap();
}
