use std::{
    io,
    os::unix::net::{UnixListener, UnixStream},
};

use super::*;
use crate::mobile_bridge::{Lines, Outgoing, write_lines};
use cagents::{
    agent::ActivityState,
    agent_execution::{Lineage, Operation, Reply, directory},
    model::{BootId, HostIncarnation, HostSessionId, LaunchRecipe},
    terminal::{
        CellSnapshot, CellStyle, CellText, RowSnapshot,
        ipc::{
            ClientEnvelope, ClientRequest, FrameError, PROTOCOL_VERSION, ServerEnvelope,
            ServerMessage, ServerResponse, TerminalDescriptor, TerminalSnapshot,
            TerminalVisibility, WireTerminalEvent, read_frame, write_frame,
        },
    },
};

const WAIT: Duration = Duration::from_secs(5);

fn row(text: &str) -> Arc<RowSnapshot> {
    Arc::new(RowSnapshot {
        cells: text
            .chars()
            .map(|ch| CellSnapshot {
                text: CellText::new(ch.encode_utf8(&mut [0; 4])),
                ..CellSnapshot::default()
            })
            .collect(),
        wrapped: false,
        hyperlinks: Vec::new(),
    })
}

pub(in crate::mobile_bridge) fn frame(generation: u64, rows: &[&str]) -> RenderSnapshot {
    RenderSnapshot {
        generation,
        columns: 80,
        rows: rows.len() as u16,
        lines: rows.iter().map(|text| row(text)).collect::<Vec<_>>().into(),
        ..RenderSnapshot::empty()
    }
}

#[test]
fn screen_clips_older_rows_and_long_unicode_lines_without_rendering_controls() {
    let long = "界".repeat(MAX_ROW_BYTES / 3 + 1);
    let mut rows = vec!["older"; MAX_ROWS + 1];
    for row in rows
        .iter_mut()
        .rev()
        .take(MAX_SCREEN_BYTES / MAX_ROW_BYTES + 2)
    {
        *row = &long;
    }
    *rows.last_mut().unwrap() = "  tail\t   ";
    let frame = frame(1, &rows);
    let screen = screen(TerminalId::new(), &frame, api::Activity::Working, Some(42));
    assert!(screen.clipped);
    assert_eq!(usize::from(screen.rows), rows.len());
    assert_eq!(screen.last_output_at, Some(42));
    assert_eq!(screen.lines.last().unwrap(), "  tail");
    assert!(screen.lines.len() < MAX_ROWS);
    assert!(screen.lines.iter().map(String::len).sum::<usize>() <= MAX_SCREEN_BYTES);
    assert!(screen.lines.iter().all(|line| line.len() <= MAX_ROW_BYTES));
}

#[test]
fn screen_keeps_grid_spacing_and_masks_invisible_cells() {
    let cell = |text: &str| CellSnapshot {
        text: CellText::new(text),
        ..Default::default()
    };
    let mut hidden = cell("s");
    hidden.style = CellStyle {
        invisible: true,
        ..Default::default()
    };
    let row = Arc::new(RowSnapshot {
        cells: vec![
            cell("界"),
            CellSnapshot::default(),
            hidden,
            CellSnapshot::default(),
            cell("x"),
        ],
        ..Default::default()
    });
    let frame = RenderSnapshot {
        columns: 5,
        rows: 1,
        lines: vec![row].into(),
        ..RenderSnapshot::empty()
    };
    assert_eq!(
        screen(TerminalId::new(), &frame, api::Activity::Idle, None).lines,
        ["界  x"]
    );
}

pub(in crate::mobile_bridge) fn next_line(lines: &Lines) -> api::ServerLine {
    match lines
        .outgoing
        .recv_timeout(WAIT)
        .expect("a line for the phone")
    {
        Outgoing::Line(line) => *line,
        Outgoing::TerminalScreen(pending) => api::ServerLine::Event(api::Event::TerminalScreen(
            pending.lock().unwrap().take().unwrap(),
        )),
        Outgoing::Exit => panic!("the bridge exited"),
    }
}

fn next_screen(lines: &Lines) -> api::TerminalScreen {
    let api::ServerLine::Event(api::Event::TerminalScreen(screen)) = next_line(lines) else {
        panic!("expected a terminal screen");
    };
    screen
}

