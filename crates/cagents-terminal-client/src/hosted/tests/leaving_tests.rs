//! What becomes of the person's input when the daemon that hosts a terminal is
//! replaced: the scripted one here takes some of it and says that it leaves.
use cagents::terminal::{
    KeyModifiers, MouseAction, MouseButton, SearchMatch, TerminalKey,
    ipc::{DAEMON_TAKING_OVER, WireTerminalEvent},
};

use super::{
    input_rejection_tests::{MockHost, settle},
    *,
};

pub(super) fn pressed(key: TerminalKey, modifiers: KeyModifiers) -> KeyInput {
    KeyInput {
        action: KeyAction::Press,
        key,
        modifiers,
        text: None,
        unshifted_codepoint: None,
    }
}

pub(super) fn mouse(action: MouseAction, button: Option<MouseButton>, x: f32) -> MouseInput {
    MouseInput {
        action,
        button,
        modifiers: KeyModifiers::default(),
        x,
        y: 1.0,
        screen_width: 80,
        screen_height: 24,
        cell_width: 1,
        cell_height: 1,
        any_button_pressed: action == MouseAction::Press,
    }
}

/// One of each thing a person does to a terminal that must arrive once.
fn typed() -> Vec<ClientCommand> {
    let control = KeyModifiers {
        control: true,
        ..KeyModifiers::default()
    };
    vec![
        ClientCommand::Input(b"echo ".to_vec()),
        ClientCommand::Paste("two\nlines".into(), PasteOrigin::Clipboard),
        ClientCommand::Key(pressed(TerminalKey::Enter, KeyModifiers::default())),
        ClientCommand::Key(pressed(TerminalKey::Character('c'), control)),
        ClientCommand::Mouse(mouse(MouseAction::Press, Some(MouseButton::Left), 1.0)),
        ClientCommand::Mouse(mouse(MouseAction::Release, Some(MouseButton::Left), 1.0)),
    ]
}

fn requests(commands: &[ClientCommand], terminal_id: TerminalId) -> Vec<ClientRequest> {
    commands
        .iter()
        .map(|command| command.clone().into_request(terminal_id))
        .collect()
}

fn ask(mock: &MockHost, commands: Vec<ClientCommand>) {
    for command in commands {
        mock.handle.try_command(command).unwrap();
    }
}

/// Accepts the next `count` requests and returns them.
fn taken(mock: &mut MockHost, count: usize) -> Vec<ClientRequest> {
    (0..count)
        .map(|_| {
            let sent = mock.request();
            mock.response(sent.request_id, ServerResponse::Accepted);
            sent.request
        })
        .collect()
}

/// Nothing more was sent, and the person heard of nothing.
fn nothing_else(mock: &mut MockHost) {
    ask(mock, vec![ClientCommand::ClearScrollback]);
    assert!(matches!(
        taken(mock, 1).as_slice(),
        [ClientRequest::ClearTerminalScrollback { .. }]
    ));
    let heard: Vec<_> = mock.handle.events().try_iter().collect();
    assert!(heard.is_empty(), "{heard:?}");
    assert!(!mock.handle.take_typing_lost());
    assert!(!mock.handle.take_paste_held());
}

/// Wherever the daemon stops, what it answered is not sent again and what it
/// didn't is, in order and before what was typed while it was away. The last
/// answer comes right before its last word.
#[test]
fn what_a_leaving_daemon_did_not_answer_goes_to_the_next_once_and_in_order() {
    let commands = typed();
    for answered in 0..=commands.len() {
        let mut mock = MockHost::begin(false);
        mock.attach();
        let sent = requests(&commands, mock.session.id);
        ask(&mock, commands.clone());
        let ids: Vec<_> = sent
            .iter()
            .map(|expected| {
                let request = mock.request();
                assert_eq!(&request.request, expected);
                request.request_id
            })
            .collect();
        for id in &ids[..answered] {
            mock.response(*id, ServerResponse::Accepted);
        }
        mock.leave();
        assert!(mock.handle.attachment_expected());
        ask(
            &mock,
            vec![ClientCommand::Input(b"typed meanwhile".to_vec())],
        );
        mock.resume();
        mock.attach();

        let mut expected = sent[answered..].to_vec();
        expected.push(ClientRequest::Input {
            terminal_id: mock.session.id,
            bytes: b"typed meanwhile".to_vec(),
        });
        assert_eq!(
            taken(&mut mock, expected.len()),
            expected,
            "{answered} answered"
        );
        nothing_else(&mut mock);
        mock.stop();
    }
}

