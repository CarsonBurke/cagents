//! Framed transport fixtures qualify the startup predicate, without a provider,
//! a daemon subprocess, native UI, or a background peer thread.
use super::*;
use crate::{
    model::{BootId, HostIncarnation, HostSessionId},
    terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
        ServerEnvelope, ServerMessage, ServerResponse, TerminalDescriptor, read_frame, write_frame,
    },
};
use cagents_terminal_client::HostedTerminalHandle;
use std::{
    io,
    os::unix::net::{UnixListener, UnixStream},
    thread,
};

fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("startup-fixture"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("current"),
    }
}

fn session() -> TerminalSession {
    let CardKind::Terminal(mut session) = crate::app::tests::terminal_card_state().kind else {
        unreachable!();
    };
    let proof = proof();
    session.continuity = TerminalContinuity::Live {
        host_session_id: proof.host_session_id,
        boot_id: proof.boot_id,
        host_incarnation: proof.host_incarnation,
    };
    session
}

fn descriptor(session: &TerminalSession) -> TerminalDescriptor {
    TerminalDescriptor {
        screen_lost_after_crash: false,
        session: session.clone(),
        generation: 0,
        event_sequence: 0,
        activity: None,
        agent_activity: None,
        upgrade_sources: Vec::new(),
        upgrade_relaunches: Vec::new(),
        lineage: None,
        title: None,
        oldest_event_sequence: 1,
        attached: true,
        transcript: None,
    }
}

fn accept(listener: &UnixListener) -> UnixStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                return stream;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "original client did not connect");
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("accept original client: {error}"),
        }
    }
}

fn read(stream: &mut UnixStream) -> ClientEnvelope {
    read_frame(stream).unwrap().expect("client request")
}

fn send(stream: &mut UnixStream, request_id: u64, message: ServerMessage) {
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

fn connect(stream: &mut UnixStream, resumed: Vec<TerminalDescriptor>) {
    let request = read(stream);
    assert!(matches!(request.request, ClientRequest::Connect { .. }));
    send(
        stream,
        request.request_id,
        ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: proof(),
                resumed,
            },
        },
    );
}

fn attach(stream: &mut UnixStream, session: &TerminalSession) -> ClientEnvelope {
    let request = read(stream);
    assert_eq!(request.proof, Some(proof()));
    assert!(
        matches!(request.request, ClientRequest::Attach { terminal_id, .. }
        if terminal_id == session.id)
    );
    request
}

fn acknowledge(stream: &mut UnixStream, request: &ClientEnvelope, session: &TerminalSession) {
    send(
        stream,
        request.request_id,
        ServerMessage::Response {
            response: ServerResponse::Attached {
                terminal: descriptor(session),
            },
        },
    );
}

fn wait_ready(surface: &TerminalSurface, session: &TerminalSession) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match terminal_surface_ready(session, surface) {
            Ok(true) => return,
            Ok(false) => {
                assert!(
                    Instant::now() < deadline,
                    "accepted terminal did not become ready"
                );
                thread::sleep(Duration::from_millis(1));
            }
            Err(reason) => panic!("accepted terminal failed: {reason:?}"),
        }
    }
}

