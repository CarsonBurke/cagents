//! Real Unix framing at the hosted adapter boundary; no daemon/provider starts.
use super::*;
use cagents::terminal::ipc::WireTerminalEvent;
use cagents::terminal::{
    KeyAction, KeyModifiers, MouseAction, MouseButton, SearchMatch, TerminalKey,
};

pub(super) struct MockHost {
    _directory: tempfile::TempDir,
    listener: UnixListener,
    pub(super) stream: UnixStream,
    pub(super) handle: HostedTerminalHandle,
    pub(super) proof: HostSessionProof,
    pub(super) session: TerminalSession,
    pub(super) attachment: u64,
    /// What it can do besides the baseline.
    pub(super) speaks: Capabilities,
    /// The turn that the next connection's reply names.
    pub(super) turn: Option<DaemonTurn>,
    wakes: Arc<AtomicUsize>,
}

/// Answers a connection's first request.
fn connected(stream: &mut UnixStream, id: u64, proof: &HostSessionProof, trailer: Trailer) {
    let connected = ServerEnvelope {
        version: PROTOCOL_VERSION,
        request_id: Some(id),
        proof: proof.clone(),
        message: ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: proof.clone(),
                resumed: Vec::new(),
            },
        },
    };
    write_frame(stream, &trailer.with_frame(connected)).unwrap();
}

impl MockHost {
    pub(super) fn begin(spawn: bool) -> Self {
        Self::speaking(spawn, Capabilities::default())
    }