/// The daemon can be replaced again before it took anything, or before it
/// attached the terminal.
#[test]
fn input_outlives_several_daemons_that_leave_one_after_another() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    let commands = typed();
    let sent = requests(&commands, mock.session.id);
    ask(&mock, commands);
    for _ in 0..2 {
        // This one leaves with none of it answered, and the next one without
        // having attached the terminal.
        for expected in &sent {
            assert_eq!(&mock.request().request, expected);
        }
        mock.leave();
        mock.resume();
        mock.leave();
        mock.resume();
        mock.attach();
    }
    assert_eq!(taken(&mut mock, sent.len()), sent);
    nothing_else(&mut mock);
    mock.stop();
}

/// The person types on while the daemon goes. Whether that still reached its
/// socket or not, it arrives once.
#[test]
fn input_that_crosses_the_last_word_arrives_once() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    ask(&mock, vec![ClientCommand::Input(b"1".to_vec())]);
    let first = mock.request();
    let handle = mock.handle.clone();
    let typing = thread::spawn(move || {
        for number in 2..=60 {
            handle.input(number.to_string()).unwrap();
            thread::sleep(Duration::from_micros(200));
        }
    });
    mock.response(first.request_id, ServerResponse::Accepted);
    mock.leave();
    typing.join().unwrap();
    mock.resume();
    mock.attach();
    let arrived: Vec<_> = taken(&mut mock, 59)
        .into_iter()
        .map(|request| match request {
            ClientRequest::Input { bytes, .. } => String::from_utf8(bytes).unwrap(),
            other => panic!("{other:?}"),
        })
        .collect();
    let typed: Vec<_> = (2..=60).map(|number| number.to_string()).collect();
    assert_eq!(arrived, typed);
    nothing_else(&mut mock);
    mock.stop();
}

/// A write fails as soon as the daemon is gone, while its last answer and word
/// still wait to be read.
#[test]
fn a_connection_that_takes_nothing_more_is_read_to_its_last_word() {
    let (client, mut daemon) = UnixStream::pair().unwrap();
    let proof = proof("leaving");
    let terminal_id = TerminalId::new();
    let mut connection = ConnectionIo::new(client, terminal_id, PROTOCOL_VERSION).unwrap();
    let mut next_request_id = 2;
    let mut pending = BTreeMap::new();
    let mut input =
        |connection: &mut ConnectionIo, pending: &mut BTreeMap<u64, PendingRequest>, text: &str| {
            let command = ClientCommand::Input(text.into());
            connection.send(
                &proof,
                &mut next_request_id,
                pending,
                PendingRequest::Command(command.clone()),
                command.into_request(terminal_id),
            );
        };
    input(&mut connection, &mut pending, "taken");
    let taken: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
    let answer = ServerEnvelope {
        version: PROTOCOL_VERSION,
        request_id: Some(taken.request_id),
        proof: proof.clone(),
        message: ServerMessage::Response {
            response: ServerResponse::Accepted,
        },
    };
    write_frame(&mut daemon, &answer).unwrap();
    let leaving = Leaving::envelope(PROTOCOL_VERSION, proof.clone()).unwrap();
    write_frame(&mut daemon, &leaving.wire()).unwrap();
    drop(daemon);

    input(&mut connection, &mut pending, "too late");
    let until = connection
        .finishing
        .expect("the daemon takes nothing more once it is gone");
    // Kept, though it isn't written.
    let stop = WorkerStop::default();
    let next = |connection: &ConnectionIo| wait_for_last_words(&stop, connection.incoming(), until);
    assert!(matches!(
        next(&connection),
        ClientWork::Server(envelope) if envelope.request_id == Some(taken.request_id)
    ));
    pending.remove(&taken.request_id);
    assert!(matches!(next(&connection), ClientWork::ServerLeaving));
    let unanswered = Unanswered::new(pending, true);
    assert!(matches!(
        unanswered.untaken.as_slice(),
        [ClientCommand::Input(bytes)] if bytes == b"too late"
    ));
}

