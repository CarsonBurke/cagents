use std::path::PathBuf;

use super::*;
use crate::{model::TerminalId, terminal_ipc::capabilities::read_hello};

#[test]
fn command_run_refuses_an_unavailable_command_without_launching() {
    let (_proof, host) = panic_test_host("command-core");
    let directory = crate::fixture_tempdir().unwrap();
    let registry =
        super::super::model::Registry::at(&directory.path().join("registry.sqlite3")).unwrap();
    host.lock().unwrap().install_model(registry);
    let command = uuid::Uuid::new_v4();
    let request = ClientRequest::Command {
        authority: crate::agent_execution::Authority::default(),
        operation: crate::commands::Request::Run(crate::commands::RunRequest {
            command,
            revision: 1,
            subject: None,
            input: None,
            project: None,
            agent: None,
            idempotency_key: uuid::Uuid::new_v4(),
            account: None,
        }),
    };
    let (response, events, shutdown) = process_request(&host, 1, request).unwrap();
    assert_eq!(
        response,
        ServerResponse::Command(crate::commands::Response::Refused(
            crate::commands::RunError::CommandUnavailable { command },
        )),
    );
    assert!(events.is_empty());
    assert!(!shutdown);
}

mod reconnect_output {
    use super::*;
    use crate::{
        host::state::before_metadata_read,
        model::{LaunchRecipe, TerminalContinuity, TerminalSession},
        terminal::{CellSnapshot, CellText, RenderSnapshot, RenderStreamFixture, RowSnapshot},
    };

    fn publish(stream: &RenderStreamFixture, generation: u64, text: &str) {
        stream.publish_snapshot(RenderSnapshot {
            generation,
            columns: 4,
            rows: 1,
            lines: vec![Arc::new(RowSnapshot {
                cells: text
                    .chars()
                    .map(|character| CellSnapshot {
                        text: CellText::new(&character.to_string()),
                        ..CellSnapshot::default()
                    })
                    .collect(),
                ..RowSnapshot::default()
            })]
            .into(),
            ..RenderSnapshot::empty()
        });
    }

    fn snapshot(host: &SharedHost, id: TerminalId, after_generation: u64) -> TerminalSnapshot {
        snapshot_for(host, 2, id, after_generation)
    }

    fn snapshot_for(
        host: &SharedHost,
        client: u64,
        id: TerminalId,
        after_generation: u64,
    ) -> TerminalSnapshot {
        let (response, _, _) = process_request(
            host,
            client,
            ClientRequest::Snapshot {
                terminal_id: id,
                after_generation,
            },
        )
        .unwrap();
        let ServerResponse::Snapshot { snapshot, .. } = response else {
            panic!("expected the terminal snapshot response");
        };
        snapshot.unwrap_or_else(|| {
            panic!("output after reveal did not advance beyond presentation {after_generation}")
        })
    }

    fn terminal() -> (SharedHost, TerminalId, RenderStreamFixture) {
        let (_, host) = panic_test_host("reconnect-output");
        let id = TerminalId::new();
        let recipe = LaunchRecipe {
            program: "/must-not-execute".into(),
            arguments: Vec::new(),
            working_directory: "/".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let stream = RenderStreamFixture::new(|_| {});
        publish(&stream, 1, "init");
        {
            let mut state = host.lock().unwrap();
            state.register_client(1);
            state.reserve_spawn(id).unwrap();
            state
                .finish_spawn(
                    1,
                    TerminalSession {
                        id,
                        launch: recipe.clone(),
                        continuity: TerminalContinuity::RelaunchAvailable {
                            recipe,
                            last_exit: None,
                        },
                        owned_codex_listener: None,
                        transcript_path: None,
                        resume_hint: None,
                        recovery_origin: None,
                        predecessor: None,
                    },
                    stream.handle.clone(),
                    true,
                )
                .unwrap();
        }
        (host, id, stream)
    }

    #[test]
    fn reconnect_uses_the_worker_installed_during_the_transcript_read() {
        let (host, id, _stream) = terminal();
        let directory = tempfile::tempdir().unwrap();
        let original_path = directory.path().join("original.log");
        let replacement_path = directory.path().join("replacement.log");
        std::fs::write(&original_path, "old").unwrap();
        std::fs::write(&replacement_path, "replacement").unwrap();
        {
            let mut state = host.lock().unwrap();
            state.register_client(2);
            state
                .terminals
                .get_mut(&id)
                .unwrap()
                .session
                .transcript_path = Some(original_path);
        }
        let replacement = RenderStreamFixture::new(|_| {});
        publish(&replacement, 2, "next");
        before_metadata_read({
            let host = Arc::clone(&host);
            let handle = replacement.handle.clone();
            let path = replacement_path.clone();
            move || {
                let mut state = host.lock().unwrap();
                let record = state.terminals.get_mut(&id).unwrap();
                record.handle = handle;
                record.session.transcript_path = Some(path);
            }
        });

        let (resumed, replay) = prepare_resume(
            &host,
            2,
            vec![ResumeCursor {
                terminal_id: id,
                generation: crate::terminal_ipc::SUPPRESS_GRID_REPLAY,
                event_sequence: 0,
            }],
            &current_proof(&host),
            1,
            PROTOCOL_VERSION,
            None,
        )
        .unwrap();
        let [terminal] = resumed.as_slice() else {
            panic!("expected the replacement terminal to resume");
        };
        assert_eq!(terminal.session.id, id);
        assert_eq!(terminal.generation, 2);
        let metadata = terminal.transcript.as_ref().unwrap();
        assert_eq!(metadata.path, replacement_path);
        assert_eq!(metadata.byte_len, 11);
        assert!(matches!(
            replay.first(),
            Some(ServerMessage::TerminalWorker { terminal_id, instance })
                if *terminal_id == id && *instance == replacement.handle.execution_instance()
        ));
    }

    fn successive_frames(visibility: TerminalVisibility, reconnect: bool, cursor: u64) {
        let (host, id, stream) = terminal();
        process_request(
            &host,
            1,
            ClientRequest::SetVisibility {
                terminal_id: id,
                visibility,
            },
        )
        .unwrap();
        disconnect_client(&host, 1);
        host.lock().unwrap().register_client(2);
        let replay = if reconnect {
            // The real Connect handler delegates its resume handshake here.
            let (resumed, replay) = prepare_resume(
                &host,
                2,
                vec![ResumeCursor {
                    terminal_id: id,
                    generation: cursor,
                    event_sequence: 0,
                }],
                &current_proof(&host),
                1,
                PROTOCOL_VERSION,
                None,
            )
            .unwrap();
            assert_eq!(resumed.len(), 1);
            assert_eq!(resumed[0].session.id, id);
            replay
        } else {
            let (response, replay, _) = process_request(
                &host,
                2,
                ClientRequest::Attach {
                    terminal_id: id,
                    after_generation: cursor,
                    after_event_sequence: 0,
                },
            )
            .unwrap();
            assert!(matches!(response, ServerResponse::Attached { .. }));
            replay
        };
        if cursor == crate::terminal_ipc::SUPPRESS_GRID_REPLAY {
            assert!(
                !replay
                    .iter()
                    .any(|message| matches!(message, ServerMessage::Snapshot { .. })),
                "hidden attachment must still suppress grid replay"
            );
        }
        process_request(
            &host,
            2,
            ClientRequest::SetVisibility {
                terminal_id: id,
                visibility: TerminalVisibility::Visible,
            },
        )
        .unwrap();
        // Real worker publication; the fixture supplies grids without a PTY.
        publish(&stream, 2, "back");
        let mut screen =
            cagents_terminal_client::apply_snapshot(snapshot(&host, id, 0), None).unwrap();
        if cursor != crate::terminal_ipc::SUPPRESS_GRID_REPLAY {
            assert!(screen.generation > cursor);
        }
        for (generation, text) in [(3, "more"), (4, "done")] {
            publish(&stream, generation, text);
            let next = snapshot(&host, id, screen.generation);
            assert!(next.generation > screen.generation);
            screen = cagents_terminal_client::apply_snapshot(next, Some(&screen)).unwrap();
            assert_eq!(
                screen.lines[0]
                    .cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>(),
                text
            );
        }
    }

    fn retained_frames(visibility: TerminalVisibility, reconnect: bool, overlapping: bool) {
        let (host, id, stream) = terminal();
        let client = cagents_terminal_client::RetainedPresentationFixture::new();
        assert!(client.apply(snapshot_for(&host, 1, id, 0)));
        // Scrolling changes presentation revisions without advancing the worker.
        for _ in 0..99 {
            process_request(
                &host,
                1,
                ClientRequest::Scroll {
                    terminal_id: id,
                    scroll: crate::terminal_ipc::TerminalScroll::Bottom,
                },
            )
            .unwrap();
        }
        assert!(client.apply(snapshot_for(&host, 1, id, client.cursor())));
        assert_eq!(stream.handle.generation(), 1);
        assert_eq!(client.cursor(), 100);
        client.set_visibility(visibility);
        process_request(
            &host,
            1,
            ClientRequest::SetVisibility {
                terminal_id: id,
                visibility,
            },
        )
        .unwrap();
        if !overlapping {
            if reconnect {
                disconnect_client(&host, 1);
            } else {
                process_request(&host, 1, ClientRequest::Detach { terminal_id: id }).unwrap();
            }
        }
        host.lock().unwrap().register_client(2);
        let replay = if reconnect {
            prepare_resume(
                &host,
                2,
                vec![ResumeCursor {
                    terminal_id: id,
                    generation: client.cursor(),
                    event_sequence: 0,
                }],
                &current_proof(&host),
                1,
                PROTOCOL_VERSION,
                None,
            )
            .unwrap()
            .1
        } else {
            process_request(
                &host,
                2,
                ClientRequest::Attach {
                    terminal_id: id,
                    after_generation: client.cursor(),
                    after_event_sequence: 0,
                },
            )
            .unwrap()
            .1
        };
        assert!(
            !replay
                .iter()
                .any(|message| matches!(message, ServerMessage::Snapshot { .. }))
        );
        if overlapping {
            disconnect_client(&host, 1);
        }
        client.set_visibility(TerminalVisibility::Visible);
        process_request(
            &host,
            2,
            ClientRequest::SetVisibility {
                terminal_id: id,
                visibility: TerminalVisibility::Visible,
            },
        )
        .unwrap();
        let delivery = host.lock().unwrap().clients[&2].clone();
        let redraw = (0..delivery.queued())
            .filter_map(|_| match delivery.pop().unwrap().into_message() {
                ServerMessage::Redraw { generation, .. } => Some(generation),
                _ => None,
            })
            .max()
            .expect("reveal must announce a redraw");
        assert!(
            client.needs_snapshot(redraw),
            "reveal presentation {redraw} was rejected by the retained client at {}",
            client.frame().generation
        );
        // The client must also accept a full repaint through its publication filter.
        let reveal = snapshot(&host, id, client.cursor());
        let revision = reveal.generation;
        assert!(client.apply(reveal));
        assert_eq!(client.frame().generation, revision);
        assert!(revision > 100);
        process_request(
            &host,
            2,
            ClientRequest::AcknowledgeRedraw {
                terminal_id: id,
                generation: revision,
            },
        )
        .unwrap();
        for (generation, text) in [(2, "more"), (3, "done")] {
            publish(&stream, generation, text);
            let next = snapshot(&host, id, client.cursor());
            assert!(client.needs_snapshot(next.generation));
            let revision = next.generation;
            assert!(client.apply(next));
            let frame = client.frame();
            assert_eq!(frame.generation, revision);
            assert_eq!(
                frame.lines[0]
                    .cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>(),
                text
            );
            process_request(
                &host,
                2,
                ClientRequest::AcknowledgeRedraw {
                    terminal_id: id,
                    generation: revision,
                },
            )
            .unwrap();
        }
    }

    #[test]
    fn retained_hidden_reconnect_applies_reveal_and_successive_frames() {
        retained_frames(TerminalVisibility::Hidden, true, false);
    }

    #[test]
    fn retained_hibernated_reconnect_applies_reveal_and_successive_frames() {
        retained_frames(TerminalVisibility::Hibernated, true, false);
    }

    #[test]
    fn retained_hidden_attach_applies_reveal_and_successive_frames() {
        retained_frames(TerminalVisibility::Hidden, false, false);
    }

    #[test]
    fn retained_hibernated_attach_applies_reveal_and_successive_frames() {
        retained_frames(TerminalVisibility::Hibernated, false, false);
    }

    #[test]
    fn retained_hidden_reconnect_before_old_disconnect_applies_frames() {
        retained_frames(TerminalVisibility::Hidden, true, true);
    }

    #[test]
    fn hidden_reconnect_keeps_successive_output_frames_advancing() {
        successive_frames(
            TerminalVisibility::Hidden,
            true,
            crate::terminal_ipc::SUPPRESS_GRID_REPLAY,
        );
    }

    #[test]
    fn hibernated_reconnect_keeps_successive_output_frames_advancing() {
        successive_frames(
            TerminalVisibility::Hibernated,
            true,
            crate::terminal_ipc::SUPPRESS_GRID_REPLAY,
        );
    }

    #[test]
    fn hidden_attach_keeps_successive_output_frames_advancing() {
        successive_frames(
            TerminalVisibility::Hidden,
            false,
            crate::terminal_ipc::SUPPRESS_GRID_REPLAY,
        );
    }

    #[test]
    fn finite_reconnect_cursor_still_advances_past_the_observed_presentation() {
        successive_frames(TerminalVisibility::Visible, true, 100);
    }
}

#[test]
fn recovery_chat_requests_preserve_ordinary_exit_and_committed_shutdown_fences() {
    for ordinary_exit in [true, false] {
        let (proof, host) = panic_test_host("recovery-chat-exit-fence");
        host.lock()
            .unwrap()
            .retain_startup_recovery("original owner requires explicit Close".into());
        // The new read-only request crosses the real dispatch path before
        // shutdown, without requiring an actor, adoption or transcript.
        assert!(matches!(
            process_request(&host, 0, ClientRequest::ChatList).unwrap().0,
            ServerResponse::ChatListed { sessions } if sessions.is_empty()
        ));
        let source = crate::chat::Session {
            id: TerminalId::new(),
            proof: Some(proof),
            terminal: None,
            native_continuity: Default::default(),
            owned_codex_listener: None,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Codex,
                session_id: None,
                recipe: crate::model::LaunchRecipe {
                    program: "/must-not-execute".into(),
                    arguments: Vec::new(),
                    working_directory: "/".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
        };
        {
            let mut state = host.lock().unwrap();
            if ordinary_exit {
                state.begin_ordinary_exit_cleanup();
            } else {
                // No live originals exist in this local gate fixture, so
                // the real request_shutdown transition may commit.
                state.request_shutdown();
            }
            assert!(state.shutting_down());
        }
        for request in [
            ClientRequest::ChatList,
            ClientRequest::ChatCloseRetained { session: source },
            ClientRequest::ShutdownV1 {
                version: SHUTDOWN_VERSION,
                operation: ShutdownOperation::Preflight,
            },
        ] {
            let startup = chat_startup_request(&request);
            let shutdown = matches!(request, ClientRequest::ShutdownV1 { .. });
            let failure = process_request(&host, 0, request).unwrap_err();
            assert_eq!(failure.retryable, startup);
            assert_eq!(
                failure.code,
                if ordinary_exit {
                    ProtocolErrorCode::TerminalUnavailable
                } else {
                    ProtocolErrorCode::DaemonShutdownCommitted
                }
            );
            assert_eq!(
                failure.message,
                if ordinary_exit && shutdown {
                    "The daemon is already shutting down. It is waiting for its session processes to exit. Run `cagents daemon status` to check progress."
                } else if ordinary_exit {
                    "The daemon is already shutting down. It is waiting for its session processes to exit."
                } else {
                    "The background service is stopping or updating, so it isn't taking requests. Try again in a moment."
                }
            );
            let state = host.lock().unwrap();
            assert!(state.shutting_down());
            assert_eq!(state.ordinary_exit_cleanup_pending(), ordinary_exit);
            assert_eq!(
                state.startup_recovery(),
                Some("original owner requires explicit Close")
            );
            assert!(state.chats.is_empty());
            assert!(state.chat_spawning.is_empty());
            assert!(state.native_closing.is_empty());
        }
    }
}

#[test]
fn oversized_chat_inventory_lists_through_the_connection_writer() {
    use crate::{
        control::{ControlClient, ControlError},
        terminal_ipc::ChatInventoryPage,
    };

    let (proof, host) = panic_test_host("wire-chat-pages");
    let (mut session, _) = account_switch_sessions(proof);
    session
        .launch
        .recipe
        .environment
        .extend((0..8).map(|index| (format!("FIXTURE_VALUE_{index}"), "x".repeat(120 * 1024))));
    let mut expected = Vec::new();
    {
        let mut state = host.lock().unwrap();
        for _ in 0..9 {
            session.id = TerminalId::new();
            state.chat_spawning.insert(session.id, session.clone());
            expected.push(session.id);
        }
    }
    expected.sort_unstable();

    thread::scope(|scope| {
        let (stream, peer) = UnixStream::pair().unwrap();
        scope.spawn(|| serve_fixture_user(peer, 1, host.clone()));
        let mut client = ControlClient::from_stream(stream).unwrap();
        let sessions = client.list_chats().unwrap();
        assert_eq!(
            sessions
                .iter()
                .map(|session| session.id)
                .collect::<Vec<_>>(),
            expected
        );
        assert!(
            sessions
                .iter()
                .all(|hosted| hosted.launch.recipe == session.launch.recipe)
        );

        let ServerResponse::ChatListedPage(first) =
            client.fixture_request(ClientRequest::ChatList).unwrap()
        else {
            panic!("oversized inventory must start with a page");
        };
        assert!(!first.complete);
        let removed = expected.pop().unwrap();
        host.lock().unwrap().chat_spawning.remove(&removed).unwrap();
        let continuation = ClientRequest::ChatListPage {
            receipt: first.receipt,
            offset: first.sessions.len() as u32,
        };
        let (other, peer) = UnixStream::pair().unwrap();
        scope.spawn(|| serve_fixture_user(peer, 2, host.clone()));
        let mut other = ControlClient::from_stream(other).unwrap();
        assert!(matches!(
            other.fixture_request(continuation),
            Err(ControlError::Remote {
                retryable: true,
                ..
            })
        ));
        let mut first = Some(first);
        let frozen = ChatInventoryPage::collect(
            |request| match request {
                ClientRequest::ChatList => {
                    Ok(ServerResponse::ChatListedPage(first.take().unwrap()))
                }
                request => client.fixture_request(request),
            },
            |message| ControlError::Configure(io::Error::other(message)),
        )
        .unwrap();
        assert_eq!(frozen.last().unwrap().id, removed);
        assert_eq!(frozen.len(), expected.len() + 1);
        assert_eq!(
            client
                .list_chats()
                .unwrap()
                .iter()
                .map(|session| session.id)
                .collect::<Vec<_>>(),
            expected,
        );
    });
}

fn account_switch_sessions(
    proof: HostSessionProof,
) -> (crate::chat::Session, crate::chat::Session) {
    let source = crate::chat::Session {
        id: TerminalId::new(),
        proof: Some(proof),
        terminal: None,
        native_continuity: Default::default(),
        owned_codex_listener: None,
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Codex,
            session_id: Some("12345678-1234-4234-8234-123456789abc".into()),
            recipe: crate::model::LaunchRecipe {
                program: "/must-not-execute".into(),
                arguments: Vec::new(),
                working_directory: "/".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        },
    };
    let mut replacement = source.clone();
    replacement.id = TerminalId::new();
    replacement.proof = None;
    (source, replacement)
}

/// The daemon's admission refuses an automatic account switch before it
/// changes anything, so the switch is marked as refused before any effect
/// and keeps the sentence; an explicit recovery keeps the refusal as is.
#[test]
fn admission_refusing_an_automatic_switch_marks_it_not_admitted() {
    let (proof, host) = panic_test_host("automatic-switch-admission");
    let (source, replacement) = account_switch_sessions(proof);
    host.lock().unwrap().request_shutdown();
    for (idle_generation, code) in [
        (Some(3), ProtocolErrorCode::NotAdmitted),
        (None, ProtocolErrorCode::DaemonShutdownCommitted),
    ] {
        let failure = process_request(
            &host,
            0,
            ClientRequest::ChatRecoverAccount {
                source: source.clone(),
                replacement: replacement.clone(),
                idle_generation,
                execution_environment: Default::default(),
            },
        )
        .unwrap_err();
        assert_eq!(failure.code, code, "{idle_generation:?}");
        assert_eq!(
            failure.message,
            "The background service is stopping or updating, so it isn't taking requests. Try again in a moment."
        );
        assert!(!failure.retryable);
        let state = host.lock().unwrap();
        assert!(state.chats.is_empty());
        assert!(state.chat_spawning.is_empty());
    }
}

fn wire_control_request(
    stream: &mut UnixStream,
    proof: &HostSessionProof,
    id: u64,
    request: ClientRequest,
) {
    crate::terminal_ipc::write_frame(
        stream,
        &ClientEnvelope {
            version: PROTOCOL_VERSION,
            proof: Some(proof.clone()),
            request_id: id,
            request,
        },
    )
    .unwrap();
}

fn await_exclusive_queue(gate: &ControlGate) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while gate.try_shared().is_some() {
        assert!(
            Instant::now() < deadline,
            "the exclusive request never queued"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_queued_account_switch_is_refused_if_the_workspace_is_reopening() {
    let (proof, host) = panic_test_host("queued-account-switch");
    let (source, mut replacement) = account_switch_sessions(proof);
    replacement
        .launch
        .recipe
        .environment
        .insert("CODEX_HOME".into(), "/alternate-account".into());
    assert!(crate::chat::is_account_recovery(&source, &replacement));
    let gate = control_gate(&host);
    thread::scope(|scope| {
        let update = gate.exclusive();
        let switch = scope.spawn(|| {
            process_request(
                &host,
                1,
                ClientRequest::ChatRecoverAccount {
                    source,
                    replacement,
                    idle_generation: Some(3),
                    execution_environment: Default::default(),
                },
            )
        });
        host.lock().unwrap().workspace_reopening = true;
        drop(update);

        let failure = switch.join().unwrap().unwrap_err();
        assert_eq!(failure.code, ProtocolErrorCode::NotAdmitted);
        assert!(failure.retryable);
        assert_eq!(
            failure.message,
            crate::workspace_model::WORKSPACE_WRITER_UNAVAILABLE
        );
        let state = host.lock().unwrap();
        assert!(state.chats.is_empty());
        assert!(state.chat_spawning.is_empty());
    });
}

#[test]
fn oversized_resume_returns_a_correlated_refusal_without_replay() {
    use crate::{model::LaunchRecipe, terminal::RenderStreamFixture};

    let (proof, host) = panic_test_host("wire-resume-budget");
    let directory = tempfile::tempdir().unwrap();
    let transcript = directory.path().join("terminal.log");
    std::fs::write(&transcript, "previous output").unwrap();
    let recipe = LaunchRecipe {
        environment: (0..8)
            .map(|index| (format!("FIXTURE_VALUE_{index}"), "x".repeat(127 * 1024)))
            .collect(),
        ..LaunchRecipe::shell("/".into()).unwrap()
    };
    let mut cursors = Vec::new();
    {
        let mut state = host.lock().unwrap();
        state.register_client(1);
        for _ in 0..9 {
            let id = TerminalId::new();
            state.reserve_spawn(id).unwrap();
            state
                .finish_spawn(
                    1,
                    TerminalDescriptor::relaunchable(id, recipe.clone(), Some(transcript.clone()))
                        .session,
                    RenderStreamFixture::new(|_| {}).handle,
                    false,
                )
                .unwrap();
            cursors.push(ResumeCursor {
                terminal_id: id,
                generation: crate::terminal_ipc::SUPPRESS_GRID_REPLAY,
                event_sequence: 0,
            });
        }
    }
    let id = cursors[0].terminal_id;
    // Eight descriptors fit just below the wire ceiling. The old inventory
    // reply's fixed headroom would refuse this valid handshake.
    let (resumed, _) = prepare_resume(
        &host,
        3,
        cursors[..8].to_vec(),
        &proof,
        7,
        PROTOCOL_VERSION,
        None,
    )
    .unwrap();
    assert_eq!(resumed.len(), 8);
    assert!(resumed.iter().all(|terminal| {
        terminal
            .transcript
            .as_ref()
            .is_some_and(|metadata| metadata.path == transcript && metadata.byte_len == 15)
    }));
    disconnect_client(&host, 3);

    let (mut stream, peer) = UnixStream::pair().unwrap();
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| serve_fixture_user(peer, 2, host.clone()));
        crate::terminal_ipc::write_frame(
            &mut stream,
            &ClientEnvelope {
                version: PROTOCOL_VERSION,
                request_id: 7,
                proof: None,
                request: ClientRequest::Connect {
                    expected_host: Some(proof.clone()),
                    resume: cursors,
                },
            },
        )
        .unwrap();
        let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
        let reply: ServerEnvelope = codec.read(&mut stream).unwrap().unwrap();
        assert_eq!(reply.request_id, Some(7));
        assert_eq!(reply.proof, proof);
        assert!(matches!(
            reply.message,
            ServerMessage::Error(ProtocolError {
                code: ProtocolErrorCode::InvalidRequest,
                message,
                retryable: false,
            }) if message.contains("attach terminals separately")
        ));
        assert!(codec.read::<ServerEnvelope>(&mut stream).unwrap().is_none());
    });
    assert!(!host.lock().unwrap().descriptor(2, id).unwrap().attached);
}

#[test]
fn a_device_mention_stops_its_blocked_git_read_when_the_peer_disconnects() {
    use crate::device_service::{Operation, Reply};
    use crate::repository::{MentionFilesRead, RepositoryRequest};
    use std::{ffi::CString, fs, os::unix::fs::OpenOptionsExt};

    let (proof, host) = panic_test_host("device-mention-disconnect");
    let directory = crate::fixture_tempdir().unwrap();
    let blocked = directory.path().join("blocked");
    let ready = directory.path().join("ready");
    let git = |worktree: &std::path::Path, args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(worktree)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
    };
    for worktree in [&blocked, &ready] {
        fs::create_dir(worktree).unwrap();
        git(worktree, &["init", "-q", "--template="]);
    }
    fs::write(ready.join("checked.txt"), "ready to list").unwrap();
    let fifo = directory.path().join("blocked-config");
    let name = CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: the terminated path names a new FIFO within the private fixture.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    git(
        &blocked,
        &[
            "config",
            "--local",
            "--add",
            "include.path",
            fifo.to_str().unwrap(),
        ],
    );

    let connect = |id| {
        let (stream, peer) = UnixStream::pair().unwrap();
        stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
        let host = Arc::clone(&host);
        let (done, completed) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            serve(peer, id, host);
            let _ = done.send(());
        });
        let (stream, _) = crate::control::ControlClient::from_stream(stream)
            .unwrap()
            .into_handshaken_stream();
        stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
        (stream, completed, worker)
    };
    let listing = |worktree| ClientRequest::DeviceOperation {
        operation: Operation::Repository(
            serde_json::to_string(&RepositoryRequest::MentionFiles {
                worktree,
                previous: None,
            })
            .unwrap(),
        ),
    };
    let (mut stream, completed, worker) = connect(1);
    wire_control_request(&mut stream, &proof, 2, listing(blocked));
    let deadline = Instant::now() + Duration::from_secs(5);
    let writer = loop {
        match fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
        {
            Ok(writer) => break writer,
            Err(error)
                if error.raw_os_error() == Some(libc::ENXIO) && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("the admitted read never opened its Git config: {error}"),
        }
    };
    // A terminal can close meanwhile, which takes the gate this way.
    let gate = control_gate(&host);
    let closing = gate.exclusive_when_free_until(Instant::now() + Duration::from_secs(5));
    assert!(closing.is_some(), "a blocked read holds the gate");
    drop(closing);

    // Git cannot finish reading this included file while the writer remains
    // open. Closing the client must release its server before that happens.
    drop(stream);
    let cancelled = completed.recv_timeout(Duration::from_secs(5));
    // If the assertion fails, Git can read the config more than once while
    // unwinding. Remove the include before releasing the blocked read.
    fs::remove_file(&fifo).unwrap();
    drop(writer);
    worker.join().unwrap();
    cancelled.expect("disconnect must stop Git while its config remains blocked");

    let (mut stream, _, worker) = connect(2);
    wire_control_request(&mut stream, &proof, 2, listing(ready));
    stream.shutdown(Shutdown::Write).unwrap();
    let reply: ServerEnvelope = FrameCodec::new(MAX_FRAME_BYTES)
        .read(&mut stream)
        .unwrap()
        .unwrap();
    assert_eq!(reply.request_id, Some(2));
    let ServerMessage::Response {
        response:
            ServerResponse::DeviceOperation {
                reply: Reply::Repository(reply),
            },
    } = reply.message
    else {
        panic!("a new read can finish after the client closes only its write half");
    };
    let reply = serde_json::from_str::<crate::repository::RepositoryReply>(&reply)
        .unwrap()
        .into_mention_files()
        .unwrap();
    assert!(matches!(reply, MentionFilesRead::Listed { paths, .. } if paths == ["checked.txt"]));
    drop(stream);
    worker.join().unwrap();
}

#[test]
fn a_queued_account_switch_can_be_withdrawn_while_the_daemon_is_busy() {
    let (proof, host) = panic_test_host("withdraw-account-switch");
    let (client, server) = UnixStream::pair().unwrap();
    let server_host = Arc::clone(&host);
    let server = thread::spawn(move || serve(server, 1, server_host));
    let (mut stream, _) = crate::control::ControlClient::from_stream(client)
        .unwrap()
        .into_handshaken_stream();
    let gate = control_gate(&host);
    let update = gate.exclusive();
    let (source, replacement) = account_switch_sessions(proof.clone());
    wire_control_request(
        &mut stream,
        &proof,
        2,
        ClientRequest::ChatRecoverAccount {
            source,
            replacement,
            idle_generation: Some(3),
            execution_environment: Default::default(),
        },
    );
    stream.shutdown(Shutdown::Write).unwrap();

    let reply: ServerEnvelope = FrameCodec::new(MAX_FRAME_BYTES)
        .read(&mut stream)
        .unwrap()
        .expect("the peer kept its read half open for the withdrawal reply");
    assert_eq!(reply.request_id, Some(2));
    let ServerMessage::Error(error) = reply.message else {
        panic!("the switch was not refused");
    };
    assert_eq!(error.code, ProtocolErrorCode::NotAdmitted);
    assert!(!error.retryable);
    drop(update);
    server.join().unwrap();
    let state = host.lock().unwrap();
    assert!(state.chats.is_empty());
    assert!(state.chat_spawning.is_empty());
}

#[test]
fn a_dropped_exclusive_client_releases_the_queue_even_with_buffered_input() {
    let (proof, host) = panic_test_host("abandon-queued-shutdown");
    let (client, server) = UnixStream::pair().unwrap();
    let server_host = Arc::clone(&host);
    let (dispatched, requests) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        serve_connection(
            server,
            1,
            server_host,
            |host, client, request, stream, transcript| {
                if matches!(&request, ClientRequest::Shutdown) {
                    dispatched.send(()).unwrap();
                }
                process_wire_request(host, client, request, Some(stream), transcript)
            },
        );
    });
    let (mut stream, _) = crate::control::ControlClient::from_stream(client)
        .unwrap()
        .into_handshaken_stream();
    let gate = control_gate(&host);
    let slow = gate.shared();
    wire_control_request(
        &mut stream,
        &proof,
        2,
        ClientRequest::ShutdownV1 {
            version: SHUTDOWN_VERSION,
            operation: ShutdownOperation::Preflight,
        },
    );
    await_exclusive_queue(&gate);
    wire_control_request(&mut stream, &proof, 3, ClientRequest::Shutdown);
    drop(stream);

    let (entered, ordinary) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            drop(gate.shared());
            let _ = entered.send(());
        });
        let result = ordinary.recv_timeout(Duration::from_secs(2));
        drop(slow);
        result.expect("the departed peer held ordinary requests back");
    });
    server.join().unwrap();
    assert_eq!(
        requests.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    );
    assert!(!host.lock().unwrap().shutting_down());
}