    pub(super) fn speaking(spawn: bool, speaks: Capabilities) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("host.sock");
        let listener = cagents::descriptor::bind(&socket).unwrap();
        let proof = proof("input-admission");
        let session = session();
        let wakes = Arc::new(AtomicUsize::new(0));
        let wake = wakes.clone();
        let callback = move |_| {
            wake.fetch_add(1, Ordering::Relaxed);
        };
        let handle = if spawn {
            HostedTerminalHandle::attach_or_spawn_at(
                socket,
                session.clone(),
                TerminalSpawnOptions::default(),
                Some(proof.clone()),
                callback,
            )
        } else {
            HostedTerminalHandle::connect_at(socket, session.id, Some(proof.clone()), callback)
        }
        .unwrap();
        let mut stream = accept_connection(&listener);
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(
            matches!(&connect.request, ClientRequest::Connect { expected_host: Some(expected), .. } if expected == &proof)
        );
        connected(
            &mut stream,
            connect.request_id,
            &proof,
            Trailer {
                capabilities: speaks,
                turn: Some(DaemonTurn::FIRST),
                ..Trailer::default()
            },
        );
        let attachment: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert_eq!(attachment.proof, Some(proof.clone()));
        assert!(match &attachment.request {
            ClientRequest::Spawn {
                session: source, ..
            } => spawn && source.id == session.id,
            ClientRequest::Attach { terminal_id, .. } => !spawn && *terminal_id == session.id,
            _ => false,
        });
        let visibility: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(matches!(
            visibility.request,
            ClientRequest::SetVisibility { .. }
        ));
        let mut this = Self {
            _directory: directory,
            listener,
            stream,
            handle,
            proof,
            session,
            attachment: attachment.request_id,
            speaks,
            turn: Some(DaemonTurn::FIRST),
            wakes,
        };
        this.response(visibility.request_id, ServerResponse::Accepted);
        this
    }

    pub(super) fn attach(&mut self) {
        self.response(
            self.attachment,
            ServerResponse::Attached {
                terminal: TerminalDescriptor {
                    session: self.session.clone(),
                    generation: 0,
                    event_sequence: 0,
                    oldest_event_sequence: 1,
                    attached: true,
                    transcript: None,
                    activity: None,
                    agent_activity: None,
                    screen_lost_after_crash: false,
                    upgrade_sources: Vec::new(),
                    upgrade_relaunches: Vec::new(),
                    lineage: None,
                    title: None,
                },
            },
        );
        self.handle
            .wait_until_attached(Duration::from_secs(2))
            .unwrap();
        assert!(matches!(
            self.handle
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            TerminalEvent::ResumeHintChanged(_)
        ));
        assert!(self.handle.events().try_iter().next().is_none());
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.handle.current_attachment() != Ok(Some(self.proof.clone())) {
            assert!(Instant::now() < deadline, "not attached to this daemon");
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(self.handle.proof(), Some(self.proof.clone()));
    }

    pub(super) fn send(&mut self, request_id: Option<u64>, message: ServerMessage) {
        write_frame(
            &mut self.stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id,
                proof: self.proof.clone(),
                message,
            },
        )
        .unwrap();
    }
    pub(super) fn response(&mut self, id: u64, response: ServerResponse) {
        self.send(Some(id), ServerMessage::Response { response });
    }
    pub(super) fn refuse(&mut self, id: Option<u64>, code: ProtocolErrorCode, retryable: bool) {
        self.send(
            id,
            ServerMessage::Error(ProtocolError::new(
                code,
                "fixture admission refusal",
                retryable,
            )),
        );
    }
    pub(super) fn request(&mut self) -> ClientEnvelope {
        let request: ClientEnvelope = read_frame(&mut self.stream).unwrap().unwrap();
        assert_eq!(request.proof, Some(self.proof.clone()));
        request
    }
    pub(super) fn no_reconnect(&self) {
        assert!(
            matches!(cagents::descriptor::accept(&self.listener), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
    }
    pub(super) fn reconnect(&self) -> UnixStream {
        let mut next = accept_connection(&self.listener);
        let request: ClientEnvelope = read_frame(&mut next).unwrap().unwrap();
        assert!(
            matches!(request.request, ClientRequest::Connect { expected_host: Some(expected), .. } if expected == self.proof)
        );
        next
    }
    /// Ends the connection, and returns once the handle has opened another.
    pub(super) fn drop_connection(&mut self) {
        self.stream.shutdown(std::net::Shutdown::Both).unwrap();
        self.accept_next();
    }
    /// Waits for the connection the handle opens after it gave up this one.
    pub(super) fn accept_next(&mut self) {
        self.stream = accept_connection(&self.listener);
    }
    /// Says that the daemon leaves, and returns as [`Self::drop_connection`].
    pub(super) fn leave(&mut self) {
        let leaving = Leaving::envelope(PROTOCOL_VERSION, self.proof.clone()).unwrap();
        write_frame(&mut self.stream, &leaving.wire()).unwrap();
        self.drop_connection();
    }
    /// The connection just opened is to the next daemon, which has a proof of
    /// its own.
    pub(super) fn succeed(&mut self) {
        let turn = self.turn.map_or(DaemonTurn::FIRST, DaemonTurn::next);
        self.turn = Some(turn);
        self.proof = proof(&format!("turn {turn}"));
    }
    /// Takes the new connection as far as [`Self::begin`] does.
    pub(super) fn resume(&mut self) {
        let restored = self.resume_view();
        assert!(restored.is_empty(), "nothing to restore: {restored:?}");
    }
    /// Takes the new connection up to the request for the terminal.
    pub(super) fn greet(&mut self) {
        let connect: ClientEnvelope = read_frame(&mut self.stream).unwrap().unwrap();
        let ClientRequest::Connect { expected_host, .. } = connect.request else {
            panic!("not a greeting");
        };
        // A daemon refuses a view that insists on another one.
        assert!(expected_host.is_none_or(|expected| expected == self.proof));
        connected(
            &mut self.stream,
            connect.request_id,
            &self.proof,
            Trailer {
                capabilities: self.speaks,
                turn: self.turn,
                ..Trailer::default()
            },
        );
        let attachment = self.request();
        assert!(matches!(attachment.request, ClientRequest::Attach { .. }));
        self.attachment = attachment.request_id;
    }
    /// [`Self::resume`], returning what the handle restored ahead of the
    /// terminal's visibility.
    pub(super) fn resume_view(&mut self) -> Vec<ClientRequest> {
        self.greet();
        let mut restored = Vec::new();
        loop {
            let request = self.request();
            self.response(request.request_id, ServerResponse::Accepted);
            if matches!(request.request, ClientRequest::SetVisibility { .. }) {
                return restored;
            }
            restored.push(request.request);
        }
    }
    /// Says which worker runs the terminal, as follows each attachment.
    pub(super) fn worker(&mut self, instance: uuid::Uuid) {
        self.send(
            None,
            ServerMessage::TerminalWorker {
                terminal_id: self.session.id,
                instance,
            },
        );
    }
    pub(super) fn event(&mut self, sequence: u64, event: WireTerminalEvent) {
        self.send(
            None,
            ServerMessage::Event {
                terminal_id: self.session.id,
                sequence,
                event,
            },
        );
    }
    pub(super) fn stop(&self) {
        self.handle.stop_for_test();
        let worker = self.handle.inner.worker.lock().unwrap().take().unwrap();
        let (sent, received) = crossbeam_channel::bounded(1);
        let join = thread::spawn(move || {
            sent.send(worker.join().is_ok()).unwrap();
        });
        assert!(
            received
                .recv_timeout(Duration::from_secs(2))
                .expect("actual hosted worker must join after Stop")
        );
        join.join().unwrap();
    }
}

/// Returns once the handle has acted on everything sent to it before.
pub(super) fn settle(mock: &mut MockHost, sequence: u64) {
    mock.event(sequence, WireTerminalEvent::Bell);
    assert_eq!(
        mock.handle.events().recv_timeout(Duration::from_secs(2)),
        Ok(TerminalEvent::Bell)
    );
}

fn wait_for_rejection(mock: &MockHost) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while mock
        .handle
        .inner
        .published
        .input_rejection
        .lock()
        .unwrap()
        .is_none()
    {
        assert!(
            Instant::now() < deadline,
            "actual framed rejection was not retained"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

/// Text the daemon hasn't sent when the connection drops never comes, whether
/// or not it had accepted the copy.
#[test]
fn a_copy_the_connection_drops_on_is_reported_lost_once() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    let selection = SearchMatch {
        start_row: 0,
        start_column: 0,
        end_row: 0,
        end_column: 3,
    };
    for accepted in [false, true] {
        let request = uuid::Uuid::new_v4();
        mock.handle.copy_selection(request, selection).unwrap();
        let asked = mock.request();
        assert!(matches!(
            asked.request,
            ClientRequest::CopyTerminalSelection { .. }
        ));
        if accepted {
            mock.response(asked.request_id, ServerResponse::Accepted);
        }
        mock.drop_connection();
        let event = mock
            .handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(
            matches!(&event, TerminalEvent::ClipboardText { request: lost, result: Err(_) } if *lost == request),
            "{event:?}"
        );
        mock.resume();
        mock.attach();
    }

    // Text that came is not lost with a later connection.
    let request = uuid::Uuid::new_v4();
    mock.handle.copy_selection(request, selection).unwrap();
    let asked = mock.request();
    mock.response(asked.request_id, ServerResponse::Accepted);
    mock.event(
        1,
        WireTerminalEvent::ClipboardText {
            request,
            text: "text".into(),
        },
    );
    assert_eq!(
        mock.handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        TerminalEvent::ClipboardText {
            request,
            result: Ok("text".into()),
        }
    );
    mock.drop_connection();
    mock.resume();
    mock.attach();
}

#[test]
fn correlated_input_queue_full_keeps_attachment_and_never_replays_input() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    let commands = [
        ClientCommand::Input(b"rejected input".to_vec()),
        ClientCommand::Paste("rejected paste".into(), PasteOrigin::Clipboard),
        ClientCommand::Key(KeyInput {
            action: KeyAction::Press,
            key: TerminalKey::Character('x'),
            modifiers: KeyModifiers::default(),
            text: Some("x".into()),
            unshifted_codepoint: Some('x'),
        }),
        ClientCommand::Mouse(MouseInput {
            action: MouseAction::Press,
            button: Some(MouseButton::Left),
            modifiers: KeyModifiers::default(),
            x: 1.0,
            y: 1.0,
            screen_width: 80,
            screen_height: 24,
            cell_width: 1,
            cell_height: 1,
            any_button_pressed: true,
        }),
    ];
    let mut previous = mock.attachment;
    for command in commands {
        let operation = command.operation();
        let expected = command.into_request(mock.session.id);
        // Use the real public input APIs, not a fabricated PendingRequest.
        match &expected {
            ClientRequest::Input { bytes, .. } => mock.handle.input(bytes.clone()).unwrap(),
            ClientRequest::Paste { text, origin, .. } => {
                mock.handle.paste(text.clone(), *origin).unwrap()
            }
            ClientRequest::Key { input, .. } => mock.handle.key(input.clone()).unwrap(),
            ClientRequest::Mouse { input, .. } => mock.handle.mouse(*input).unwrap(),
            _ => unreachable!(),
        }
        let actual = mock.request();
        assert!(actual.request_id > previous);
        previous = actual.request_id;
        assert_eq!(
            serde_json::to_value(&actual.request).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        mock.refuse(Some(actual.request_id), ProtocolErrorCode::QueueFull, true);
        let event = mock
            .handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(
            matches!(event, TerminalEvent::InputRejected { operation: actual, message } if actual == operation && message.contains("input was not accepted"))
        );
        assert_eq!(mock.handle.proof(), Some(mock.proof.clone()));
        mock.handle.wait_until_attached(Duration::ZERO).unwrap();
        mock.no_reconnect();
    }
    mock.handle.input(b"next accepted input".to_vec()).unwrap();
    let next = mock.request();
    assert!(!mock.handle.take_input_resumed(), "nothing was taken yet");
    assert!(next.request_id > previous);
    assert!(
        matches!(next.request, ClientRequest::Input { terminal_id, bytes } if terminal_id == mock.session.id && bytes == b"next accepted input")
    );
    mock.response(next.request_id, ServerResponse::Accepted);
    // What was refused no longer needs saying, and that is told once.
    let deadline = Instant::now() + Duration::from_secs(2);
    while !mock.handle.take_input_resumed() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    mock.handle.input(b"another".to_vec()).unwrap();
    let another = mock.request();
    mock.response(another.request_id, ServerResponse::Accepted);
    mock.event(
        1,
        WireTerminalEvent::TitleChanged {
            title: "same live owner".into(),
        },
    );
    assert_eq!(
        mock.handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        TerminalEvent::TitleChanged("same live owner".into())
    );
    assert!(!mock.handle.take_input_resumed());
    mock.no_reconnect();
    mock.stop();
}

#[test]
fn clear_scrollback_refusals_and_acceptance_are_correlated_without_detaching() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    let mut sequence = 0;
    for (error, refusal) in [
        (
            Some((ProtocolErrorCode::QueueFull, true)),
            Some(TerminalCommandRefusal::Busy),
        ),
        (
            Some((ProtocolErrorCode::TerminalInputWorkerClosed, true)),
            Some(TerminalCommandRefusal::Stopped),
        ),
        (None, None),
        (
            Some((ProtocolErrorCode::TerminalOutputCompleted, false)),
            Some(TerminalCommandRefusal::Stopped),
        ),
    ] {
        mock.handle.clear_scrollback().unwrap();
        let clear = mock.request();
        assert!(
            matches!(clear.request, ClientRequest::ClearTerminalScrollback { terminal_id } if terminal_id == mock.session.id)
        );
        let queued = mock.handle.take_scrollback_clear_updates();
        assert!(!queued.accepted);
        assert!(queued.refusal.is_none());
        if let Some((code, retryable)) = error {
            mock.refuse(Some(clear.request_id), code, retryable);
        } else {
            mock.response(clear.request_id, ServerResponse::Accepted);
        }
        // The real completion event can follow the refusal on the same socket.
        let event = if matches!(error, Some((ProtocolErrorCode::TerminalOutputCompleted, _))) {
            TerminalEvent::Completed {
                exit_code: 0,
                signal: None,
                intentional: false,
            }
        } else {
            TerminalEvent::Bell
        };
        sequence += 1;
        mock.event(sequence, event.clone().into());
        assert_eq!(
            mock.handle
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            event
        );
        let updates = mock.handle.take_scrollback_clear_updates();
        assert_eq!(updates.accepted, refusal.is_none());
        assert_eq!(updates.refusal, refusal);
        assert_eq!(
            mock.handle.current_attachment().unwrap(),
            Some(mock.proof.clone())
        );
    }
    mock.handle
        .search(7, "retained history".into(), false)
        .unwrap();
    let search = mock.request();
    assert!(
        matches!(search.request, ClientRequest::SearchTerminal { request: 7, query, .. } if query == "retained history")
    );
    mock.response(search.request_id, ServerResponse::Accepted);
    let result = TerminalEvent::SearchResults {
        owner: None,
        request: 7,
        query: "retained history".into(),
        matches: vec![cagents::terminal::SearchMatch {
            start_row: 3,
            start_column: 0,
            end_row: 3,
            end_column: 15,
        }],
        truncated: false,
    };
    mock.event(sequence + 1, result.clone().into());
    assert_eq!(
        mock.handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        result,
    );
    assert_eq!(
        mock.handle.current_attachment().unwrap(),
        Some(mock.proof.clone())
    );
    mock.no_reconnect();
    mock.stop();
}

#[test]
fn clear_scrollback_keeps_proof_and_connection_failures_on_the_recovery_path() {
    for code in [
        ProtocolErrorCode::ProofMismatch,
        ProtocolErrorCode::QueueFull,
    ] {
        let mut mock = MockHost::begin(false);
        mock.attach();
        mock.handle.clear_scrollback().unwrap();
        let request_id = mock.request().request_id;
        let proof_failure = code == ProtocolErrorCode::ProofMismatch;
        mock.refuse(proof_failure.then_some(request_id), code, !proof_failure);
        if proof_failure {
            assert!(matches!(
                mock.handle
                    .events()
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap(),
                TerminalEvent::Error {
                    operation: "clear terminal scrollback",
                    ..
                }
            ));
            assert!(mock.handle.current_attachment().is_err());
        } else {
            drop(mock.reconnect());
            assert!(mock.handle.events().try_iter().next().is_none());
        }
        let updates = mock.handle.take_scrollback_clear_updates();
        assert!(!updates.accepted);
        assert!(updates.refusal.is_none());
        mock.stop();
    }
}

#[test]
fn saturated_event_queue_retains_coalesced_rejection_without_blocking_shutdown_or_stop() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    for sequence in 1..=EVENT_CAPACITY as u64 {
        mock.event(sequence, WireTerminalEvent::Bell);
    }
    mock.handle.input(b"not accepted".to_vec()).unwrap();
    let input = mock.request();
    mock.refuse(Some(input.request_id), ProtocolErrorCode::QueueFull, true);
    wait_for_rejection(&mock);
    mock.handle
        .paste("also not accepted", PasteOrigin::Clipboard)
        .unwrap();
    let paste = mock.request();
    assert!(matches!(paste.request, ClientRequest::Paste { .. }));
    mock.refuse(Some(paste.request_id), ProtocolErrorCode::QueueFull, true);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if mock
            .handle
            .inner
            .published
            .input_rejection
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(_, operation, _)| *operation == "send terminal input")
        {
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    // This real control must round-trip BEFORE the UI drains its full inbox.
    let handle = mock.handle.clone();
    let (finished, result) = crossbeam_channel::bounded(1);
    let shutdown = thread::spawn(move || {
        finished.send(handle.shutdown()).unwrap();
    });
    let request = mock.request();
    assert!(
        matches!(request.request, ClientRequest::ShutdownTerminal { terminal_id } if terminal_id == mock.session.id)
    );
    mock.response(request.request_id, ServerResponse::Accepted);
    assert_eq!(result.recv_timeout(Duration::from_secs(2)).unwrap(), Ok(()));
    shutdown.join().unwrap();
    mock.no_reconnect();
    let before = mock.wakes.load(Ordering::Relaxed);
    let queued = mock.handle.events();
    assert!(
        mock.wakes.load(Ordering::Relaxed) > before,
        "full drain must enqueue another semantic turn"
    );
    assert_eq!(
        queued
            .try_iter()
            .filter(|event| matches!(event, TerminalEvent::Bell))
            .count(),
        EVENT_CAPACITY
    );
    assert!(matches!(
        mock.handle.events().try_recv().unwrap(),
        TerminalEvent::InputRejected {
            operation: "send terminal input",
            ..
        }
    ));
    assert!(
        mock.handle
            .inner
            .published
            .input_rejection
            .lock()
            .unwrap()
            .is_none()
    );
    assert!(mock.handle.events().try_recv().is_err());
    // A full channel with another retained rejection must not delay Stop/join.
    for sequence in EVENT_CAPACITY as u64 + 1..=2 * EVENT_CAPACITY as u64 {
        mock.event(sequence, WireTerminalEvent::Bell);
    }
    mock.handle.input(b"last rejected input".to_vec()).unwrap();
    let input = mock.request();
    mock.refuse(Some(input.request_id), ProtocolErrorCode::QueueFull, true);
    wait_for_rejection(&mock);
    mock.stop();
}