#[test]
fn hibernated_startup_waits_for_fresh_exact_ack_after_socket_eof() {
    let directory = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(directory.path().join("daemon.sock")).unwrap();
    let session = session();
    let handle = HostedTerminalHandle::connect_at(
        directory.path().join("daemon.sock"),
        session.id,
        Some(proof()),
        |_| {},
    )
    .unwrap();
    // Keep one original handle across every real connection below. The old
    // historical API remains an explicit control, never a reconnect waiter.
    let surface = TerminalSurface::from(handle.clone());
    surface.hibernate().unwrap();
    assert!(surface.snapshot().detached);
    let mut first = accept(&listener);
    assert_eq!(surface.current_attachment(), Ok(None));
    assert!(!surface.has_current_attachment());
    connect(&mut first, Vec::new());
    let request = attach(&mut first, &session);
    assert_eq!(terminal_surface_ready(&session, &surface), Ok(false));
    assert_eq!(surface.host_proof(), None);
    acknowledge(&mut first, &request, &session);
    wait_ready(&surface, &session);
    assert_eq!(surface.current_attachment(), Ok(Some(proof())));
    assert!(surface.has_current_attachment());
    assert!(
        surface.snapshot().detached,
        "hibernation itself stays detached"
    );

    drop(first); // Actual EOF/reset causes the existing worker to retry.
    let mut second = accept(&listener);
    assert_eq!(
        surface.host_proof(),
        Some(proof()),
        "historical identity survives"
    );
    assert_eq!(
        surface.attachment_failure(),
        None,
        "retry is not a permanent refusal"
    );
    handle.wait_until_attached(Duration::ZERO).unwrap();
    assert_eq!(surface.current_attachment(), Ok(None));
    assert!(!surface.has_current_attachment());
    assert_eq!(terminal_surface_ready(&session, &surface), Ok(false));
    connect(&mut second, Vec::new());
    let request = attach(&mut second, &session);
    assert_eq!(
        surface.current_attachment(),
        Ok(None),
        "Connected is not an exact Attach ACK"
    );
    assert_eq!(terminal_surface_ready(&session, &surface), Ok(false));
    acknowledge(&mut second, &request, &session);
    wait_ready(&surface, &session);

    let mut other = session.clone();
    other.id = TerminalId::new();
    assert!(terminal_surface_ready(&other, &surface).is_err());
    let mut replaced = session.clone();
    replaced.continuity = TerminalContinuity::Live {
        host_session_id: HostSessionId::new("replacement"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("different"),
    };
    assert_eq!(
        terminal_surface_ready(&replaced, &surface),
        Err(Unready::Mismatch { attached: proof() }),
        "the exact terminal is attached, under a service its record does not name"
    );

    drop(second);
    let mut third = accept(&listener);
    assert_eq!(terminal_surface_ready(&session, &surface), Ok(false));
    connect(&mut third, vec![descriptor(&session)]);
    wait_ready(&surface, &session); // Real exact-ID resumed acceptance is sufficient.
    surface.stop_for_test();
    assert!(surface.current_attachment().is_err());
    assert!(!surface.has_current_attachment());
    drop(third);
}

#[test]
fn another_resumed_terminal_cannot_hide_the_actual_attach_refusal() {
    let directory = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(directory.path().join("daemon.sock")).unwrap();
    let session = session();
    let handle = HostedTerminalHandle::connect_at(
        directory.path().join("daemon.sock"),
        session.id,
        Some(proof()),
        |_| {},
    )
    .unwrap();
    let surface = TerminalSurface::from(handle);
    surface.hibernate().unwrap();
    let mut stream = accept(&listener);
    let mut other = session.clone();
    other.id = TerminalId::new();
    connect(&mut stream, vec![descriptor(&other)]);
    let request = attach(&mut stream, &session);
    assert_eq!(surface.current_attachment(), Ok(None));
    assert!(!surface.has_current_attachment());
    assert_eq!(terminal_surface_ready(&session, &surface), Ok(false));
    send(
        &mut stream,
        request.request_id,
        ServerMessage::Error(ProtocolError::new(
            ProtocolErrorCode::TerminalNotFound,
            "exact terminal refused",
            false,
        )),
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while surface.attachment_failure().is_none() {
        assert!(
            Instant::now() < deadline,
            "actual refusal was not published"
        );
        thread::sleep(Duration::from_millis(1));
    }
    let reason = surface.attachment_failure().unwrap();
    assert!(reason.contains("exact terminal refused"));
    assert_eq!(surface.current_attachment(), Err(reason.clone()));
    assert!(!surface.has_current_attachment());
    assert_eq!(
        terminal_surface_ready(&session, &surface),
        Err(Unready::Failed(reason.clone()))
    );
    surface.stop_for_test();
    assert_eq!(
        surface.current_attachment(),
        Err(reason),
        "first refusal survives stop"
    );
}

#[test]
fn oversized_terminal_refusal_fits_the_startup_handshake_without_losing_recovery() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let session = session();
    let mut card = crate::app::tests::terminal_card_state();
    card.kind = CardKind::Terminal(session.clone());
    app.cards.insert(card.id, CardRuntime::Loading);
    Arc::make_mut(&mut app.durable).cards = vec![card.clone()].into();
    let raw = format!("exact terminal refused\n\t{}", "多字\r\n  ".repeat(3000));
    app.startup_gate.opened = Some(Instant::now());
    for _ in 0..2 {
        app.startup_attach_failed(card.id, session.id, raw.clone());
        app.startup_gate.retries.expire_window();
    }
    let reason = app
        .startup_pane_check()
        .expect_err("exhausted attachment must be reported");
    assert!(reason.starts_with("1 saved pane could not reconnect"));
    assert!(reason.contains("exact terminal refused"));
    assert!(
        reason.contains("Open it to see why and what to do next"),
        "{reason}"
    );
    assert!(
        reason.contains(&format!("\u{201c}{}\u{201d}", card.title)),
        "named as its tab is: {reason}"
    );
    assert!(!reason.contains(&card.id.to_string()));
    assert!(
        reason.len() < 4096 - 128,
        "leave room for launch-handshake framing"
    );
    assert!(!reason.contains(['\r', '\n', '\t']));
    assert_eq!(
        app.startup_attach_exhausted(card.id),
        Some(raw.as_str()),
        "only the transport summary is bounded; original recovery detail remains"
    );
}

#[test]
fn the_startup_warning_follows_each_saved_terminal_until_it_attaches() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let mut panes = Vec::new();
    for (title, reason) in [
        ("Build shell", "build shell was refused"),
        ("Review shell", "review shell was refused"),
    ] {
        let session = session();
        let mut card = crate::app::tests::terminal_card_state();
        card.title = title.into();
        card.kind = CardKind::Terminal(session.clone());
        app.cards
            .insert(card.id, CardRuntime::Failed(reason.into()));
        let id = card.id;
        Arc::make_mut(&mut app.durable).cards.push(card);
        panes.push((id, session));
    }
    app.startup_gate = State::fixture_opened();
    drop(app.update(Message::VerifyStartupPanes));
    let key = NoticeKey::StartupPaneRecovery;
    let notice = |app: &Cagents| {
        app.notices
            .entries
            .iter()
            .find(|entry| entry.notice.key.as_ref() == Some(&NoticeKey::StartupPaneRecovery))
            .unwrap()
            .notice
            .clone()
    };
    let initial = notice(&app);
    assert!(
        initial
            .message
            .contains("2 saved panes could not reconnect")
    );
    assert!(initial.message.contains("Build shell") && initial.message.contains("Review shell"));
    let launcher_report = app.startup_gate.reported_notice().unwrap().to_owned();
    let unrelated = NoticeKey::UpdateVerification("update-fixture".into());
    app.notices.record(
        TransientNotice::warning(Raised::Background, "Update verification failed")
            .with_key(unrelated.clone()),
    );

    let mut attached = Vec::new();
    for (index, (card, session)) in panes.into_iter().enumerate() {
        let handle =
            HostedTerminalHandle::connect_at(&socket, session.id, Some(proof()), |_| {}).unwrap();
        let surface = TerminalSurface::from(handle);
        let mut stream = accept(&listener);
        connect(&mut stream, Vec::new());
        let request = attach(&mut stream, &session);
        app.cards
            .insert(card, CardRuntime::Terminal(surface.clone()));
        let before_ack = notice(&app);
        drop(app.update(Message::TerminalWake {
            card,
            generation: 0,
        }));
        assert_eq!(
            notice(&app),
            before_ack,
            "connection alone does not qualify"
        );
        acknowledge(&mut stream, &request, &session);
        wait_ready(&surface, &session);
        drop(app.update(Message::TerminalWake {
            card,
            generation: 0,
        }));
        if index == 0 {
            let remaining = notice(&app);
            assert!(
                remaining
                    .message
                    .contains("1 saved pane could not reconnect")
            );
            assert!(remaining.message.contains("Review shell"));
            assert!(!remaining.message.contains("Build shell"));
            assert_eq!(
                remaining.details.as_deref(),
                Some("review shell was refused")
            );
        } else {
            assert!(!app.notices.has(key.clone()));
        }
        assert!(app.notices.has(unrelated.clone()));
        assert_eq!(
            app.startup_gate.reported_notice(),
            Some(launcher_report.as_str())
        );
        attached.push((surface, stream));
    }
    for (surface, _) in &attached {
        surface.stop_for_test();
    }
}