#[test]
fn the_peer_check_preserves_buffered_input_and_only_a_switch_cancels_on_write_eof() {
    use std::io::Write;
    let (mut client, mut server) = UnixStream::pair().unwrap();
    client.write_all(b"next frame").unwrap();
    assert!(!request_abandoned(&server, true));
    client.shutdown(Shutdown::Write).unwrap();
    assert!(!request_abandoned(&server, false));
    let mut input = [0; 10];
    server.read_exact(&mut input).unwrap();
    assert_eq!(&input, b"next frame");
    assert!(request_abandoned(&server, true));
}

fn wait_client_retirement(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "original terminal retirement did not settle"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn finish_test_terminal_close(
    host: &SharedHost,
    terminal: TerminalId,
    handle: &crate::terminal::TerminalHandle,
    generation: Result<Option<String>, String>,
) -> Result<(), ProtocolError> {
    let source = host.lock().unwrap().terminals[&terminal].session.clone();
    let close = reserve_terminal_close(
        host,
        terminal,
        handle,
        &source,
        None,
        generation,
        CloseBasis::Saved(None),
    )?;
    finish_terminal_close(host, close)
}

fn retry_retirement_close(
    host: &SharedHost,
    request: impl Fn() -> ClientRequest,
) -> RequestOutcome {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match process_request(host, 1, request()) {
            Ok(reply) => return reply,
            Err(error)
                if error.code == ProtocolErrorCode::TerminalUnavailable
                    && error.retryable
                    && (error.message.contains("original terminal holder")
                        || error.message.contains("Terminal worker retirement")) =>
            {
                assert!(Instant::now() < deadline, "close stayed pending: {error:?}");
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("unexpected close refusal: {error:?}"),
        }
    }
}

type RetentionClient = (
    SharedHost,
    tempfile::TempDir,
    crate::model::TerminalSession,
    crate::terminal::TerminalHandle,
);

fn retention_client_host(name: &str) -> RetentionClient {
    retention_client_worker(name, false)
}

fn retention_client_worker(name: &str, running: bool) -> RetentionClient {
    let (_, host) = panic_test_host(name);
    let directory = tempfile::Builder::new().prefix("rp-").tempdir().unwrap();
    let mut recipe = crate::model::LaunchRecipe::shell(directory.path().into()).unwrap();
    recipe.program = if running { "/bin/cat" } else { "/usr/bin/true" }.into();
    recipe.arguments.clear();
    let session = crate::model::TerminalSession {
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let terminal =
        crate::terminal::TerminalHandle::spawn(session.clone(), Default::default(), |_| {})
            .unwrap();
    if !running {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !terminal.is_completed() {
            assert!(Instant::now() < deadline, "real PTY did not complete");
            thread::sleep(Duration::from_millis(5));
        }
        terminal.shutdown().unwrap();
        let proof = host.lock().unwrap().proof_handle();
        wait_client_retirement(|| {
            matches!(
                terminal.completed_retirement(&session, &proof),
                crate::terminal::TerminalRetirement::Released
            )
        });
    }
    {
        let mut state = host.lock().unwrap();
        state.install_model(
            super::super::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        );
        state.register_client(1);
        state.reserve_spawn(session.id).unwrap();
        state
            .finish_spawn(1, session.clone(), terminal.clone(), false)
            .unwrap();
    }
    (host, directory, session, terminal)
}

/// Hold the real handler after final retirement but before serve_with can
/// enqueue its response. Ordinary exit must not seal that delivery gap.
// Linux only: the private-runtime harness lives in the exit-drain fixtures,
// which watch processes through pidfds and `/proc`.
#[cfg(target_os = "linux")]
#[test]
fn destructive_terminal_replies_drain_before_ordinary_exit_seals_delivery() {
    use std::sync::mpsc;
    const CASE: &str = "CAGENTS_EXIT_DRAIN_TEST_CASE";
    let name = thread::current().name().unwrap().to_owned();
    let cases = match std::env::var(CASE) {
        Ok(case) => vec![case],
        Err(_) => ["checked", "release", "shutdown", "chat"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
    };
    fn chat_close_case() {
        use crate::chat::protocol::{Adapter, ProcessSpec, Step};
        struct Quiet;
        impl Adapter for Quiet {
            fn initialize(&mut self) -> Result<Step, String> {
                Ok(Step::default())
            }
            fn command(&mut self, _: crate::chat::Command) -> Result<Step, String> {
                Ok(Step::default())
            }
            fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
                Ok(Step::default())
            }
        }
        thread_local! {
            static PAUSE: std::cell::RefCell<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>> =
                const { std::cell::RefCell::new(None) };
        }
        fn close_then_pause(
            host: &SharedHost,
            client: ClientId,
            request: ClientRequest,
        ) -> Result<RequestOutcome, ProtocolError> {
            let closing = matches!(&request, ClientRequest::ChatClose { .. });
            if matches!(&request, ClientRequest::ChatCloseRetained { .. }) {
                assert!(
                    host.lock().unwrap().ordinary_exit_cleanup_blocked(),
                    "retained Close must own reply custody even on refusal"
                );
            }
            let result = process_request(host, client, request);
            if closing {
                assert!(result.is_ok(), "real native chat close failed: {result:?}");
                assert!(host.lock().unwrap().chats.is_empty());
                PAUSE.with(|pause| {
                    let (closed, resume) = pause.borrow_mut().take().unwrap();
                    closed.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(5)).unwrap();
                });
            }
            result
        }
        fn send(
            stream: &mut UnixStream,
            proof: &HostSessionProof,
            id: u64,
            request: ClientRequest,
        ) {
            FrameCodec::new(MAX_CLIENT_FRAME_BYTES)
                .write(
                    stream,
                    &ClientEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: id,
                        proof: Some(proof.clone()),
                        request,
                    },
                )
                .unwrap();
        }
        fn reply(stream: &mut UnixStream, id: u64) -> ServerMessage {
            let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
            loop {
                let envelope = codec
                    .read::<ServerEnvelope>(stream)
                    .unwrap()
                    .expect("native close reply lost before delivery drained");
                if envelope.request_id == Some(id) {
                    return envelope.message;
                }
            }
        }
        let (proof, host) = panic_test_host("chat-reply-custody");
        let directory = tempfile::Builder::new().prefix("cq-").tempdir().unwrap();
        let mut recipe = crate::model::LaunchRecipe::shell(directory.path().into()).unwrap();
        // The adapter is in-process; its harmless JSON-lines transport
        // is a real local cat, never an installed model/provider.
        recipe.program = "/bin/cat".into();
        recipe.arguments.clear();
        let spec = ProcessSpec::from(&recipe);
        let mut initial = Step::default();
        let store = crate::chat::runtime::preflight(&spec, &mut initial).unwrap();
        let actor = crate::chat::runtime::Handle::start(
            spec,
            Box::new(Quiet),
            initial,
            store,
            None,
            |_| {},
        )
        .unwrap();
        assert!(!actor.is_completed());
        let source = crate::chat::Session {
            id: TerminalId::new(),
            proof: Some(proof.clone()),
            terminal: None,
            native_continuity: Default::default(),
            owned_codex_listener: None,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Omp,
                recipe,
                session_id: None,
                draft_model: None,
            },
        };
        {
            let mut state = host.lock().unwrap();
            state.install_model(
                super::super::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
            );
            state.chats.insert(source.id, {
                let __exec_instance = uuid::Uuid::new_v4();
                let __session = source.clone();
                let __handle = actor.clone();
                let __stream = crate::host::chat::presentation::ChatStream::shared(
                    __handle.clone(),
                    __exec_instance,
                    &__session,
                    std::collections::BTreeMap::from([(1, false)]),
                    Default::default(),
                );
                super::super::chat::Record {
                    console_recipe: None,
                    paired_terminal: None,
                    source_process: None,
                    completion_observed: false,
                    stream: __stream,
                }
            });
        }
        let (mut stream, server_stream) = UnixStream::pair().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (closed_tx, closed_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let serving_host = Arc::clone(&host);
        let serving = thread::spawn(move || {
            PAUSE.with(|pause| *pause.borrow_mut() = Some((closed_tx, resume_rx)));
            serve_with(server_stream, 1, serving_host, close_then_pause);
        });
        send(
            &mut stream,
            &proof,
            1,
            ClientRequest::Connect {
                expected_host: Some(proof.clone()),
                resume: Vec::new(),
            },
        );
        assert!(matches!(
            reply(&mut stream, 1),
            ServerMessage::Response {
                response: ServerResponse::Connected { .. }
            }
        ));
        // This actor has no detached authenticated holder. Real retained
        // cleanup must refuse it; its error reply must release the guard.
        // Successful retained-native teardown is not claimed here.
        send(
            &mut stream,
            &proof,
            2,
            ClientRequest::ChatCloseRetained {
                session: source.clone(),
            },
        );
        assert!(matches!(reply(&mut stream, 2), ServerMessage::Error(error)
            if error.code == ProtocolErrorCode::TerminalUnavailable && error.retryable));
        let deadline = Instant::now() + Duration::from_secs(5);
        while host.lock().unwrap().ordinary_exit_cleanup_blocked() {
            assert!(
                Instant::now() < deadline,
                "refused retained close leaked reply custody"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!actor.is_completed());
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle()
                .same_attachment(&actor)
        );
        assert!(host.lock().unwrap().chat_spawning.is_empty());
        assert!(host.lock().unwrap().native_closing.is_empty());
        send(
            &mut stream,
            &proof,
            3,
            ClientRequest::ChatClose { chat_id: source.id },
        );
        closed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(actor.is_completed());
        assert!(host.lock().unwrap().chats.is_empty());
        let super::super::OrdinaryExit::Draining(drain) =
            super::super::begin_ordinary_exit(&host, false)
        else {
            panic!("ordinary fixture must enter cleanup");
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !drain.try_seal_absence() {
            assert!(
                Instant::now() < deadline,
                "chat child custody did not settle"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let mut cleanup_error = None;
        assert!(host.lock().unwrap().ordinary_exit_cleanup_blocked());
        assert!(!super::super::finish_shutdown_owners(
            &host,
            &mut cleanup_error,
            false
        ));
        resume_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while host.lock().unwrap().ordinary_exit_cleanup_blocked() {
            assert!(
                Instant::now() < deadline,
                "native chat reply guard did not release"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(super::super::finish_shutdown_owners(
            &host,
            &mut cleanup_error,
            false
        ));
        assert!(cleanup_error.is_none());
        let deliveries = {
            let mut state = host.lock().unwrap();
            assert!(drain.try_seal_absence());
            assert!(!state.ordinary_exit_cleanup_blocked());
            let deliveries = state.close_ordinary_exit_registration();
            assert_eq!(
                state.begin_custody_reply(99).unwrap_err().code,
                ProtocolErrorCode::TerminalUnavailable
            );
            deliveries
        };
        super::super::close_shutdown_deliveries(&host, &deliveries);
        assert!(matches!(reply(&mut stream, 3), ServerMessage::Response {
            response: ServerResponse::ChatClosed { chat_id, .. }
        } if chat_id == source.id));
        let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
        while let Some(envelope) = codec.read::<ServerEnvelope>(&mut stream).unwrap() {
            assert_eq!(envelope.request_id, None);
            assert!(matches!(envelope.message, ServerMessage::HostShuttingDown));
        }
        serving.join().unwrap();
        assert!(host.lock().unwrap().clients.is_empty());
        assert!(!host.lock().unwrap().ordinary_exit_cleanup_blocked());
    }
    for case in cases {
        let Some(_root) = super::super::exit_drain_tests::private_runtime_case(&name, Some(&case))
        else {
            continue;
        };
        if case == "chat" {
            chat_close_case();
            continue;
        }
        thread_local! {
            static PAUSE: std::cell::RefCell<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>> =
                const { std::cell::RefCell::new(None) };
        }
        fn retire_then_pause(
            host: &SharedHost,
            client: ClientId,
            request: ClientRequest,
        ) -> Result<RequestOutcome, ProtocolError> {
            let closing = matches!(
                &request,
                ClientRequest::CloseTerminalChecked { .. }
                    | ClientRequest::CloseTerminalSource { .. }
                    | ClientRequest::ReleaseCompletedTerminal { .. }
                    | ClientRequest::ShutdownTerminal { .. }
            );
            let result = process_request(host, client, request);
            if closing {
                assert!(
                    result.is_ok(),
                    "real terminal retirement failed: {result:?}"
                );
                let state = host.lock().unwrap();
                assert!(state.terminals.is_empty());
                assert!(state.terminal_retirements.is_empty());
                drop(state);
                PAUSE.with(|pause| {
                    let (retired, resume) = pause.borrow_mut().take().unwrap();
                    retired.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(5)).unwrap();
                });
            }
            result
        }
        fn send(
            stream: &mut UnixStream,
            proof: &HostSessionProof,
            request_id: u64,
            request: ClientRequest,
        ) {
            FrameCodec::new(MAX_CLIENT_FRAME_BYTES)
                .write(
                    stream,
                    &ClientEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: Some(proof.clone()),
                        request,
                    },
                )
                .unwrap();
        }
        fn reply(stream: &mut UnixStream, request_id: u64) -> ServerMessage {
            let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
            loop {
                let envelope = codec
                    .read::<ServerEnvelope>(stream)
                    .unwrap()
                    .expect("correlated reply was lost before delivery drained");
                if envelope.request_id == Some(request_id) {
                    return envelope.message;
                }
            }
        }

        let (host, _directory, mut session, _terminal) = retention_client_host(&case);
        let proof = current_proof(&host);
        assert!(!host.lock().unwrap().ordinary_exit_cleanup_blocked());
        let (mut stream, server_stream) = UnixStream::pair().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (retired_tx, retired_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let serving_host = Arc::clone(&host);
        let serving = thread::spawn(move || {
            PAUSE.with(|pause| *pause.borrow_mut() = Some((retired_tx, resume_rx)));
            serve_with(server_stream, 1, serving_host, retire_then_pause);
        });
        send(
            &mut stream,
            &proof,
            1,
            ClientRequest::Connect {
                expected_host: Some(proof.clone()),
                resume: Vec::new(),
            },
        );
        assert!(matches!(
            reply(&mut stream, 1),
            ServerMessage::Response {
                response: ServerResponse::Connected { .. }
            }
        ));
        let id = session.id;
        let request = match case.as_str() {
            "checked" => ClientRequest::CloseTerminalChecked {
                terminal_id: id,
                allow_active: false,
            },
            "release" => {
                session.continuity = crate::model::TerminalContinuity::Exited {
                    last_exit: crate::model::TerminalExit {
                        code: Some(0),
                        signal: None,
                        occurred_at_unix_ms: 1,
                    },
                };
                ClientRequest::ReleaseCompletedTerminal {
                    session,
                    allow_active: false,
                }
            }
            "shutdown" => ClientRequest::ShutdownTerminal { terminal_id: id },
            _ => panic!("unknown destructive request fixture"),
        };
        send(&mut stream, &proof, 2, request);
        retired_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(retention_pin_generation(&host, id), Ok(None));
        let super::super::OrdinaryExit::Draining(drain) =
            super::super::begin_ordinary_exit(&host, false)
        else {
            panic!("ordinary fixture must enter cleanup");
        };
        wait_client_retirement(|| drain.try_seal_absence());
        // Actual original-child absence is already sealed: only the
        // outstanding correlated reply can block final Host registration.
        assert!(host.lock().unwrap().ordinary_exit_cleanup_blocked());
        resume_tx.send(()).unwrap();
        wait_client_retirement(|| !host.lock().unwrap().ordinary_exit_cleanup_blocked());
        let deliveries = {
            let mut state = host.lock().unwrap();
            assert!(drain.try_seal_absence());
            assert!(!state.ordinary_exit_cleanup_blocked());
            let deliveries = state.close_ordinary_exit_registration();
            assert_eq!(
                state.begin_custody_reply(99).unwrap_err().code,
                ProtocolErrorCode::TerminalUnavailable,
            );
            deliveries
        };
        // Close the real writer BEFORE reading the queued success: the
        // frame must survive close_after_drain, not merely a live socket.
        super::super::close_shutdown_deliveries(&host, &deliveries);
        let response = reply(&mut stream, 2);
        if case == "shutdown" {
            assert!(matches!(
                response,
                ServerMessage::Response {
                    response: ServerResponse::Accepted
                }
            ));
        } else {
            assert!(matches!(response, ServerMessage::Response {
                response: ServerResponse::TerminalCloseChecked {
                    terminal_id,
                    outcome: crate::terminal_ipc::TerminalCloseResult::Closed,
                }
            } if terminal_id == id));
        }
        let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
        while let Some(envelope) = codec.read::<ServerEnvelope>(&mut stream).unwrap() {
            assert_eq!(envelope.request_id, None);
            assert!(matches!(envelope.message, ServerMessage::HostShuttingDown));
        }
        serving.join().unwrap();
        assert!(host.lock().unwrap().clients.is_empty());
        assert!(!host.lock().unwrap().ordinary_exit_cleanup_blocked());
    }
}

fn terminal_presence(id: TerminalId) -> crate::notifications::Presence {
    crate::notifications::Presence {
        application: crate::notifications::Application::Cagents,
        window: "retention-client".into(),
        focused_target: None,
        sessions: vec![id],
        focused: None,
    }
}

/// A Close reserves the terminal while its pane stays open, and the app names
/// every open pane in its presence. A pane with no terminal here reserves
/// nothing, so closing one that's proven gone can't be refused this way.
#[test]
fn notification_presence_is_refused_only_for_a_terminal_mid_close() {
    let (host, _directory, session, handle) = retention_client_host("presence-close");
    let id = session.id;
    let presence = |id| ClientRequest::NotificationPresence {
        presence: terminal_presence(id),
    };
    process_request(&host, 1, presence(TerminalId::new())).unwrap();
    host.lock()
        .unwrap()
        .terminal_retirements
        .insert(id, super::super::state::Retirement::explicit_close(handle));
    let error = process_request(&host, 1, presence(id)).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(error.retryable);
}

#[test]
fn notification_presence_reservation_fences_durable_pins_and_shutdown() {
    let (host, directory, session, handle) = retention_client_host("presence-retention");
    let id = session.id;
    {
        let mut state = host.lock().unwrap();
        state
            .terminal_retirements
            .insert(id, super::super::state::Retirement::submitting(handle));
    }
    let registry = super::super::agent_execution::registry(&host).unwrap();
    for watch in [false, true] {
        let request = if watch {
            ClientRequest::WatchNotifications {
                presence: terminal_presence(id),
            }
        } else {
            ClientRequest::NotificationPresence {
                presence: terminal_presence(id),
            }
        };
        let error = process_request(&host, 1, request).unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::TerminalUnavailable);
        assert!(error.retryable);
        assert!(
            registry
                .lock()
                .unwrap()
                .retention_pin_generation(id)
                .unwrap()
                .is_none()
        );
    }
    for request in [
        ClientRequest::Shutdown,
        ClientRequest::ShutdownV1 {
            version: SHUTDOWN_VERSION,
            operation: ShutdownOperation::Preflight,
        },
        ClientRequest::UpgradeImpact {
            policy: crate::update::impact::Policy::Interrupt,
        },
    ] {
        let error = process_request(&host, 1, request).unwrap_err();
        assert!(error.retryable && error.message.contains("pending"));
    }
    host.lock()
        .unwrap()
        .terminal_retirements
        .mutate(&id, |entry| {
            entry.failure = Some("retained exact owner".into());
        })
        .unwrap();
    let error = process_request(&host, 1, ClientRequest::Shutdown).unwrap_err();
    assert!(error.retryable && error.message.contains("unconfirmed"));
    assert!(!host.lock().unwrap().shutting_down());
    // Failed cleanup remains conservatively claimable for presentation;
    // only the in-flight cleanup reservation refuses a new saved claim.
    process_request(
        &host,
        1,
        ClientRequest::NotificationPresence {
            presence: terminal_presence(id),
        },
    )
    .unwrap();
    assert!(
        registry
            .lock()
            .unwrap()
            .retention_pin_generation(id)
            .unwrap()
            .is_some()
    );
    let mut editor = terminal_presence(id);
    editor.application = crate::notifications::Application::Ceditor;
    assert!(
        process_request(
            &host,
            1,
            ClientRequest::NotificationPresence { presence: editor }
        )
        .is_err()
    );
    process_request(
        &host,
        1,
        ClientRequest::ShutdownTerminal { terminal_id: id },
    )
    .unwrap();
    let state = host.lock().unwrap();
    assert!(!state.terminals.contains_key(&id));
    assert!(!state.terminal_retirements.contains_key(&id));
    drop(state);
    assert!(
        registry
            .lock()
            .unwrap()
            .retention_pin_generation(id)
            .unwrap()
            .is_none()
    );
    let (_, missing_registry) = panic_test_host("presence-without-registry");
    missing_registry.lock().unwrap().register_client(1);
    assert!(
        process_request(
            &missing_registry,
            1,
            ClientRequest::NotificationPresence {
                presence: terminal_presence(TerminalId::new()),
            }
        )
        .is_ok(),
        "unavailable retention storage must not break the conservative old notification path"
    );
    assert!(
        super::super::model::Registry::at(&directory.path().join("model.sqlite3"))
            .unwrap()
            .retention_pin_generation(id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn close_waits_beside_other_clients_input_instead_of_ahead_of_it() {
    let (host, _directory, session, handle) = retention_client_host("close-fence");
    let id = session.id;
    process_request(
        &host,
        1,
        ClientRequest::NotificationPresence {
            presence: terminal_presence(id),
        },
    )
    .unwrap();
    let pin = retention_pin_generation(&host, id);
    assert!(pin.as_ref().unwrap().is_some());
    handle.shutdown().unwrap();
    let gate = control_gate(&host);
    let registry = super::super::agent_execution::registry(&host).unwrap();
    let input_can_enter = || {
        (0..500).any(|_| {
            thread::sleep(Duration::from_millis(1));
            gate.try_shared().is_some()
        })
    };
    let slow_request = gate.shared();
    let worker = {
        let (host, handle) = (host.clone(), handle.clone());
        thread::spawn(move || finish_test_terminal_close(&host, id, &handle, pin))
    };
    thread::sleep(Duration::from_millis(50));
    assert!(
        input_can_enter(),
        "close queued ahead of other clients' input"
    );
    let slow_commit = registry.lock().unwrap();
    drop(slow_request);
    thread::sleep(Duration::from_millis(50));
    assert!(
        input_can_enter(),
        "close held the writer while another thread committed"
    );
    drop(slow_commit);
    worker.join().unwrap().unwrap();
    assert!(!host.lock().unwrap().terminals.contains_key(&id));
    assert_eq!(retention_pin_generation(&host, id), Ok(None));
}

fn close_wait(budget: Duration) -> CloseWait {
    let started = Instant::now();
    CloseWait {
        fence: "test",
        started,
        deadline: started + budget,
    }
}

/// The publication can finish between the attached client's read and the
/// reservation. Its receipt must go through the final comparison and delete.
#[test]
fn a_first_window_claim_can_arrive_during_an_attached_close() {
    let (host, _directory, session, handle) = retention_client_worker("claim-at-close", true);
    let id = session.id;
    let source = host.lock().unwrap().terminals[&id].session.clone();
    let before = retention_pin_generation(&host, id);
    assert_eq!(before, Ok(None));
    process_request(
        &host,
        1,
        ClientRequest::NotificationPresence {
            presence: terminal_presence(id),
        },
    )
    .unwrap();
    let claim = retention_pin_generation(&host, id);
    assert!(claim.as_ref().unwrap().is_some());
    let reserve =
        |basis| reserve_terminal_close(&host, id, &handle, &source, None, before.clone(), basis);
    // Even a saved source with no shared view cannot take the new claim.
    assert!(reserve(CloseBasis::Saved(None)).is_err());
    let close = reserve(CloseBasis::Attached).unwrap();
    assert_eq!(close.generation, claim);
    assert_eq!(
        handle.close_checked(true),
        crate::terminal_ipc::TerminalCloseResult::Closed
    );
    finish_terminal_close(&host, close).unwrap();
    assert_eq!(retention_pin_generation(&host, id), Ok(None));
    assert!(!host.lock().unwrap().terminals.contains_key(&id));
}

#[test]
fn a_second_window_claim_still_fences_an_attached_close() {
    let (host, _directory, session, handle) = retention_client_worker("two-claims-at-close", true);
    let id = session.id;
    let source = host.lock().unwrap().terminals[&id].session.clone();
    let before = retention_pin_generation(&host, id);
    assert_eq!(before, Ok(None));
    let publish = |window: &str| {
        let mut presence = terminal_presence(id);
        presence.window = window.into();
        process_request(&host, 1, ClientRequest::NotificationPresence { presence }).unwrap();
        retention_pin_generation(&host, id)
    };
    let first = publish("one");
    let reserve = |generation| {
        reserve_terminal_close(
            &host,
            id,
            &handle,
            &source,
            None,
            generation,
            CloseBasis::Attached,
        )
    };
    let close = reserve(before.clone()).unwrap();
    // An Active answer leaves this new owner's pin in place.
    withdraw_terminal_close(&host, close);
    assert_eq!(retention_pin_generation(&host, id), first);
    let second = publish("two");
    assert_ne!(first, second);
    for stale in [before, first, Err("unknown".into())] {
        let error = reserve(stale).err().expect("a newer claim must survive");
        assert_eq!(error.code, ProtocolErrorCode::TerminalUnavailable);
        assert!(error.retryable);
        assert!(!handle.is_completed());
        assert_eq!(retention_pin_generation(&host, id), second);
        assert!(!host.lock().unwrap().terminal_retirements.contains_key(&id));
    }
    let close = reserve(second).unwrap();
    assert_eq!(
        handle.close_checked(true),
        crate::terminal_ipc::TerminalCloseResult::Closed
    );
    finish_terminal_close(&host, close).unwrap();
    assert_eq!(retention_pin_generation(&host, id), Ok(None));
}

#[test]
fn a_close_whose_terminal_ended_past_its_deadline_still_finishes() {
    let (host, _directory, session, handle) = retention_client_host("close-slow-end");
    let id = session.id;
    let source = host.lock().unwrap().terminals[&id].session.clone();
    let pin = retention_pin_generation(&host, id);
    let mut close = reserve_terminal_close(
        &host,
        id,
        &handle,
        &source,
        None,
        pin,
        CloseBasis::Saved(None),
    )
    .unwrap();
    handle.shutdown().unwrap();
    close.deadline = Instant::now();
    finish_terminal_close(&host, close).unwrap();
    assert!(!host.lock().unwrap().terminals.contains_key(&id));
}

#[test]
fn a_close_fence_refuses_while_a_request_holds_the_gate() {
    let (host, _directory, session, _handle) = retention_client_host("close-held-gate");
    let gate = control_gate(&host);
    let request = gate.shared();
    let refusal = close_fence(
        &host,
        &gate,
        session.id,
        close_wait(Duration::from_millis(50)),
    )
    .unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(refusal.retryable);
    drop(request);
    // Free again, the same fence is granted.
    assert!(
        close_fence(
            &host,
            &gate,
            session.id,
            close_wait(Duration::from_secs(10))
        )
        .is_ok()
    );
}

#[test]
fn a_close_refused_after_removing_its_pin_can_retry() {
    let (host, _directory, session, handle) = retention_client_host("close-refused");
    let id = session.id;
    process_request(
        &host,
        1,
        ClientRequest::NotificationPresence {
            presence: terminal_presence(id),
        },
    )
    .unwrap();
    let pin = retention_pin_generation(&host, id);
    handle.shutdown().unwrap();
    let gate = control_gate(&host);
    let slow_request = gate.shared();
    let refusal = close_fence(&host, &gate, id, close_wait(Duration::ZERO)).unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(refusal.retryable);
    drop(slow_request);

    let source = host.lock().unwrap().terminals[&id].session.clone();
    let close = reserve_terminal_close(
        &host,
        id,
        &handle,
        &source,
        None,
        pin.clone(),
        CloseBasis::Saved(None),
    )
    .unwrap();
    super::super::agent_execution::registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .forget_retention_pin(id, pin.as_ref().unwrap().as_ref().unwrap())
        .unwrap();
    drop(close);
    assert!(host.lock().unwrap().terminals.contains_key(&id));

    finish_test_terminal_close(&host, id, &handle, Ok(None)).unwrap();
    assert!(!host.lock().unwrap().terminals.contains_key(&id));
}

/// #7761: a close answered with running work withdraws its reservation, and
/// a failed cleanup it displaced comes back intact, so the pane can ask and
/// retry without anything looking mid-close.
#[test]
fn a_withdrawn_close_restores_the_retirement_it_displaced() {
    let (host, _directory, session, handle) = retention_client_host("close-withdrawn");
    let id = session.id;
    let source = host.lock().unwrap().terminals[&id].session.clone();
    let reserve = || {
        let pin = retention_pin_generation(&host, id);
        reserve_terminal_close(
            &host,
            id,
            &handle,
            &source,
            None,
            pin,
            CloseBasis::Saved(None),
        )
        .unwrap()
    };

    // Nothing displaced: the reservation simply goes.
    let close = reserve();
    assert!(host.lock().unwrap().terminal_retirements.contains_key(&id));
    withdraw_terminal_close(&host, close);
    assert!(!host.lock().unwrap().terminal_retirements.contains_key(&id));

    let mut failed = super::super::state::Retirement::explicit_close(handle.clone());
    failed.failure = Some("retained exact owner".into());
    let failed_ticket = failed.ticket;
    host.lock().unwrap().terminal_retirements.insert(id, failed);
    let close = reserve();
    assert_ne!(
        host.lock().unwrap().terminal_retirements[&id].ticket,
        failed_ticket
    );
    withdraw_terminal_close(&host, close);
    let state = host.lock().unwrap();
    let restored = &state.terminal_retirements[&id];
    assert_eq!(restored.ticket, failed_ticket);
    assert_eq!(restored.failure.as_deref(), Some("retained exact owner"));
}

/// #7756: a shared pane's record can miss what its terminal reported about
/// itself while it ran. Its Close still names this terminal, on every step
/// that checks the source, and is never refused as changed; a source that
/// names another terminal still is.
#[test]
fn terminal_close_source_missing_the_terminals_own_reports_still_closes() {
    let (host, _directory, session, _handle) = retention_client_host("close-missed-reports");
    let id = session.id;
    let published = host.lock().unwrap().descriptor(0, id).unwrap().session;
    {
        let mut state = host.lock().unwrap();
        let record = state.terminals.get_mut(&id).unwrap();
        assert!(record.set_resume_hint(Some("codex resume reported-later")));
        record.session.transcript_path = Some("/fixture/reported-transcript".into());
    }
    let mut window = published.clone();
    window.resume_hint = None;
    window.transcript_path = None;

    let state = host.lock().unwrap();
    let basis = state
        .terminal_removal_basis_for(&window, source_cleanup_conflict)
        .expect("the window's record still names this terminal");
    assert!(matches!(
        basis,
        crate::workspace_model::views::TerminalRemovalBasis::Worker { .. }
    ));
    validate_cleanup_source(&state, Some(&(window.clone(), basis.clone()))).unwrap();

    let other = TerminalId::new();
    let changes: [fn(&mut crate::model::TerminalSession, TerminalId); 4] = [
        |source, _| source.launch.program = "/different-program".into(),
        |source, other| source.predecessor = Some(other),
        |source, other| source.recovery_origin = Some(other),
        |source, _| source.launch.arguments.push("--other".into()),
    ];
    for change in changes {
        let mut different = window.clone();
        change(&mut different, other);
        let refused = state
            .terminal_removal_basis_for(&different, source_cleanup_conflict)
            .unwrap_err();
        assert_eq!(refused.code, ProtocolErrorCode::TerminalCloseSourceConflict);
        let refused =
            validate_cleanup_source(&state, Some(&(different, basis.clone()))).unwrap_err();
        assert_eq!(refused.code, ProtocolErrorCode::TerminalCloseSourceConflict);
    }
}

#[test]
fn terminal_close_ignores_observed_resume_hint_updates_but_rejects_owner_changes() {
    let (host, _directory, session, handle) = retention_client_host("close-resume-hint");
    let id = session.id;
    let source = host.lock().unwrap().terminals[&id].session.clone();

    // Mutating an immutable owner field on the expected close source must
    // still be rejected before reserving the close.
    let mut wrong_owner = source.clone();
    wrong_owner.launch.program = "/different-program".into();
    let mismatch = reserve_terminal_close(
        &host,
        id,
        &handle,
        &wrong_owner,
        None,
        Ok(None),
        CloseBasis::Saved(None),
    )
    .err()
    .expect("immutable owner mismatch must be rejected");
    assert_eq!(mismatch.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(mismatch.retryable);

    // An asynchronous foreground `ResumeHintChanged` update before
    // `validate_cleanup_source` / `reserve_terminal_close` must not reject
    // closing the exact same worker.
    let basis_source = host.lock().unwrap().descriptor(0, id).unwrap().session;
    let basis = host
        .lock()
        .unwrap()
        .terminal_removal_basis(&basis_source)
        .unwrap();
    assert!(
        host.lock()
            .unwrap()
            .terminals
            .get_mut(&id)
            .unwrap()
            .set_resume_hint(Some("observed-before-reserve"))
    );
    {
        let state = host.lock().unwrap();
        validate_cleanup_source(&state, Some(&(basis_source.clone(), basis.clone()))).unwrap();
        let mut wrong_basis_source = basis_source;
        wrong_basis_source.launch.program = "/different-program".into();
        let conflict =
            validate_cleanup_source(&state, Some(&(wrong_basis_source, basis))).unwrap_err();
        assert_eq!(
            conflict.code,
            ProtocolErrorCode::TerminalCloseSourceConflict
        );
    }
    let close = reserve_terminal_close(
        &host,
        id,
        &handle,
        &source,
        None,
        Ok(None),
        CloseBasis::Saved(None),
    )
    .unwrap();

    // Another `ResumeHintChanged` update (e.g. foreground CLI exiting while
    // shutdown settles) before `finish_terminal_close` must not abort
    // retirement either.
    assert!(
        host.lock()
            .unwrap()
            .terminals
            .get_mut(&id)
            .unwrap()
            .set_resume_hint(None)
    );
    handle.shutdown().unwrap();
    finish_terminal_close(&host, close).unwrap();
    assert!(!host.lock().unwrap().terminals.contains_key(&id));
}

#[test]
fn republishing_a_window_writes_only_new_or_restored_claims() {
    let (host, _directory, session, _handle) = retention_client_host("republish");
    let id = session.id;
    let stable = TerminalId::new();
    let mut initial = terminal_presence(id);
    initial.sessions.push(stable);
    host.lock().unwrap().register_client(7);
    process_request(
        &host,
        7,
        ClientRequest::WatchNotifications {
            presence: initial.clone(),
        },
    )
    .unwrap();
    let publish = |presence| {
        process_request(&host, 1, ClientRequest::NotificationPresence { presence }).unwrap();
    };
    let claimed = retention_pin_generation(&host, id);
    let stable_claim = retention_pin_generation(&host, stable);
    assert!(claimed.as_ref().unwrap().is_some());
    assert!(stable_claim.as_ref().unwrap().is_some());
    publish(initial.clone());
    assert_eq!(retention_pin_generation(&host, id), claimed);

    // Adding a card leaves the existing claim, so its close can proceed,
    // and dropping that card again claims nothing new.
    let other = TerminalId::new();
    let mut both = initial.clone();
    both.sessions.push(other);
    publish(both);
    assert_eq!(retention_pin_generation(&host, id), claimed);
    assert!(retention_pin_generation(&host, other).unwrap().is_some());
    publish(initial.clone());
    assert_eq!(retention_pin_generation(&host, id), claimed);

    // A close removed this claim while the window still reports the card.
    super::super::agent_execution::registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .forget_retention_pin(id, claimed.as_ref().unwrap().as_ref().unwrap())
        .unwrap();
    publish(initial);
    let restored = retention_pin_generation(&host, id);
    assert!(restored.as_ref().unwrap().is_some());
    assert_ne!(restored, claimed);
    assert_eq!(retention_pin_generation(&host, stable), stable_claim);
}

#[test]
fn explicit_completed_close_cannot_forget_a_republished_pin_or_fake_missing_cleanup() {
    let (host, _directory, mut session, handle) = retention_client_host("close-republication");
    let id = session.id;
    process_request(
        &host,
        1,
        ClientRequest::NotificationPresence {
            presence: terminal_presence(id),
        },
    )
    .unwrap();
    let closing_generation = retention_pin_generation(&host, id);
    assert!(closing_generation.as_ref().unwrap().is_some());
    handle.shutdown().unwrap();
    // An already-admitted presence can publish after its initial Host
    // check. Final compaction must drain this real reader before deciding.
    let gate = control_gate(&host);
    let publication = gate.shared();
    host.lock()
        .unwrap()
        .ensure_retention_available(&[id])
        .unwrap();
    let worker_host = host.clone();
    let worker_handle = handle.clone();
    let worker_source = host.lock().unwrap().terminals[&id].session.clone();
    let worker_generation = closing_generation.clone();
    let (started, start) = crossbeam_channel::bounded(1);
    let (finished, finish) = crossbeam_channel::bounded(1);
    let worker = thread::spawn(move || {
        started.send(()).unwrap();
        assert!(
            finished
                .send(reserve_terminal_close(
                    &worker_host,
                    id,
                    &worker_handle,
                    &worker_source,
                    None,
                    worker_generation,
                    CloseBasis::Saved(None),
                ))
                .is_ok()
        );
    });
    start.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        matches!(
            finish.recv_timeout(Duration::from_millis(100)),
            Err(crossbeam_channel::RecvTimeoutError::Timeout)
        ),
        "compaction bypassed admitted ownership publication"
    );
    super::super::agent_execution::registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .pin_window_terminals(&[id])
        .unwrap();
    let replacement_generation = retention_pin_generation(&host, id);
    assert_ne!(closing_generation, replacement_generation);
    drop(publication);
    assert!(
        finish
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .is_err()
    );
    worker.join().unwrap();
    assert!(host.lock().unwrap().terminals.contains_key(&id));
    assert_eq!(retention_pin_generation(&host, id), replacement_generation);
    // Retry captures the newly published generation only after the old
    // attempt truthfully retained both record and newer saved membership.
    let latest = retention_pin_generation(&host, id);
    finish_test_terminal_close(&host, id, &handle, latest).unwrap();
    assert!(!host.lock().unwrap().terminals.contains_key(&id));
    session.continuity = crate::model::TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    let error = process_request(
        &host,
        1,
        ClientRequest::ReleaseCompletedTerminal {
            session,
            allow_active: true,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(error.retryable);
    assert_eq!(retention_pin_generation(&host, id), Ok(None));
    let (ended_host, _ended_directory, ended, _) = retention_client_host("checked-ended-history");
    assert!(
        matches!(
            process_request(
                &ended_host,
                1,
                ClientRequest::CloseTerminalChecked {
                    terminal_id: ended.id,
                    allow_active: false,
                }
            )
            .unwrap()
            .0,
            ServerResponse::TerminalCloseChecked {
                outcome: crate::terminal_ipc::TerminalCloseResult::Closed,
                ..
            }
        ),
        "completed history still has a real close/join path"
    );
    assert!(!ended_host.lock().unwrap().terminals.contains_key(&ended.id));
    let (unknown_host, unknown_directory, unknown, _) =
        retention_client_host("unknown-pin-storage");
    let writer =
        rusqlite::Connection::open(unknown_directory.path().join("model.sqlite3")).unwrap();
    writer
        .execute_batch("PRAGMA user_version=2147483647")
        .unwrap();
    let error = process_request(
        &unknown_host,
        1,
        ClientRequest::CloseTerminalChecked {
            terminal_id: unknown.id,
            allow_active: false,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(error.retryable && error.message.contains("ownership was unknown"));
    assert!(
        unknown_host
            .lock()
            .unwrap()
            .terminals
            .contains_key(&unknown.id),
        "unknown pin storage must not be treated as a known absent local pin"
    );
}

#[test]
fn completed_close_preserves_a_replacement_worker_and_exact_native_pair() {
    use crate::chat::protocol::{Adapter, ProcessSpec, Step};
    struct Quiet;
    impl Adapter for Quiet {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: crate::chat::Command) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let (host, _directory, session, old) = retention_client_host("close-worker-replacement");
    let id = session.id;
    process_request(
        &host,
        1,
        ClientRequest::NotificationPresence {
            presence: terminal_presence(id),
        },
    )
    .unwrap();
    let old_pin = retention_pin_generation(&host, id);
    let removed = host.lock().unwrap().retire_terminal(id).unwrap();
    drop(removed);
    let mut current = session.clone();
    current.launch.program = "/bin/cat".into();
    let replacement =
        crate::terminal::TerminalHandle::spawn(current.clone(), Default::default(), |_| {})
            .unwrap();
    {
        let mut state = host.lock().unwrap();
        state.reserve_spawn(id).unwrap();
        state
            .finish_spawn(1, current.clone(), replacement.clone(), false)
            .unwrap();
    }
    assert!(terminal_close_pair(&host, id, &old).is_err());
    assert!(finish_test_terminal_close(&host, id, &old, old_pin.clone()).is_err());
    assert!(
        host.lock().unwrap().terminals[&id]
            .handle
            .same_worker(&replacement)
    );
    assert!(!replacement.is_completed());
    assert_eq!(retention_pin_generation(&host, id), old_pin);

    let mut initial = Step::default();
    let spec = ProcessSpec::from(&current.launch);
    let store = crate::chat::runtime::preflight(&spec, &mut initial).unwrap();
    let actor = crate::chat::runtime::Handle::start(
        spec,
        Box::new(Quiet),
        initial,
        store,
        Some("pair-one".into()),
        |_| {},
    )
    .unwrap();
    {
        let mut state = host.lock().unwrap();
        let proof = state.proof_handle().as_ref().clone();
        state.chats.insert(id, {
            let __exec_instance = uuid::Uuid::new_v4();
            let __session = crate::chat::Session {
                id,
                proof: Some(proof),
                terminal: Some(Box::new(current.clone())),
                launch: crate::chat::Launch {
                    provider: crate::agent::Provider::Codex,
                    recipe: current.launch.clone(),
                    session_id: Some("pair-one".into()),
                    draft_model: None,
                },
                native_continuity: Default::default(),
                owned_codex_listener: None,
            };
            let __handle = actor.clone();
            let __stream = crate::host::chat::presentation::ChatStream::shared(
                __handle.clone(),
                __exec_instance,
                &__session,
                Default::default(),
                Default::default(),
            );
            super::super::chat::Record {
                console_recipe: None,
                paired_terminal: Some(replacement.clone()),
                source_process: None,
                completion_observed: false,
                stream: __stream,
            }
        });
    }
    let captured = terminal_close_pair(&host, id, &replacement)
        .unwrap()
        .unwrap();
    let spec = ProcessSpec::from(&current.launch);
    let mut initial = Step::default();
    let store = crate::chat::runtime::preflight(&spec, &mut initial).unwrap();
    let next_actor = crate::chat::runtime::Handle::start(
        spec,
        Box::new(Quiet),
        initial,
        store,
        Some("pair-two".into()),
        |_| {},
    )
    .unwrap();
    {
        let mut state = host.lock().unwrap();
        let record = state.chats.get_mut(&id).unwrap();
        record.set_handle_for_test(next_actor.clone());
        record.set_execution_instance_for_test(uuid::Uuid::new_v4());
    }
    super::super::chat::close_terminal_actor(&host, id, &captured).unwrap();
    assert!(
        !next_actor.is_completed(),
        "old receipt must not close a replacement actor"
    );
    assert!(finish_test_terminal_close(&host, id, &replacement, old_pin.clone()).is_err());
    assert!(
        host.lock().unwrap().terminals[&id]
            .handle
            .same_worker(&replacement)
    );
    assert_eq!(retention_pin_generation(&host, id), old_pin);
    let removed = host.lock().unwrap().chats.remove(&id).unwrap();
    drop(removed);
    actor.close().unwrap();
    next_actor.close().unwrap();
    assert!(matches!(
        retry_retirement_close(&host, || ClientRequest::CloseTerminalChecked {
            terminal_id: id,
            allow_active: true,
        })
        .0,
        ServerResponse::TerminalCloseChecked {
            outcome: crate::terminal_ipc::TerminalCloseResult::Closed,
            ..
        }
    ));
    assert!(!host.lock().unwrap().terminals.contains_key(&id));
    assert!(retention_pin_generation(&host, id).unwrap().is_none());
}

#[test]
fn source_checked_close_cannot_retarget_a_completed_replacement_after_basis_read() {
    let (host, _directory, mut session, original) = retention_client_host("source-close-race");
    let id = session.id;
    session.continuity = crate::model::TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    let basis = host
        .lock()
        .unwrap()
        .terminal_removal_basis(&session)
        .unwrap();
    // B publishes after the metadata reply and before the destructive RPC.
    let replacement =
        crate::terminal::TerminalHandle::spawn(session.clone(), Default::default(), |_| {})
            .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !replacement.is_completed() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    {
        let mut state = host.lock().unwrap();
        drop(state.retire_terminal(id));
    }
    let absent = process_request(
        &host,
        1,
        ClientRequest::CloseTerminalSource {
            session: session.clone(),
            basis: basis.clone(),
            completed_only: true,
            allow_active: false,
            capture: None,
        },
    )
    .unwrap_err();
    assert_eq!(absent.code, ProtocolErrorCode::TerminalCloseSourceAbsent);
    assert_eq!(
        absent.message,
        crate::terminal_ipc::TERMINAL_CLOSE_SOURCE_ABSENT
    );
    {
        let mut state = host.lock().unwrap();
        state.reserve_spawn(id).unwrap();
        state
            .finish_spawn(1, session.clone(), replacement.clone(), false)
            .unwrap();
    }
    for completed_only in [false, true] {
        for allow_active in [false, true] {
            let error = process_request(
                &host,
                1,
                ClientRequest::CloseTerminalSource {
                    session: session.clone(),
                    basis: basis.clone(),
                    completed_only,
                    allow_active,
                    capture: None,
                },
            )
            .unwrap_err();
            assert_eq!(error.code, ProtocolErrorCode::TerminalCloseSourceConflict);
            assert_eq!(
                error.message,
                crate::terminal_ipc::TERMINAL_CLOSE_SOURCE_CONFLICT
            );
            let state = host.lock().unwrap();
            assert!(state.terminals[&id].handle.same_worker(&replacement));
            assert!(!state.terminal_retirements.contains_key(&id));
        }
    }
    let current = host
        .lock()
        .unwrap()
        .terminal_removal_basis(&session)
        .unwrap();
    retry_retirement_close(&host, || ClientRequest::CloseTerminalSource {
        session: session.clone(),
        basis: current.clone(),
        completed_only: true,
        allow_active: false,
        capture: None,
    });
    assert!(!host.lock().unwrap().terminals.contains_key(&id));
    original.shutdown().unwrap();
    replacement.shutdown().unwrap();
}

#[test]
fn ended_source_close_retries_natural_cleanup() {
    use crate::{
        model::{TerminalContinuity, TerminalExit, TerminalSession},
        terminal::TerminalHandle,
        terminal_ipc::TerminalCloseResult,
    };

    let (_, host) = panic_test_host("ended-source-close-retry");
    let directory = crate::fixture_tempdir().unwrap();
    let mut launch = crate::model::LaunchRecipe::shell(directory.path().into()).unwrap();
    launch.program = "/usr/bin/python3".into();
    launch.arguments = vec![
        "-c".into(),
        r#"
import os, pathlib, signal, sys, time
sys.stdin.readline()
directory = pathlib.Path.cwd()
ready, started = os.pipe()
if os.fork() == 0:
    os.close(ready)
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
    with open(os.devnull, "rb+") as devnull:
        for fd in range(3):
            os.dup2(devnull.fileno(), fd)
    pathlib.Path("job.pid").write_text(str(os.getpid()))
    os.close(started)
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline and directory.exists() and not (directory / "finish").exists():
        time.sleep(0.02)
    os._exit(0)
os.close(started)
os.read(ready, 1)
sys.exit(3)
"#
        .into(),
    ];
    let mut session = TerminalSession {
        id: TerminalId::new(),
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch.clone(),
            last_exit: None,
        },
        launch,
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        predecessor: None,
        recovery_origin: None,
    };
    let handle = TerminalHandle::spawn(session.clone(), Default::default(), |_| {}).unwrap();
    handle.use_product_shutdown_budget_for_test();
    {
        let mut state = host.lock().unwrap();
        state.install_model(
            super::super::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        );
        state.register_client(1);
        state.reserve_spawn(session.id).unwrap();
        state
            .finish_spawn(1, session.clone(), handle.clone(), false)
            .unwrap();
    }
    handle.input(b"start\n").unwrap();
    crate::test_timing::eventually("the natural cleanup budget to expire", || {
        handle.awaiting_natural_cleanup()
    });
    let pid = std::fs::read_to_string(directory.path().join("job.pid"))
        .unwrap()
        .parse()
        .unwrap();
    let job = crate::daemon::PinnedProcess::open(pid).unwrap();
    session.continuity = TerminalContinuity::Exited {
        last_exit: TerminalExit {
            code: Some(3),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    let basis = host
        .lock()
        .unwrap()
        .terminal_removal_basis(&session)
        .unwrap();
    let request = |allow_active| ClientRequest::CloseTerminalSource {
        session: session.clone(),
        basis: basis.clone(),
        completed_only: true,
        allow_active,
        capture: None,
    };
    // While the proved redirected job runs, allow_active = false asks and keeps
    // both the job and its original terminal worker intact.
    let outcome = process_request(&host, 1, request(false)).unwrap().0;
    assert!(matches!(
        outcome,
        ServerResponse::TerminalCloseChecked {
            outcome: TerminalCloseResult::Active | TerminalCloseResult::Unconfirmed { .. },
            ..
        }
    ));
    assert!(
        host.lock().unwrap().terminals[&session.id]
            .handle
            .same_worker(&handle)
    );
    assert!(!job.exited().unwrap());

    std::fs::write(directory.path().join("finish"), "").unwrap();
    crate::test_timing::eventually("the exact redirected job to exit", || job.exited().unwrap());
    let outcome = retry_retirement_close(&host, || request(true)).0;
    assert!(matches!(
        outcome,
        ServerResponse::TerminalCloseChecked {
            outcome: TerminalCloseResult::Closed,
            ..
        }
    ));
    assert!(!host.lock().unwrap().terminals.contains_key(&session.id));
}

#[cfg(target_os = "linux")]
#[test]
fn lost_holder_allows_close_after_its_original_root_exits() {
    lost_holder_retirement(false);
}

#[cfg(target_os = "linux")]
#[test]
fn lost_holder_close_waits_for_a_redirected_job() {
    lost_holder_retirement(true);
}

#[cfg(target_os = "linux")]
fn lost_holder_retirement(with_job: bool) {
    use super::super::fixture_test;
    use crate::{
        daemon::PinnedProcess,
        model::{
            CardId, CardKind, HostIncarnation, HostSessionId, LaunchRecipe, TerminalContinuity,
            TerminalSession,
        },
        terminal_ipc::TerminalCloseResult,
        workspace_model::{
            ModelEdit,
            views::{CapturedTerminalSource, Pane, Scope},
        },
    };

    const RUNTIME: &str = "CAGENTS_LOST_TERMINAL_HOLDER_RUNTIME";
    let Some(runtime) = std::env::var_os(RUNTIME).map(PathBuf::from) else {
        let runtime = fixture_test::root("th-", &std::env::temp_dir());
        let root = runtime.path();
        let test = thread::current();
        let command = fixture_test::exact(
            crate::process::CommandSpec::new(std::env::current_exe().unwrap()),
            test.name().unwrap(),
        );
        let command = fixture_test::private_paths(command, root, root)
            .env(RUNTIME, root)
            .timeout(Duration::from_secs(180));
        fixture_test::run_logged(&command, root, "stdout.log", "stderr.log")
            .assert_passed(&command);
        return;
    };
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new(uuid::Uuid::new_v4().to_string()),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(uuid::Uuid::new_v4().to_string()),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut state = super::super::state::HostState::new(proof.clone());
    state.install_model(super::super::model::Registry::at(&runtime.join("model.sqlite3")).unwrap());
    state.enable_holder_recovery();
    state.register_client(1);
    let host = Arc::new(super::super::state::HostLock::new(state));
    let request = |request| process_request(&host, 1, request).unwrap().0;
    let spawn = |command: &str| {
        let id = TerminalId::new();
        let recipe = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), command.into()],
            working_directory: runtime.clone(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        assert!(matches!(
            request(ClientRequest::Spawn {
                session: TerminalSession {
                    id,
                    launch: recipe.clone(),
                    owned_codex_listener: None,
                    predecessor: None,
                    recovery_origin: None,
                    transcript_path: None,
                    resume_hint: None,
                    continuity: TerminalContinuity::RelaunchAvailable {
                        recipe,
                        last_exit: None,
                    },
                },
                options: Default::default(),
            }),
            ServerResponse::Spawned { .. }
        ));
        id
    };
    let command = if with_job {
        r#"trap '' HUP
           /bin/sleep 120 </dev/null >/dev/null 2>&1 &
           printf '%s\n' "$!" > job.pid
           printf '\033]2;Holder loss fixture\007'
           exec /bin/cat"#
    } else {
        r#"trap '' HUP; printf '\033]2;Holder loss fixture\007'; exec /bin/cat"#
    };
    let terminal = spawn(command);
    let neighbor = spawn("exec /bin/cat");
    let list = || match request(ClientRequest::List) {
        ServerResponse::Listed { terminals } => terminals,
        response => panic!("expected terminal inventory, got {response:?}"),
    };
    crate::test_timing::eventually("the original root to ignore HUP and set its title", || {
        list().iter().any(|row| {
            row.session.id == terminal && row.title.as_deref() == Some("Holder loss fixture")
        })
    });
    let handle = host.lock().unwrap().terminals[&terminal].handle.clone();
    handle.use_product_shutdown_budget_for_test();
    let source = list()
        .into_iter()
        .find(|row| row.session.id == terminal)
        .unwrap()
        .session;
    let scope = Scope::Worktree {
        repository: runtime.clone(),
        path: runtime.clone(),
    };
    let edit = |edit| request(ClientRequest::EditWorkspaceModel { edit });
    edit(ModelEdit::OpenProject {
        repository: runtime.clone(),
        name: "terminal fixture".into(),
        kind: Default::default(),
    });
    edit(ModelEdit::SeedView {
        scope: scope.clone(),
        panes: vec![Pane {
            id: CardId::new(),
            title: "terminal fixture".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 1.0,
            scope: None,
            kind: CardKind::Terminal(source.clone()),
        }],
        closed: vec![],
    });
    let model = host.lock().unwrap().read_model().unwrap();
    let view = model.views.iter().find(|view| view.scope == scope).unwrap();
    let capture = CapturedTerminalSource {
        registry: model.identity,
        repository: runtime.clone(),
        scope,
        view_revision: view.revision,
        model_sequence: model.sequence,
        before: Box::new(view.panes[0].clone()),
    };
    let basis = host
        .lock()
        .unwrap()
        .terminal_removal_basis(&source)
        .unwrap();
    let close = || ClientRequest::CloseTerminalSource {
        session: source.clone(),
        basis: basis.clone(),
        completed_only: true,
        allow_active: false,
        capture: Some(capture.clone()),
    };
    let live = process_request(&host, 1, close()).unwrap_err();
    assert_eq!(live.code, ProtocolErrorCode::InvalidRequest);
    let record = handle.holder_identity().unwrap();
    let holder = PinnedProcess::open(record.holder.pid.try_into().unwrap()).unwrap();
    let root = PinnedProcess::open(record.root.pid.try_into().unwrap()).unwrap();
    assert!(record.holder.is_current() && record.root.is_current());
    assert!(holder.signal(libc::SIGKILL).unwrap());
    crate::test_timing::eventually("the exact holder to exit", || holder.exited().unwrap());
    assert!(!root.exited().unwrap());
    assert!(list().iter().any(|row| {
        row.session.id == terminal && row.session.continuity.can_resume_live(&proof)
    }));
    assert!(root.signal(libc::SIGKILL).unwrap());
    assert!(
        root.wait_for_exit(crate::test_timing::EVENTUALLY).unwrap(),
        "the original root must exit before its archived result can be released"
    );

    let outcome = if with_job {
        let pid: libc::pid_t = std::fs::read_to_string(runtime.join("job.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let job = PinnedProcess::open(pid.try_into().unwrap()).unwrap();
        // SAFETY: query only the session of this test's pinned child.
        assert_eq!(unsafe { libc::getsid(pid) }, record.root.pid);
        crate::test_timing::eventually("the terminal to retain its pending cleanup", || {
            handle.awaiting_natural_cleanup()
        });
        assert!(matches!(
            request(close()),
            ServerResponse::TerminalCloseChecked {
                outcome: TerminalCloseResult::Unknown(_),
                ..
            }
        ));
        assert!(!job.exited().unwrap());
        assert!(job.signal(libc::SIGKILL).unwrap());
        crate::test_timing::eventually("the pinned same-session job to exit", || {
            job.exited().unwrap()
        });
        // Without the holder, only the host-wide census can say that the
        // session is empty. It can't while processes keep starting elsewhere
        // on the machine, and the close then answers that cleanup is
        // unconfirmed and keeps the terminal, for the caller to ask again.
        crate::terminal::fail_next_census_for_test();
        let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
        let mut unconfirmed = 0;
        loop {
            let outcome = request(close());
            if !matches!(
                outcome,
                ServerResponse::TerminalCloseChecked {
                    outcome: TerminalCloseResult::Unknown(_),
                    ..
                }
            ) {
                assert!(unconfirmed > 0, "the failed census was not consulted");
                break outcome;
            }
            unconfirmed += 1;
            assert!(
                list().iter().any(|row| row.session.id == terminal),
                "an unconfirmed close must keep the terminal"
            );
            assert!(
                Instant::now() < deadline,
                "the job exited but its terminal's cleanup stayed unconfirmed: {outcome:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    } else {
        // Losing the holder can force the worker's bounded natural cleanup
        // off its own process tree and onto a changing host-wide census. It
        // then keeps the archived result for an exact, read-only recheck.
        // Listing the terminal never retries that census.
        let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
        loop {
            let result = handle.observed_exit_without_status().then(|| {
                handle.confirm_retained_cleanup(
                    (Instant::now() + handle.shutdown_join_budget()).min(deadline),
                )
            });
            if matches!(result, Some(Ok(()))) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "lost holder's root exited but cleanup did not settle: recheck={result:?}, inventory={:?}",
                list().into_iter().find(|row| row.session.id == terminal)
            );
            thread::sleep(Duration::from_millis(20));
        }
        let ended = list()
            .into_iter()
            .find(|row| row.session.id == terminal)
            .unwrap()
            .session;
        let TerminalContinuity::RelaunchAvailable {
            last_exit: Some(exit),
            ..
        } = &ended.continuity
        else {
            panic!("inventory lost the completed terminal's unknown exit: {ended:?}");
        };
        assert_eq!((exit.code, exit.signal.as_deref()), (None, None));
        request(ClientRequest::ReleaseCompletedTerminal {
            session: ended,
            allow_active: false,
        })
    };
    assert!(
        matches!(
            outcome,
            ServerResponse::TerminalCloseChecked {
                outcome: TerminalCloseResult::Closed,
                ..
            }
        ),
        "{outcome:?}"
    );
    let remaining = list();
    assert!(remaining.iter().all(|row| row.session.id != terminal));
    assert!(remaining.iter().any(|row| {
        row.session.id == neighbor && row.session.continuity.can_resume_live(&proof)
    }));
    let discovery = crate::terminal::holder::socket(&paths.directory.join("holders"), terminal);
    assert!(!discovery.exists() && !discovery.with_extension("json").exists());
    request(ClientRequest::ShutdownTerminal {
        terminal_id: neighbor,
    });
}

#[test]
fn explicit_close_retains_registered_original_until_actual_holder_receipt() {
    use std::os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::PermissionsExt,
    };
    const CHILD: &str = "CAGENTS_EXPLICIT_RECEIPT_CHILD";
    const AUTH_PRESENT: &str = "CAGENTS_EXPLICIT_RECEIPT_AUTH_PRESENT";
    let name = thread::current().name().unwrap().to_owned();
    if std::env::var(CHILD).as_deref() != Ok(name.as_str()) {
        let private = tempfile::Builder::new().prefix("cr-").tempdir().unwrap();
        std::fs::set_permissions(private.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let stdout = private.path().join("stdout.log");
        let stderr = private.path().join("stderr.log");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture", "--test-threads=1"])
            .env(CHILD, &name)
            .env("TMPDIR", private.path())
            .env("XDG_RUNTIME_DIR", private.path())
            .env(
                AUTH_PRESENT,
                std::env::var_os(crate::agent_execution::AUTHORITY_ENV)
                    .is_some()
                    .to_string(),
            )
            .stdout(std::fs::File::create(&stdout).unwrap())
            .stderr(std::fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(40);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                if let Ok(bytes) = std::fs::read(private.path().join("release-obstruction")) {
                    let fault = std::path::PathBuf::from(std::ffi::OsString::from_vec(bytes));
                    if fault.starts_with(private.path()) {
                        let _ = std::fs::remove_dir(fault);
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "explicit receipt child timed out; evidence {}",
                    private.keep().display()
                );
            }
            thread::sleep(Duration::from_millis(5));
        };
        let raw_out = std::fs::read_to_string(stdout).unwrap();
        let raw_err = std::fs::read_to_string(stderr).unwrap();
        print!("{raw_out}");
        eprint!("{raw_err}");
        assert!(
            status.success(),
            "receipt child {status}; evidence {}",
            private.keep().display()
        );
        assert!(raw_out.contains(&name) && raw_out.contains("1 passed; 0 failed"));
        return;
    }
    assert_eq!(
        std::env::var(AUTH_PRESENT).unwrap(),
        std::env::var_os(crate::agent_execution::AUTHORITY_ENV)
            .is_some()
            .to_string()
    );
    let proof = HostSessionProof {
        host_session_id: crate::model::HostSessionId::new(uuid::Uuid::new_v4().to_string()),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: crate::model::HostIncarnation::new(uuid::Uuid::new_v4().to_string()),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let directory = tempfile::Builder::new().prefix("rp-").tempdir().unwrap();
    let mut recipe = crate::model::LaunchRecipe::shell(directory.path().into()).unwrap();
    recipe.program = "/bin/sh".into();
    recipe.arguments = vec![
        "-c".into(),
        "printf 'exact-registered-close-result'; exit 0".into(),
    ];
    let source = crate::model::TerminalSession {
        id: TerminalId::new(),
        launch: recipe,
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: crate::model::TerminalContinuity::DetachedSameBoot {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        },
    };
    let recovery = crate::terminal::holder::Recovery {
        source: source.clone(),
        previous_sources: vec![],
        relaunches: vec![],
        options: Default::default(),
        execution_environment: None,
        execution_recipe: None,
        archived_history: None,
        launched_ceiling: None,
    };
    let handle = crate::terminal::TerminalHandle::spawn(
        source.clone(),
        crate::terminal::TerminalConfig {
            holder_recovery: Some(recovery),
            ..Default::default()
        },
        |_| {},
    )
    .unwrap();
    wait_client_retirement(|| handle.is_completed() && handle.worker_joined_for_test());
    let original = handle.holder_identity().unwrap().clone();
    assert!(original.holder.is_current());
    assert!(!original.root.is_current());
    let host = Arc::new(super::super::state::HostLock::new(
        super::super::state::HostState::new(proof.clone()),
    ));
    {
        let mut state = host.lock().unwrap();
        state.install_model(
            super::super::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        );
        state.register_client(1);
        state.reserve_spawn(source.id).unwrap();
        state
            .finish_spawn(1, source.clone(), handle.clone(), false)
            .unwrap();
    }
    process_request(
        &host,
        1,
        ClientRequest::NotificationPresence {
            presence: terminal_presence(source.id),
        },
    )
    .unwrap();
    let pin = retention_pin_generation(&host, source.id);
    assert!(pin.as_ref().unwrap().is_some());
    let receipt = paths.directory.join("holders").join(format!(
        "{}-{}-{}.closed",
        original.terminal, original.holder.pid, original.holder.start
    ));
    std::fs::create_dir(&receipt).unwrap();
    struct Obstruction(std::path::PathBuf);
    impl Drop for Obstruction {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir(&self.0);
        }
    }
    let obstruction = Obstruction(receipt.clone());
    let marker = std::env::temp_dir().join("release-obstruction");
    std::fs::write(&marker, receipt.as_os_str().as_bytes()).unwrap();
    let error = process_request(
        &host,
        1,
        ClientRequest::ShutdownTerminal {
            terminal_id: source.id,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(
        error.retryable
            && error
                .message
                .contains("original terminal holder has not exited")
    );
    assert!(handle.worker_joined_for_test());
    assert!(
        original.holder.is_current(),
        "join must not be mistaken for original holder exit"
    );
    assert!(matches!(
        handle.completed_retirement(&source, &proof),
        crate::terminal::TerminalRetirement::WaitingForHolder(_)
    ));
    assert!(
        host.lock().unwrap().terminals[&source.id]
            .handle
            .same_worker(&handle)
    );
    assert_eq!(retention_pin_generation(&host, source.id), pin);
    // Force the unlocked-probe admission interval and its interrupted
    // request path without starting any provider or installing a test hook.
    let current_source = host.lock().unwrap().terminals[&source.id].session.clone();
    let interrupted = reserve_terminal_close(
        &host,
        source.id,
        &handle,
        &current_source,
        None,
        pin.clone(),
        CloseBasis::Saved(None),
    )
    .unwrap();
    let mut refused_recipe = source.launch.clone();
    refused_recipe.program = "/missing-retirement-claim-never-started".into();
    let candidate = crate::chat::Session {
        id: TerminalId::new(),
        terminal: Some(Box::new(source.clone())),
        proof: Some(proof.clone()),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: refused_recipe,
            session_id: None,
            draft_model: None,
        },
        native_continuity: Default::default(),
        owned_codex_listener: None,
    };
    let error = process_request(
        &host,
        1,
        ClientRequest::ChatStart {
            session: candidate.clone(),
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(error.retryable && error.message.contains("completing retirement"));
    drop(interrupted);
    assert!(
        host.lock().unwrap().terminal_retirements[&source.id]
            .failure
            .is_some()
    );
    let error = process_request(
        &host,
        1,
        ClientRequest::ChatStart {
            session: candidate,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(
        error.retryable && error.message.contains("unconfirmed"),
        "retained failure permits inspection/retry, never a new native writer"
    );
    let mut ended = source.clone();
    ended.continuity = crate::model::TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    assert_eq!(retention_pin_generation(&host, source.id), pin);
    drop(obstruction);
    std::fs::remove_file(marker).unwrap();
    wait_client_retirement(|| {
        matches!(
            handle.completed_retirement(&source, &proof),
            crate::terminal::TerminalRetirement::Released
        )
    });
    let exact_receipt = std::fs::read(&receipt).unwrap();
    assert!(!exact_receipt.is_empty());
    let saved_receipt = receipt.with_extension("closed.saved");
    std::fs::rename(&receipt, &saved_receipt).unwrap();
    // An absent receipt for an already-exited pinned holder with absent
    // discovery settles (#8135), whereas a present unauthenticated/corrupted
    // receipt must still refuse and retain the retry surface.
    std::fs::write(&receipt, b"unauthenticated-receipt").unwrap();
    let error = process_request(
        &host,
        1,
        ClientRequest::ReleaseCompletedTerminal {
            session: ended.clone(),
            allow_active: false,
        },
    )
    .unwrap_err();
    assert!(error.retryable);
    assert!(
        host.lock().unwrap().terminals[&source.id]
            .handle
            .same_worker(&handle)
    );
    assert_eq!(
        retention_pin_generation(&host, source.id),
        pin,
        "an unauthenticated receipt must retain the retry surface"
    );
    std::fs::rename(&saved_receipt, &receipt).unwrap();
    assert_eq!(std::fs::read(&receipt).unwrap(), exact_receipt);
    // A separate real WAL writer permits the membership read but refuses
    // our IMMEDIATE deletion for the existing bounded busy timeout.
    let blocked = rusqlite::Connection::open(directory.path().join("model.sqlite3")).unwrap();
    blocked.execute_batch("BEGIN IMMEDIATE").unwrap();
    let error = process_request(
        &host,
        1,
        ClientRequest::ReleaseCompletedTerminal {
            session: ended.clone(),
            allow_active: false,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(error.retryable && error.message.contains("pin could not be removed"));
    assert!(
        host.lock().unwrap().terminals[&source.id]
            .handle
            .same_worker(&handle)
    );
    assert_eq!(retention_pin_generation(&host, source.id), pin);
    assert!(
        host.lock().unwrap().terminal_retirements[&source.id]
            .failure
            .is_some()
    );
    blocked.execute_batch("ROLLBACK").unwrap();
    assert!(matches!(
        process_request(
            &host,
            1,
            ClientRequest::ReleaseCompletedTerminal {
                session: ended,
                allow_active: false,
            }
        )
        .unwrap()
        .0,
        ServerResponse::TerminalCloseChecked {
            outcome: crate::terminal_ipc::TerminalCloseResult::Closed,
            ..
        }
    ));
    assert!(!host.lock().unwrap().terminals.contains_key(&source.id));
    assert!(
        !host
            .lock()
            .unwrap()
            .terminal_retirements
            .contains_key(&source.id)
    );
    assert_eq!(retention_pin_generation(&host, source.id), Ok(None));
    wait_client_retirement(|| {
        !original.holder.is_current() && !crate::daemon::child_reaper::has_outstanding_ownership()
    });
    assert_eq!(std::fs::read(receipt).unwrap(), exact_receipt);
}

#[test]
fn resident_release_drains_admitted_control_operations_before_retirement() {
    let (proof, host) = panic_test_host("resident-release-gate");
    let gate = control_gate(&host);
    // Model an admitted submission between authentication and acceptance.
    let admitted = gate.shared();
    let release = crate::terminal_ipc::ChatReleaseProof {
        session: crate::chat::Session {
            id: TerminalId::new(),
            proof: Some(proof),
            terminal: None,
            native_continuity: Default::default(),
            owned_codex_listener: None,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                session_id: None,
                recipe: crate::model::LaunchRecipe {
                    program: "/missing-never-started".into(),
                    arguments: vec![],
                    working_directory: "/fixture".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
        },
        execution_instance: uuid::Uuid::new_v4(),
        generation: 0,
    };
    // Inspection stays a shared operation and promptly reports absence.
    assert!(
        process_request(
            &host,
            1,
            ClientRequest::ChatRelease {
                proof: release.clone(),
                dry_run: true
            }
        )
        .is_err()
    );
    let worker_host = host.clone();
    let (started, ready) = crossbeam_channel::bounded(1);
    let (finished, result) = crossbeam_channel::bounded(1);
    let worker = thread::spawn(move || {
        started.send(()).unwrap();
        finished
            .send(process_request(
                &worker_host,
                1,
                ClientRequest::ChatRelease {
                    proof: release,
                    dry_run: false,
                },
            ))
            .unwrap();
    });
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        matches!(
            result.recv_timeout(Duration::from_millis(100)),
            Err(crossbeam_channel::RecvTimeoutError::Timeout)
        ),
        "mutating release crossed an admitted operation before its acceptance completed"
    );
    drop(admitted);
    assert!(
        result
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .is_err()
    );
    worker.join().unwrap();
}

#[test]
fn completed_release_refuses_live_or_changed_sessions() {
    use crate::model::{
        BootId, HostIncarnation, HostSessionId, LaunchRecipe, TerminalExit, TerminalSession,
    };
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("completed-release"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    let host = Arc::new(crate::host::state::HostLock::new(
        super::super::state::HostState::new(proof),
    ));
    let model = tempfile::tempdir().unwrap();
    host.lock().unwrap().install_model(
        super::super::model::Registry::at(&model.path().join("model.sqlite3")).unwrap(),
    );
    let mut recipe = LaunchRecipe::shell("/".into()).unwrap();
    recipe.program = "/bin/cat".into();
    recipe.arguments.clear();
    let mut session = TerminalSession {
        id: TerminalId::new(),
        launch: recipe.clone(),
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        transcript_path: None,
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let handle = crate::terminal::TerminalHandle::spawn(
        session.clone(),
        crate::terminal::TerminalConfig::default(),
        |_| {},
    )
    .unwrap();
    {
        let mut state = host.lock().unwrap();
        state.register_client(1);
        state.reserve_spawn(session.id).unwrap();
        state
            .finish_spawn(1, session.clone(), handle.clone(), true)
            .unwrap();
    }
    session.continuity = crate::model::TerminalContinuity::Exited {
        last_exit: TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 0,
        },
    };
    assert!(
        process_request(
            &host,
            1,
            ClientRequest::ReleaseCompletedTerminal {
                session: session.clone(),
                allow_active: false,
            }
        )
        .is_err()
    );
    assert!(
        !handle.is_completed(),
        "a forged completed receipt cannot stop a running process"
    );
    handle.shutdown().unwrap();
    let mut changed = session.clone();
    changed.launch.arguments.push("different".into());
    assert!(
        process_request(
            &host,
            1,
            ClientRequest::ReleaseCompletedTerminal {
                session: changed,
                allow_active: false
            }
        )
        .is_err()
    );
    let _ = retry_retirement_close(&host, || ClientRequest::ReleaseCompletedTerminal {
        session: session.clone(),
        allow_active: false,
    });
}

#[test]
fn completed_terminal_requires_confirmation_for_its_exact_native_actor() {
    assert_completed_native_confirmation(crate::agent::Provider::Codex);
}

#[test]
fn completed_console_requires_confirmation_for_its_exact_native_actor() {
    assert_completed_native_confirmation(crate::agent::Provider::Claude);
}

fn assert_completed_native_confirmation(provider: crate::agent::Provider) {
    for completed_only in [true, false] {
        assert_completed_native_confirmation_case(provider, completed_only);
    }
}

fn assert_completed_native_confirmation_case(
    provider: crate::agent::Provider,
    completed_only: bool,
) {
    use crate::{
        chat::{
            self,
            protocol::{Adapter, ProcessSpec, Step},
        },
        model::{
            BootId, HostIncarnation, HostSessionId, TerminalContinuity, TerminalExit,
            TerminalSession,
        },
    };
    struct Quiet;
    impl Adapter for Quiet {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: chat::Command) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("paired-completion"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    let host = Arc::new(crate::host::state::HostLock::new(
        super::super::state::HostState::new(proof.clone()),
    ));
    let model = tempfile::tempdir().unwrap();
    host.lock().unwrap().install_model(
        super::super::model::Registry::at(&model.path().join("model.sqlite3")).unwrap(),
    );
    let mut recipe = crate::model::LaunchRecipe::shell("/".into()).unwrap();
    recipe.program = "/usr/bin/true".into();
    recipe.arguments.clear();
    let session = TerminalSession {
        id: TerminalId::new(),
        launch: recipe.clone(),
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::Exited {
            last_exit: TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        },
    };
    let terminal =
        crate::terminal::TerminalHandle::spawn(session.clone(), Default::default(), |_| {})
            .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !terminal.is_completed() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    recipe.program = "/bin/cat".into();
    let spec = ProcessSpec::from(&recipe);
    let mut initial = Step::default();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let actor = chat::runtime::Handle::start(
        spec,
        Box::new(Quiet),
        initial,
        store,
        Some("exact-thread".into()),
        |_| {},
    )
    .unwrap();
    {
        let mut state = host.lock().unwrap();
        state.register_client(1);
        state.reserve_spawn(session.id).unwrap();
        state
            .finish_spawn(1, session.clone(), terminal.clone(), false)
            .unwrap();
        state.chats.insert(session.id, {
            let __exec_instance = uuid::Uuid::new_v4();
            let __session = chat::Session {
                id: session.id,
                native_continuity: Default::default(),
                owned_codex_listener: None,
                proof: Some(proof),
                terminal: Some(Box::new(session.clone())),
                launch: chat::Launch {
                    provider,
                    recipe,
                    session_id: Some("exact-thread".into()),
                    draft_model: None,
                },
            };
            let __handle = actor.clone();
            let __stream = crate::host::chat::presentation::ChatStream::shared(
                __handle.clone(),
                __exec_instance,
                &__session,
                Default::default(),
                Default::default(),
            );
            super::super::chat::Record {
                console_recipe: (provider != crate::agent::Provider::Codex)
                    .then(|| session.launch.clone()),
                paired_terminal: Some(terminal),
                source_process: None,
                completion_observed: false,
                stream: __stream,
            }
        });
    }
    let basis = host
        .lock()
        .unwrap()
        .terminal_removal_basis(&session)
        .unwrap();
    let request = |allow_active| ClientRequest::CloseTerminalSource {
        session: session.clone(),
        basis: basis.clone(),
        completed_only,
        allow_active,
        capture: None,
    };
    assert!(matches!(
        process_request(&host, 1, request(false)).unwrap().0,
        ServerResponse::TerminalCloseChecked {
            outcome: crate::terminal_ipc::TerminalCloseResult::Active,
            ..
        }
    ));
    assert!(
        !actor.is_completed(),
        "a completed PTY does not authorize stopping its native actor"
    );
    assert!(!host.presentation().is_notification_closed(session.id));
    host.lock()
        .unwrap()
        .chats
        .get_mut(&session.id)
        .unwrap()
        .with_session_mut(|chat| {
            chat.terminal
                .as_mut()
                .unwrap()
                .launch
                .arguments
                .push("changed".into());
        });
    assert!(process_request(&host, 1, request(true)).is_err());
    assert!(!actor.is_completed());
    host.lock()
        .unwrap()
        .chats
        .get_mut(&session.id)
        .unwrap()
        .set_terminal(Some(Box::new(session.clone())));
    assert!(matches!(
        retry_retirement_close(&host, || request(true)).0,
        ServerResponse::TerminalCloseChecked {
            outcome: crate::terminal_ipc::TerminalCloseResult::Closed,
            ..
        }
    ));
    assert!(actor.is_completed());
    assert!(!host.lock().unwrap().chats.contains_key(&session.id));
    let state = host.lock().unwrap();
    assert!(!state.terminals.contains_key(&session.id));
    assert!(!state.presentation.is_notification_closed(session.id));
}

#[test]
pub(in crate::host) fn slow_chat_close_allows_list_but_fences_upgrade_and_shutdown() {
    if !super::super::state::tests::upgrade_fixture_in_fresh_process() {
        return;
    }
    use crate::{
        agent::Provider,
        chat::{
            self, Command,
            protocol::{Adapter, ProcessSpec, Step},
            runtime::Handle,
        },
        model::{BootId, HostIncarnation, HostSessionId, LaunchRecipe},
    };
    use std::collections::BTreeMap;

    struct DelayedCommand {
        entered: crossbeam_channel::Sender<()>,
        release: crossbeam_channel::Receiver<()>,
    }
    impl Adapter for DelayedCommand {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            self.entered.send(()).map_err(|error| error.to_string())?;
            self.release.recv().map_err(|error| error.to_string())?;
            Ok(Step::default())
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("control-barrier"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    let host = Arc::new(crate::host::state::HostLock::new(
        super::super::state::HostState::new(proof.clone()),
    ));
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: directory.path().to_path_buf(),
        environment: BTreeMap::new(),
    };
    let spec = ProcessSpec::from(&recipe);
    let mut initial = Step::default();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let (entered, pending) = crossbeam_channel::bounded(1);
    let (release, released) = crossbeam_channel::bounded(1);
    let handle = Handle::start(
        spec,
        Box::new(DelayedCommand {
            entered,
            release: released,
        }),
        initial,
        store,
        None,
        |_| {},
    )
    .unwrap();
    let chat_id = TerminalId::new();
    let capability = {
        let mut state = host.lock().unwrap();
        state.register_client(1);
        state.register_client(2);
        state.chats.insert(chat_id, {
            let __exec_instance = uuid::Uuid::nil();
            let __session = chat::Session {
                native_continuity: Default::default(),
                owned_codex_listener: None,
                id: chat_id,
                launch: chat::Launch {
                    provider: Provider::Claude,
                    recipe,
                    session_id: None,
                    draft_model: None,
                },
                proof: Some(proof),
                terminal: None,
            };
            let __handle = handle.clone();
            let __stream = crate::host::chat::presentation::ChatStream::shared(
                __handle.clone(),
                __exec_instance,
                &__session,
                BTreeMap::from([(1, false)]),
                BTreeMap::new(),
            );
            super::super::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream: __stream,
            }
        });
        state.shutdown_preflight(Instant::now()).unwrap().capability
    };
    // These bounds report a missing handshake. They never let the worker
    // proceed and stand in for the fixture's explicit release.
    let handshake = Duration::from_secs(10);
    let command_handle = handle.clone();
    let command = thread::spawn(move || command_handle.command(Command::Interrupt));
    pending
        .recv_timeout(handshake)
        .expect("provider received the blocked command");
    let close_host = Arc::clone(&host);
    let close = thread::spawn(move || {
        process_request(&close_host, 1, ClientRequest::ChatClose { chat_id })
    });
    let gate = control_gate(&host);
    assert!(
        gate.wait_for_shared_admission(handshake),
        "chat close was not admitted"
    );

    // The actual close is joining the blocked provider worker. A separate
    // client's ordinary request must complete before that worker is released.
    let list_host = Arc::clone(&host);
    let (listed, listing) = crossbeam_channel::bounded(1);
    let list = thread::spawn(move || {
        listed
            .send(process_request(&list_host, 2, ClientRequest::List))
            .unwrap();
    });
    assert!(matches!(
        listing
            .recv_timeout(handshake)
            .expect("List must reply while the provider command is held")
            .unwrap()
            .0,
        ServerResponse::Listed { .. }
    ));
    list.join().unwrap();

    // Observe that Upgrade reached the exclusive queue while Close still
    // owns shared admission, then release the worker. A quiet result channel
    // could also mean the upgrade thread had not been scheduled yet.
    let upgrade_host = Arc::clone(&host);
    let upgrade = thread::spawn(move || {
        process_request(
            &upgrade_host,
            2,
            ClientRequest::PrepareUpgrade {
                capability,
                relaunch_agents: false,
            },
        )
    });
    assert!(
        gate.wait_for_queued_exclusive(handshake),
        "upgrade never queued behind Close"
    );
    release.send(()).unwrap();
    let _ = command.join().unwrap();
    assert!(matches!(
        close.join().unwrap().unwrap().0,
        ServerResponse::ChatClosed { chat_id: id, .. } if id == chat_id
    ));
    let error = upgrade.join().unwrap().unwrap_err();
    assert!(error.message.contains("inventory changed"));
    assert!(!host.lock().unwrap().shutting_down());
    assert!(!host.lock().unwrap().chats.contains_key(&chat_id));

    // A successful exclusive shutdown commits the same admission fence,
    // without persisting an upgrade checkpoint in the user's runtime path.
    assert!(matches!(
        process_request(&host, 2, ClientRequest::Shutdown)
            .unwrap()
            .0,
        ServerResponse::ShutdownAccepted
    ));
    let error = process_request(&host, 2, ClientRequest::List).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::DaemonShutdownCommitted);
    assert!(!error.retryable);
    assert!(
        prepare_resume(
            &host,
            2,
            Vec::new(),
            &current_proof(&host),
            1,
            PROTOCOL_VERSION,
            None,
        )
        .is_err()
    );
}

#[cfg(target_os = "macos")]
const SLOW_PROBE_CLAUDE_MARKER: &str = ".slow-probe-claude-fixture";

#[cfg(target_os = "macos")]
extern "C" fn run_slow_probe_claude_fixture() {
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    let Some(directory) = executable.parent() else {
        return;
    };
    if executable.file_name() != Some(std::ffi::OsStr::new("claude"))
        || !directory.join(SLOW_PROBE_CLAUDE_MARKER).is_file()
    {
        return;
    }
    let arguments: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    match arguments.first().map(String::as_str) {
        Some("-c") => {
            use std::io::{BufRead, Write};
            if std::fs::write(directory.join("terminal-ready"), b"ready").is_err() {
                std::process::exit(1);
            }
            let stdin = std::io::stdin();
            let mut stdout = std::io::stdout();
            for line in stdin.lock().lines() {
                match line {
                    Ok(line) => {
                        let _ = writeln!(stdout, "{line}");
                        let _ = stdout.flush();
                    }
                    Err(_) => break,
                }
            }
            std::process::exit(0);
        }
        Some("agents") => {
            use std::os::unix::process::CommandExt;
            let error = std::process::Command::new("/bin/bash")
                .arg(directory.join("agents"))
                .exec();
            eprintln!("slow-probe claude fixture exec /bin/bash: {error}");
            std::process::exit(1);
        }
        _ => std::process::exit(1),
    }
}

#[cfg(target_os = "macos")]
#[used]
#[unsafe(link_section = "__DATA,__mod_init_func")]
static SLOW_PROBE_CLAUDE_FIXTURE: extern "C" fn() = run_slow_probe_claude_fixture;

#[test]
fn daemon_activity_pushes_without_refresh_and_slow_probe_does_not_block_ipc() {
    fn send(
        stream: &mut UnixStream,
        proof: &HostSessionProof,
        request_id: u64,
        request: ClientRequest,
    ) {
        FrameCodec::new(MAX_CLIENT_FRAME_BYTES)
            .write(
                stream,
                &ClientEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id,
                    proof: Some(proof.clone()),
                    request,
                },
            )
            .unwrap();
    }

    fn response(stream: &mut UnixStream, proof: &HostSessionProof) -> ServerEnvelope {
        let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
        loop {
            let envelope = codec.read::<ServerEnvelope>(stream).unwrap().unwrap();
            assert_eq!(&envelope.proof, proof);
            if envelope.request_id.is_some() {
                return envelope;
            }
        }
    }

    fn wait_file(path: &std::path::Path, terminal: Option<&crate::terminal::TerminalHandle>) {
        #[cfg(target_os = "linux")]
        let timeout = Duration::from_secs(2);
        #[cfg(target_os = "macos")]
        let timeout = Duration::from_secs(10);
        let deadline = Instant::now() + timeout;
        while !std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0) {
            if Instant::now() >= deadline {
                #[cfg(target_os = "macos")]
                {
                    let image = terminal
                        .map(crate::terminal::TerminalHandle::original_root_executable_for_test);
                    panic!(
                        "fixture did not start: {}; terminal image {image:?}",
                        path.display()
                    );
                }
                #[cfg(target_os = "linux")]
                {
                    let _ = terminal;
                    panic!("fixture did not start: {}", path.display());
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    struct Cleanup {
        stream: UnixStream,
        server: Option<thread::JoinHandle<()>>,
        handle: Option<crate::terminal::TerminalHandle>,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = self.stream.shutdown(Shutdown::Both);
            if let Some(handle) = &self.handle {
                let _ = handle.shutdown();
            }
            if let Some(server) = self.server.take() {
                server.join().unwrap();
            }
        }
    }

    let parent = std::env::temp_dir().canonicalize().unwrap();
    let directory = tempfile::tempdir_in(parent).unwrap();
    let executable = directory.path().join("claude");
    // A real foreground executable with an exact provider basename.
    // The copied shell reads our local `agents` script for the real probe;
    // no installed provider, credentials, network, or model is involved.
    #[cfg(target_os = "linux")]
    crate::test_fixture::copy_program(std::path::Path::new("/bin/sh"), &executable).unwrap();
    #[cfg(target_os = "macos")]
    {
        std::hint::black_box(run_slow_probe_claude_fixture as extern "C" fn());
        // A copied system signature can hide the probe's source environment,
        // and ad-hoc re-signing an arm64e `/bin/bash` copy is killed by AMFI
        // on Apple Silicon. Copy the arm64 test binary instead.
        crate::test_fixture::copy_program(&std::env::current_exe().unwrap(), &executable).unwrap();
        std::fs::write(directory.path().join(SLOW_PROBE_CLAUDE_MARKER), b"").unwrap();
    }
    std::fs::write(
        directory.path().join("agents"),
        "printf '%s' \"$$\" > probe-started\nexec /bin/sleep 30\n",
    )
    .unwrap();
    let launch = crate::model::LaunchRecipe {
        unset_environment: Default::default(),
        program: executable.to_string_lossy().into_owned(),
        arguments: vec![
            "-c".into(),
            "printf ready > terminal-ready; while IFS= read -r line; do printf '%s\\n' \"$line\"; done".into(),
        ],
        working_directory: directory.path().to_path_buf(),
        environment: [
            ("HOME".into(), directory.path().to_string_lossy().into_owned()),
            ("CLAUDE_CONFIG_DIR".into(), directory.path().to_string_lossy().into_owned()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ].into_iter().collect(),
    };
    let terminal_id = TerminalId::new();
    let session = crate::model::TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: terminal_id,
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    };
    let proof = HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("slow-probe"),
        boot_id: crate::model::BootId::new("slow-probe"),
        host_incarnation: crate::model::HostIncarnation::new("slow-probe"),
    };
    let host = Arc::new(crate::host::state::HostLock::new(
        super::super::state::HostState::new(proof.clone()),
    ));
    let (mut stream, server_stream) = UnixStream::pair().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let server_host = Arc::clone(&host);
    let mut cleanup = Cleanup {
        stream: stream.try_clone().unwrap(),
        server: Some(thread::spawn(move || serve(server_stream, 1, server_host))),
        handle: None,
    };
    send(
        &mut stream,
        &proof,
        1,
        ClientRequest::Connect {
            expected_host: Some(proof.clone()),
            resume: Vec::new(),
        },
    );
    assert!(matches!(
        response(&mut stream, &proof).message,
        ServerMessage::Response {
            response: ServerResponse::Connected { .. }
        }
    ));
    // Startup execs the full holder image. Only subsequent IPC requests
    // must answer within a second while the provider probe is running.
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    send(
        &mut stream,
        &proof,
        2,
        ClientRequest::Spawn {
            session,
            options: Default::default(),
        },
    );
    assert!(matches!(
        response(&mut stream, &proof).message,
        ServerMessage::Response {
            response: ServerResponse::Spawned { .. }
        }
    ));
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    cleanup.handle = Some(host.lock().unwrap().handle(1, terminal_id).unwrap());
    wait_file(
        &directory.path().join("terminal-ready"),
        cleanup.handle.as_ref(),
    );
    // The daemon samples without any refresh request. Process discovery is
    // separately owned by the PTY; force its initial tick for this fixture.
    assert!(
        cleanup
            .handle
            .as_ref()
            .unwrap()
            .observe_agent_process()
            .is_some()
    );
    let monitor = super::super::activity::Monitor::start(&host).unwrap();
    let started = directory.path().join("probe-started");
    wait_file(&started, None);
    let probe_pid: i32 = std::fs::read_to_string(&started).unwrap().parse().unwrap();
    // Upgrade and shutdown admission never waits for the provider listing.
    let gate = host.lock().unwrap().control_gate.clone();
    assert!(
        gate.try_exclusive().is_some(),
        "a provider listing in flight must not hold the control gate"
    );
    // ...but it holds the lease that account and worktree reservations
    // wait for.
    let probes = Arc::clone(host.agent_probes());
    assert_eq!(
        probes
            .running()
            .into_iter()
            .map(|(_, probe)| probe.working_directory)
            .collect::<Vec<_>>(),
        [directory.path().to_path_buf()]
    );

    // Compatibility refreshes read the cache immediately; none schedules a
    // probe or creates a per-connection worker. Input shares this socket.
    for request_id in 3..12 {
        send(
            &mut stream,
            &proof,
            request_id,
            ClientRequest::RefreshAgentActivity { terminal_id },
        );
    }
    send(
        &mut stream,
        &proof,
        12,
        ClientRequest::Input {
            terminal_id,
            bytes: b"responsive\n".to_vec(),
        },
    );
    send(
        &mut stream,
        &proof,
        13,
        ClientRequest::Resize {
            terminal_id,
            size: crate::terminal_ipc::WireTerminalSize {
                columns: 90,
                rows: 30,
                cell_width_px: 9,
                cell_height_px: 18,
            },
        },
    );
    send(
        &mut stream,
        &proof,
        14,
        ClientRequest::Focus {
            terminal_id,
            focused: true,
        },
    );
    send(
        &mut stream,
        &proof,
        15,
        ClientRequest::AcknowledgeRedraw {
            terminal_id,
            generation: 0,
        },
    );
    for request_id in 3..16 {
        let envelope = response(&mut stream, &proof);
        assert_eq!(envelope.request_id, Some(request_id));
        assert!(matches!(envelope.message, ServerMessage::Response { .. }));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while unsafe { libc::kill(probe_pid, 0) } == 0 {
        assert!(
            Instant::now() < deadline,
            "timed-out daemon probe must be reaped"
        );
        thread::sleep(Duration::from_millis(5));
    }

    // The next observation succeeds after failure backoff, with no client
    // refresh, and arrives as an ordinary semantic event.
    let process = cleanup
        .handle
        .as_ref()
        .unwrap()
        .cached_agent_process()
        .unwrap();
    let rows = serde_json::json!([{
        "kind": "interactive", "pid": process.pid,
        "cwd": directory.path(), "status": "busy", "title": "Activity fixture"
    }]);
    std::fs::write(
        directory.path().join("agents"),
        format!("printf '%s' '{}'\n", rows),
    )
    .unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    let working = Some(crate::agent::Activity::new(
        crate::agent::Provider::Claude,
        crate::agent::ActivityState::Working,
    ));
    let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
    loop {
        let envelope = codec.read::<ServerEnvelope>(&mut stream).unwrap().unwrap();
        if matches!(envelope.message, ServerMessage::Event {
            event: WireTerminalEvent::AgentActivityChanged { activity }, ..
        } if activity == working)
        {
            assert_eq!(envelope.request_id, None);
            break;
        }
    }
    assert_eq!(cleanup.handle.as_ref().unwrap().agent_activity(), working);

    // Closing a GUI is independent of the daemon monitor, and a replacement
    // connection receives current activity in its attach snapshot.
    let handle = cleanup.handle.take();
    drop(cleanup);
    let (mut stream, server_stream) = UnixStream::pair().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let server_host = Arc::clone(&host);
    let cleanup = Cleanup {
        stream: stream.try_clone().unwrap(),
        server: Some(thread::spawn(move || serve(server_stream, 2, server_host))),
        handle,
    };
    send(
        &mut stream,
        &proof,
        1,
        ClientRequest::Connect {
            expected_host: Some(proof.clone()),
            resume: Vec::new(),
        },
    );
    assert!(matches!(
        response(&mut stream, &proof).message,
        ServerMessage::Response {
            response: ServerResponse::Connected { .. }
        }
    ));
    send(
        &mut stream,
        &proof,
        2,
        ClientRequest::Attach {
            terminal_id,
            after_generation: 0,
            after_event_sequence: 0,
        },
    );
    let envelope = response(&mut stream, &proof);
    assert!(matches!(envelope.message, ServerMessage::Response {
        response: ServerResponse::Attached { terminal, .. }
    } if terminal.agent_activity == working));
    drop(cleanup);
    drop(monitor);
    assert!(!host.lock().unwrap().clients.contains_key(&2));
}

#[test]
fn unsupported_shutdown_revision_does_not_mutate_host() {
    let proof = HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("test"),
        boot_id: crate::model::BootId::new("test"),
        host_incarnation: crate::model::HostIncarnation::new("test"),
    };
    let host = Arc::new(crate::host::state::HostLock::new(
        super::super::state::HostState::new(proof),
    ));
    let error = process_request(
        &host,
        1,
        ClientRequest::ShutdownV1 {
            version: SHUTDOWN_VERSION + 1,
            operation: ShutdownOperation::Stop {
                require_empty: false,
                expected_generation: None,
            },
        },
    )
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::UnsupportedVersion);
    assert!(
        host.lock()
            .unwrap_or_else(|error| error.into_inner())
            .reserve_spawn(crate::model::TerminalId::new())
            .is_ok()
    );
}

fn panic_test_host(name: &str) -> (HostSessionProof, SharedHost) {
    let proof = HostSessionProof {
        host_session_id: crate::model::HostSessionId::new(name),
        boot_id: crate::model::BootId::new(name),
        host_incarnation: crate::model::HostIncarnation::new(name),
    };
    let host = Arc::new(crate::host::state::HostLock::new(
        super::super::state::HostState::new(proof.clone()),
    ));
    (proof, host)
}

// Linux only: the private-runtime harness lives in the exit-drain fixtures,
// which watch processes through pidfds and `/proc`.
#[cfg(target_os = "linux")]
#[test]
fn agent_close_reply_drains_before_ordinary_exit_seals_delivery() {
    use crate::agent_execution::{
        Destination, Operation, Origin, Reply, Spec, Submit, Surface, Target,
    };
    use std::sync::mpsc;
    let name = thread::current().name().unwrap().to_owned();
    let Some(_root) = super::super::exit_drain_tests::private_runtime_case(&name, None) else {
        return;
    };
    thread_local! {
        static PAUSE: std::cell::RefCell<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>> =
            const { std::cell::RefCell::new(None) };
    }
    fn close_then_pause(
        host: &SharedHost,
        client: ClientId,
        request: ClientRequest,
    ) -> Result<RequestOutcome, ProtocolError> {
        let result = process_request(host, client, request);
        if matches!(&result, Ok((ServerResponse::Agent(crate::agent_execution::Reply::Closed(agent)), _, _)) if agent.closed)
        {
            PAUSE.with(|pause| {
                let (closed, resume) = pause.borrow_mut().take().unwrap();
                closed.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
            });
        }
        result
    }
    fn send(
        stream: &mut UnixStream,
        proof: &HostSessionProof,
        request_id: u64,
        request: ClientRequest,
    ) {
        FrameCodec::new(MAX_CLIENT_FRAME_BYTES)
            .write(
                stream,
                &ClientEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id,
                    proof: Some(proof.clone()),
                    request,
                },
            )
            .unwrap();
    }
    fn reply(stream: &mut UnixStream, request_id: u64) -> ServerMessage {
        let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
        loop {
            let envelope = codec
                .read::<ServerEnvelope>(stream)
                .unwrap()
                .expect("Agent Close reply was lost before delivery drained");
            if envelope.request_id == Some(request_id) {
                return envelope.message;
            }
        }
    }
    let (proof, host) = panic_test_host("agent-close-reply-custody");
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().canonicalize().unwrap();
    let mut registry =
        super::super::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    registry
        .apply(&crate::workspace_model::ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "Close fixture".into(),
            kind: crate::model::ProjectKind::Folder,
        })
        .unwrap();
    // Accept a fixture-owned pending run without dispatching any actor.
    // Close still crosses the real origin/ownership checks and durable
    // terminal-state transition, and may release the last run owner.
    let accepted = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: crate::agent::Provider::Claude,
                    account: None,
                    target: Target {
                        repository: repository.clone(),
                        directory: repository,
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Never dispatched".into(),
                idempotency_key: "close-reply-fixture".into(),
            },
            1,
        )
        .unwrap();
    let agent = accepted.agent.id;
    host.lock().unwrap().install_model(registry);
    let (mut stream, server_stream) = UnixStream::pair().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (closed_tx, closed_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let serving_host = Arc::clone(&host);
    let serving = thread::spawn(move || {
        PAUSE.with(|pause| *pause.borrow_mut() = Some((closed_tx, resume_rx)));
        serve_with(server_stream, 1, serving_host, close_then_pause);
    });
    send(
        &mut stream,
        &proof,
        1,
        ClientRequest::Connect {
            expected_host: Some(proof.clone()),
            resume: Vec::new(),
        },
    );
    assert!(matches!(
        reply(&mut stream, 1),
        ServerMessage::Response {
            response: ServerResponse::Connected { .. }
        }
    ));
    send(
        &mut stream,
        &proof,
        2,
        ClientRequest::Agent {
            authority: crate::agent_execution::Authority::default(),
            operation: Operation::Close(crate::model::AgentId::new()),
        },
    );
    assert!(matches!(reply(&mut stream, 2), ServerMessage::Error(_)));
    let deadline = Instant::now() + Duration::from_secs(5);
    while host.lock().unwrap().ordinary_exit_cleanup_blocked() {
        assert!(
            Instant::now() < deadline,
            "refused Agent Close leaked reply custody"
        );
        thread::sleep(Duration::from_millis(5));
    }
    send(
        &mut stream,
        &proof,
        3,
        ClientRequest::Agent {
            authority: crate::agent_execution::Authority::default(),
            operation: Operation::Close(agent),
        },
    );
    closed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let registry = super::super::agent_execution::registry(&host).unwrap();
    assert!(registry.lock().unwrap().agent(agent).unwrap().closed);
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .agent_run(accepted.run.id)
            .unwrap()
            .state,
        crate::agent_execution::State::Cancelled
    );
    let super::super::OrdinaryExit::Draining(drain) =
        super::super::begin_ordinary_exit(&host, false)
    else {
        panic!("ordinary fixture must enter cleanup");
    };
    assert!(drain.try_seal_absence());
    let mut cleanup_error = None;
    assert!(host.lock().unwrap().ordinary_exit_cleanup_blocked());
    assert!(!super::super::finish_shutdown_owners(
        &host,
        &mut cleanup_error,
        false
    ));
    resume_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while host.lock().unwrap().ordinary_exit_cleanup_blocked() {
        assert!(
            Instant::now() < deadline,
            "Agent Close reply guard did not release"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(super::super::finish_shutdown_owners(
        &host,
        &mut cleanup_error,
        false
    ));
    assert!(cleanup_error.is_none());
    let deliveries = {
        let mut state = host.lock().unwrap();
        assert!(drain.try_seal_absence());
        state.close_ordinary_exit_registration()
    };
    super::super::close_shutdown_deliveries(&host, &deliveries);
    assert!(matches!(reply(&mut stream, 3), ServerMessage::Response {
        response: ServerResponse::Agent(Reply::Closed(closed)),
    } if closed.id == agent && closed.closed));
    let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
    while let Some(envelope) = codec.read::<ServerEnvelope>(&mut stream).unwrap() {
        assert_eq!(envelope.request_id, None);
        assert!(matches!(envelope.message, ServerMessage::HostShuttingDown));
    }
    serving.join().unwrap();
    assert!(!host.lock().unwrap().ordinary_exit_cleanup_blocked());
}

/// The host mutex panics when its holder locks it again, on the promise
/// that only that request is lost. Its sender must hear that it failed and
/// keep a connection that still answers.
#[test]
fn a_request_that_panics_is_answered_and_the_connection_keeps_serving() {
    static RELOCKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    fn relocking_once(
        host: &SharedHost,
        client_id: ClientId,
        request: ClientRequest,
    ) -> Result<RequestOutcome, ProtocolError> {
        if !RELOCKED.swap(true, std::sync::atomic::Ordering::AcqRel) {
            let _held = host.lock().unwrap_or_else(|p| p.into_inner());
            let _ = host.lock();
        }
        process_request(host, client_id, request)
    }
    fn exchange(
        stream: &mut UnixStream,
        proof: &HostSessionProof,
        request_id: u64,
        request: ClientRequest,
    ) -> ServerMessage {
        FrameCodec::new(MAX_CLIENT_FRAME_BYTES)
            .write(
                stream,
                &ClientEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id,
                    proof: Some(proof.clone()),
                    request,
                },
            )
            .unwrap();
        let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
        loop {
            let envelope = codec
                .read::<ServerEnvelope>(stream)
                .expect("the request was never answered")
                .expect("the connection was closed");
            if envelope.request_id == Some(request_id) {
                return envelope.message;
            }
        }
    }

    let (proof, host) = panic_test_host("panicking-request");
    let (mut stream, server_stream) = UnixStream::pair().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let server_host = Arc::clone(&host);
    let server = thread::spawn(move || serve_with(server_stream, 1, server_host, relocking_once));
    assert!(matches!(
        exchange(
            &mut stream,
            &proof,
            1,
            ClientRequest::Connect {
                expected_host: Some(proof.clone()),
                resume: Vec::new(),
            },
        ),
        ServerMessage::Response {
            response: ServerResponse::Connected { .. }
        }
    ));

    let ServerMessage::Error(error) = exchange(&mut stream, &proof, 2, ClientRequest::List) else {
        panic!("the panicking request must be answered with an error");
    };
    assert_eq!(error.code, ProtocolErrorCode::Internal);
    assert!(matches!(
        exchange(&mut stream, &proof, 3, ClientRequest::List),
        ServerMessage::Response { .. }
    ));

    drop(stream);
    server.join().expect("the client thread survives the panic");
    assert!(host.lock().unwrap().clients.is_empty());
}

fn replay_terminal(host: &SharedHost) -> (TerminalId, crate::terminal::RenderStreamFixture) {
    let recipe = crate::model::LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: "/".into(),
        environment: Default::default(),
    };
    let terminal_id = TerminalId::new();
    let session = TerminalDescriptor::relaunchable(terminal_id, recipe, None).session;
    let fixture = crate::terminal::RenderStreamFixture::new(|_| {});
    host.lock()
        .unwrap()
        .finish_spawn(2, session, fixture.handle.clone(), false)
        .unwrap();
    (terminal_id, fixture)
}

/// A terminal's worker can publish an event after a client attaches but
/// before its reply and replay are queued. That event must still reach the
/// client after them: ahead of the reply it would make the client retry, and
/// ahead of the replay it would advance the client's cursor past older events.
#[test]
fn a_live_event_follows_the_attach_reply_and_its_replay() {
    use crate::terminal::TerminalEvent;

    fn attach_then_publish(
        host: &SharedHost,
        client_id: ClientId,
        request: ClientRequest,
    ) -> Result<RequestOutcome, ProtocolError> {
        let attached = match &request {
            ClientRequest::Attach { terminal_id, .. } => Some(*terminal_id),
            _ => None,
        };
        let outcome = process_request(host, client_id, request);
        if let Some(terminal_id) = attached {
            crate::host::state::record_event(
                &Arc::downgrade(host),
                terminal_id,
                TerminalEvent::ConversationTitleChanged("Live".into()),
            );
        }
        outcome
    }

    let (proof, host) = panic_test_host("attach-replay-order");
    let (terminal_id, _fixture) = replay_terminal(&host);
    let directory = tempfile::tempdir().unwrap();
    let transcript = directory.path().join("terminal.log");
    std::fs::write(&transcript, "replayed output").unwrap();
    host.lock()
        .unwrap()
        .terminals
        .get_mut(&terminal_id)
        .unwrap()
        .session
        .transcript_path = Some(transcript.clone());
    crate::host::state::record_event(
        &Arc::downgrade(&host),
        terminal_id,
        TerminalEvent::ConversationTitleChanged("Replayed".into()),
    );

    let (mut stream, server_stream) = UnixStream::pair().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let server_host = Arc::clone(&host);
    let server =
        thread::spawn(move || serve_with(server_stream, 1, server_host, attach_then_publish));
    let mut reader = FrameCodec::new(MAX_FRAME_BYTES);
    wire_control_request(
        &mut stream,
        &proof,
        1,
        ClientRequest::Connect {
            expected_host: Some(proof.clone()),
            resume: Vec::new(),
        },
    );
    wire_control_request(
        &mut stream,
        &proof,
        2,
        ClientRequest::Attach {
            terminal_id,
            after_generation: 0,
            after_event_sequence: 0,
        },
    );
    let mut order = Vec::new();
    while !order.iter().any(|step: &String| step == "event 2") {
        let envelope = reader
            .read::<ServerEnvelope>(&mut stream)
            .unwrap()
            .expect("the connection stays open");
        order.push(match envelope.message {
            ServerMessage::Response {
                response: ServerResponse::Connected { .. },
            } => "connected".into(),
            ServerMessage::Response {
                response: ServerResponse::Attached { terminal },
            } => {
                let metadata = terminal.transcript.unwrap();
                assert_eq!(metadata.path, transcript);
                assert_eq!(metadata.byte_len, 15);
                "attached".into()
            }
            ServerMessage::Event {
                terminal_id: id,
                sequence,
                ..
            } if id == terminal_id => format!("event {sequence}"),
            ServerMessage::Synchronized {
                terminal_id: id,
                event_sequence,
                ..
            } if id == terminal_id => format!("synchronized {event_sequence}"),
            _ => continue,
        });
    }
    assert_eq!(
        order,
        [
            "connected",
            "attached",
            "event 1",
            "synchronized 1",
            "event 2"
        ]
    );

    drop(stream);
    server.join().unwrap();
}

#[test]
fn a_waiting_attach_leaves_live_events_deliverable() {
    use crate::terminal::TerminalEvent;
    use std::sync::mpsc;

    let (proof, host) = panic_test_host("attach-replay-admission");
    let (terminal_id, _fixture) = replay_terminal(&host);
    let (mut stream, peer) = UnixStream::pair().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (waiting, entered) = mpsc::channel();
    let server_host = Arc::clone(&host);
    let server = thread::spawn(move || {
        serve_connection(
            peer,
            1,
            server_host,
            |host, client, request, stream, transcript| {
                if matches!(request, ClientRequest::Attach { .. }) {
                    waiting.send(()).unwrap();
                }
                process_wire_request(host, client, request, Some(stream), transcript)
            },
        );
    });
    let mut reader = FrameCodec::new(MAX_FRAME_BYTES);
    wire_control_request(
        &mut stream,
        &proof,
        1,
        ClientRequest::Connect {
            expected_host: Some(proof.clone()),
            resume: Vec::new(),
        },
    );
    assert_eq!(
        reader
            .read::<ServerEnvelope>(&mut stream)
            .unwrap()
            .unwrap()
            .request_id,
        Some(1)
    );

    // This connection already watches the same terminal it wants to resync.
    host.lock().unwrap().attach(1, terminal_id).unwrap();
    let gate = control_gate(&host);
    let exclusive = gate.exclusive();
    wire_control_request(
        &mut stream,
        &proof,
        2,
        ClientRequest::Attach {
            terminal_id,
            after_generation: crate::terminal_ipc::SUPPRESS_GRID_REPLAY,
            after_event_sequence: 1,
        },
    );
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    crate::host::state::record_event(
        &Arc::downgrade(&host),
        terminal_id,
        TerminalEvent::ConversationTitleChanged("Published while waiting".into()),
    );
    let live = reader.read::<ServerEnvelope>(&mut stream);
    drop(exclusive);
    let live = live.unwrap().unwrap();
    assert!(matches!(
        live.message,
        ServerMessage::Event { terminal_id: id, sequence: 1, .. } if id == terminal_id
    ));
    assert!(matches!(
        reader
            .read::<ServerEnvelope>(&mut stream)
            .unwrap()
            .unwrap()
            .message,
        ServerMessage::Response {
            response: ServerResponse::Attached { .. }
        }
    ));
    drop(stream);
    server.join().unwrap();
}

#[test]
fn a_resuming_connect_delivers_live_events_after_each_terminal_replay() {
    use crate::terminal::{
        CellSnapshot, RenderSnapshot, RowSnapshot, ScrollSnapshot, TerminalEvent,
    };

    let (proof, host) = panic_test_host("resume-replay-order");
    let (first, _first) = replay_terminal(&host);
    let (second, second_worker) = replay_terminal(&host);
    // A saved viewport above the bottom needs a worker read, which lets us
    // publish after both terminals attach but before resume can finish.
    second_worker.publish_snapshot(RenderSnapshot {
        generation: 1,
        rows: 1,
        columns: 1,
        lines: vec![Arc::new(RowSnapshot {
            cells: vec![CellSnapshot::default()],
            ..RowSnapshot::default()
        })]
        .into(),
        scroll: ScrollSnapshot {
            total: 2,
            len: 1,
            ..ScrollSnapshot::default()
        },
        ..RenderSnapshot::empty()
    });
    let publish = |title: &str| {
        for id in [first, second] {
            crate::host::state::record_event(
                &Arc::downgrade(&host),
                id,
                TerminalEvent::ConversationTitleChanged(title.into()),
            );
        }
    };
    publish("Before reconnect");

    let (mut stream, peer) = UnixStream::pair().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let server_host = Arc::clone(&host);
    let server = thread::spawn(move || serve_fixture_user(peer, 1, server_host));
    wire_control_request(
        &mut stream,
        &proof,
        1,
        ClientRequest::Connect {
            expected_host: Some(proof.clone()),
            resume: [first, second]
                .map(|terminal_id| ResumeCursor {
                    terminal_id,
                    generation: 0,
                    event_sequence: 0,
                })
                .into(),
        },
    );
    second_worker.answer_viewport_read(|| publish("During resume"));

    let mut reader = FrameCodec::new(MAX_FRAME_BYTES);
    let mut next = || reader.read::<ServerEnvelope>(&mut stream).unwrap().unwrap();
    let handshake = next();
    assert_eq!(handshake.request_id, Some(1));
    assert!(matches!(
        handshake.message,
        ServerMessage::Response { response: ServerResponse::Connected { resumed, .. } }
            if resumed.iter().map(|terminal| terminal.session.id).eq([first, second])
    ));
    let mut order = Vec::new();
    while order.len() < 6 {
        match next().message {
            ServerMessage::Event {
                terminal_id,
                sequence,
                ..
            } => order.push((terminal_id, sequence)),
            ServerMessage::Synchronized {
                terminal_id,
                event_sequence: 1,
                ..
            } => {
                order.push((terminal_id, 0));
            }
            ServerMessage::TerminalWorker { .. } | ServerMessage::Snapshot { .. } => {}
            other => panic!("unexpected resume frame: {other:?}"),
        }
    }
    assert_eq!(
        order,
        [
            (first, 1),
            (first, 0),
            (second, 1),
            (second, 0),
            (first, 2),
            (second, 2)
        ]
    );
    drop(stream);
    server.join().unwrap();
}

/// A daemon that took over the sessions counts their events anew, so what a
/// client saw of an earlier one's says nothing about this one's.
#[test]
fn positions_from_an_earlier_turn_resume_from_the_start() {
    use crate::{
        model::{DaemonRun, DaemonTurn},
        terminal::TerminalEvent,
        terminal_ipc::write_frame,
    };

    let (proof, _) = panic_test_host("resume-across-turns");
    let turn = DaemonTurn::FIRST.next();
    let host = Arc::new(crate::host::state::HostLock::new(HostState::new(
        DaemonRun {
            proof: proof.clone(),
            turn: Some(turn),
        },
    )));
    let (terminal_id, _worker) = replay_terminal(&host);
    crate::host::state::record_event(
        &Arc::downgrade(&host),
        terminal_id,
        TerminalEvent::ConversationTitleChanged("Said since".into()),
    );
    // A client that names no turn is taken at its word.
    for (positions_from, news) in [
        (Some(DaemonTurn::FIRST), true),
        (Some(turn), false),
        (None, false),
    ] {
        let (mut client, peer) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
        let shared = Arc::clone(&host);
        let server = thread::spawn(move || serve_fixture_user(peer, 1, shared));
        let connect = ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 1,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: Some(proof.clone()),
                resume: vec![ResumeCursor {
                    terminal_id,
                    generation: 0,
                    event_sequence: 1,
                }],
            },
        };
        let offer = Trailer {
            turn: positions_from,
            ..Trailer::default()
        };
        write_frame(&mut client, &offer.with_frame(connect)).unwrap();
        let hello = read_hello::<ServerEnvelope>(&mut client, MAX_FRAME_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(hello.turn, Some(turn));
        assert!(matches!(
            hello.envelope.message,
            ServerMessage::Response { response: ServerResponse::Connected { resumed, .. } }
                if resumed.len() == 1
        ));
        let mut reader = FrameCodec::new(MAX_FRAME_BYTES);
        let mut told = false;
        loop {
            let frame: ServerEnvelope = reader.read(&mut client).unwrap().unwrap();
            match frame.message {
                ServerMessage::Event { sequence: 1, .. } => told = true,
                ServerMessage::Synchronized { .. } => break,
                ServerMessage::TerminalWorker { .. } | ServerMessage::Snapshot { .. } => {}
                other => panic!("unexpected resume frame: {other:?}"),
            }
        }
        assert_eq!(told, news, "{positions_from:?}");
        drop(client);
        server.join().unwrap();
    }
}

/// Only the run a message was sent to can say that it never came.
#[test]
fn a_later_turn_of_the_same_daemon_does_not_deny_a_message() {
    use crate::{
        chat::{
            DeliveryKey,
            runtime::Deliveries,
            sent::{Became, Question},
        },
        control::ControlClient,
        model::{DaemonRun, DaemonTurn},
    };

    let (proof, _) = panic_test_host("message-across-turns");
    let earlier = DaemonRun {
        proof: proof.clone(),
        turn: Some(DaemonTurn::FIRST),
    };
    let state = HostState::new(DaemonRun {
        proof,
        turn: Some(DaemonTurn::FIRST.next()),
    });
    state
        .services
        .set_chat_deliveries(Some(Arc::new(Deliveries::in_memory().unwrap())));
    let host = Arc::new(crate::host::state::HostLock::new(state));
    let (stream, peer) = UnixStream::pair().unwrap();
    let server = thread::spawn(move || serve_fixture_user(peer, 1, host));
    let mut client = ControlClient::from_stream(stream).unwrap();
    let current = client.run().clone();
    assert_eq!(current.turn, Some(DaemonTurn::FIRST.next()));
    let unnumbered = DaemonRun {
        turn: None,
        ..current.clone()
    };
    for (service, became) in [
        (earlier, Became::Unknown),
        (unnumbered, Became::Unknown),
        (current, Became::NotSent),
    ] {
        let question = Question {
            key: DeliveryKey::new_v4(),
            service,
        };
        assert_eq!(client.chat_sent(question).unwrap(), became);
    }
    drop(client);
    server.join().unwrap();
}

#[test]
fn a_client_thread_that_unwinds_unregisters_its_client_and_releases_its_writer() {
    let (_, host) = panic_test_host("unwinding-client");
    let (delivered, delivery) = std::sync::mpsc::channel();
    let client_host = Arc::clone(&host);
    let client = thread::spawn(move || {
        let registration = Registration::new(client_host, 7);
        delivered.send(Arc::clone(&registration.delivery)).unwrap();
        panic!("fixture client failure");
    });
    let delivery = delivery.recv().unwrap();
    assert!(client.join().is_err());
    assert!(!host.lock().unwrap().clients.contains_key(&7));
    // The writer blocks here until the queue is closed, holding the socket.
    assert!(delivery.pop().is_none());
}

#[test]
fn handshake_timeout_tracks_one_absolute_deadline() {
    let now = Instant::now();
    let deadline = now + Duration::from_secs(5);
    assert_eq!(
        remaining_handshake_timeout(deadline, now + Duration::from_secs(2)).unwrap(),
        Duration::from_secs(3)
    );
    let error = remaining_handshake_timeout(deadline, deadline).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    let error =
        remaining_handshake_timeout(deadline, deadline + Duration::from_secs(1)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
}

/// A terminal starts existing when some client spawns it, and no redraw,
/// event or snapshot edge says so. Without this announcement a connected
/// view cannot learn that another client - the CLI - created a terminal.
#[test]
fn spawning_announces_the_terminal_to_observers_but_never_to_its_creator() {
    use crate::model::{BootId, HostIncarnation, HostSessionId, TerminalContinuity};

    let directory = tempfile::tempdir().unwrap();
    let recipe = crate::model::LaunchRecipe::shell(directory.path().to_owned()).unwrap();
    let session = crate::model::TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: crate::model::TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let terminal_id = session.id;
    let host = Arc::new(crate::host::state::HostLock::new(
        super::super::state::HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("announce-session"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        }),
    ));
    let (creator, observer, unsubscribed) = {
        let mut state = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let creator = state.register_client(1);
        let observer = state.register_client(2);
        let unsubscribed = state.register_client(3);
        state.watch_terminals(1);
        state.watch_terminals(2);
        (creator, observer, unsubscribed)
    };

    let (response, _, _) = process_request(
        &host,
        1,
        ClientRequest::Spawn {
            session,
            options: crate::terminal_ipc::TerminalSpawnOptions::default(),
        },
    )
    .unwrap();
    assert!(matches!(response, ServerResponse::Spawned { .. }));

    let announced = |delivery: &Arc<DeliveryQueue>| {
        delivery.close_after_drain();
        std::iter::from_fn(|| delivery.pop())
            .filter_map(|queued| match queued.into_message() {
                ServerMessage::TerminalCreated { terminal } => Some(terminal),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let observed = announced(&observer);
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].session.id, terminal_id);
    assert_eq!(
        observed[0].session.launch.working_directory,
        directory.path()
    );
    // The recipient is not attached, so it is owed the proof it needs to
    // attach rather than a claim that it already has.
    assert!(!observed[0].attached);
    assert!(matches!(
        observed[0].session.continuity,
        TerminalContinuity::DetachedSameBoot { .. }
    ));
    assert!(
        announced(&creator).is_empty(),
        "a spawning client already holds the descriptor its own spawn returned"
    );
    assert!(
        announced(&unsubscribed).is_empty(),
        "a client that never asked for inventory edges must not receive one"
    );

    // The terminal worker's wake callback takes the host lock, so joining
    // it while holding that lock would deadlock the shutdown.
    let handle = host
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .handle(1, terminal_id)
        .unwrap();
    handle.shutdown().unwrap();
}

#[test]
fn transfer_requests_refuse_invalid_membership_without_acknowledging_or_mutating_it() {
    use crate::{
        model::{
            BootId, BrowserId, BrowserSession, CardId, CardKind, ChannelId, HostIncarnation,
            HostSessionId,
        },
        workspace_model::{
            ModelEdit,
            views::{Change, Pane, Scope},
        },
    };
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().join("project");
    let host = Arc::new(crate::host::state::HostLock::new(
        super::super::state::HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("transfer-session"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        }),
    ));
    {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.install_model(
            super::super::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        );
        state.register_client(1);
    }
    let edit = |edit| process_request(&host, 1, ClientRequest::EditWorkspaceModel { edit });
    std::fs::create_dir(&repository).unwrap();
    edit(ModelEdit::OpenProject {
        repository: repository.clone(),
        name: "project".into(),
        kind: Default::default(),
    })
    .unwrap();
    let source = ChannelId::new();
    let destination = ChannelId::new();
    // Another project's channel is a valid destination for a page (#6630);
    // the registry's tests cover what stays in its project.
    for (id, repository) in [(source, repository.clone()), (destination, repository)] {
        edit(ModelEdit::CreateChannel {
            id,
            repository,
            title: "channel".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
    }
    let pane = Pane {
        id: CardId::new(),
        title: "browser".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: "https://example.com".parse().unwrap(),
            history: vec![],
            history_index: 0,
            scroll_x: 0.,
            scroll_y: 0.,
            fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
        }),
    };
    edit(ModelEdit::SeedView {
        scope: Scope::Channel(source),
        panes: vec![pane.clone()],
        closed: vec![],
    })
    .unwrap();
    let before = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .read_model()
        .unwrap();
    let revision = before
        .views
        .iter()
        .find(|view| view.scope == Scope::Channel(source))
        .unwrap()
        .revision;
    for (scope, id, to) in [
        (Scope::Channel(ChannelId::new()), pane.id, destination),
        (Scope::Channel(source), pane.id, ChannelId::new()),
        (Scope::Channel(source), CardId::new(), destination),
        (Scope::Channel(source), CardId::new(), source),
    ] {
        let error = edit(ModelEdit::ChangeView {
            scope,
            expected_revision: revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Transfer {
                id,
                destination: Scope::Channel(to),
                before: None,
            },
        })
        .unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
        assert!(!error.retryable);
        assert_eq!(
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .read_model()
                .unwrap(),
            before
        );
    }
    let valid = ModelEdit::ChangeView {
        scope: Scope::Channel(source),
        expected_revision: revision,
        operation: uuid::Uuid::new_v4(),
        change: Change::Transfer {
            id: pane.id,
            destination: Scope::Channel(destination),
            before: None,
        },
    };
    let moved = edit(valid.clone()).unwrap().0;
    let ServerResponse::WorkspaceModel { model: moved } = moved else {
        panic!("transfer must return its committed model")
    };
    let replayed = edit(valid).unwrap().0;
    let ServerResponse::WorkspaceModel { model: replayed } = replayed else {
        panic!("replay must return its committed model")
    };
    assert_eq!(
        moved, replayed,
        "successful replay must bypass the now-empty source pane check"
    );
}

#[test]
fn stale_pane_source_updates_return_retryable_conflict_without_partial_success() {
    use crate::{
        model::{
            BootId, BrowserId, BrowserSession, CardId, CardKind, ChannelId, HostIncarnation,
            HostSessionId,
        },
        workspace_model::{
            ModelEdit,
            views::{Change, Pane, Scope},
        },
    };
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().join("project");
    std::fs::create_dir(&repository).unwrap();
    let host = Arc::new(crate::host::state::HostLock::new(
        super::super::state::HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("source-update"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        }),
    ));
    {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.install_model(
            super::super::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        );
        state.register_client(1);
    }
    let edit = |edit| process_request(&host, 1, ClientRequest::EditWorkspaceModel { edit });
    edit(ModelEdit::OpenProject {
        repository: repository.clone(),
        name: "project".into(),
        kind: Default::default(),
    })
    .unwrap();
    let channel = ChannelId::new();
    edit(ModelEdit::CreateChannel {
        id: channel,
        repository,
        title: "channel".into(),
        title_source: Default::default(),
        checkout: None,
    })
    .unwrap();
    let original = Pane {
        id: CardId::new(),
        title: "browser".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: "https://example.com".parse().unwrap(),
            history: vec![],
            history_index: 0,
            scroll_x: 0.,
            scroll_y: 0.,
            fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
        }),
    };
    edit(ModelEdit::SeedView {
        scope: Scope::Channel(channel),
        panes: vec![original.clone()],
        closed: vec![],
    })
    .unwrap();
    let read = || {
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .read_model()
            .unwrap()
    };
    let revision = |model: &crate::workspace_model::WorkspaceModel| {
        model
            .views
            .iter()
            .find(|view| view.scope == Scope::Channel(channel))
            .unwrap()
            .revision
    };
    let mut current = original.clone();
    if let CardKind::Browser(browser) = &mut current.kind {
        browser.current_url = "https://example.com/newer".parse().unwrap();
    }
    edit(ModelEdit::ChangeView {
        scope: Scope::Channel(channel),
        expected_revision: revision(&read()),
        operation: uuid::Uuid::new_v4(),
        change: Change::Update {
            before: original.clone(),
            pane: current,
        },
    })
    .unwrap();
    let mut stale = original.clone();
    stale.title = "must not partly commit".into();
    stale.scope = Some(directory.path().join("stale"));
    let before = read();
    let error = edit(ModelEdit::ChangeView {
        scope: Scope::Channel(channel),
        expected_revision: revision(&before),
        operation: uuid::Uuid::new_v4(),
        change: Change::Update {
            before: original,
            pane: stale,
        },
    })
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::ViewConflict);
    assert!(error.retryable);
    assert_eq!(read(), before);
}

/// Current windows receive an atomic subscription snapshot and canonical
/// delta edges. An originator that also watches gets only its correlated
/// reply; a read-only client receives no unsolicited model notification.
#[test]
fn editing_the_model_announces_to_watchers_but_never_to_its_originator() {
    use crate::{
        model::{
            BootId, BrowserId, BrowserRestoreFidelity, BrowserSession, CardId, CardKind,
            HostIncarnation, HostSessionId,
        },
        workspace_model::{
            ModelEdit,
            delta::{EditEffects, EditReceipt},
            views::{Change, Pane, Scope},
        },
    };

    struct ModelSocket {
        stream: UnixStream,
        codec: FrameCodec,
        proof: HostSessionProof,
        next_request: u64,
        server: Option<thread::JoinHandle<()>>,
    }

    impl ModelSocket {
        fn connect(host: &SharedHost, id: ClientId) -> Self {
            let proof = current_proof(host);
            let (stream, peer) = UnixStream::pair().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let host = Arc::clone(host);
            let server = thread::spawn(move || serve(peer, id, host));
            let mut socket = Self {
                stream,
                codec: FrameCodec::new(MAX_FRAME_BYTES),
                proof: proof.clone(),
                next_request: 1,
                server: Some(server),
            };
            assert!(matches!(
                socket.request(ClientRequest::Connect {
                    expected_host: Some(proof.clone()),
                    resume: Vec::new(),
                }),
                ServerResponse::Connected { proof: connected, .. } if connected == proof
            ));
            socket
        }

        fn read(&mut self) -> ServerEnvelope {
            let envelope = self
                .codec
                .read::<ServerEnvelope>(&mut self.stream)
                .unwrap()
                .expect("the fixture connection must remain open");
            assert_eq!(envelope.version, PROTOCOL_VERSION);
            assert_eq!(envelope.proof, self.proof);
            envelope
        }

        fn request(&mut self, request: ClientRequest) -> ServerResponse {
            let request_id = self.next_request;
            self.next_request += 1;
            self.codec
                .write(
                    &mut self.stream,
                    &ClientEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: Some(self.proof.clone()),
                        request,
                    },
                )
                .unwrap();
            let envelope = self.read();
            assert_eq!(
                envelope.request_id,
                Some(request_id),
                "an originator or unsubscribed reader must not receive an unsolicited edge"
            );
            match envelope.message {
                ServerMessage::Response { response } => response,
                message => panic!("expected a correlated response, got {message:?}"),
            }
        }

        fn apply(&mut self, edit: ModelEdit) -> EditReceipt {
            match self.request(ClientRequest::ApplyWorkspaceEdit { edit }) {
                ServerResponse::WorkspaceEdit(receipt) => receipt,
                response => panic!("expected a delta receipt, got {response:?}"),
            }
        }

        fn edge(&mut self) -> (u64, ModelEdit, EditEffects) {
            let envelope = self.read();
            assert_eq!(envelope.request_id, None);
            match envelope.message {
                ServerMessage::WorkspaceModelEdited {
                    sequence,
                    edit,
                    effects,
                } => (sequence, edit, effects),
                message => panic!("expected an unsolicited delta edge, got {message:?}"),
            }
        }
    }

    impl Drop for ModelSocket {
        fn drop(&mut self) {
            let _ = self.stream.shutdown(Shutdown::Both);
            if let Some(server) = self.server.take() {
                server.join().unwrap();
            }
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let mut state = super::super::state::HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("model-session"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    });
    state.install_model(
        super::super::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
    );
    let host = Arc::new(crate::host::state::HostLock::new(state));
    let mut editor = ModelSocket::connect(&host, 1);
    let mut watcher = ModelSocket::connect(&host, 2);
    let mut unsubscribed = ModelSocket::connect(&host, 3);
    let mut peer = ModelSocket::connect(&host, 4);
    // The editor also watches, so origin exclusion is independent of
    // subscription. Each watcher starts from the same atomic snapshot.
    let mut identity = None;
    for window in [&mut editor, &mut watcher, &mut peer] {
        let ServerResponse::WorkspaceSnapshot { model, closed } =
            window.request(ClientRequest::WatchWorkspaceModel)
        else {
            panic!("subscribing must answer with the model and closed identities");
        };
        assert_eq!(model.sequence, 0);
        assert!(closed.is_empty());
        assert_eq!(*identity.get_or_insert(model.identity), model.identity);
    }

    let repository = directory.path().join("repo");
    std::fs::create_dir(&repository).unwrap();
    let repository = repository.canonicalize().unwrap();
    let open = ModelEdit::OpenProject {
        kind: Default::default(),
        repository: repository.clone(),
        name: "repo".into(),
    };
    // The explicit legacy edit retains its full reply while current writes
    // use delta receipts. Both routes publish the same canonical edge shape.
    let ServerResponse::WorkspaceModel { model: opened } =
        editor.request(ClientRequest::EditWorkspaceModel { edit: open.clone() })
    else {
        panic!("the legacy edit must retain its full-model response");
    };
    let channel = crate::model::ChannelId::new();
    let create = ModelEdit::CreateChannel {
        title_source: Default::default(),
        id: channel,
        repository,
        title: "shared".into(),
        checkout: None,
    };
    let created = editor.apply(create.clone());
    assert_eq!(created.identity, identity.unwrap());
    assert_eq!(created.effects.channels.len(), 1);
    assert_eq!(created.effects.channels[0].id, channel);
    assert_ne!(
        created.effects.channels[0].ordinal,
        crate::workspace_model::PENDING_ORDINAL
    );

    let scope = Scope::Channel(channel);
    assert_eq!(created.effects.views.len(), 1);
    assert_eq!(created.effects.views[0].scope, scope);
    assert_eq!(created.effects.views[0].before, None);
    let empty_revision = created.effects.views[0].after.unwrap();
    let pane = Pane {
        id: CardId::new(),
        title: "Fixture browser".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: "https://example.com".parse().unwrap(),
            history: Vec::new(),
            history_index: 0,
            scroll_x: 0.,
            scroll_y: 0.,
            fidelity: BrowserRestoreFidelity::UrlOnly,
        }),
    };
    let seed = ModelEdit::SeedView {
        scope: scope.clone(),
        panes: vec![pane.clone()],
        closed: Vec::new(),
    };
    let seeded = editor.apply(seed.clone());
    assert_eq!(seeded.effects.views.len(), 1);
    assert_eq!(seeded.effects.views[0].scope, scope);
    assert_eq!(seeded.effects.views[0].before, Some(empty_revision));
    let revision = seeded.effects.views[0].after.unwrap();
    let remove = ModelEdit::ChangeView {
        scope: scope.clone(),
        expected_revision: revision,
        operation: uuid::Uuid::new_v4(),
        change: Change::Remove { id: pane.id },
    };
    let removed = editor.apply(remove.clone());
    assert_eq!(removed.effects.views.len(), 1);
    assert_eq!(removed.effects.views[0].scope, scope);
    assert_eq!(removed.effects.views[0].before, Some(revision));
    assert!(removed.effects.views[0].after.unwrap() > revision);
    assert_eq!(removed.effects.closed, [pane.id]);

    let observed = (0..4).map(|_| watcher.edge()).collect::<Vec<_>>();
    assert_eq!(observed, (0..4).map(|_| peer.edge()).collect::<Vec<_>>());
    assert_eq!(observed[0].0, opened.sequence);
    assert_eq!(observed[0].1, open);
    assert_eq!(observed[0].2.projects, opened.projects);
    for ((sequence, edit, effects), (expected_edit, receipt)) in
        observed[1..]
            .iter()
            .zip([(create, created), (seed, seeded), (remove, removed)])
    {
        assert_eq!(*sequence, receipt.sequence);
        assert_eq!(edit, &expected_edit);
        assert_eq!(effects, &receipt.effects);
    }
    assert!(observed.windows(2).all(|pair| pair[0].0 < pair[1].0));

    // These correlated reads are ordered after every publication above.
    // An unwanted origin/read-only echo would precede the response and fail
    // ModelSocket::request instead of being silently discarded by a client.
    for client in [&mut editor, &mut unsubscribed] {
        let ServerResponse::WorkspaceModel { model } =
            client.request(ClientRequest::ReadWorkspaceModel)
        else {
            panic!("an explicit model read must retain its full response");
        };
        let view = model.views.iter().find(|view| view.scope == scope).unwrap();
        assert!(view.panes.is_empty());
        assert_eq!(view.retired, [pane.id]);
    }
}

pub(in crate::host) fn with_resident_census_client(
    host: &SharedHost,
    exercise: impl FnOnce(&mut crate::control::ControlClient),
) {
    thread::scope(|scope| {
        let (stream, peer) = UnixStream::pair().unwrap();
        let host = Arc::clone(host);
        scope.spawn(move || serve(peer, 2, host));
        let mut client = crate::control::ControlClient::from_stream(stream).unwrap();
        exercise(&mut client);
    });
}

pub(in crate::host) fn terminal_with_transcript(
    launch: crate::model::LaunchRecipe,
    path: PathBuf,
) -> crate::model::TerminalSession {
    crate::model::TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: launch.clone(),
        transcript_path: Some(path),
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    }
}

/// An inherited transcript is named for an earlier terminal. The resident
/// census must report its exact path while the new writer is still reserved.
#[test]
fn the_resident_census_names_the_inherited_transcript_during_spawn() {
    use super::super::state::AFTER_SPAWN_RESERVATION;

    let directory = tempfile::tempdir().unwrap();
    let (_, host) = panic_test_host("resident-census");
    host.lock().unwrap().register_client(1);

    // A root that waits for hangup and starts no other jobs.
    let recipe = crate::model::LaunchRecipe {
        program: "/bin/sleep".into(),
        arguments: vec!["600".into()],
        working_directory: directory.path().to_owned(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let inherited = directory.path().join("predecessor.log");
    let returned = terminal_with_transcript(recipe.clone(), inherited.clone());
    let reserved_host = Arc::clone(&host);
    let terminal_id = returned.id;
    let reserved_path = inherited.clone();
    AFTER_SPAWN_RESERVATION.with(|slot| {
        slot.replace(Some(Box::new(move || {
            with_resident_census_client(&reserved_host, |client| {
                assert!(client.list().unwrap().is_empty());
                let resident = client.resident_terminals().unwrap();
                assert_eq!(resident.terminals, [terminal_id]);
                assert_eq!(resident.transcripts, [reserved_path]);
            });
        })));
    });
    let spawn = |session| {
        process_request(
            &host,
            1,
            ClientRequest::Spawn {
                session,
                options: Default::default(),
            },
        )
    };
    let (response, _, _) = spawn(returned.clone()).unwrap();
    assert!(matches!(response, ServerResponse::Spawned { .. }));
    let terminal = host.lock().unwrap().handle(1, returned.id).unwrap();
    assert!(AFTER_SPAWN_RESERVATION.with(|slot| slot.take().is_none()));

    with_resident_census_client(&host, |client| {
        let resident = client.resident_terminals().unwrap();
        assert_eq!(resident.terminals, [returned.id]);
        assert_eq!(resident.transcripts, std::slice::from_ref(&inherited));

        let failed = terminal_with_transcript(
            crate::model::LaunchRecipe {
                program: directory
                    .path()
                    .join("missing-executable")
                    .to_str()
                    .unwrap()
                    .to_owned(),
                ..recipe
            },
            directory.path().join("failed.log"),
        );
        assert_eq!(
            spawn(failed).unwrap_err().code,
            ProtocolErrorCode::TerminalUnavailable
        );
        assert_eq!(client.resident_terminals().unwrap(), resident);
    });
    assert_eq!(terminal.shutdown(), Ok(()), "shutdown must confirm cleanup");
}

#[test]
fn paging_rejects_an_ownership_move_behind_the_cursor() {
    use super::super::state::inventory::next_page;
    use crate::{
        model::LaunchRecipe,
        terminal::{RenderStreamFixture, TerminalEvent},
    };

    let (_, host) = panic_test_host("changed-list");
    let mut ids = [TerminalId::new(), TerminalId::new()];
    ids.sort();
    let [low, high] = ids;
    let recipe = LaunchRecipe::shell("/".into()).unwrap();
    let terminals = ids.map(|_| RenderStreamFixture::new(|_| {}));
    {
        let mut state = host.lock().unwrap();
        state.register_client(1);
        for (id, terminal) in ids.into_iter().zip(&terminals) {
            state.reserve_spawn(id).unwrap();
            let mut source = TerminalDescriptor::relaunchable(id, recipe.clone(), None).session;
            source.resume_hint = (id == high).then(|| "conversation".into());
            state
                .finish_spawn(1, source, terminal.handle.clone(), false)
                .unwrap();
        }
    }
    let (page, complete) = next_page(&host, 1, None, 1).unwrap();
    assert!(!complete);
    assert_eq!(page[0].session.id, low);
    assert!(page[0].session.resume_hint.is_none());

    let host_ref = Arc::downgrade(&host);
    for (id, hint) in [(low, Some("conversation".into())), (high, None)] {
        super::super::state::record_event(&host_ref, id, TerminalEvent::ResumeHintChanged(hint));
    }
    let refusal = next_page(&host, 1, Some(low), 1).unwrap_err();
    assert_eq!(
        refusal.message,
        crate::terminal_ipc::TERMINAL_INVENTORY_CHANGED
    );
    assert!(refusal.retryable);
    let (page, complete) = next_page(&host, 1, None, 1).unwrap();
    assert!(!complete);
    assert_eq!(page[0].session.resume_hint.as_deref(), Some("conversation"));
    let (page, complete) = next_page(&host, 1, Some(low), 1).unwrap();
    assert!(complete);
    assert_eq!(page[0].session.id, high);
    assert!(page[0].session.resume_hint.is_none());
}

#[test]
fn listing_pages_the_inventory_and_refuses_a_whole_reply_that_cannot_fit() {
    use super::super::state::inventory::next_page;
    use crate::model::{BootId, HostIncarnation, HostSessionId, TerminalContinuity};

    let directory = tempfile::tempdir().unwrap();
    let host = Arc::new(crate::host::state::HostLock::new(
        super::super::state::HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("list-pages-session"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        }),
    ));
    host.lock().unwrap().register_client(1);
    for _ in 0..3 {
        let recipe = crate::model::LaunchRecipe::shell(directory.path().to_owned()).unwrap();
        let session = crate::model::TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        };
        let (response, _, _) = process_request(
            &host,
            1,
            ClientRequest::Spawn {
                session,
                options: crate::terminal_ipc::TerminalSpawnOptions::default(),
            },
        )
        .unwrap();
        assert!(matches!(response, ServerResponse::Spawned { .. }));
    }
    let whole = host.lock().unwrap().list(1);
    let ids = |terminals: &[TerminalDescriptor]| {
        terminals
            .iter()
            .map(|terminal| terminal.session.id)
            .collect::<Vec<_>>()
    };
    let mut sorted = ids(&whole);
    sorted.sort();
    assert_eq!(ids(&whole), sorted, "the inventory lists in identity order");

    // The reply the client sees at the default budget is one complete page.
    // The shells keep writing, so compare identities: their activity moves
    // between reads.
    let (response, _, _) =
        process_request(&host, 1, ClientRequest::ListPage { after: None }).unwrap();
    let ServerResponse::ListedPage {
        terminals,
        complete,
    } = response
    else {
        panic!("ListPage answers with a page");
    };
    assert_eq!((ids(&terminals), complete), (ids(&whole), true));

    // At a budget one descriptor fills, every page holds exactly one, and
    // following each page's last identity reads the rest.
    let budget = whole
        .iter()
        .map(|terminal| postcard::experimental::serialized_size(terminal).unwrap())
        .max()
        .unwrap();
    let mut pages = Vec::new();
    let mut after = None;
    loop {
        let (page, complete) = next_page(&host, 1, after, budget).unwrap();
        after = page.last().map(|terminal| terminal.session.id);
        pages.push(page);
        if complete {
            break;
        }
    }
    assert_eq!(pages.iter().map(Vec::len).collect::<Vec<_>>(), [1, 1, 1]);
    assert_eq!(ids(&pages.concat()), ids(&whole));
    // A descriptor larger than the budget still has a page of its own.
    let (page, complete) = next_page(&host, 1, None, 1).unwrap();
    assert_eq!((ids(&page), complete), (vec![whole[0].session.id], false));
    // A cursor other than the one the daemon just returned cannot continue.
    let last = whole.last().map(|terminal| terminal.session.id);
    assert!(next_page(&host, 1, last, budget).is_err());

    // An older CLI still gets the whole inventory in one reply while it fits,
    // and a refusal it can read once it would not.
    let size = postcard::experimental::serialized_size(&ServerResponse::Listed {
        terminals: whole.clone(),
    })
    .unwrap();
    assert_eq!(
        listed_in_one_reply(whole.clone(), size).unwrap(),
        ServerResponse::Listed {
            terminals: whole.clone(),
        }
    );
    let refusal = listed_in_one_reply(whole.clone(), size - 1).unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::InvalidRequest);
    assert!(refusal.message.contains("too large to list in one reply"));

    for terminal in &whole {
        let handle = host
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .handle(1, terminal.session.id)
            .unwrap();
        handle.shutdown().unwrap();
    }
}

#[test]
fn oversized_terminal_inventory_lists_through_the_connection_writer() {
    use crate::{control::ControlClient, model::LaunchRecipe, terminal::RenderStreamFixture};

    let (_, host) = panic_test_host("wire-list-pages");
    // Each launch fits in a page. Together the descriptors exceed even the
    // wire frame limit, as a large set of terminals with environment maps can.
    let recipe = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: "/".into(),
        environment: (0..8)
            .map(|index| (format!("FIXTURE_VALUE_{index}"), "x".repeat(120 * 1024)))
            .collect(),
        unset_environment: Default::default(),
    };
    let mut ids = Vec::new();
    let _terminals = {
        let mut state = host.lock().unwrap();
        state.register_client(1);
        (0..9)
            .map(|_| {
                let id = TerminalId::new();
                let terminal = RenderStreamFixture::new(|_| {});
                state.reserve_spawn(id).unwrap();
                state
                    .finish_spawn(
                        1,
                        TerminalDescriptor::relaunchable(id, recipe.clone(), None).session,
                        terminal.handle.clone(),
                        false,
                    )
                    .unwrap();
                ids.push(id);
                terminal
            })
            .collect::<Vec<_>>()
    };
    ids.sort_unstable();

    thread::scope(|scope| {
        let (stream, peer) = UnixStream::pair().unwrap();
        scope.spawn(move || serve_fixture_user(peer, 2, host));
        let mut client = ControlClient::from_stream(stream).unwrap();
        let refusal = client.fixture_request(ClientRequest::List).unwrap_err();
        assert!(matches!(
            refusal,
            crate::control::ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message,
                retryable: false,
            } if message.contains("too large to list in one reply")
        ));
        let listed = client.list().unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|terminal| terminal.session.id)
                .collect::<Vec<_>>(),
            ids
        );
        assert!(
            listed
                .iter()
                .all(|terminal| terminal.session.launch == recipe)
        );
    });
}

#[test]
fn capability_hello_answers_only_clients_that_offered_capabilities() {
    use crate::terminal_ipc::{capabilities::Capability, write_frame};

    let (proof, host) = panic_test_host("capability-hello");
    let device_id = "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap();
    host.set_device_id(Some(device_id));
    for offer in [
        None,
        Some(Capabilities::default()),
        Some(Capabilities::supported()),
    ] {
        let (mut client, daemon) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
        let host = Arc::clone(&host);
        let server = thread::spawn(move || serve(daemon, 1, host));
        let connect = ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 1,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: Some(proof.clone()),
                resume: Vec::new(),
            },
        };
        match offer {
            Some(offer) => write_frame(&mut client, &offer.with_frame(connect)).unwrap(),
            None => write_frame(&mut client, &connect).unwrap(),
        }
        let hello = read_hello::<ServerEnvelope>(&mut client, MAX_FRAME_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(hello.envelope.request_id, Some(1));
        assert_eq!(
            hello.device_id,
            offer
                .filter(|offer| offer.contains(Capability::DeviceIdentity))
                .map(|_| device_id)
        );
        assert!(matches!(
            hello.envelope.message,
            ServerMessage::Response {
                response: ServerResponse::Connected { proof: connected, .. },
            } if connected == proof
        ));
        assert_eq!(
            hello
                .capabilities
                .unwrap()
                .map(|names| names.contains(Capability::WorkspaceSequence)),
            offer.map(|names| names.contains(Capability::WorkspaceSequence)),
        );
        drop(client);
        server.join().unwrap();
    }
}

/// A client in the range gets its answers in its own number, to a request made
/// by name as to any other, and keeps to the number it began with.
#[test]
fn every_protocol_in_the_range_is_answered_in_its_own_number() {
    use crate::terminal_ipc::{
        OLDEST_PROTOCOL,
        named::{Frame, NamedEnvelope, Operation, WorkspaceSequence, WorkspaceSequenceReply},
        read_frame, write_frame,
    };

    let (proof, host) = panic_test_host("protocol-range");
    let directory = crate::fixture_tempdir().unwrap();
    host.lock().unwrap().install_model(
        super::super::model::Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
    );
    for protocol in (OLDEST_PROTOCOL..=PROTOCOL_VERSION)
        .filter(|&protocol| crate::terminal_ipc::speaks_protocol(protocol))
    {
        let (mut client, daemon) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
        let shared = Arc::clone(&host);
        let server = thread::spawn(move || serve_fixture_user(daemon, 1, shared));
        let ask = |request_id, request| ClientEnvelope {
            version: protocol,
            request_id,
            proof: Some(proof.clone()),
            request,
        };
        let connect = ask(
            1,
            ClientRequest::Connect {
                expected_host: Some(proof.clone()),
                resume: Vec::new(),
            },
        );
        write_frame(&mut client, &Capabilities::supported().with_frame(connect)).unwrap();
        let hello = read_hello::<ServerEnvelope>(&mut client, MAX_FRAME_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(hello.envelope.version, protocol);
        let capability = WorkspaceSequence::CAPABILITY;
        assert!(
            hello
                .capabilities
                .unwrap()
                .is_some_and(|names| names.contains(capability))
        );

        write_frame(&mut client, &ask(2, ClientRequest::List)).unwrap();
        let listed: ServerEnvelope = read_frame(&mut client).unwrap().unwrap();
        assert_eq!((listed.version, listed.request_id), (protocol, Some(2)));

        let named = |version, request_id| {
            NamedEnvelope::new(
                version,
                request_id,
                proof.clone(),
                capability,
                WorkspaceSequence,
            )
            .unwrap()
        };
        write_frame(&mut client, &named(protocol, 3).wire()).unwrap();
        let Frame::Named(reply) = FrameCodec::new(MAX_FRAME_BYTES)
            .read_decoding(&mut client, Frame::<ServerEnvelope>::decode)
            .unwrap()
            .unwrap()
        else {
            panic!("a request made by name is answered by name")
        };
        assert_eq!((reply.version, reply.request_id), (protocol, 3));
        reply.decode_payload::<WorkspaceSequenceReply>().unwrap();

        write_frame(&mut client, &named(protocol + 1, 4).wire()).unwrap();
        let refused: ServerEnvelope = read_frame(&mut client).unwrap().unwrap();
        assert_eq!((refused.version, refused.request_id), (protocol, Some(4)));
        assert!(matches!(
            refused.message,
            ServerMessage::Error(error) if error.code == ProtocolErrorCode::UnsupportedVersion
        ));
        drop(client);
        server.join().unwrap();
    }
}

/// A client newer than this daemon learns the daemon's protocol from the
/// refusal, and is served once it greets again in that one.
#[test]
fn a_newer_client_is_served_after_it_greets_again_in_this_protocol() {
    use crate::terminal_ipc::{read_frame, write_frame};

    let (proof, host) = panic_test_host("greeted-again");
    let directory = crate::fixture_tempdir().unwrap();
    host.lock().unwrap().install_model(
        super::super::model::Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
    );
    let (mut client, daemon) = UnixStream::pair().unwrap();
    client.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
    let server = thread::spawn(move || serve_fixture_user(daemon, 1, host));
    let greet = |version| {
        Capabilities::supported().with_frame(ClientEnvelope {
            version,
            request_id: 1,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: Some(proof.clone()),
                resume: Vec::new(),
            },
        })
    };
    write_frame(&mut client, &greet(PROTOCOL_VERSION + 1)).unwrap();
    let refused: ServerEnvelope = read_frame(&mut client).unwrap().unwrap();
    assert_eq!(
        (refused.version, refused.request_id),
        (PROTOCOL_VERSION, Some(1))
    );
    assert!(matches!(
        refused.message,
        ServerMessage::Error(error) if error.code == ProtocolErrorCode::UnsupportedVersion
    ));

    write_frame(&mut client, &greet(PROTOCOL_VERSION)).unwrap();
    let hello = read_hello::<ServerEnvelope>(&mut client, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert!(matches!(
        hello.envelope.message,
        ServerMessage::Response {
            response: ServerResponse::Connected { .. }
        }
    ));
    let list = ClientEnvelope {
        version: PROTOCOL_VERSION,
        request_id: 2,
        proof: Some(proof.clone()),
        request: ClientRequest::List,
    };
    write_frame(&mut client, &list).unwrap();
    let listed: ServerEnvelope = read_frame(&mut client).unwrap().unwrap();
    assert_eq!(
        (listed.version, listed.request_id),
        (PROTOCOL_VERSION, Some(2))
    );
    drop(client);
    server.join().unwrap();
}

/// A view that resumes its terminal with its hello hears what it goes on with,
/// and nothing the daemon wouldn't do for it.
#[test]
fn a_resuming_hello_is_answered_what_a_view_goes_on_with() {
    use crate::terminal_ipc::{capabilities::Capability, write_frame};

    let (_, host) = panic_test_host("resuming-hello");
    let device_id = "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap();
    host.set_device_id(Some(device_id));
    let leaving = Capabilities::only(Capability::DaemonLeaving);
    let identity = Capabilities::only(Capability::DeviceIdentity);
    for (offer, expected) in [
        (None, None),
        (Some(Capabilities::default()), Some(Capabilities::default())),
        (Some(leaving), Some(leaving)),
        (Some(identity), Some(identity)),
        (
            Some(Capabilities::supported()),
            Some(
                identity
                    .with(Capability::DaemonLeaving)
                    .with(Capability::TerminalTyping),
            ),
        ),
    ] {
        let (mut client, daemon) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
        let host = Arc::clone(&host);
        let server = thread::spawn(move || serve(daemon, 1, host));
        let connect = ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 1,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: None,
                resume: vec![ResumeCursor {
                    terminal_id: TerminalId::new(),
                    generation: 0,
                    event_sequence: 0,
                }],
            },
        };
        match offer {
            Some(offer) => write_frame(&mut client, &offer.with_frame(connect)).unwrap(),
            None => write_frame(&mut client, &connect).unwrap(),
        }
        let hello = read_hello::<ServerEnvelope>(&mut client, MAX_FRAME_BYTES)
            .unwrap()
            .unwrap();
        assert!(matches!(
            hello.envelope.message,
            ServerMessage::Response {
                response: ServerResponse::Connected { .. },
            }
        ));
        assert_eq!(hello.capabilities.unwrap(), expected);
        assert_eq!(
            hello.device_id,
            expected
                .filter(|answer| answer.contains(Capability::DeviceIdentity))
                .map(|_| device_id)
        );
        drop(client);
        server.join().unwrap();
    }
}

#[test]
fn device_identity_hello_refuses_a_different_device_before_resuming() {
    use crate::terminal_ipc::{capabilities::Capability, write_frame};

    let (_, host) = panic_test_host("device-identity-hello");
    let device_id = "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap();
    host.set_device_id(Some(device_id));
    // A nonempty resume needs the shared gate. The refusal must come first.
    let gate = control_gate(&host);
    let exclusive = gate.exclusive();
    let (mut client, daemon) = UnixStream::pair().unwrap();
    client.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
    let server = thread::spawn(move || serve(daemon, 1, host));
    let offer = Capabilities::only(Capability::DeviceIdentity);
    let connect = ClientEnvelope {
        version: PROTOCOL_VERSION,
        request_id: 1,
        proof: None,
        request: ClientRequest::Connect {
            expected_host: None,
            resume: vec![ResumeCursor {
                terminal_id: TerminalId::new(),
                generation: 0,
                event_sequence: 0,
            }],
        },
    };
    let other = "6affbec6-604a-4dab-a8fe-ec78ba8ab341".parse().unwrap();
    write_frame(&mut client, &offer.with_device_id(connect, Some(other))).unwrap();
    let reply = read_hello::<ServerEnvelope>(&mut client, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(reply.envelope.request_id, Some(1));
    assert!(matches!(
        reply.envelope.message,
        ServerMessage::Error(error)
            if error.code == ProtocolErrorCode::PermissionDenied
                && error.message.contains(&device_id.to_string())
                && error.message.contains(&other.to_string())
    ));
    drop(exclusive);
    drop(client);
    server.join().unwrap();
}

#[test]
fn named_project_reopen_checks_the_registry_close_at_publication() {
    use crate::{
        control::ControlClient,
        workspace_model::{ModelEdit, ProjectCloseObservation},
    };

    let (_, host) = panic_test_host("named-observed-project");
    let directory = crate::fixture_tempdir().unwrap();
    host.lock().unwrap().install_model(
        super::super::model::Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
    );
    let repository = directory.path().canonicalize().unwrap().join("project");
    let (stream, peer) = UnixStream::pair().unwrap();
    let daemon = thread::spawn(move || serve_fixture_user(peer, 1, host));
    let mut client = ControlClient::from_stream(stream).unwrap();
    let kind = crate::model::ProjectKind::Folder;
    let open = ModelEdit::OpenProject {
        repository: repository.clone(),
        name: "Before close".into(),
        kind,
    };
    let close = ModelEdit::CloseProject {
        repository: repository.clone(),
    };
    client.apply_workspace_edit(open).unwrap();
    let closed = client.apply_workspace_edit(close.clone()).unwrap();
    let observation = ProjectCloseObservation {
        registry: closed.identity,
        through: closed.sequence,
    };
    let receipt = client
        .reopen_observed_project(repository.clone(), "Reopened".into(), kind, observation)
        .unwrap();
    assert_eq!(receipt.effects.projects[0].name, "Reopened");
    assert!(receipt.sequence > observation.through);
    let closed_again = client.apply_workspace_edit(close).unwrap();
    let error = client
        .reopen_observed_project(repository, "Stale picker".into(), kind, observation)
        .unwrap_err();
    assert!(matches!(
        error,
        crate::control::ControlError::Remote {
            code: ProtocolErrorCode::InvalidRequest,
            retryable: false,
            ..
        }
    ));
    assert_eq!(
        client.read_workspace_sequence().unwrap(),
        Some((closed_again.identity, closed_again.sequence))
    );
    drop(client);
    daemon.join().unwrap();
}

/// Windows that hold the same panes outside any channel ask at once, each with
/// an identity of its own, and all get the one channel.
#[test]
fn windows_asking_for_a_checkouts_channel_get_the_same_one() {
    use crate::{
        control::ControlClient,
        model::{ChannelId, ChannelTitleSource},
        terminal_ipc::named::CheckoutChannel,
        workspace_model::ModelEdit,
    };

    let (_, host) = panic_test_host("named-checkout-channel");
    let directory = crate::fixture_tempdir().unwrap();
    host.lock().unwrap().install_model(
        super::super::model::Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
    );
    let repository = directory.path().canonicalize().unwrap().join("project");
    let mut daemons = Vec::new();
    let mut connect = |id| {
        let (stream, peer) = UnixStream::pair().unwrap();
        let host = Arc::clone(&host);
        daemons.push(thread::spawn(move || serve_fixture_user(peer, id, host)));
        ControlClient::from_stream(stream).unwrap()
    };
    let mut first = connect(1);
    let mut second = connect(2);
    first
        .apply_workspace_edit(ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "Project".into(),
            kind: crate::model::ProjectKind::Folder,
        })
        .unwrap();
    // A conversation the person named is no place for the panes.
    let conversation = ChannelId::new();
    first
        .apply_workspace_edit(ModelEdit::CreateChannel {
            id: conversation,
            repository: repository.clone(),
            title: "Conversation".into(),
            title_source: ChannelTitleSource::Manual,
            checkout: None,
        })
        .unwrap();
    let ask = |client: &mut ControlClient| {
        let id = ChannelId::new();
        let reply = client
            .checkout_channel(CheckoutChannel {
                id,
                repository: repository.clone(),
                checkout: None,
                title: String::new(),
            })
            .unwrap()
            .expect("this daemon answers it");
        (id, reply)
    };

    let (made, answer) = ask(&mut first);
    assert_eq!((answer.channel, answer.created), (made, true));
    let (_, answer) = ask(&mut second);
    assert_eq!((answer.channel, answer.created), (made, false));
    let (_, again) = ask(&mut first);
    assert_eq!((again.channel, again.created), (made, false));

    let mut channels: Vec<_> = second
        .read_workspace_model()
        .unwrap()
        .channels
        .iter()
        .map(|channel| channel.id)
        .collect();
    channels.sort();
    let mut expected = vec![conversation, made];
    expected.sort();
    assert_eq!(channels, expected);
    drop((first, second));
    for daemon in daemons {
        daemon.join().unwrap();
    }
}

/// Each window seeds the panes it saved into their worktree's strip before it
/// asks. The answer comes once they are in the channel, in their order, and a
/// window that seeds them again afterwards moves none of them back.
#[test]
fn a_checkouts_channel_takes_the_panes_windows_seeded_into_its_strip() {
    use crate::{
        control::ControlClient,
        model::{
            BrowserId, BrowserRestoreFidelity, BrowserSession, CardId, CardKind, ChannelId,
            ProjectKind,
        },
        terminal_ipc::named::CheckoutChannel,
        workspace_model::{
            CheckoutFixture, ModelEdit,
            views::{Pane, Scope},
        },
    };

    let (_, host) = panic_test_host("named-checkout-strip");
    let directory = crate::fixture_tempdir().unwrap();
    host.lock().unwrap().install_model(
        super::super::model::Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
    );
    let checkout = CheckoutFixture::new();
    let strip = |path: &std::path::Path| Scope::Worktree {
        repository: checkout.repository.clone(),
        path: path.to_path_buf(),
    };
    let pane = |path: &std::path::Path| Pane {
        id: CardId::new(),
        title: "browser".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: Some(path.to_path_buf()),
        kind: CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: "https://example.com".parse().unwrap(),
            history: vec![],
            history_index: 0,
            scroll_x: 0.,
            scroll_y: 0.,
            fidelity: BrowserRestoreFidelity::UrlOnly,
        }),
    };
    let mut daemons = Vec::new();
    let mut connect = |id| {
        let (stream, peer) = UnixStream::pair().unwrap();
        let host = Arc::clone(&host);
        daemons.push(thread::spawn(move || serve_fixture_user(peer, id, host)));
        ControlClient::from_stream(stream).unwrap()
    };
    let mut first = connect(1);
    let mut second = connect(2);
    first
        .apply_workspace_edit(ModelEdit::OpenProject {
            repository: checkout.repository.clone(),
            name: "Project".into(),
            kind: ProjectKind::Git,
        })
        .unwrap();
    let seed = |client: &mut ControlClient, path: &std::path::Path, panes: Vec<Pane>| {
        client
            .apply_workspace_edit(ModelEdit::SeedView {
                scope: strip(path),
                panes,
                closed: vec![],
            })
            .unwrap();
    };
    let ask = |client: &mut ControlClient| {
        client
            .checkout_channel(CheckoutChannel {
                id: ChannelId::new(),
                repository: checkout.repository.clone(),
                checkout: Some(checkout.linked.clone()),
                title: "feature".into(),
            })
            .unwrap()
            .expect("this daemon answers it")
    };
    let listed = |client: &mut ControlClient, scope: &Scope| -> Vec<CardId> {
        client
            .read_workspace_model()
            .unwrap()
            .views
            .iter()
            .filter(|view| &view.scope == scope)
            .flat_map(|view| view.panes.iter().map(|pane| pane.id))
            .collect()
    };

    let linked = checkout.linked.as_path();
    let both = [pane(linked), pane(linked)];
    let main_checkouts = pane(&checkout.main);
    seed(&mut first, linked, both.to_vec());
    seed(&mut first, &checkout.main, vec![main_checkouts.clone()]);
    let answer = ask(&mut first);
    assert!(answer.created);
    let channel = Scope::Channel(answer.channel);
    let moved = [both[0].id, both[1].id];
    assert_eq!(listed(&mut first, &channel), moved);
    assert!(listed(&mut first, &strip(linked)).is_empty());
    assert_eq!(
        listed(&mut first, &strip(&checkout.main)),
        [main_checkouts.id],
        "another checkout's panes stay where they are"
    );

    // The second window saved the same panes, and one more of its own.
    let own = pane(linked);
    seed(
        &mut second,
        linked,
        vec![both[0].clone(), own.clone(), both[1].clone()],
    );
    assert_eq!(listed(&mut second, &channel), moved);
    let again = ask(&mut second);
    assert_eq!((again.channel, again.created), (answer.channel, false));
    assert_eq!(
        listed(&mut second, &channel),
        [both[0].id, both[1].id, own.id]
    );
    assert!(listed(&mut second, &strip(linked)).is_empty());
    drop((first, second));
    for daemon in daemons {
        daemon.join().unwrap();
    }
}