/// `ls -l ~/old` losing its `ls` would run something nobody typed.
#[test]
fn typing_after_a_dropped_connection_is_not_sent_without_its_beginning() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    mock.handle.input(b"ec".to_vec()).unwrap();
    // The host read it, and never said whether the terminal took it.
    mock.request();
    mock.drop_connection();
    mock.handle.input(b"ho hello\n".to_vec()).unwrap();
    mock.handle.focus(true).unwrap();
    assert!(matches!(
        mock.resume_view().as_slice(),
        [ClientRequest::Focus { focused: true, .. }]
    ));
    mock.attach();
    settle(&mut mock, 1);
    assert!(mock.handle.take_typing_lost());
    assert!(!mock.handle.take_typing_lost(), "told once");
    // Typed on without a pause, it still belongs to what was lost.
    mock.handle.input(b"; rm old\n".to_vec()).unwrap();
    mock.handle.focus(false).unwrap();
    let kept = mock.request();
    assert!(matches!(
        kept.request,
        ClientRequest::Focus { focused: false, .. }
    ));
    mock.response(kept.request_id, ServerResponse::Accepted);
    assert!(!mock.handle.take_typing_lost(), "part of what was told");
    assert!(!mock.handle.take_paste_held(), "nothing was pasted");
    // So does a paste, which is told as not sent.
    mock.handle
        .paste("make deploy", PasteOrigin::Clipboard)
        .unwrap();
    mock.handle.focus(true).unwrap();
    let kept = mock.request();
    assert!(matches!(
        kept.request,
        ClientRequest::Focus { focused: true, .. }
    ));
    mock.response(kept.request_id, ServerResponse::Accepted);
    assert!(mock.handle.take_paste_held());
    assert!(!mock.handle.take_paste_held(), "told once");
    thread::sleep(TYPING_PAUSE + Duration::from_millis(100));
    mock.handle.input(b"seen again".to_vec()).unwrap();
    let typed = mock.request();
    assert!(matches!(typed.request, ClientRequest::Input { bytes, .. } if bytes == b"seen again"));
    mock.stop();
}