/// Without the word nobody knows what a daemon took, so nothing it may have
/// taken is sent again. What it turned away it said it didn't take.
#[test]
fn a_connection_that_ends_without_the_word_says_what_may_be_lost() {
    let input = |text: &str| PendingRequest::Command(ClientCommand::Input(text.into()));
    let turned_away = |text: &str| PendingRequest::TurnedAway(ClientCommand::Input(text.into()));
    let ended = |sent: Vec<PendingRequest>, daemon_left| {
        let Unanswered {
            untaken,
            lost_typing,
        } = Unanswered::new((2..).zip(sent).collect(), daemon_left);
        let untaken: Vec<_> = untaken
            .into_iter()
            .map(|command| match command {
                ClientCommand::Input(bytes) => String::from_utf8(bytes).unwrap(),
                other => panic!("{other:?}"),
            })
            .collect();
        (untaken, lost_typing)
    };
    let both = || vec!["a".to_owned(), "b".to_owned()];
    assert_eq!(ended(vec![input("a"), input("b")], false), (vec![], 2));
    assert_eq!(ended(vec![input("a"), input("b")], true), (both(), 0));
    assert_eq!(
        ended(vec![turned_away("a"), turned_away("b")], false),
        (both(), 0)
    );
    assert_eq!(
        ended(vec![turned_away("a"), input("b")], false),
        (vec![], 2),
        "the second could have been taken without the first"
    );
    assert_eq!(ended(vec![turned_away("a"), input("b")], true), (both(), 0));
    let overtaken = |text: &str| PendingRequest::Overtaken(ClientCommand::Input(text.into()));
    assert_eq!(
        ended(vec![overtaken("a"), turned_away("c")], true),
        (vec![], 2),
        "the daemon took what was typed between the two"
    );
    // A click that may be lost says nothing about what was typed.
    let click = ClientCommand::Mouse(mouse(MouseAction::Press, Some(MouseButton::Left), 1.0));
    assert_eq!(
        ended(
            vec![PendingRequest::Command(click), turned_away("a")],
            false
        ),
        (vec!["a".to_owned()], 0)
    );
}

/// A daemon that is stopping turns requests away before it does anything.
#[test]
fn input_that_a_stopping_daemon_turned_away_goes_to_the_next() {
    for says_so in [false, true] {
        let mut mock = MockHost::begin(false);
        mock.attach();
        let commands = typed();
        let sent = requests(&commands, mock.session.id);
        ask(&mock, commands);
        let ids: Vec<_> = sent.iter().map(|_| mock.request().request_id).collect();
        mock.response(ids[0], ServerResponse::Accepted);
        // Its last word speaks for one it didn't get to.
        let refused = if says_so {
            &ids[1..ids.len() - 1]
        } else {
            &ids[1..]
        };
        for id in refused {
            mock.send(
                Some(*id),
                ServerMessage::Error(ProtocolError::daemon_shutdown_committed()),
            );
        }
        if says_so {
            mock.leave();
        } else {
            mock.drop_connection();
        }
        mock.resume();
        mock.attach();
        assert_eq!(taken(&mut mock, sent.len() - 1), sent[1..]);
        nothing_else(&mut mock);
        mock.stop();
    }
}