#[test]
fn checked_terminal_attach_refuses_before_subscribing_to_another_worker() {
    use crate::terminal_ipc::{
        SUPPRESS_GRID_REPLAY,
        named::{
            AttachCheckedTerminal, AttachCheckedTerminalReply, Frame, NamedEnvelope, Operation,
        },
        read_frame, write_frame,
    };

    let (proof, host) = panic_test_host("checked-terminal-attachment");
    let (terminal_id, fixture) = replay_terminal(&host);
    let worker = fixture.handle.execution_instance();
    for negotiated in [false, true] {
        let (mut client, daemon) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
        let shared = Arc::clone(&host);
        let server = thread::spawn(move || serve_fixture_user(daemon, 1, shared));
        let connect = ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 1,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: Some(proof.clone()),
                resume: Vec::new(),
            },
        };
        let capability = AttachCheckedTerminal::CAPABILITY;
        if negotiated {
            write_frame(
                &mut client,
                &Capabilities::only(capability).with_frame(connect),
            )
            .unwrap();
        } else {
            write_frame(&mut client, &connect).unwrap();
        }
        let hello = read_hello::<ServerEnvelope>(&mut client, MAX_FRAME_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(
            hello
                .capabilities
                .unwrap()
                .is_some_and(|names| names.contains(capability)),
            negotiated,
        );
        let request = |id, worker| {
            NamedEnvelope::new(
                PROTOCOL_VERSION,
                id,
                proof.clone(),
                capability,
                AttachCheckedTerminal {
                    terminal_id,
                    worker,
                    after_generation: SUPPRESS_GRID_REPLAY,
                    after_event_sequence: 0,
                },
            )
            .unwrap()
        };
        let rejected = request(
            2,
            if negotiated {
                uuid::Uuid::new_v4()
            } else {
                worker
            },
        );
        write_frame(&mut client, &rejected.wire()).unwrap();
        let error: ServerEnvelope = read_frame(&mut client).unwrap().unwrap();
        assert_eq!(error.request_id, Some(2));
        assert!(matches!(error.message, ServerMessage::Error(error)
            if error.code == if negotiated { ProtocolErrorCode::ProofMismatch }
                             else { ProtocolErrorCode::InvalidRequest }));
        assert!(
            !host
                .lock()
                .unwrap()
                .descriptor(1, terminal_id)
                .unwrap()
                .attached
        );
        if negotiated {
            write_frame(&mut client, &request(3, worker).wire()).unwrap();
            let Frame::Named(reply) = FrameCodec::new(MAX_FRAME_BYTES)
                .read_decoding(&mut client, Frame::<ServerEnvelope>::decode)
                .unwrap()
                .unwrap()
            else {
                panic!("checked reply must precede the replay")
            };
            assert_eq!(reply.request_id, 3);
            let attached: AttachCheckedTerminalReply = reply.decode_payload().unwrap();
            assert_eq!(attached.worker, worker);
            assert_eq!(attached.terminal.session.id, terminal_id);
            assert!(attached.terminal.attached);
        }
        drop(client);
        server.join().unwrap();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn named_device_terminal_recovery_replays_once_and_binds_both_reads_to_its_worker() {
    use crate::{
        control::ControlClient,
        daemon::{HostLease, RuntimePaths},
        model::{CardId, CardKind, LaunchRecipe, TerminalContinuity, TerminalSession},
        terminal_ipc::named::{RecoverTerminal, TerminalRecoveryOpen},
        workspace_model::{
            ModelEdit,
            views::{CapturedTerminalSource, Pane, Scope},
        },
    };

    let name = thread::current().name().unwrap().to_owned();
    let Some(root) = super::super::exit_drain_tests::private_runtime_case(&name, None) else {
        return;
    };
    let proof = HostSessionProof {
        host_session_id: uuid::Uuid::new_v4().to_string().into(),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: uuid::Uuid::new_v4().to_string().into(),
    };
    let paths = RuntimePaths::discover().unwrap();
    let _lease = HostLease::acquire(&paths, &proof).unwrap();
    let _listener = std::os::unix::net::UnixListener::bind(&paths.socket).unwrap();
    let mut state = HostState::new(proof.clone());
    let proc_root = root.join("proc");
    std::fs::create_dir(&proc_root).unwrap();
    state.terminal_recovery_proc_root = Some(proc_root.clone());
    state.install_model(super::super::model::Registry::at(&root.join("registry.sqlite3")).unwrap());
    let host = Arc::new(super::super::state::HostLock::new(state));
    let (stream, peer) = UnixStream::pair().unwrap();
    let daemon_host = Arc::clone(&host);
    let server = thread::spawn(move || serve_fixture_user(peer, 1, daemon_host));
    let mut client = ControlClient::from_stream(stream).unwrap();
    let source = TerminalSession {
        id: TerminalId::new(),
        launch: LaunchRecipe {
            program: "/bin/cat".into(),
            arguments: Vec::new(),
            working_directory: root.clone(),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        predecessor: None,
        recovery_origin: None,
        continuity: TerminalContinuity::Live {
            host_session_id: "departed".into(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: "departed".into(),
        },
    };
    let saved_proof = source.continuity.live_proof().unwrap();
    let detached = TerminalSession {
        continuity: TerminalContinuity::DetachedSameBoot {
            host_session_id: saved_proof.host_session_id,
            boot_id: saved_proof.boot_id,
            host_incarnation: saved_proof.host_incarnation,
        },
        ..source.clone()
    };
    let scope = Scope::Worktree {
        repository: root.clone(),
        path: root.clone(),
    };
    let pane = CardId::new();
    client
        .edit_workspace_model(ModelEdit::OpenProject {
            repository: root.clone(),
            name: "recovery fixture".into(),
            kind: Default::default(),
        })
        .unwrap();
    client
        .edit_workspace_model(ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![Pane {
                id: pane,
                title: "recovery fixture".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 1.0,
                scope: None,
                kind: CardKind::Terminal(detached.clone()),
            }],
            closed: Vec::new(),
        })
        .unwrap();
    let model = client.read_workspace_model().unwrap();
    let view = model.views.iter().find(|view| view.scope == scope).unwrap();
    assert_eq!(view.panes[0].kind, CardKind::Terminal(detached));
    let capture = CapturedTerminalSource {
        registry: model.identity,
        repository: root.clone(),
        scope: scope.clone(),
        view_revision: view.revision,
        model_sequence: model.sequence,
        before: Box::new(view.panes[0].clone()),
    };
    let inspect = || RecoverTerminal {
        source: source.clone(),
        open: None,
    };
    let replay = || RecoverTerminal {
        source: source.clone(),
        open: Some(Box::new(TerminalRecoveryOpen {
            explicit_retry: true,
            options: Default::default(),
            capture: Some(Box::new(capture.clone())),
        })),
    };
    assert!(
        client
            .recover_terminal_on_device(inspect())
            .unwrap()
            .is_none()
    );
    assert!(client.list().unwrap().is_empty());
    // An agent held under this terminal's ID is reconnected only for someone
    // who opens the pane, not for a window asking what became of it.
    let conversation = crate::chat::Session {
        proof: Some(proof.clone()),
        ..crate::chat::fresh_session(
            crate::agent::Provider::Claude,
            source.id,
            root.clone(),
            &crate::account::Account::system(crate::agent::Provider::Claude),
        )
        .unwrap()
    };
    host.lock().unwrap().hold_agent(
        source.id,
        super::super::state::HeldAgent {
            agent: None,
            title: None,
            reason: "the console did not start".into(),
            helper: crate::daemon::holder_registry::Process {
                pid: i32::MAX - 1,
                start: 1,
            },
            sources: vec![conversation],
            runs: None,
        },
    );
    assert!(
        client
            .recover_terminal_on_device(inspect())
            .unwrap()
            .is_none()
    );
    let Err(crate::control::ControlError::Remote { message, .. }) =
        client.recover_terminal_on_device(replay())
    else {
        panic!("a held agent whose helper is gone must not start another console");
    };
    assert!(message.contains("console could not reconnect"), "{message}");
    assert!(client.list().unwrap().is_empty());
    host.lock().unwrap().settle_native_adoption(source.id);
    let pid = i32::MAX - 1;
    let possible_survivor = proc_root.join(pid.to_string());
    std::fs::create_dir(&possible_survivor).unwrap();
    std::fs::write(
        possible_survivor.join("stat"),
        format!("{pid} (sh) S 1 {pid} {pid} 0"),
    )
    .unwrap();
    std::fs::write(possible_survivor.join("cmdline"), b"sh\0").unwrap();
    std::fs::write(
        possible_survivor.join("environ"),
        format!("CAGENTS_TERMINAL_ID={}\0", source.id),
    )
    .unwrap();
    let Err(error) = client.recover_terminal_on_device(replay()) else {
        panic!("a live process still marked for this terminal must refuse replay");
    };
    assert!(
        matches!(error, crate::control::ControlError::Remote { code: ProtocolErrorCode::TerminalUnavailable, message, .. }
        if message.contains(&pid.to_string()))
    );
    assert!(client.list().unwrap().is_empty());
    std::fs::remove_dir_all(possible_survivor).unwrap();
    let mut altered_launch = replay();
    altered_launch
        .source
        .launch
        .arguments
        .push("different".into());
    let mut altered_proof = replay();
    let TerminalContinuity::Live {
        host_incarnation, ..
    } = &mut altered_proof.source.continuity
    else {
        unreachable!()
    };
    *host_incarnation = "different".into();
    for altered in [altered_launch, altered_proof] {
        let Err(crate::control::ControlError::Remote { code, message, .. }) =
            client.recover_terminal_on_device(altered)
        else {
            panic!("only the attached form of the exact saved terminal can replay");
        };
        assert_eq!(code, ProtocolErrorCode::InvalidRequest);
        assert!(message.contains("captured terminal differs"));
        assert!(client.list().unwrap().is_empty());
    }
    let mut stale_capture = replay();
    stale_capture
        .open
        .as_mut()
        .unwrap()
        .capture
        .as_mut()
        .unwrap()
        .registry = uuid::Uuid::new_v4();
    assert!(matches!(
        client.recover_terminal_on_device(stale_capture),
        Err(crate::control::ControlError::Remote {
            code: ProtocolErrorCode::ViewConflict,
            ..
        })
    ));
    assert!(client.list().unwrap().is_empty());

    let worker = client
        .recover_terminal_on_device(replay())
        .unwrap()
        .unwrap();
    assert!(worker.started_here);
    assert_eq!(worker.session.predecessor, Some(source.id));
    assert!(!worker.worker.is_nil());
    let transcript = crate::terminal::transcript_path(worker.session.id).unwrap();
    assert!(transcript.starts_with(root.join("data")));
    assert_eq!(worker.session.transcript_path.as_ref(), Some(&transcript));
    // As in an ordinary shared Retry, the admitting daemon retains the
    // original pane until the window attaches the worker and saves its source.
    let model = client.read_workspace_model().unwrap();
    let view = model.views.iter().find(|view| view.scope == scope).unwrap();
    let pane = view.panes.iter().find(|row| row.id == pane).unwrap();
    assert!(matches!(&pane.kind, CardKind::Terminal(saved) if saved.id == source.id));
    assert_eq!(client.list().unwrap().len(), 1);
    assert!(
        !client.list().unwrap()[0].attached,
        "recovery is a control connection"
    );
    drop(client);
    server.join().unwrap();

    let (stream, peer) = UnixStream::pair().unwrap();
    let daemon_host = Arc::clone(&host);
    let server = thread::spawn(move || serve_fixture_user(peer, 2, daemon_host));
    let mut client = ControlClient::from_stream(stream).unwrap();
    for request in [inspect(), replay()] {
        let returned = client.recover_terminal_on_device(request).unwrap().unwrap();
        assert!(!returned.started_here);
        assert_eq!(returned.session.id, worker.session.id);
        assert_eq!(returned.worker, worker.worker);
        assert_eq!(returned.session.transcript_path.as_ref(), Some(&transcript));
    }
    assert_eq!(client.list().unwrap().len(), 1);
    drop(client);
    server.join().unwrap();
    let handle = host.lock().unwrap().terminals[&worker.session.id]
        .handle
        .clone();
    assert!(handle.transcript_location().is_some());
    handle
        .shutdown_until(Instant::now() + Duration::from_secs(5))
        .unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn device_terminal_recovery_returns_none_for_verified_closed_receipt_on_automatic_open() {
    use crate::{
        control::ControlClient,
        daemon::{HostLease, RuntimePaths},
        model::{LaunchRecipe, TerminalContinuity, TerminalSession},
        terminal_ipc::named::{RecoverTerminal, TerminalRecoveryOpen},
    };

    let name = thread::current().name().unwrap().to_owned();
    let Some(root) = super::super::exit_drain_tests::private_runtime_case(&name, None) else {
        return;
    };
    let proof = HostSessionProof {
        host_session_id: uuid::Uuid::new_v4().to_string().into(),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: uuid::Uuid::new_v4().to_string().into(),
    };
    let paths = RuntimePaths::discover().unwrap();
    let _lease = HostLease::acquire(&paths, &proof).unwrap();
    let _listener = std::os::unix::net::UnixListener::bind(&paths.socket).unwrap();
    let mut state = HostState::new(proof.clone());
    let proc_root = root.join("proc");
    std::fs::create_dir(&proc_root).unwrap();
    state.terminal_recovery_proc_root = Some(proc_root);
    let host = Arc::new(super::super::state::HostLock::new(state));

    let source = TerminalSession {
        id: TerminalId::new(),
        launch: LaunchRecipe {
            program: "/bin/cat".into(),
            arguments: Vec::new(),
            working_directory: root,
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        predecessor: None,
        recovery_origin: None,
        continuity: TerminalContinuity::Live {
            host_session_id: "departed".into(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: "departed".into(),
        },
    };
    let holders = paths.socket.parent().unwrap().join("holders");
    crate::secure_file::prepare_private_directory(&holders).unwrap();
    let current = crate::terminal::holder::Process::read(std::process::id() as i32).unwrap();
    let dead = crate::terminal::holder::Process {
        pid: current.pid,
        start: current.start.wrapping_add(1),
    };
    let record = crate::terminal::holder::Record {
        version: 5,
        build: None,
        kind: crate::daemon::holder_registry::Kind::Terminal,
        application: crate::instance::APPLICATION_ID.into(),
        boot: proof.boot_id,
        terminal: source.id,
        holder: dead.clone(),
        root: dead,
    };
    let recovery = crate::terminal::holder::Recovery {
        source: source.clone(),
        previous_sources: Vec::new(),
        relaunches: Vec::new(),
        options: crate::terminal::TerminalSpawnOptions::default(),
        execution_environment: None,
        execution_recipe: None,
        archived_history: None,
        launched_ceiling: None,
    };
    crate::terminal::holder::cleanup::publish_in(&holders, &record, &recovery).unwrap();

    let (stream, peer) = UnixStream::pair().unwrap();
    let daemon_host = Arc::clone(&host);
    let server = thread::spawn(move || serve_fixture_user(peer, 1, daemon_host));
    let mut client = ControlClient::from_stream(stream).unwrap();

    // Automatic open (`explicit_retry: false`) must not spawn or error — it
    // returns `Ok(None)` so the caller offers relaunch.
    let automatic = client
        .recover_terminal_on_device(RecoverTerminal {
            source: source.clone(),
            open: Some(Box::new(TerminalRecoveryOpen {
                explicit_retry: false,
                options: Default::default(),
                capture: None,
            })),
        })
        .expect("automatic open of already-closed terminal should settle as None");
    assert!(automatic.is_none());
    assert!(client.list().unwrap().is_empty());

    // Explicit retry (`explicit_retry: true`) still launches cleanly.
    let retried = client
        .recover_terminal_on_device(RecoverTerminal {
            source: source.clone(),
            open: Some(Box::new(TerminalRecoveryOpen {
                explicit_retry: true,
                options: Default::default(),
                capture: None,
            })),
        })
        .expect("explicit retry should relaunch cleanly")
        .expect("explicit retry should return an attached worker");
    assert!(retried.started_here);
    assert_eq!(retried.session.predecessor, Some(source.id));
    assert_eq!(client.list().unwrap().len(), 1);

    drop(client);
    server.join().unwrap();
    let handle = host.lock().unwrap().terminals[&retried.session.id]
        .handle
        .clone();
    handle
        .shutdown_until(Instant::now() + Duration::from_secs(5))
        .unwrap();
}

#[test]
fn a_device_says_what_a_new_chat_there_offers() {
    use crate::{chat::draft_commands::Place, control::ControlClient};

    let (_proof, host) = panic_test_host("device-draft-commands");
    let (client, peer) = UnixStream::pair().unwrap();
    let daemon = thread::spawn(move || serve(peer, 1, host));
    let mut client = ControlClient::from_stream(client).unwrap();
    // No chat has run there, so it offers the provider's own.
    let offered = client
        .draft_commands(Place {
            provider: crate::agent::Provider::Antigravity,
            account: "/nowhere/account".into(),
            folder: "/nowhere/project".into(),
        })
        .unwrap()
        .expect("the daemon knows the question");
    let lists = |name: &str| offered.commands.iter().any(|command| command.name == name);
    assert!(lists("teamwork") && !lists("compact"));
    drop(client);
    daemon.join().unwrap();
}

#[test]
fn a_device_reads_its_stored_image_in_parts_and_says_which_refusal_kept_one() {
    use crate::{
        chat::attachment_assets::ReadErrorKind,
        control::ControlClient,
        device_service::stored_image::{Part, Request},
    };

    let (_proof, host) = panic_test_host("device-stored-image");
    // The store is this thread's, so the daemon serves here and the window
    // asks from another thread.
    crate::chat::attachment_assets::with_test_image(|image| {
        let reference = image.reference.unwrap();
        let stored = std::fs::read(&image.path).unwrap();
        let (client, peer) = UnixStream::pair().unwrap();
        let window = thread::spawn(move || {
            let mut client = ControlClient::from_stream(client).unwrap();
            let mut read = |reference: &crate::chat::ImageReference, offset| {
                client
                    .read_image_asset(Request {
                        reference: reference.clone(),
                        offset,
                    })
                    .unwrap()
                    .expect("the daemon reads stored images in parts")
            };
            let total = stored.len() as u64;
            assert_eq!(
                read(&reference, 0),
                Ok(Part {
                    total,
                    bytes: stored.clone(),
                })
            );
            assert_eq!(
                read(&reference, 5),
                Ok(Part {
                    total,
                    bytes: stored[5..].to_vec(),
                })
            );
            let mut gone = reference.clone();
            gone.id = uuid::Uuid::new_v4();
            let missing = read(&gone, 0).unwrap_err();
            assert_eq!(missing.kind, ReadErrorKind::Missing);
            let mut foreign = reference.clone();
            foreign.device = uuid::Uuid::new_v4();
            assert_eq!(read(&foreign, 0).unwrap_err().kind, ReadErrorKind::Foreign);
            // The baseline read words the same refusal for an older window.
            let error = client
                .device_operation(crate::device_service::Operation::ReadImageAsset {
                    reference: gone,
                })
                .unwrap_err();
            assert!(matches!(
                error,
                crate::control::ControlError::Remote {
                    code: ProtocolErrorCode::InvalidRequest,
                    message,
                    ..
                } if message == missing.to_string()
            ));
        });
        serve(peer, 1, Arc::clone(&host));
        window.join().unwrap();
    });
}

#[test]
fn a_multipart_device_save_publishes_only_on_its_own_connection_and_revision() {
    use crate::{
        control::ControlClient,
        device_service::{
            Operation, Reply,
            editor_save::{PART_BYTES, Request, Start},
        },
        fs_safety::FileRevision,
        repository::{
            RepositoryReply,
            editor_file::{FileWriteOutcome, MAX_EDITABLE_FILE_BYTES},
        },
        terminal_ipc::capabilities::Capability,
    };

    let (_proof, host) = panic_test_host("device-multipart-save");
    let private = crate::fixture_tempdir().unwrap();
    let worktree = private.path().canonicalize().unwrap();
    let path = PathBuf::from("notes.txt");
    let destination = worktree.join(&path);
    std::fs::write(&destination, "original").unwrap();
    let revision = || FileRevision::of(&std::fs::File::open(&destination).unwrap()).unwrap();
    let connect = |id| {
        let (client, peer) = UnixStream::pair().unwrap();
        let host = Arc::clone(&host);
        let server = thread::spawn(move || serve(peer, id, host));
        let client = ControlClient::from_stream(client).unwrap();
        assert!(client.supports(Capability::DeviceRepositorySaveParts));
        (client, server)
    };
    // Staging is daemon-wide. Keep these IDs away from other host fixtures.
    let (mut first, first_server) = connect(u64::MAX - 101);
    let (mut second, second_server) = connect(u64::MAX - 102);
    let ask =
        |client: &mut ControlClient, part| client.device_operation(Operation::RepositorySave(part));
    let stage = |client: &mut ControlClient, content: &[u8], baseline, content_hash| {
        let begin = Request::Begin(Start {
            worktree: worktree.clone(),
            path: path.clone(),
            revision: baseline,
            content_hash,
            total: content.len() as u32,
            digest: *blake3::hash(content).as_bytes(),
        });
        assert_eq!(ask(client, begin).unwrap(), Reply::RepositorySavePending);
        for (index, part) in content.chunks(PART_BYTES).enumerate() {
            let append = Request::Append {
                offset: (index * PART_BYTES) as u32,
                bytes: part.to_vec(),
            };
            assert_eq!(ask(client, append).unwrap(), Reply::RepositorySavePending);
        }
    };
    let finish = |client: &mut ControlClient| {
        let Reply::Repository(encoded) = ask(client, Request::Finish).unwrap() else {
            panic!("expected the ordinary repository write outcome");
        };
        serde_json::from_str::<RepositoryReply>(&encoded)
            .unwrap()
            .into_file_written()
            .unwrap()
    };

    // One edit is held to the original revision while another publishes.
    // The largest editable file fits through the actual daemon frame reader.
    let original = revision();
    let content = "é".repeat(MAX_EDITABLE_FILE_BYTES as usize / 2);
    let original_hash = Some(*blake3::hash(b"original").as_bytes());
    stage(&mut first, content.as_bytes(), original, original_hash);
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), "original");
    assert!(ask(&mut second, Request::Finish).is_err());
    stage(
        &mut second,
        b"another editor's save",
        original,
        original_hash,
    );
    assert!(matches!(
        finish(&mut second),
        FileWriteOutcome::SavedObserved { .. }
    ));
    assert_eq!(
        finish(&mut first),
        FileWriteOutcome::Conflict {
            disk_hash: *blake3::hash(b"another editor's save").as_bytes()
        },
    );
    assert!(ask(&mut first, Request::Finish).is_err());
    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        "another editor's save"
    );

    // An explicit overwrite still has to name the current revision.
    let current = revision();
    stage(&mut first, content.as_bytes(), current, None);
    assert!(matches!(
        finish(&mut first),
        FileWriteOutcome::SavedObserved { revision: Some(saved), .. } if saved != current
    ));
    assert_eq!(
        blake3::hash(&std::fs::read(&destination).unwrap()),
        blake3::hash(content.as_bytes()),
    );
    drop((first, second));
    first_server.join().unwrap();
    second_server.join().unwrap();
}

#[test]
fn a_newer_device_save_of_the_original_bytes_fences_an_unadmitted_write() {
    use crate::{control::ControlClient, device_service::editor};

    let (_proof, host) = panic_test_host("device-editor");
    let private = crate::fixture_tempdir().unwrap();
    let root = private.path().to_owned();
    let path = std::path::PathBuf::from("draft.txt");
    std::fs::write(root.join(&path), "original").unwrap();
    let connect = |id| {
        let (client, peer) = UnixStream::pair().unwrap();
        let host = Arc::clone(&host);
        let server = thread::spawn(move || serve(peer, id, host));
        (ControlClient::from_stream(client).unwrap(), server)
    };
    let (mut first, first_server) = connect(1);
    let (mut second, second_server) = connect(2);
    let read = || editor::Request::Read {
        root: root.clone(),
        path: path.clone(),
    };
    let Some(editor::Reply::Read(original)) = first.device_editor_operation(read()).unwrap() else {
        panic!("the initial editor read must prove its revision");
    };
    let revision = original.revision.unwrap();
    let write = |content: &str| editor::Request::Write {
        root: root.clone(),
        path: path.clone(),
        expected: "original".into(),
        revision,
        content: content.into(),
    };

    // This payload already names the old revision. Its connection can
    // enter the daemon only after the newer explicit Save has succeeded.
    let delayed = write("obsolete first edit");
    let Some(editor::Reply::Saved(saved)) =
        second.device_editor_operation(write("original")).unwrap()
    else {
        panic!("an explicit same-text Save must publish a new revision");
    };
    assert_ne!(saved.revision, Some(revision));
    let error = first.device_editor_operation(delayed).unwrap_err();
    assert!(matches!(
        error,
        crate::control::ControlError::Remote {
            code: ProtocolErrorCode::InvalidRequest,
            message,
            ..
        } if message.contains("file changed on the device")
    ));

    let Some(editor::Reply::Read(current)) = second.device_editor_operation(read()).unwrap() else {
        panic!("the saved revision must be readable");
    };
    assert_eq!(current.revision, saved.revision);
    assert_eq!(current.text, "original");
    assert_eq!(
        std::fs::read_to_string(root.join(&path)).unwrap(),
        "original"
    );

    let old_write = second.device_operation(crate::device_service::Operation::Write {
        root: root.clone(),
        path: path.clone(),
        expected: "original".into(),
        content: "bytes-only write".into(),
    });
    assert!(matches!(
        old_write,
        Err(crate::control::ControlError::Remote { code: ProtocolErrorCode::InvalidRequest, message, .. })
            if message.contains("Update the window")
    ));
    assert_eq!(
        std::fs::read_to_string(root.join(path)).unwrap(),
        "original"
    );
    drop((first, second));
    first_server.join().unwrap();
    second_server.join().unwrap();
}

#[test]
fn named_workspace_read_requires_a_negotiated_capability() {
    use crate::{
        control::ControlClient,
        terminal_ipc::{capabilities::Capability, named::NamedEnvelope, read_frame, write_frame},
    };

    let (proof, host) = panic_test_host("named-workspace");
    let directory = crate::fixture_tempdir().unwrap();
    host.lock().unwrap().install_model(
        super::super::model::Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
    );
    let capability = Capability::WorkspaceSequenceNamed;
    let (stream, peer) = UnixStream::pair().unwrap();
    let daemon_host = Arc::clone(&host);
    let daemon = thread::spawn(move || serve(peer, 1, daemon_host));
    let mut client = ControlClient::from_stream(stream).unwrap();
    assert!(client.supports(capability));
    assert!(client.read_workspace_sequence().unwrap().is_some());
    drop(client);
    daemon.join().unwrap();

    let (mut stream, peer) = UnixStream::pair().unwrap();
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
    let daemon = thread::spawn(move || serve(peer, 2, host));
    let connect = ClientEnvelope {
        version: PROTOCOL_VERSION,
        request_id: 1,
        proof: None,
        request: ClientRequest::Connect {
            expected_host: Some(proof.clone()),
            resume: Vec::new(),
        },
    };
    write_frame(&mut stream, &connect).unwrap();
    let welcome: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        welcome.message,
        ServerMessage::Response {
            response: ServerResponse::Connected { .. }
        }
    ));

    let named = NamedEnvelope::new(PROTOCOL_VERSION, 2, proof.clone(), capability, ()).unwrap();
    write_frame(&mut stream, &named.wire()).unwrap();
    let refusal: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert_eq!(refusal.request_id, Some(2));
    assert!(matches!(
        refusal.message,
        ServerMessage::Error(error) if error.code == ProtocolErrorCode::InvalidRequest
    ));

    let legacy = ClientEnvelope {
        version: PROTOCOL_VERSION,
        request_id: 3,
        proof: Some(proof),
        request: ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::Sequence,
        },
    };
    write_frame(&mut stream, &legacy).unwrap();
    let sequence: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert_eq!(sequence.request_id, Some(3));
    assert!(matches!(
        sequence.message,
        ServerMessage::Response {
            response: ServerResponse::WorkspaceMetadata(
                crate::workspace_model::metadata::Reply::Sequence { .. },
            ),
        }
    ));
    drop(stream);
    daemon.join().unwrap();
}