pub(in crate::mobile_bridge) struct FakeDaemon {
    pub(in crate::mobile_bridge) stream: UnixStream,
    proof: HostSessionProof,
}

impl FakeDaemon {
    fn receive(&mut self) -> ClientEnvelope {
        read_frame(&mut self.stream).unwrap().expect("a request")
    }

    pub(in crate::mobile_bridge) fn send(
        &mut self,
        request_id: Option<u64>,
        message: ServerMessage,
    ) {
        self.try_send(request_id, message).unwrap();
    }

    /// [`Self::send`] to a client that may go at any time.
    pub(in crate::mobile_bridge) fn try_send(
        &mut self,
        request_id: Option<u64>,
        message: ServerMessage,
    ) -> Result<(), FrameError> {
        write_frame(
            &mut self.stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id,
                proof: self.proof.clone(),
                message,
            },
        )
    }

    pub(in crate::mobile_bridge) fn reply(&mut self, request_id: u64, response: ServerResponse) {
        self.send(Some(request_id), ServerMessage::Response { response });
    }
}

pub(in crate::mobile_bridge) fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("session"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    }
}

fn accept_directory_lookup(listener: &UnixListener, proof: &HostSessionProof) -> (FakeDaemon, u64) {
    let (stream, _) = cagents::descriptor::accept(listener).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut daemon = FakeDaemon {
        stream,
        proof: proof.clone(),
    };
    let connect = daemon.receive();
    assert!(matches!(connect.request, ClientRequest::Connect { .. }));
    daemon.reply(
        connect.request_id,
        ServerResponse::Connected {
            proof: proof.clone(),
            resumed: Vec::new(),
        },
    );
    let read = daemon.receive();
    assert!(matches!(
        read.request,
        ClientRequest::Agent {
            operation: Operation::Context {
                scope: directory::Scope::All,
                standing: false
            },
            ..
        }
    ));
    (daemon, read.request_id)
}

fn listed_terminal(session: TerminalId) -> ServerResponse {
    ServerResponse::Agent(Reply::Context(directory::Context {
        sessions: directory::Sessions {
            caller: None,
            scope: directory::Scope::All,
            sessions: vec![directory::Member {
                session: directory::Entry {
                    id: session,
                    surface: directory::Surface::Terminal,
                    provider: Some(Provider::Claude),
                    title: None,
                    channel: None,
                    view_scope: None,
                    channel_repository: None,
                    lineage_channel: None,
                    state: ActivityState::Working,
                    directory: None,
                    worktree: None,
                    project: None,
                    project_name: None,
                    delegation: None,
                    relation: directory::Relation::Peer,
                    lineage: Lineage(session),
                },
                exited: false,
                failure: None,
                active_at: None,
                limit: None,
                account: None,
                cache: None,
                context: None,
                request: None,
                background: None,
                standing: None,
            }],
        },
        lineage_channel: None,
    }))
}

#[test]
fn unwatch_cancels_a_stalled_terminal_directory_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = cagents::descriptor::bind(&socket).unwrap();
    let proof = proof();
    let (outbox, lines) = Outbox::new();
    let watch = Watch::start(1, TerminalId::new(), socket, proof.clone(), outbox).unwrap();
    let (mut lookup, _) = accept_directory_lookup(&listener, &proof);
    lookup
        .stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();

    // Do not answer the directory request. Unwatch shuts its socket down.
    drop(watch);
    assert!(
        read_frame::<ClientEnvelope>(&mut lookup.stream)
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        next_line(&lines),
        api::ServerLine::Error { id: Some(1), error } if error.code == api::ErrorCode::Unavailable
    ));
    assert!(lines.outgoing.try_recv().is_err());
}