/// A view asks for more than what the person types, and what it asks between two
/// keys is refused like them.
#[test]
fn whatever_a_stopping_daemon_refuses_first_no_input_is_lost() {
    for says_so in [false, true] {
        let mut mock = MockHost::begin(false);
        mock.attach();
        let sent = requests(&typed(), mock.session.id);
        let mut ids = Vec::new();
        for (place, command) in typed().into_iter().enumerate() {
            if place == 1 {
                mock.send(
                    None,
                    ServerMessage::Redraw {
                        terminal_id: mock.session.id,
                        generation: 7,
                    },
                );
                let snapshot = mock.request();
                assert!(matches!(snapshot.request, ClientRequest::Snapshot { .. }));
                ids.push(snapshot.request_id);
            }
            ask(&mock, vec![command]);
            ids.push(mock.request().request_id);
        }
        if says_so {
            ids.pop();
        }
        for id in ids {
            mock.send(
                Some(id),
                ServerMessage::Error(ProtocolError::daemon_shutdown_committed()),
            );
        }
        if says_so {
            mock.send(None, ServerMessage::HostShuttingDown);
            mock.leave();
        } else {
            mock.accept_next();
        }
        mock.resume();
        mock.attach();
        assert_eq!(taken(&mut mock, sent.len()), sent);
        nothing_else(&mut mock);
        mock.stop();
    }
}

/// While it takes over a daemon can attach a terminal and refuse everything else.
#[test]
fn a_daemon_that_attaches_before_it_serves_is_asked_again_in_silence() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    mock.leave();
    ask(&mock, vec![ClientCommand::Input(b"typed".to_vec())]);
    for _ in 0..3 {
        mock.greet();
        let view = mock.request();
        assert!(matches!(view.request, ClientRequest::SetVisibility { .. }));
        mock.attach();
        let input = mock.request();
        assert!(matches!(input.request, ClientRequest::Input { .. }));
        for id in [view.request_id, input.request_id] {
            mock.send(
                Some(id),
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    DAEMON_TAKING_OVER,
                    true,
                )),
            );
        }
        mock.accept_next();
        assert!(mock.handle.attachment_expected());
        assert!(mock.handle.events().try_iter().next().is_none());
    }
    mock.resume();
    mock.attach();
    assert!(matches!(
        taken(&mut mock, 1).as_slice(),
        [ClientRequest::Input { bytes, .. }] if bytes == b"typed"
    ));
    nothing_else(&mut mock);
    mock.stop();
}

#[test]
fn only_a_daemon_that_serves_starts_the_wait_for_one_over() {
    let mut reconnect = Reconnect::new();
    assert!(!reconnect.is_exhausted());
    let gone = reconnect.since.unwrap();
    let first = reconnect.pause(MAX_RECONNECT_DELAY);
    assert!(reconnect.pause(MAX_RECONNECT_DELAY) > first);
    reconnect.attached();
    assert_eq!(reconnect.since, Some(gone));
    reconnect.since = gone.checked_sub(ATTACHMENT_TIMEOUT);
    assert!(!reconnect.is_exhausted(), "the terminal was there once");
    reconnect.since = gone.checked_sub(RECONNECT_TIMEOUT);
    assert!(reconnect.is_exhausted());
    reconnect.served();
    assert!(!reconnect.is_exhausted());
    assert_eq!(reconnect.pause(MAX_RECONNECT_DELAY), first);
}

/// What was turned away can't go in front of what was then taken.
#[test]
fn input_that_was_overtaken_is_told_and_not_sent_late() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    ask(
        &mock,
        vec![
            ClientCommand::Input(b"first".to_vec()),
            ClientCommand::Input(b"second".to_vec()),
        ],
    );
    let (first, second) = (mock.request(), mock.request());
    mock.send(
        Some(first.request_id),
        ServerMessage::Error(ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            DAEMON_TAKING_OVER,
            true,
        )),
    );
    mock.response(second.request_id, ServerResponse::Accepted);
    mock.accept_next();
    mock.resume();
    mock.attach();
    assert!(mock.handle.take_typing_lost());
    nothing_else(&mut mock);
    mock.stop();
}