#[test]
fn a_pending_answer_is_admitted_as_the_persons_request_on_one_conversation() {
    use crate::{
        control::{ControlClient, ControlError},
        terminal_ipc::capabilities::Capability,
    };

    let (_, host) = panic_test_host("named-pending-answer");
    let answer = |client: &mut ControlClient| {
        let error = client
            .answer_pending(
                TerminalId::new(),
                "token".into(),
                "allow".into(),
                Vec::new(),
                u64::MAX,
            )
            .unwrap_err();
        match error {
            ControlError::Remote { code, .. } => code,
            error => panic!("expected a refusal, got {error:?}"),
        }
    };
    let connect = |client_id| {
        let (stream, peer) = UnixStream::pair().unwrap();
        let daemon_host = Arc::clone(&host);
        let daemon = thread::spawn(move || serve_fixture_user(peer, client_id, daemon_host));
        let client = ControlClient::from_stream(stream).unwrap();
        assert!(client.supports(Capability::ChatAnswerPending));
        assert!(client.answers_pending());
        (client, daemon)
    };

    // The person's answer reaches the conversations, which hold no such
    // request.
    let (mut client, daemon) = connect(1);
    assert_eq!(answer(&mut client), ProtocolErrorCode::TerminalNotFound);
    drop(client);
    daemon.join().unwrap();

    // An agent's connection may not answer for the person.
    host.client_standing()
        .lock()
        .agent_clients
        .insert(2, crate::agent_execution::Lineage(TerminalId::new()));
    let (mut client, daemon) = connect(2);
    assert_eq!(answer(&mut client), ProtocolErrorCode::PermissionDenied);
    drop(client);
    daemon.join().unwrap();

    // Nor is an answer taken while the daemon shuts down.
    let (mut client, daemon) = connect(3);
    host.lock().unwrap().set_shutting_down(true);
    let refused = answer(&mut client);
    assert_ne!(refused, ProtocolErrorCode::TerminalNotFound);
    assert_eq!(
        Err(refused),
        super::ensure_open(&host, None).map_err(|error| error.code)
    );
    drop(client);
    daemon.join().unwrap();
}