/// Told of the loss while the connection is still down, someone pauses and
/// types a new command. It is held back too, so they are told again.
#[test]
fn a_command_typed_anew_before_the_connection_is_back_is_told_as_lost() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    mock.handle.input(b"ec".to_vec()).unwrap();
    mock.request();
    mock.drop_connection();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !mock.handle.take_typing_lost() {
        assert!(Instant::now() < deadline, "told while disconnected");
        thread::sleep(Duration::from_millis(1));
    }
    mock.handle.input(b"echo hello\n".to_vec()).unwrap();
    mock.resume();
    mock.attach();
    settle(&mut mock, 1);
    assert!(mock.handle.take_typing_lost(), "the new command went too");
    mock.stop();
}

/// A daemon that is replaced is back within a moment, and says then what the
/// agent does. Until it does, or the terminal is given up, what the agent did
/// last stands, rather than its row reading as if no agent were there.
#[test]
fn what_an_agent_did_last_stands_across_a_dropped_connection() {
    use cagents::agent::{Activity, ActivityState, Provider};
    let mut mock = MockHost::begin(false);
    mock.attach();
    let working = Some(Activity::new(Provider::Claude, ActivityState::Working));
    mock.event(
        1,
        WireTerminalEvent::AgentActivityChanged { activity: working },
    );
    assert_eq!(
        mock.handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        TerminalEvent::AgentActivityChanged(working)
    );
    mock.drop_connection();
    assert_eq!(mock.handle.agent_activity(), working);
    mock.resume();
    assert_eq!(mock.handle.agent_activity(), working);
    assert!(mock.handle.events().try_iter().next().is_none());
    mock.stop();
    assert_eq!(mock.handle.agent_activity(), None);
}