#[test]
fn the_window_notice_keeps_the_components_reason_as_details() {
    let reason = format!(
        "{}1 pane did not reconnect.{DETAILS_LABEL}os error 111.",
        instance::UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX
    );
    let notice = incomplete_notice(&reason);
    assert_eq!(notice.message, "1 pane did not reconnect.");
    assert_eq!(notice.details.as_deref(), Some("os error 111"));
}

#[test]
fn a_pane_the_gate_gave_up_on_says_why_and_that_nothing_was_lost() {
    let known = unavailable_terminal_caption(Some("it changed while it was being checked"));
    assert!(known.contains("It changed while it was being checked."));
    assert!(known.contains("Nothing was closed or restarted"));
    assert!(unavailable_terminal_caption(None).contains("Nothing was closed or restarted"));
}

#[test]
fn the_window_notice_omits_the_launcher_prefix() {
    let reason = format!(
        "{}saved panes did not reconnect",
        instance::UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX
    );
    assert_eq!(
        incomplete_notice(&reason).message,
        "Saved panes did not reconnect"
    );
}

/// The launcher fixed its deadline when the inventory was announced, so a pane
/// settling must not bring this window's report forward.
#[test]
fn the_budget_does_not_shrink_as_panes_settle() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = crate::app::tests::terminal_card_state();
    app.cards.insert(card.id, CardRuntime::Loading);
    Arc::make_mut(&mut app.durable).cards = vec![card].into();
    let elapsed = launcher_budget(1) + Duration::from_secs(5);
    app.startup_gate = State::fixture_opened();
    app.startup_gate.budget = Some(launcher_budget(3));
    app.startup_gate.opened = Some(Instant::now() - elapsed);
    drop(app.update(Message::VerifyStartupPanes));
    assert!(!app.startup_gate.reported);

    app.startup_gate.budget = Some(launcher_budget(1));
    drop(app.update(Message::VerifyStartupPanes));
    assert!(app.startup_gate.reported);
}