#[test]
fn a_pending_answer_is_refused_during_startup_recovery() {
    use crate::control::{ControlClient, ControlError};

    let (_, host) = panic_test_host("named-pending-answer-startup-recovery");
    let chat_id = TerminalId::new();
    let (stream, peer) = UnixStream::pair().unwrap();
    let daemon_host = Arc::clone(&host);
    let daemon = thread::spawn(move || serve_fixture_user(peer, 1, daemon_host));
    let mut client = ControlClient::from_stream(stream).unwrap();
    assert!(client.answers_pending());
    let answer = |client: &mut ControlClient| {
        client.answer_pending(
            chat_id,
            "token".into(),
            "allow".into(),
            Vec::new(),
            crate::chat::now_ms().unwrap() + 5_000,
        )
    };
    assert!(matches!(
        answer(&mut client),
        Err(ControlError::Remote {
            code: ProtocolErrorCode::TerminalNotFound,
            ..
        })
    ));

    let detail = "original owner requires explicit Close";
    {
        let mut state = host.lock().unwrap();
        state.await_startup_for_test(chat_id);
        state.retain_startup_recovery(detail.into());
    }
    let refusal = answer(&mut client).unwrap_err();
    assert!(
        matches!(
            refusal,
            ControlError::Remote {
                code: ProtocolErrorCode::StartupRecoveryHeld, ref message, retryable: false,
            } if message.ends_with(detail)
        ),
        "{refusal:?}"
    );
    drop(client);
    daemon.join().unwrap();
}