/// The phone's acknowledgement releases the daemon's next capture, so it is
/// paced to what the phone can show. A frame held back is still acknowledged
/// when the interval ends, or the daemon would send the phone nothing more.
#[test]
fn the_phone_acknowledges_at_most_ten_frames_a_second_and_never_strands_the_last() {
    let start = Instant::now();
    let mut acknowledgement = Acknowledgement::default();
    assert_eq!(acknowledgement.take_due(1, start), Some(1));
    assert_eq!(
        acknowledgement.take_due(2, start + Duration::from_millis(10)),
        None
    );
    assert_eq!(
        acknowledgement.take_due(3, start + Duration::from_millis(60)),
        None
    );
    assert!(
        acknowledgement.due.recv_timeout(WAIT).is_ok(),
        "nothing wakes the watch to acknowledge the held-back frame"
    );
    assert_eq!(
        acknowledgement.take_due(3, start + ACKNOWLEDGEMENT_INTERVAL),
        Some(3)
    );
    // Nothing newer: nothing to acknowledge, and no timer left armed.
    assert_eq!(
        acknowledgement.take_due(3, start + 3 * ACKNOWLEDGEMENT_INTERVAL),
        None
    );
    assert!(acknowledgement.due.try_recv().is_err());
}

pub(in crate::mobile_bridge) fn accept_watch(
    listener: &UnixListener,
    proof: HostSessionProof,
    session: TerminalId,
    state: ActivityState,
) -> FakeDaemon {
    let (stream, _) = cagents::descriptor::accept(listener).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut daemon = FakeDaemon { stream, proof };
    let connect = daemon.receive();
    assert!(matches!(connect.request, ClientRequest::Connect { .. }));
    let mut terminal = TerminalDescriptor::relaunchable(
        session,
        LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: "/fixture/project".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        None,
    );
    terminal.attached = true;
    terminal.event_sequence = 2;
    terminal.agent_activity = Some(cagents::agent::Activity::new(Provider::Claude, state));
    daemon.reply(
        connect.request_id,
        ServerResponse::Connected {
            proof: daemon.proof.clone(),
            resumed: vec![terminal],
        },
    );
    let visible = daemon.receive();
    assert!(matches!(
        visible.request,
        ClientRequest::SetVisibility { terminal_id, visibility: TerminalVisibility::Visible }
            if terminal_id == session
    ));
    daemon.reply(visible.request_id, ServerResponse::Accepted);
    daemon
}