/// The daemon forgets a view with its connection. The view is still there,
/// and sees no change of its own to report.
#[test]
fn a_view_keeps_its_size_focus_and_place_across_a_dropped_connection() {
    let size = |columns| TerminalSize {
        columns,
        rows: 10,
        cell_width_px: 8,
        cell_height_px: 16,
    };
    let mut mock = MockHost::begin(false);
    let terminal_id = mock.session.id;
    mock.attach();
    mock.handle.resize(size(100)).unwrap();
    mock.handle.focus(true).unwrap();
    for _ in 0..2 {
        let sent = mock.request();
        mock.response(sent.request_id, ServerResponse::Accepted);
    }
    let mut frame = published_grid(1, "history");
    frame.scroll = cagents::terminal::ScrollSnapshot {
        total: 90,
        offset: 30,
        len: 10,
        ..Default::default()
    };
    mock.send(
        None,
        ServerMessage::Snapshot {
            terminal_id,
            snapshot: TerminalSnapshot::full(&frame),
        },
    );
    mock.event(1, WireTerminalEvent::Bell);
    assert_eq!(
        mock.handle.events().recv_timeout(Duration::from_secs(2)),
        Ok(TerminalEvent::Bell)
    );
    assert_eq!(mock.handle.snapshot().scroll.offset, 30);

    mock.drop_connection();
    mock.handle.resize(size(120)).unwrap();
    let restored = mock.resume_view();
    assert!(
        matches!(
            restored.as_slice(),
            [
                ClientRequest::Resize { size: restored, .. },
                ClientRequest::Scroll {
                    scroll: TerminalScroll::Row(30),
                    ..
                },
                ClientRequest::Focus { focused: true, .. },
            ] if *restored == WireTerminalSize::from(size(120))
        ),
        "as it is now: {restored:?}"
    );
    mock.stop();
}