#[test]
fn a_pending_answer_requires_a_negotiated_capability() {
    use crate::terminal_ipc::{
        capabilities::Capability,
        named::{ChatAnswerPending, NamedEnvelope},
        read_frame, write_frame,
    };

    let (proof, host) = panic_test_host("named-pending-answer-offer");
    let (mut stream, peer) = UnixStream::pair().unwrap();
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
    let daemon = thread::spawn(move || serve(peer, 1, host));
    // A Connect without a capability offer, as an older client sends.
    let connect = ClientEnvelope {
        version: PROTOCOL_VERSION,
        request_id: 1,
        proof: None,
        request: ClientRequest::Connect {
            expected_host: Some(proof.clone()),
            resume: Vec::new(),
        },
    };
    write_frame(&mut stream, &connect).unwrap();
    let _: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
    let named = NamedEnvelope::new(
        PROTOCOL_VERSION,
        2,
        proof,
        Capability::ChatAnswerPending,
        ChatAnswerPending {
            authority: Default::default(),
            chat_id: uuid::Uuid::nil(),
            token: "token".into(),
            action: "allow".into(),
            answers: Vec::new(),
            expires_at_ms: u64::MAX,
        },
    )
    .unwrap();
    write_frame(&mut stream, &named.wire()).unwrap();
    let refusal: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert_eq!(refusal.request_id, Some(2));
    assert!(matches!(
        refusal.message,
        ServerMessage::Error(error) if error.code == ProtocolErrorCode::InvalidRequest
    ));
    drop(stream);
    daemon.join().unwrap();
}