#[test]
fn watches_a_terminal_with_daemon_push_until_the_provider_leaves() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = cagents::descriptor::bind(&socket).unwrap();
    let session = TerminalId::new();
    let proof = proof();
    let (outbox, lines) = Outbox::new();
    let _watch = Watch::start(1, session, socket, proof.clone(), outbox).unwrap();
    let (mut lookup, request) = accept_directory_lookup(&listener, &proof);
    lookup.reply(request, listed_terminal(session));
    assert!(
        read_frame::<ClientEnvelope>(&mut lookup.stream)
            .unwrap()
            .is_none()
    );
    let mut daemon = accept_watch(&listener, proof, session, ActivityState::Working);

    // The descriptor describes the current agent. Older activity events
    // replayed ahead of the grid must not replace it or end this watch.
    for (sequence, activity) in [
        (1, None),
        (
            2,
            Some(cagents::agent::Activity::new(
                Provider::Codex,
                ActivityState::Idle,
            )),
        ),
    ] {
        daemon.send(
            None,
            ServerMessage::Event {
                terminal_id: session,
                sequence,
                event: WireTerminalEvent::AgentActivityChanged { activity },
            },
        );
    }
    daemon.send(
        None,
        ServerMessage::Redraw {
            terminal_id: session,
            generation: 1,
        },
    );
    let read = daemon.receive();
    assert!(matches!(
        read.request,
        ClientRequest::Snapshot { terminal_id, after_generation: 0 } if terminal_id == session
    ));

    let first = frame(1, &["running"]);
    let second = frame(2, &["finished"]);
    // The ordinary desktop transport pushes full and incremental snapshots.
    for (frame, snapshot, expected) in [
        (&first, TerminalSnapshot::full(&first), "running"),
        (&second, TerminalSnapshot::diff(&second, &first), "finished"),
    ] {
        if frame.generation == 1 {
            daemon.reply(
                read.request_id,
                ServerResponse::Snapshot {
                    terminal_id: session,
                    snapshot: Some(snapshot),
                },
            );
            assert_eq!(
                next_line(&lines),
                api::ServerLine::Ok {
                    id: 1,
                    reply: api::Reply::default()
                }
            );
        } else {
            daemon.send(
                None,
                ServerMessage::Snapshot {
                    terminal_id: session,
                    snapshot,
                },
            );
        }
        let screen = next_screen(&lines);
        assert_eq!(screen.session, session.to_string());
        assert_eq!(screen.activity, api::Activity::Working);
        assert_eq!(screen.lines, [expected]);
        let ack = daemon.receive();
        assert!(matches!(
            ack.request,
            ClientRequest::AcknowledgeRedraw { terminal_id, generation }
                if terminal_id == session && generation == frame.generation
        ));
        daemon.reply(ack.request_id, ServerResponse::Accepted);
    }

    daemon.send(
        None,
        ServerMessage::Event {
            terminal_id: session,
            sequence: 3,
            event: WireTerminalEvent::AgentActivityChanged {
                activity: Some(cagents::agent::Activity::new(
                    Provider::Claude,
                    ActivityState::Approval,
                )),
            },
        },
    );
    let screen = next_screen(&lines);
    assert_eq!(screen.activity, api::Activity::Waiting);
    assert_eq!(screen.lines, ["finished"]);

    daemon.send(
        None,
        ServerMessage::Event {
            terminal_id: session,
            sequence: 4,
            // Ordinary PTY exit clears provider activity before the exit event.
            event: WireTerminalEvent::AgentActivityChanged { activity: None },
        },
    );
    assert!(matches!(
        next_line(&lines),
        api::ServerLine::Event(api::Event::TerminalEnded(ending))
            if ending.session == session.to_string()
                && ending.message == "The terminal is no longer running this agent."
    ));
    // Even while the phone keeps its final text, the daemon attachment is gone.
    assert!(
        read_frame::<ClientEnvelope>(&mut daemon.stream)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_slow_phone_gets_only_the_latest_queued_screen_before_the_end() {
    let (outbox, lines) = Outbox::new();
    let publisher = Publisher {
        session: TerminalId::new(),
        state: Arc::new(Mutex::new(Some(State::Opening(1)))),
        pending: PendingScreen::default(),
        outbox: outbox.clone(),
    };
    for text in ["a", "b", "c"] {
        publisher.screen(screen(
            publisher.session,
            &frame(1, &[text]),
            api::Activity::Working,
            None,
        ));
    }
    publisher.finish(exited(0, None));
    assert_eq!(
        next_line(&lines),
        api::ServerLine::Ok {
            id: 1,
            reply: api::Reply::default()
        }
    );
    assert_eq!(next_screen(&lines).lines, ["c"]);
    assert!(matches!(
        next_line(&lines),
        api::ServerLine::Event(api::Event::TerminalEnded(_))
    ));
    assert!(lines.outgoing.try_recv().is_err());
    // Also run the real writer's slot branch.
    let pending = PendingScreen::default();
    outbox.terminal_screen(
        &pending,
        screen(publisher.session, &frame(2, &[]), api::Activity::Idle, None),
    );
    outbox.exit();
    let mut output = io::Cursor::new(Vec::new());
    write_lines(lines, &mut output);
    assert!(
        String::from_utf8(output.into_inner())
            .unwrap()
            .contains("\"event\":\"terminal_screen\"")
    );
}

#[test]
fn stopping_during_open_answers_once_and_fences_a_late_screen() {
    let (outbox, lines) = Outbox::new();
    let (stop, _stopped) = bounded(0);
    let session = TerminalId::new();
    let publisher = Publisher {
        session,
        state: Arc::new(Mutex::new(Some(State::Opening(3)))),
        pending: PendingScreen::default(),
        outbox,
    };
    let mut watch = Watch {
        session,
        _stop: stop,
        lookup: WatchSocket::default(),
        publisher: publisher.clone(),
        history: None,
        socket: PathBuf::new(),
        proof: proof(),
    };
    // Nothing above it is read before it is known to be an agent's.
    for (above, code) in [
        (None, api::ErrorCode::Unavailable),
        (Some("nowhere"), api::ErrorCode::BadRequest),
    ] {
        assert_eq!(watch.read_history(4, above).unwrap_err().code, code);
    }
    drop(watch);
    publisher.screen(screen(
        session,
        &frame(1, &["too late"]),
        api::Activity::Working,
        None,
    ));
    publisher.finish(exited(0, None));
    assert!(matches!(
        next_line(&lines),
        api::ServerLine::Error { id: Some(3), error } if error.code == api::ErrorCode::Unavailable
    ));
    assert!(lines.outgoing.try_recv().is_err());
}