/// Clicks and key releases say nothing about a command line.
#[test]
fn only_typing_counts_as_lost() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    mock.handle
        .key(KeyInput {
            action: KeyAction::Release,
            key: TerminalKey::Character('a'),
            modifiers: KeyModifiers::default(),
            text: None,
            unshifted_codepoint: Some('a'),
        })
        .unwrap();
    assert!(matches!(mock.request().request, ClientRequest::Key { .. }));
    mock.drop_connection();
    mock.resume();
    mock.attach();
    assert!(!mock.handle.take_typing_lost());
    mock.stop();
}

/// The terminal can't be reached again through this handle, so what waited
/// for it is told as lost, ahead of the failure that ends the handle.
#[test]
fn typing_that_waits_for_a_terminal_that_is_gone_is_told_as_lost() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    mock.drop_connection();
    mock.handle.input(b"make deploy\n".to_vec()).unwrap();
    let connect: ClientEnvelope = read_frame(&mut mock.stream).unwrap().unwrap();
    mock.send(
        Some(connect.request_id),
        ServerMessage::Error(ProtocolError::new(
            ProtocolErrorCode::ProofMismatch,
            "another daemon",
            false,
        )),
    );
    assert!(matches!(
        mock.handle.events().recv_timeout(Duration::from_secs(2)),
        Ok(TerminalEvent::Error { .. })
    ));
    assert!(mock.handle.take_typing_lost());
}

/// The daemon answers again but no longer has the terminal, so what was typed
/// meanwhile goes nowhere.
#[test]
fn typing_for_a_terminal_the_daemon_no_longer_has_is_told_as_lost() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    mock.drop_connection();
    mock.handle.input(b"make deploy\n".to_vec()).unwrap();
    mock.resume();
    mock.refuse(
        Some(mock.attachment),
        ProtocolErrorCode::TerminalNotFound,
        false,
    );
    assert!(matches!(
        mock.handle.events().recv_timeout(Duration::from_secs(2)),
        Ok(TerminalEvent::Error { .. })
    ));
    assert!(mock.handle.take_typing_lost());
    assert!(
        read_frame::<ClientEnvelope>(&mut mock.stream)
            .unwrap()
            .is_none()
    );
}

/// The next daemon hasn't got the terminal. The window recovers the pane by
/// itself when it hears that the connection failed, and not when a view did.
#[test]
fn a_terminal_the_next_daemon_does_not_have_is_a_lost_connection() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    mock.worker(uuid::Uuid::new_v4());
    mock.leave();
    mock.succeed();
    mock.handle.input(b"make deploy\n".to_vec()).unwrap();
    mock.resume();
    mock.refuse(
        Some(mock.attachment),
        ProtocolErrorCode::TerminalNotFound,
        false,
    );
    assert!(matches!(
        mock.handle.events().recv_timeout(Duration::from_secs(2)),
        Ok(TerminalEvent::Error {
            operation: "connect to cagents daemon",
            ..
        })
    ));
    assert!(mock.handle.take_typing_lost());
    assert!(
        read_frame::<ClientEnvelope>(&mut mock.stream)
            .unwrap()
            .is_none()
    );
}

/// Nothing was under way when the connection dropped, so what was typed
/// meanwhile is whole.
#[test]
fn typing_while_disconnected_is_sent_once_connected_again() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    mock.drop_connection();
    mock.handle.input(b"echo hello\n".to_vec()).unwrap();
    mock.resume();
    mock.attach();
    let typed = mock.request();
    assert!(
        matches!(typed.request, ClientRequest::Input { bytes, .. } if bytes == b"echo hello\n")
    );
    mock.stop();
}