#[test]
fn pending_requests_are_read_as_the_session_listing_is() {
    use crate::{
        control::{ControlClient, ControlError},
        terminal_ipc::{MobileWatch, read_frame},
    };

    let (_, host) = panic_test_host("named-pending-requests");
    let directory = crate::fixture_tempdir().unwrap();
    let registry =
        super::super::model::Registry::at(&directory.path().join("pending-requests.sqlite"))
            .unwrap();
    host.services()
        .set_execution_registry(Some(Arc::new(std::sync::Mutex::new(registry))));
    let connect = |client_id| {
        let (stream, peer) = UnixStream::pair().unwrap();
        let wire = stream.try_clone().unwrap();
        let daemon_host = Arc::clone(&host);
        let daemon = thread::spawn(move || serve_fixture_user(peer, client_id, daemon_host));
        let client = ControlClient::from_stream(stream).unwrap();
        assert!(client.answers_pending());
        (client, wire, daemon)
    };

    // Each combined read rearms the watch even when the listing is empty.
    let (mut client, mut wire, daemon) = connect(1);
    let topic = MobileWatch::Sessions;
    client.watch_mobile(topic).unwrap();
    for _ in 0..2 {
        host.lock().unwrap().mobile_sessions_changed();
        wire.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
        let changed: ServerEnvelope = read_frame(&mut wire).unwrap().unwrap();
        assert_eq!(changed.request_id, None);
        assert_eq!(changed.message, ServerMessage::MobileChanged { topic });
        assert_eq!(
            client.mobile_sessions_with_requests().unwrap(),
            Some(Vec::new())
        );
    }
    assert_eq!(client.pending_requests().unwrap(), Some(Vec::new()));
    drop((client, wire));
    daemon.join().unwrap();

    // Refused while the daemon shuts down, as the listing is.
    let (mut client, wire, daemon) = connect(2);
    host.lock().unwrap().set_shutting_down(true);
    let code = |result: Result<_, ControlError>| match result {
        Err(ControlError::Remote { code, .. }) => code,
        other => panic!("expected a refusal, got {other:?}"),
    };
    let refused = code(client.pending_requests().map(|_| ()));
    assert_eq!(refused, code(client.mobile_sessions().map(|_| ())));
    assert_eq!(
        refused,
        code(client.mobile_sessions_with_requests().map(|_| ()))
    );
    drop((client, wire));
    daemon.join().unwrap();
}