/// Neither what a view keeps nor what still waits to be taken in.
#[test]
fn nothing_that_waits_reaches_another_program() {
    let (commands, arriving) = crossbeam_channel::unbounded();
    let mut outbox = Outbox::new(arriving);
    let left = Some(MouseButton::Left);
    for _ in 0..3000 {
        for command in [
            ClientCommand::Input(b"x".to_vec()),
            ClientCommand::Mouse(mouse(MouseAction::Press, left, 1.0)),
        ] {
            commands.send(command).unwrap();
        }
    }
    commands.send(ClientCommand::ClearScrollback).unwrap();
    assert_eq!(outbox.forget_input(), Ok(3000));
    assert!(matches!(
        outbox.next(),
        Some(ClientCommand::ClearScrollback)
    ));
    assert!(outbox.next().is_none());
}

/// The clipboard can still be read when the terminal turns out to run another
/// program. Whoever finds that out first, the person hears of it.
#[cfg(feature = "ui")]
#[test]
fn what_waits_behind_a_paste_for_another_program_is_told() {
    for discarded_first in [false, true] {
        let mut mock = MockHost::begin(false);
        mock.attach();
        mock.worker(uuid::Uuid::new_v4());
        settle(&mut mock, 1);
        let surface = crate::TerminalSurface::from(mock.handle.clone());
        let paste = surface.reserve_input().unwrap();
        surface.input("behind it").unwrap();
        assert!(!surface.take_typing_lost());
        mock.leave();
        mock.turn = Some(DaemonTurn::FIRST.next());
        mock.resume();
        mock.attach();
        assert!(!surface.take_typing_lost(), "it can still be the same");
        mock.worker(uuid::Uuid::new_v4());
        settle(&mut mock, 1);
        if discarded_first {
            paste.discard();
        }
        assert!(surface.take_typing_lost());
        assert!(!surface.take_typing_lost());
        paste.paste("text".into(), PasteOrigin::Clipboard).unwrap();
        assert!(!surface.take_typing_lost());
        nothing_else(&mut mock);
        mock.stop();
    }
}

/// The window's next program doesn't know what was typed into this one, so this
/// one stays until all of it has arrived.
#[cfg(feature = "ui")]
#[test]
fn typing_waits_until_a_daemon_answers_it() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    let surface = crate::TerminalSurface::from(mock.handle.clone());
    assert!(!surface.typing_waiting());

    surface.input("one").unwrap();
    surface.input("two").unwrap();
    assert!(surface.typing_waiting());
    assert_eq!(taken(&mut mock, 1).len(), 1);
    settle(&mut mock, 1);
    mock.request();
    assert!(surface.typing_waiting(), "the second isn't answered");
    mock.leave();
    assert!(surface.typing_waiting(), "nobody is there to take it");
    mock.resume();
    mock.attach();
    assert_eq!(taken(&mut mock, 1).len(), 1);
    settle(&mut mock, 2);
    assert!(!surface.typing_waiting());

    let paste = surface.reserve_input().unwrap();
    assert!(
        surface.typing_waiting(),
        "the clipboard is still being read"
    );
    paste.release().unwrap();
    assert!(!surface.typing_waiting());

    surface.input("three").unwrap();
    mock.request();
    let _paste = surface.reserve_input().unwrap();
    assert!(surface.typing_waiting());
    mock.stop();
    assert!(!surface.typing_waiting(), "nothing can come of it any more");
}

/// The daemon that takes over says what runs in the terminal. What was typed for
/// one program must not reach another.
#[test]
fn input_goes_only_to_the_program_it_was_typed_for() {
    use std::io::Read;

    for replaced in [false, true] {
        let mut mock = MockHost::begin(false);
        mock.attach();
        let program = uuid::Uuid::new_v4();
        mock.worker(program);
        settle(&mut mock, 1);
        ask(&mock, typed());
        let sent = requests(&typed(), mock.session.id);
        for expected in &sent {
            assert_eq!(&mock.request().request, expected);
        }
        mock.leave();
        mock.turn = Some(DaemonTurn::FIRST.next());
        mock.resume();
        mock.attach();
        settle(&mut mock, 1);
        mock.stream.set_nonblocking(true).unwrap();
        let early = mock.stream.read(&mut [0]);
        assert!(
            matches!(&early, Err(error) if error.kind() == io::ErrorKind::WouldBlock),
            "{early:?}"
        );
        mock.stream.set_nonblocking(false).unwrap();

        if replaced {
            let next = uuid::Uuid::new_v4();
            mock.worker(next);
            settle(&mut mock, 2);
            let runs = *mock
                .handle
                .inner
                .published
                .execution_instance
                .lock()
                .unwrap();
            assert_eq!(runs, Some(next));
            assert!(mock.handle.take_typing_lost());
            assert!(mock.handle.attachment_expected());
        } else {
            mock.worker(program);
            assert_eq!(taken(&mut mock, sent.len()), sent);
        }
        nothing_else(&mut mock);
        mock.stop();
    }
}