#[test]
fn queue_full_outside_correlated_input_preserves_existing_failure_paths() {
    for kind in [
        "attach",
        "spawn",
        "control",
        "unsolicited",
        "unknown",
        "wrong-proof",
    ] {
        let mut mock = MockHost::begin(kind == "spawn");
        let request_id = if matches!(kind, "attach" | "spawn") {
            Some(mock.attachment)
        } else {
            mock.attach();
            match kind {
                "control" => {
                    mock.handle.focus(true).unwrap();
                    Some(mock.request().request_id)
                }
                "unsolicited" => None,
                "unknown" => Some(u64::MAX),
                "wrong-proof" => {
                    mock.handle
                        .input(b"must not be reclassified".to_vec())
                        .unwrap();
                    Some(mock.request().request_id)
                }
                _ => unreachable!(),
            }
        };
        if kind == "wrong-proof" {
            write_frame(
                &mut mock.stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id,
                    proof: proof("other-incarnation"),
                    message: ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::QueueFull,
                        "must not trust this refusal",
                        true,
                    )),
                },
            )
            .unwrap();
        } else {
            mock.refuse(request_id, ProtocolErrorCode::QueueFull, true);
        }
        let _next = mock.reconnect();
        let events = mock.handle.events().try_iter().collect::<Vec<_>>();
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, TerminalEvent::InputRejected { .. }))
        );
        // Only a refused request of the person's is theirs to know of. The
        // rest is tried again until the terminal is given up.
        assert_eq!(
            events
                .iter()
                .any(|event| matches!(event, TerminalEvent::Error { .. })),
            kind == "control",
            "{kind}: {events:?}"
        );
        assert!(mock.handle.attachment_expected(), "{kind}");
        mock.stop();
    }
}

#[test]
fn proof_auth_and_wire_errors_cannot_be_reclassified_as_input_refusals() {
    for code in [
        ProtocolErrorCode::ProofMismatch,
        ProtocolErrorCode::PermissionDenied,
    ] {
        let mut mock = MockHost::begin(false);
        let request_id = if code == ProtocolErrorCode::ProofMismatch {
            mock.attach();
            mock.handle.input(b"original input".to_vec()).unwrap();
            mock.request().request_id
        } else {
            mock.attachment
        };
        mock.refuse(
            Some(request_id),
            code,
            code == ProtocolErrorCode::ProofMismatch,
        );
        assert!(matches!(
            mock.handle
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            TerminalEvent::Error { .. }
        ));
        assert_eq!(
            mock.handle.events().recv_timeout(Duration::from_secs(2)),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected)
        );
        assert!(mock.handle.wait_until_attached(Duration::ZERO).is_err());
        mock.no_reconnect();
        mock.stop();
    }
    let mut mock = MockHost::begin(false);
    mock.attach();
    mock.handle.input(b"nonretryable refusal".to_vec()).unwrap();
    let input = mock.request();
    mock.refuse(Some(input.request_id), ProtocolErrorCode::QueueFull, false);
    assert!(matches!(
        mock.handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        TerminalEvent::Error { .. }
    ));
    mock.no_reconnect();
    mock.event(
        1,
        WireTerminalEvent::Error {
            operation: "write terminal input".into(),
            message: "The terminal input queue is full; input was not accepted.".into(),
        },
    );
    assert!(matches!(
        mock.handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        TerminalEvent::Error { .. }
    ));
    mock.stop();
}

#[test]
fn closed_input_admission_keeps_the_same_connection_for_actual_completion() {
    for refusal in [
        ProtocolError::terminal_input_worker_closed(),
        ProtocolError::terminal_output_completed(),
    ] {
        let mut mock = MockHost::begin(false);
        mock.attach();
        let key = KeyInput {
            action: KeyAction::Release,
            key: TerminalKey::Enter,
            modifiers: KeyModifiers::default(),
            text: None,
            unshifted_codepoint: None,
        };
        mock.handle.key(key.clone()).unwrap();
        let request = mock.request();
        assert!(
            matches!(request.request, ClientRequest::Key { terminal_id, input }
            if terminal_id == mock.session.id && input == key)
        );
        mock.send(Some(request.request_id), ServerMessage::Error(refusal));
        assert!(matches!(
            mock.handle.events().recv_timeout(Duration::from_secs(2)).unwrap(),
            TerminalEvent::InputRejected { operation: "release terminal key", message }
                if message.contains("this input was not sent") && !message.contains("queue is full")
        ));
        mock.handle.wait_until_attached(Duration::ZERO).unwrap();
        assert_eq!(mock.handle.proof(), Some(mock.proof.clone()));
        mock.no_reconnect();
        mock.event(
            1,
            WireTerminalEvent::Completed {
                exit_code: 17,
                signal: None,
                intentional: false,
            },
        );
        assert!(matches!(
            mock.handle
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            TerminalEvent::Completed {
                exit_code: 17,
                signal: None,
                intentional: false
            }
        ));
        // A distinct observational control is the next request: the refused
        // physical key is neither replayed nor silently acknowledged.
        mock.handle.focus(false).unwrap();
        let next = mock.request();
        assert!(next.request_id > request.request_id);
        assert!(
            matches!(next.request, ClientRequest::Focus { terminal_id, focused: false }
            if terminal_id == mock.session.id)
        );
        mock.response(next.request_id, ServerResponse::Accepted);
        mock.no_reconnect();
        mock.stop();
    }
}