#[test]
fn a_phones_watch_lasts_as_long_as_the_bridge_connection_that_reported_it() {
    use crate::control::{ControlClient, ControlError};

    let (_, host) = panic_test_host("named-phone-watching");
    let watch = host.lock().unwrap().phone_watch.clone();
    let phone = "SHA256:lbmsoA0yIEcEiVDRnMWuzm+nV+3ZEEpVIURqFoeSspg";
    let connect = |client_id| {
        let (stream, peer) = UnixStream::pair().unwrap();
        let daemon_host = Arc::clone(&host);
        let daemon = thread::spawn(move || serve_fixture_user(peer, client_id, daemon_host));
        (ControlClient::from_stream(stream).unwrap(), daemon)
    };
    let watching = || watch.at(std::time::Instant::now()).is_watching(phone);

    let (mut client, daemon) = connect(1);
    assert!(client.report_phone_watching(phone, true).unwrap());
    assert!(watching());
    assert!(client.report_phone_watching(phone, false).unwrap());
    assert!(!watching());
    assert!(client.report_phone_watching(phone, true).unwrap());
    // The bridge exits, crashes or loses its SSH session: its connection
    // closes, and the watch ends with it.
    drop(client);
    daemon.join().unwrap();
    assert!(!watching());

    // A fingerprint that names nothing is refused.
    let (mut client, daemon) = connect(2);
    assert!(matches!(
        client.report_phone_watching("", true),
        Err(ControlError::Remote {
            code: ProtocolErrorCode::InvalidRequest,
            ..
        })
    ));
    drop(client);
    daemon.join().unwrap();

    // An agent's connection may not keep the person's phone from waking.
    host.client_standing()
        .lock()
        .agent_clients
        .insert(3, crate::agent_execution::Lineage(TerminalId::new()));
    let (mut client, daemon) = connect(3);
    assert!(matches!(
        client.report_phone_watching(phone, true),
        Err(ControlError::Remote {
            code: ProtocolErrorCode::PermissionDenied,
            ..
        })
    ));
    assert!(!watching());
    drop(client);
    daemon.join().unwrap();
}

#[test]
fn only_the_person_moves_notices_between_desktops() {
    use crate::{
        control::{ControlClient, ControlError},
        terminal_ipc::named::{CarriedNotice, PresentNotices, ShowDeviceNotices},
    };

    let (_, host) = panic_test_host("named-device-notices");
    host.client_standing()
        .lock()
        .agent_clients
        .insert(2, crate::agent_execution::Lineage(TerminalId::new()));
    let connect = |client_id| {
        let (stream, peer) = UnixStream::pair().unwrap();
        let daemon_host = Arc::clone(&host);
        let daemon = thread::spawn(move || serve_fixture_user(peer, client_id, daemon_host));
        (ControlClient::from_stream(stream).unwrap(), daemon)
    };
    let offer = PresentNotices {
        window: uuid::Uuid::new_v4(),
        idle_ms: 0,
        preferences: Some("{}".into()),
        posted: Vec::new(),
        declined: Vec::new(),
    };
    let show = ShowDeviceNotices {
        device: "build-host".into(),
        window: "device-0123456789abcdef".into(),
        notices: Vec::new(),
        posted: Vec::new(),
    };
    let code = |error| match error {
        ControlError::Remote { code, .. } => code,
        error => panic!("{error}"),
    };

    let (mut agent, daemon) = connect(2);
    assert_eq!(
        code(agent.present_notices(offer.clone()).unwrap_err()),
        ProtocolErrorCode::PermissionDenied
    );
    assert_eq!(
        code(agent.show_device_notices(show.clone()).unwrap_err()),
        ProtocolErrorCode::PermissionDenied
    );
    drop(agent);
    daemon.join().unwrap();

    let (mut person, daemon) = connect(1);
    let shown = person.show_device_notices(show.clone()).unwrap().unwrap();
    assert_eq!(
        shown.problem.as_deref(),
        Some("The background service here can't show notifications")
    );
    let notice = CarriedNotice {
        id: uuid::Uuid::new_v4(),
        event: "{}".into(),
    };
    for refused in [
        ShowDeviceNotices {
            device: "This computer".into(),
            ..show.clone()
        },
        ShowDeviceNotices {
            window: "../main".into(),
            ..show.clone()
        },
        ShowDeviceNotices {
            notices: vec![notice; crate::terminal_ipc::named::MAX_CARRIED_NOTICES + 1],
            ..show
        },
    ] {
        assert_eq!(
            code(person.show_device_notices(refused).unwrap_err()),
            ProtocolErrorCode::InvalidRequest
        );
    }
    assert_eq!(
        code(
            person
                .present_notices(PresentNotices {
                    preferences: Some("not json".into()),
                    ..offer
                })
                .unwrap_err()
        ),
        ProtocolErrorCode::InvalidRequest
    );
    drop(person);
    daemon.join().unwrap();
}

#[test]
fn a_phones_watch_requires_a_negotiated_capability() {
    use crate::terminal_ipc::{
        capabilities::Capability,
        named::{NamedEnvelope, PhoneWatching},
        read_frame, write_frame,
    };

    let (proof, host) = panic_test_host("named-phone-watching-offer");
    let watch = host.lock().unwrap().phone_watch.clone();
    let (mut stream, peer) = UnixStream::pair().unwrap();
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
    let daemon = thread::spawn(move || serve(peer, 1, host));
    // A Connect without a capability offer, as an older client sends.
    let connect = ClientEnvelope {
        version: PROTOCOL_VERSION,
        request_id: 1,
        proof: None,
        request: ClientRequest::Connect {
            expected_host: Some(proof.clone()),
            resume: Vec::new(),
        },
    };
    write_frame(&mut stream, &connect).unwrap();
    let _: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
    let named = NamedEnvelope::new(
        PROTOCOL_VERSION,
        2,
        proof,
        Capability::PhoneWatching,
        PhoneWatching {
            phone: "SHA256:phone".into(),
            watching: true,
        },
    )
    .unwrap();
    write_frame(&mut stream, &named.wire()).unwrap();
    let refusal: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert_eq!(refusal.request_id, Some(2));
    assert!(matches!(
        refusal.message,
        ServerMessage::Error(error) if error.code == ProtocolErrorCode::InvalidRequest
    ));
    assert!(
        !watch
            .at(std::time::Instant::now())
            .is_watching("SHA256:phone")
    );
    drop(stream);
    daemon.join().unwrap();
}

#[test]
fn only_a_live_agent_session_shows_a_page() {
    use crate::{
        agent_execution::Authority, control::ControlClient, terminal_ipc::named::ArtifactShow,
    };

    let (_proof, host) = panic_test_host("artifact-show-refusals");
    let (client, peer) = UnixStream::pair().unwrap();
    let window = thread::spawn(move || {
        let mut client = ControlClient::from_stream(client).unwrap();
        let mut show = |authority| {
            client
                .show_artifact(ArtifactShow {
                    authority,
                    title: "Bytes saved".into(),
                    source: "report.html".into(),
                    page: b"<p>hi</p>".to_vec(),
                })
                .unwrap_err()
        };
        // The person's own connection has no conversation to show it in,
        // and a credential no live session holds is no session's.
        for authority in [Authority::default(), Authority::session("forged".into())] {
            assert!(matches!(
                show(authority),
                crate::control::ControlError::Remote {
                    code: ProtocolErrorCode::PermissionDenied,
                    ..
                }
            ));
        }
    });
    serve(peer, 1, Arc::clone(&host));
    window.join().unwrap();
}

#[test]
fn only_the_persons_connection_reaches_phone_access_and_a_removed_phones_closes() {
    use crate::{
        agent_execution::{Authority, Lineage},
        control::{ControlClient, ControlError},
        mobile::{
            access::{Allowed, Claim, Reply, Request},
            pairing::{AuthorizedKeys, PublicKey},
        },
    };

    let (_, host) = panic_test_host("named-phone-access");
    let data = tempfile::tempdir().unwrap();
    host.phone_access().open(
        data.path().join("phones.json"),
        Ok(AuthorizedKeys::in_home(data.path())),
    );
    let phone = PublicKey::ed25519(&[1; 32]).fingerprint();
    let connect = |client_id| {
        let (client, peer) = UnixStream::pair().unwrap();
        let host = Arc::clone(&host);
        let daemon = thread::spawn(move || serve(peer, client_id, host));
        (ControlClient::from_stream(client).unwrap(), daemon)
    };

    // An agent's own connection may neither allow a phone, remove one, act
    // as one nor learn of them.
    host.client_standing()
        .bind_agent(1, Lineage(TerminalId::new()), Authority::default())
        .unwrap();
    let (mut agent, agent_daemon) = connect(1);
    for request in [
        Request::Allow {
            phone: phone.clone(),
            allowed: Allowed::asked(),
        },
        Request::Remove {
            phone: phone.clone(),
        },
        Request::Connect {
            claim: Claim::Phone(phone.clone()),
        },
        Request::List,
    ] {
        let error = agent.phone_access(request.clone()).unwrap_err();
        assert!(
            matches!(
                error,
                ControlError::Remote {
                    code: ProtocolErrorCode::PermissionDenied,
                    ..
                }
            ),
            "{request:?}: {error:?}"
        );
    }

    let (mut person, person_daemon) = connect(2);
    let allow = Request::Allow {
        phone: phone.clone(),
        allowed: Allowed::asked(),
    };
    assert_eq!(person.phone_access(allow).unwrap(), Some(Reply::Recorded));
    let (mut bridge, bridge_daemon) = connect(3);
    let claim = Claim::Phone(phone.clone());
    assert_eq!(
        bridge.phone_access(Request::Connect { claim }).unwrap(),
        Some(Reply::Connected(Allowed::asked()))
    );
    let bridge = thread::spawn(move || bridge.wait_until_closed());
    assert_eq!(
        person.phone_access(Request::Remove { phone }).unwrap(),
        Some(Reply::Recorded)
    );
    // Ends only because the daemon closed it.
    bridge.join().unwrap();
    drop((agent, person));
    for daemon in [agent_daemon, person_daemon, bridge_daemon] {
        daemon.join().unwrap();
    }
}

#[test]
fn an_agents_session_lets_in_no_phone_another_computer_introduces() {
    use crate::{
        agent_execution::{Authority, Lineage},
        control::ControlClient,
        mobile::{
            access::Allowed,
            introductions,
            pairing::{self, AuthorizedKeys, PublicKey},
            phones,
        },
    };

    let (_, host) = panic_test_host("introduced-phone-access");
    let home = tempfile::tempdir().unwrap();
    let keys = AuthorizedKeys::in_home(home.path());
    let record = home.path().join("data").join("phones.json");
    host.phone_access().open(record, Ok(keys.clone()));
    let connect = |client_id| {
        let (client, peer) = UnixStream::pair().unwrap();
        let host = Arc::clone(&host);
        let daemon = thread::spawn(move || serve(peer, client_id, host));
        (ControlClient::from_stream(client).unwrap(), daemon)
    };
    host.client_standing()
        .bind_agent(1, Lineage(TerminalId::new()), Authority::default())
        .unwrap();
    let (mut agent, daemon) = connect(1);

    let introduced = home.path().join("introduced").join("phones.json");
    let key = PublicKey::ed25519(&[1; 32]);
    let own: crate::device::DeviceId = uuid::Uuid::new_v4().to_string().parse().unwrap();
    let request = serde_json::json!({
        "version": 1, "device": own, "key": key.openssh(), "name": "Pixel 9",
        "allowed": Allowed::asked(),
    })
    .to_string();
    introductions::receive(
        &introduced,
        &mut agent,
        Some(own),
        &keys,
        std::path::Path::new("/x/cagents"),
        request.as_bytes(),
        || unreachable!("it is refused before anything is read"),
    )
    .unwrap_err();
    let request =
        serde_json::json!({ "version": 1, "device": own, "key": key.openssh() }).to_string();
    introductions::give_up(
        &introduced,
        &mut agent,
        Some(own),
        &keys,
        request.as_bytes(),
    )
    .unwrap_err();
    // Neither can it take a phone out of `authorized_keys`.
    let line = pairing::bridge_command(std::path::Path::new("/x/cagents"), &key).unwrap();
    keys.add_phone(&key, "Pixel 9", &line).unwrap();
    phones::unpair(Ok(&mut agent), &keys, &key).unwrap_err();
    assert_eq!(keys.phones().unwrap().len(), 1);
    std::fs::remove_file(keys.path()).unwrap();
    assert!(!introduced.parent().unwrap().exists());
    assert!(!keys.path().exists());
    drop(agent);
    daemon.join().unwrap();
}

/// When something else manages `authorized_keys`, the person can still allow
/// a phone in it and cut one off.
#[test]
fn a_phone_in_a_linked_authorized_keys_can_be_allowed_and_cut_off() {
    use crate::{
        control::ControlClient,
        mobile::{
            access::{Allowed, Claim, Reply, Request},
            pairing::{AuthorizedKeys, PublicKey},
            phones,
        },
    };

    let (_, host) = panic_test_host("phones-linked-keys");
    let home = tempfile::tempdir().unwrap();
    let keys = AuthorizedKeys::in_home(home.path());
    let record = home.path().join("data").join("phones.json");
    host.phone_access().open(record, Ok(keys.clone()));
    let mut daemons = Vec::new();
    let mut connect = |client_id| {
        let (client, peer) = UnixStream::pair().unwrap();
        let host = Arc::clone(&host);
        daemons.push(thread::spawn(move || serve(peer, client_id, host)));
        ControlClient::from_stream(client).unwrap()
    };
    let recorded = |daemon: &mut ControlClient| phones::recorded(daemon).unwrap().len();

    let key = PublicKey::ed25519(&[1; 32]);
    let cli = std::path::Path::new("/x/cagents");
    keys.add_phone(&key, "Pixel 9", "/x/cagents daemon bridge --mobile")
        .unwrap();
    let managed = home.path().join("managed_keys");
    std::fs::rename(keys.path(), &managed).unwrap();
    std::os::unix::fs::symlink(&managed, keys.path()).unwrap();
    let phone = keys.phones().unwrap().remove(0);

    let mut person = connect(1);
    let error =
        phones::allow_paired(&mut person, &keys, &phone, &Allowed::asked(), cli).unwrap_err();
    assert!(error.starts_with("Pixel 9 is allowed, but"), "{error}");
    let mut bridge = connect(2);
    let claim = Claim::Unnamed(Allowed::follow());
    assert_eq!(
        bridge.phone_access(Request::Connect { claim }).unwrap(),
        Some(Reply::Connected(Allowed::follow()))
    );

    let error = phones::unpair(Ok(connect(3)), &keys, &key).unwrap_err();
    assert!(
        error.starts_with("The phone can no longer connect"),
        "{error}"
    );
    bridge.wait_until_closed();
    assert_eq!(recorded(&mut person), 0);
    assert_eq!(keys.phones().unwrap(), [phone]);

    // A pairing whose line can't be written allows nothing.
    let error = phones::pair(&mut person, &key.fingerprint(), &Allowed::asked(), || {
        Err::<(), _>("The line can't be written.".into())
    })
    .unwrap_err();
    assert_eq!(error, "The line can't be written.");
    assert_eq!(recorded(&mut person), 0);
    drop(person);
    for daemon in daemons {
        daemon.join().unwrap();
    }
}

#[test]
fn device_relay_statuses_requires_negotiation_and_person_standing() {
    use crate::{
        agent_execution::{Authority, Lineage},
        control::{ControlClient, ControlError},
        device_trust::RelayStatuses,
        terminal_ipc::{capabilities::Capability, named::NamedEnvelope, read_frame, write_frame},
    };

    let (proof, host) = panic_test_host("named-device-relay-statuses");

    // 1. An unnegotiated connection (older client) is refused.
    let (mut stream, peer) = UnixStream::pair().unwrap();
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
    let daemon = thread::spawn({
        let host = Arc::clone(&host);
        move || serve(peer, 1, host)
    });
    write_frame(
        &mut stream,
        &ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 1,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: Some(proof.clone()),
                resume: Vec::new(),
            },
        },
    )
    .unwrap();
    let _: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
    let named = NamedEnvelope::new(
        PROTOCOL_VERSION,
        2,
        proof,
        Capability::DeviceRelayStatus,
        RelayStatuses,
    )
    .unwrap();
    write_frame(&mut stream, &named.wire()).unwrap();
    let refusal: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert_eq!(refusal.request_id, Some(2));
    assert!(matches!(
        refusal.message,
        ServerMessage::Error(error) if error.code == ProtocolErrorCode::InvalidRequest
    ));
    drop(stream);
    daemon.join().unwrap();

    // 2. A negotiated person connection succeeds.
    let (client, peer) = UnixStream::pair().unwrap();
    let person = thread::spawn(move || {
        let mut client = ControlClient::from_stream(client).unwrap();
        let statuses = client.device_relay_statuses().unwrap();
        assert_eq!(statuses, Some(Vec::new()));
    });
    serve(peer, 2, Arc::clone(&host));
    person.join().unwrap();

    // 3. An agent session's connection is refused with PermissionDenied.
    host.client_standing()
        .bind_agent(3, Lineage(TerminalId::new()), Authority::default())
        .unwrap();
    let (client, peer) = UnixStream::pair().unwrap();
    let agent = thread::spawn(move || {
        let mut client = ControlClient::from_stream(client).unwrap();
        let error = client.device_relay_statuses().unwrap_err();
        assert!(matches!(
            error,
            ControlError::Remote {
                code: ProtocolErrorCode::PermissionDenied,
                ..
            }
        ));
    });
    serve(peer, 3, Arc::clone(&host));
    agent.join().unwrap();
}

/// An agent's own connection can't let a linked computer answer the prompts
/// here. The guardrail refuses it whatever its approvals, which its own test
/// checks, before anything is read or written.
#[test]
fn an_agent_cannot_let_a_linked_computer_answer_prompts() {
    use crate::{
        agent_execution::{Authority, Lineage},
        automations::prompts::remote::{Decider, Request},
        control::{ControlClient, ControlError},
    };

    let (_proof, host) = panic_test_host("named-device-prompts");
    host.client_standing()
        .bind_agent(2, Lineage(TerminalId::new()), Authority::default())
        .unwrap();
    let (client, peer) = UnixStream::pair().unwrap();
    let agent = thread::spawn(move || {
        let mut client = ControlClient::from_stream(client).unwrap();
        let request = Request::SetAllowed {
            peer: uuid::Uuid::from_u128(1),
            deciders: vec![Decider {
                automation: uuid::Uuid::from_u128(3),
                name: "Permission reviewer".into(),
                choice: uuid::Uuid::from_u128(4),
            }],
        };
        let deadline = std::time::Instant::now() + HANDSHAKE_TIMEOUT;
        let error = client.device_prompts(request, deadline).unwrap_err();
        let ControlError::Remote { code, message, .. } = error else {
            panic!("{error:?}")
        };
        assert_eq!(code, ProtocolErrorCode::PermissionDenied);
        assert!(
            message.contains("Only the person chooses which computers' bots"),
            "{message}"
        );
    });
    serve(peer, 2, Arc::clone(&host));
    agent.join().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn handshake_records_linux_peer_confinement_from_socket() {
    const SOCKET_ENV: &str = "CAGENTS_TEST_HANDSHAKE_CONFINEMENT_SOCKET";
    if let Some(socket) = std::env::var_os(SOCKET_ENV) {
        let mut control =
            crate::control::ControlClient::connect(std::path::Path::new(&socket)).unwrap();
        let _ = control.daemon_status();
        return;
    }

    // 1. A non-hosted peer (`requires_session_authority == false`) skips Linux
    // confinement inspection and stays fail-closed (`false`).
    let (_, host) = panic_test_host("peer-confinement-handshake");
    let (client, server) = UnixStream::pair().unwrap();
    let server_host = Arc::clone(&host);
    let (observed_tx, observed_rx) = std::sync::mpsc::channel();
    let server_thread = thread::spawn(move || {
        serve_connection(
            server,
            7,
            server_host,
            |host, client_id, request, stream, transcript| {
                let _ = observed_tx.send(host.client_standing().peer_unconfined(client_id));
                process_wire_request(host, client_id, request, Some(stream), transcript)
            },
        );
    });
    let mut control = crate::control::ControlClient::from_stream(client).unwrap();
    let _ = control.daemon_status().unwrap();
    assert!(!observed_rx.recv_timeout(Duration::from_secs(5)).unwrap());
    drop(control);
    server_thread.join().unwrap();

    // 2. A hosted peer (direct child process, `requires_session_authority ==
    // true`) runs `socket_peer_confinement` and records its exact result.
    let dir = crate::fixture_tempdir().unwrap();
    let socket = dir.path().join("confinement.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "host::client::tests::handshake_records_linux_peer_confinement_from_socket",
            "--nocapture",
        ])
        .env(SOCKET_ENV, &socket)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (hosted_server, _) = listener.accept().unwrap();
    let expected = crate::daemon::peer_credentials(&hosted_server)
        .ok()
        .is_some_and(|peer| {
            crate::daemon::socket_peer_confinement(&hosted_server, peer).is_unconfined()
        });
    let (hosted_tx, hosted_rx) = std::sync::mpsc::channel();
    let hosted_host = Arc::clone(&host);
    let hosted_thread = thread::spawn(move || {
        serve_connection(
            hosted_server,
            8,
            hosted_host,
            |host, client_id, request, stream, transcript| {
                let _ = hosted_tx.send((
                    host.client_standing().requires_session_authority(client_id),
                    host.client_standing().peer_unconfined(client_id),
                ));
                process_wire_request(host, client_id, request, Some(stream), transcript)
            },
        );
    });
    let (requires_authority, unconfined) = hosted_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(requires_authority);
    assert_eq!(unconfined, expected);
    let _ = child.wait();
    hosted_thread.join().unwrap();
}