/// While no daemon is there only how the view is now counts, not how it came to
/// be so.
#[test]
fn of_movements_while_the_daemon_is_away_the_newest_counts() {
    let size = |columns| TerminalSize {
        columns,
        rows: 10,
        cell_width_px: 8,
        cell_height_px: 16,
    };
    let mut mock = MockHost::begin(false);
    mock.attach();
    let left = Some(MouseButton::Left);
    ask(
        &mock,
        vec![
            ClientCommand::Resize(size(100)),
            ClientCommand::Focus(false),
            ClientCommand::Mouse(mouse(MouseAction::Press, left, 1.0)),
        ],
    );
    for _ in 0..3 {
        mock.request();
    }
    mock.leave();
    ask(
        &mock,
        vec![
            ClientCommand::Mouse(mouse(MouseAction::Motion, left, 2.0)),
            ClientCommand::Resize(size(110)),
            ClientCommand::Mouse(mouse(MouseAction::Motion, left, 3.0)),
            ClientCommand::Mouse(mouse(MouseAction::Press, Some(MouseButton::WheelUp), 3.0)),
            ClientCommand::Mouse(mouse(MouseAction::Motion, left, 4.0)),
            ClientCommand::Focus(true),
            ClientCommand::Resize(size(120)),
            ClientCommand::Mouse(mouse(MouseAction::Release, left, 4.0)),
        ],
    );
    let restored = mock.resume_view();
    assert!(
        matches!(
            restored.as_slice(),
            [
                ClientRequest::Resize { size: newest, .. },
                ClientRequest::Focus { focused: true, .. },
            ] if *newest == WireTerminalSize::from(size(120))
        ),
        "{restored:?}"
    );
    mock.attach();
    let clicked = [
        ClientCommand::Mouse(mouse(MouseAction::Press, left, 1.0)),
        ClientCommand::Mouse(mouse(MouseAction::Motion, left, 4.0)),
        ClientCommand::Mouse(mouse(MouseAction::Release, left, 4.0)),
    ];
    let clicked = requests(&clicked, mock.session.id);
    assert_eq!(taken(&mut mock, clicked.len()), clicked);
    nothing_else(&mut mock);
    mock.stop();
}

/// A daemon that has the terminal's connection but not yet the terminal says so
/// and is asked again. Its pane shows what it did, and what is typed waits.
#[test]
fn a_terminal_still_being_taken_over_is_waited_for_in_silence() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    let frame = published_grid(1, "still here");
    mock.send(
        None,
        ServerMessage::Snapshot {
            terminal_id: mock.session.id,
            snapshot: TerminalSnapshot::full(&frame),
        },
    );
    mock.event(1, WireTerminalEvent::Bell);
    assert_eq!(
        mock.handle.events().recv_timeout(Duration::from_secs(2)),
        Ok(TerminalEvent::Bell)
    );
    mock.leave();
    ask(&mock, vec![ClientCommand::Input(b"typed".to_vec())]);
    for _ in 0..3 {
        mock.resume();
        mock.send(
            Some(mock.attachment),
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                DAEMON_TAKING_OVER,
                true,
            )),
        );
        assert!(
            read_frame::<ClientEnvelope>(&mut mock.stream)
                .unwrap()
                .is_none()
        );
        mock.accept_next();
        assert!(mock.handle.attachment_expected());
        assert!(!mock.handle.has_current_attachment());
        assert_eq!(mock.handle.frame().generation, 1);
        assert!(!mock.handle.frame().detached);
        assert!(mock.handle.events().try_iter().next().is_none());
    }
    mock.resume();
    mock.attach();
    assert!(matches!(
        taken(&mut mock, 1).as_slice(),
        [ClientRequest::Input { bytes, .. }] if bytes == b"typed"
    ));
    nothing_else(&mut mock);
    mock.stop();
    assert!(!mock.handle.attachment_expected());
}