#[test]
fn unavailable_refusals_require_the_exact_pre_effect_input_contract() {
    use ProtocolErrorCode::{
        TerminalInputWorkerClosed, TerminalOutputCompleted, TerminalUnavailable,
    };
    for (kind, code, message, retryable) in [
        (
            "input",
            TerminalUnavailable,
            "unknown partial input delivery",
            true,
        ),
        (
            "input",
            TerminalUnavailable,
            "the terminal worker has closed",
            true,
        ),
        (
            "input",
            TerminalInputWorkerClosed,
            "the terminal worker has closed",
            false,
        ),
        (
            "input",
            TerminalOutputCompleted,
            "terminal output has completed",
            true,
        ),
        (
            "attach",
            TerminalInputWorkerClosed,
            "the terminal worker has closed",
            true,
        ),
        (
            "control",
            TerminalInputWorkerClosed,
            "the terminal worker has closed",
            true,
        ),
        (
            "unsolicited",
            TerminalInputWorkerClosed,
            "the terminal worker has closed",
            true,
        ),
        (
            "unknown",
            TerminalInputWorkerClosed,
            "the terminal worker has closed",
            true,
        ),
        (
            "wrong-proof",
            TerminalInputWorkerClosed,
            "the terminal worker has closed",
            true,
        ),
        (
            "wrong-version",
            TerminalInputWorkerClosed,
            "the terminal worker has closed",
            true,
        ),
    ] {
        let mut mock = MockHost::begin(false);
        let request_id = if kind == "attach" {
            Some(mock.attachment)
        } else {
            mock.attach();
            match kind {
                "input" | "wrong-proof" | "wrong-version" => {
                    mock.handle.input(b"never replay".to_vec()).unwrap();
                    Some(mock.request().request_id)
                }
                "control" => {
                    mock.handle.focus(true).unwrap();
                    Some(mock.request().request_id)
                }
                "unsolicited" => None,
                "unknown" => Some(u64::MAX),
                _ => unreachable!(),
            }
        };
        write_frame(
            &mut mock.stream,
            &ServerEnvelope {
                version: if kind == "wrong-version" {
                    PROTOCOL_VERSION - 1
                } else {
                    PROTOCOL_VERSION
                },
                request_id,
                proof: if kind == "wrong-proof" {
                    proof("other-incarnation")
                } else {
                    mock.proof.clone()
                },
                message: ServerMessage::Error(ProtocolError::new(code, message, retryable)),
            },
        )
        .unwrap();
        if retryable {
            let _next = mock.reconnect();
        }
        if !matches!(kind, "input" | "control") {
            assert!(mock.handle.events().try_recv().is_err(), "{kind}");
        } else {
            let first = mock.handle.events().recv_timeout(Duration::from_secs(2));
            assert!(
                matches!(first, Ok(TerminalEvent::Error { message: actual, .. }) if actual == message)
            );
        }
        assert!(
            mock.handle
                .events()
                .try_iter()
                .all(|event| !matches!(event, TerminalEvent::InputRejected { .. }))
        );
        mock.stop();
    }
}

#[test]
fn full_event_inbox_preserves_mixed_pre_effect_refusals_and_completion() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    for sequence in 1..=EVENT_CAPACITY as u64 {
        mock.event(sequence, WireTerminalEvent::Bell);
    }
    mock.handle.input(b"queue refused".to_vec()).unwrap();
    let input = mock.request();
    mock.refuse(Some(input.request_id), ProtocolErrorCode::QueueFull, true);
    wait_for_rejection(&mock);
    mock.handle.input(b"closed refused".to_vec()).unwrap();
    let input = mock.request();
    mock.send(
        Some(input.request_id),
        ServerMessage::Error(ProtocolError::terminal_input_worker_closed()),
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if mock
            .handle
            .inner
            .published
            .input_rejection
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(_, _, reason)| *reason == InputRejectionReason::Coalesced)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "closed refusal must not block on the UI inbox"
        );
        thread::sleep(Duration::from_millis(1));
    }
    let queued = mock.handle.events();
    assert_eq!(
        queued
            .try_iter()
            .filter(|event| matches!(event, TerminalEvent::Bell))
            .count(),
        EVENT_CAPACITY
    );
    assert!(matches!(mock.handle.events().try_recv().unwrap(),
        TerminalEvent::InputRejected { operation: "send terminal input", message }
        if message == "Terminal input was refused before it was sent."));
    mock.event(
        EVENT_CAPACITY as u64 + 1,
        WireTerminalEvent::Completed {
            exit_code: 19,
            signal: None,
            intentional: false,
        },
    );
    assert!(matches!(
        mock.handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        TerminalEvent::Completed { exit_code: 19, .. }
    ));
    mock.no_reconnect();
    mock.stop();
}
