use super::*;
use crate::terminal::ipc::{
    ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage, ServerResponse,
    TerminalDescriptor, read_frame, write_frame,
};
#[test]
fn stale_success_same_terminal_never_sends_shutdown_to_the_winning_client() {
    assert_rejected_success_preserves_owner(false, false);
}
#[test]
fn stale_success_after_native_handoff_never_shuts_down_the_chat_owner() {
    assert_rejected_success_preserves_owner(true, false);
}
#[test]
fn current_retry_success_rejected_after_handoff_preserves_the_native_owner() {
    assert_rejected_success_preserves_owner(true, true);
}
fn assert_rejected_success_preserves_owner(native_owner: bool, current_operation: bool) {
    let (mut app, card, _source_directory) = super::super::tests::live_agent_app("codex");
    let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
        unreachable!()
    };
    let session = session.clone();
    let terminal = session.id;
    if native_owner {
        drop(app.update(Message::ChatUi(chat_ui::Action::Switch(card))));
        let ready =
            chat_ui::ready_message_for_pending_switch(&app, card, crate::chat::Snapshot::default());
        drop(app.update(ready));
        assert!(
            matches!(&app.card_state(card).unwrap().kind, CardKind::Chat(session) if session.id == terminal)
        );
    }
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let proof = HostSessionProof {
        host_session_id: "test-host".into(),
        boot_id: "test-boot".into(),
        host_incarnation: "test-incarnation".into(),
    };
    let descriptor = TerminalDescriptor {
        screen_lost_after_crash: false,
        session: session.clone(),
        generation: 0,
        event_sequence: 0,
        oldest_event_sequence: 1,
        attached: true,
        transcript: None,
        activity: None,
        agent_activity: None,
        upgrade_sources: Vec::new(),
        upgrade_relaunches: Vec::new(),
        lineage: None,
        title: None,
    };
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        write_frame(
            &mut stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: vec![descriptor],
                    },
                },
            },
        )
        .unwrap();
        let visibility: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(matches!(
            visibility.request,
            ClientRequest::SetVisibility { .. }
        ));
        write_frame(
            &mut stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(visibility.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Accepted,
                },
            },
        )
        .unwrap();
        ready_tx.send(()).unwrap();
        loop {
            match read_frame::<ClientEnvelope>(&mut stream) {
                Ok(Some(request)) => {
                    if matches!(request.request, ClientRequest::ShutdownTerminal { .. }) {
                        return true;
                    }
                    write_frame(
                        &mut stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(request.request_id),
                            proof: proof.clone(),
                            message: ServerMessage::Response {
                                response: ServerResponse::Accepted,
                            },
                        },
                    )
                    .unwrap();
                }
                Ok(None) | Err(_) => return false,
            }
        }
    });
    let handle = TerminalSurface::from(
        HostedTerminalHandle::connect_at(socket, terminal, None, |_| {}).unwrap(),
    );
    ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    if !native_owner {
        app.cards
            .insert(card, CardRuntime::Terminal(handle.clone()));
    }
    app.begin_terminal_start(card);
    let stale = uuid::Uuid::new_v4();
    app.terminal_failure.outstanding.insert(stale, card);
    if current_operation {
        app.terminal_failure.attempts.insert(
            card,
            Attempt {
                operation: stale,
                details: Details::capture(&session, None),
            },
        );
    }
    drop(app.update_terminal_failure(Action::RetryFinished {
        card,
        operation: stale,
        terminal,
        result: Ok(Box::new(StartedTerminal {
            handle,
            session,
            spawned: true,
            save_failure: None,
        })),
    }));
    assert!(app.terminal_runtime_claims(terminal));
    if native_owner {
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Chat(_))));
    } else {
        assert!(matches!(
            app.cards.get(&card),
            Some(CardRuntime::Terminal(_))
        ));
    }
    assert!(!app.terminal_start_in_flight(card));
    assert!(
        !server.join().unwrap(),
        "stale success shut down the winning hosted PTY"
    );
}