/// What a caller waits for is asked of the next daemon too, rather than told as
/// failed when nothing went wrong.
#[test]
fn a_copy_and_a_shutdown_are_asked_of_the_next_daemon() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    let copy = uuid::Uuid::new_v4();
    mock.handle
        .copy_selection(
            copy,
            SearchMatch {
                start_row: 0,
                start_column: 0,
                end_row: 0,
                end_column: 3,
            },
        )
        .unwrap();
    assert!(matches!(
        mock.request().request,
        ClientRequest::CopyTerminalSelection { request, .. } if request == copy
    ));
    let handle = mock.handle.clone();
    let shutdown = thread::spawn(move || handle.shutdown());
    assert!(matches!(
        mock.request().request,
        ClientRequest::ShutdownTerminal { .. }
    ));
    mock.leave();
    mock.resume();
    mock.attach();
    assert!(matches!(
        taken(&mut mock, 2).as_slice(),
        [
            ClientRequest::CopyTerminalSelection { request, .. },
            ClientRequest::ShutdownTerminal { .. },
        ] if *request == copy
    ));
    assert_eq!(shutdown.join().unwrap(), Ok(()));
    mock.event(
        1,
        WireTerminalEvent::ClipboardText {
            request: copy,
            text: "text".into(),
        },
    );
    assert_eq!(
        mock.handle.events().recv_timeout(Duration::from_secs(2)),
        Ok(TerminalEvent::ClipboardText {
            request: copy,
            result: Ok("text".into()),
        })
    );
    mock.stop();
}

/// A later daemon may say more than this client knows.
#[test]
fn a_named_frame_this_client_does_not_know_is_skipped() {
    let mut mock = MockHost::begin(false);
    mock.attach();
    let unknown = NamedEnvelope::new(
        PROTOCOL_VERSION,
        0,
        mock.proof.clone(),
        Capability::WorkspaceSequenceNamed,
        "something else",
    )
    .unwrap();
    write_frame(&mut mock.stream, &unknown.wire()).unwrap();
    nothing_else(&mut mock);
    mock.no_reconnect();
    mock.stop();
}

/// A daemon can leave while a recovered terminal is still being checked.
#[test]
fn a_checked_attachment_waits_for_the_next_daemon() {
    use cagents::terminal::ipc::capabilities::read_hello;

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = cagents::descriptor::bind(&socket).unwrap();
    let pinned = proof("recovery-daemon");
    let handle = HostedTerminalHandle::connect_recovered_at(
        socket,
        TerminalId::new(),
        pinned.clone(),
        uuid::Uuid::new_v4(),
        |_| {},
    )
    .unwrap();
    for _ in 0..2 {
        let mut stream = accept_connection(&listener);
        let hello = read_hello::<ClientEnvelope>(&mut stream, MAX_FRAME_BYTES)
            .unwrap()
            .unwrap();
        let offered = hello.capabilities.unwrap().unwrap();
        write_frame(
            &mut stream,
            &offered.with_frame(ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.envelope.request_id),
                proof: pinned.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: pinned.clone(),
                        resumed: Vec::new(),
                    },
                },
            }),
        )
        .unwrap();
        assert!(matches!(
            FrameCodec::new(MAX_FRAME_BYTES)
                .read_decoding(&mut stream, Frame::<ClientEnvelope>::decode)
                .unwrap()
                .unwrap(),
            Frame::Named(_)
        ));
        let leaving = Leaving::envelope(PROTOCOL_VERSION, pinned.clone()).unwrap();
        write_frame(&mut stream, &leaving.wire()).unwrap();
        assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
    }
    assert!(handle.attachment_expected());
    assert!(handle.events().try_iter().next().is_none());
}
