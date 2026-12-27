//! Typing into a terminal whose daemon records what the program got. The one
//! scripted here can stop anywhere, with or without its last word, and its
//! record can be there afterwards or not.
use std::collections::BTreeSet;

use cagents::terminal::{
    KeyModifiers, MouseAction, MouseButton, TerminalKey,
    ipc::{DAEMON_TAKING_OVER, WireTerminalEvent},
    typing::Known,
};

use super::{
    input_rejection_tests::MockHost,
    leaving_tests::{mouse, pressed},
    *,
};

const PROGRAM: uuid::Uuid = uuid::Uuid::from_u128(1);

/// A daemon with a program behind it, and what that daemon recorded.
struct Service {
    mock: MockHost,
    program: uuid::Uuid,
    /// What the program got.
    got: Vec<TypedInput>,
    settled: BTreeSet<u64>,
    known: Known,
}

impl Service {
    fn begin() -> Self {
        let records = Capabilities::only(Typing::CAPABILITY);
        let mut mock = MockHost::speaking(false, records);
        mock.attach();
        mock.worker(PROGRAM);
        let mut service = Self {
            mock,
            program: PROGRAM,
            got: Vec::new(),
            settled: BTreeSet::new(),
            known: Known::default(),
        };
        service.meet();
        service
    }

    /// The next thing typed, or the question before the first.
    fn typing(&mut self) -> (u64, Typing) {
        let frame = FrameCodec::new(MAX_FRAME_BYTES)
            .read_decoding(&mut self.mock.stream, Frame::<ClientEnvelope>::decode)
            .unwrap()
            .unwrap();
        let Frame::Named(frame) = frame else {
            panic!("not numbered");
        };
        assert_eq!(frame.capability(), Some(Typing::CAPABILITY));
        let typing: Typing = frame.decode_payload().unwrap();
        assert_eq!(typing.terminal, self.mock.session.id);
        (frame.request_id, typing)
    }

    fn reply(&mut self, request_id: u64) {
        self.answer(request_id, true);
    }

    /// The daemon can't take it, as something is missing before it.
    fn lacks(&mut self, request_id: u64) {
        self.answer(request_id, false);
    }

    fn answer(&mut self, request_id: u64, taken: bool) {
        let reply = NamedEnvelope::new(
            PROTOCOL_VERSION,
            request_id,
            self.mock.proof.clone(),
            Typing::CAPABILITY,
            TypingReply {
                execution: self.program,
                taken,
                known: self.known,
            },
        )
        .unwrap();
        write_frame(&mut self.mock.stream, &reply.wire()).unwrap();
    }

    fn meet(&mut self) {
        let (request, typing) = self.typing();
        assert_eq!(typing.input, None);
        self.reply(request);
        self.known.before = true;
        self.known.through = self.known.through.max(typing.first - 1);
    }

    /// Has the program get what was typed, unless it did before.
    fn take(&mut self, typing: Typing) {
        let input = typing.input.unwrap();
        self.known.through = self.known.through.max(typing.first - 1);
        assert_eq!(input.execution, Some(self.program));
        if input.number > self.known.through && self.settled.insert(input.number) {
            self.got.push(input.input);
        }
        while self.settled.contains(&(self.known.through + 1)) {
            self.known.through += 1;
        }
    }

    /// Takes and answers the next `count`.
    fn serve(&mut self, count: usize) {
        for _ in 0..count {
            let (request, typing) = self.typing();
            self.take(typing);
            self.reply(request);
        }
    }

    fn end(&mut self, leaves: bool) {
        if leaves {
            self.mock.leave();
        } else {
            self.mock.drop_connection();
        }
        self.mock.succeed();
    }

    /// The next daemon attaches the terminal.
    fn resume(&mut self) {
        self.mock.resume();
        self.mock.attach();
        self.mock.worker(self.program);
    }

    fn forget(&mut self) {
        self.settled.clear();
        self.known = Known::default();
    }

    fn type_all(&self, commands: &[ClientCommand]) {
        for command in commands {
            self.mock.handle.try_command(command.clone()).unwrap();
        }
    }

    fn type_text(&self, text: &str) {
        self.type_all(&[ClientCommand::Input(text.into())]);
    }

    fn turn_away(&mut self, request_id: u64) {
        let taking_over = ServerMessage::Error(ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            DAEMON_TAKING_OVER,
            true,
        ));
        self.mock.send(Some(request_id), taking_over);
    }

    fn expect_rejection(&mut self) {
        assert!(matches!(
            self.mock
                .handle
                .events()
                .recv_timeout(Duration::from_secs(2)),
            Ok(TerminalEvent::InputRejected { .. })
        ));
    }

    /// Nothing more was typed, and whether the person heard that something may
    /// be missing.
    fn finish(&mut self, lost: bool) {
        self.type_all(&[ClientCommand::ClearScrollback]);
        let asked = self.mock.request();
        assert!(matches!(
            asked.request,
            ClientRequest::ClearTerminalScrollback { .. }
        ));
        self.mock
            .response(asked.request_id, ServerResponse::Accepted);
        // It is the first event, and what was answered before it is settled.
        self.mock.event(1, WireTerminalEvent::Bell);
        assert_eq!(
            self.mock
                .handle
                .events()
                .recv_timeout(Duration::from_secs(2)),
            Ok(TerminalEvent::Bell)
        );
        assert_eq!(self.mock.handle.take_typing_lost(), lost);
        let unanswered = &self.mock.handle.inner.published.typing_unanswered;
        assert_eq!(unanswered.load(Ordering::Acquire), 0);
        self.mock.stop();
    }
}

/// One of each thing a person does to a terminal that must arrive once, and
/// what the program gets of it.
fn everything() -> (Vec<ClientCommand>, Vec<TypedInput>) {
    let control = KeyModifiers {
        control: true,
        ..KeyModifiers::default()
    };
    let enter = pressed(TerminalKey::Enter, KeyModifiers::default());
    let interrupt = pressed(TerminalKey::Character('c'), control);
    let click = mouse(MouseAction::Press, Some(MouseButton::Left), 1.0);
    let text = "two\nlines".to_owned();
    (
        vec![
            ClientCommand::Input(b"echo ".to_vec()),
            ClientCommand::Paste(text.clone(), PasteOrigin::Clipboard),
            ClientCommand::Key(enter.clone()),
            ClientCommand::Key(interrupt.clone()),
            ClientCommand::Mouse(click),
        ],
        vec![
            TypedInput::Bytes(b"echo ".to_vec()),
            TypedInput::Paste {
                text,
                origin: PasteOrigin::Clipboard,
            },
            TypedInput::Key(enter),
            TypedInput::Key(interrupt),
            TypedInput::Mouse(click),
        ],
    )
}

/// Wherever the daemon stops, and whether it could say so or not, the program
/// gets everything once and in order, before what was typed meanwhile.
#[test]
fn a_record_makes_everything_arrive_once_wherever_a_daemon_ends() {
    let (commands, expected) = everything();
    for taken in 0..=commands.len() {
        for answered in 0..=taken {
            for leaves in [false, true] {
                let mut service = Service::begin();
                service.type_all(&commands);
                let typed: Vec<_> = commands.iter().map(|_| service.typing()).collect();
                for (index, (request, typing)) in typed.into_iter().enumerate().take(taken) {
                    service.take(typing);
                    if index < answered {
                        service.reply(request);
                    }
                }
                service.end(leaves);
                service.type_text("typed meanwhile");
                // One that ends before it attached the terminal changes nothing.
                service.mock.resume();
                service.end(false);
                service.resume();
                service.meet();
                service.serve(commands.len() - taken + 1);

                let mut expected = expected.clone();
                expected.push(TypedInput::Bytes(b"typed meanwhile".to_vec()));
                assert_eq!(
                    service.got, expected,
                    "{taken} taken, {answered} answered, leaves: {leaves}"
                );
                service.finish(false);
            }
        }
    }
}

/// Without its record only the connection tells. What was answered is done, and
/// what may have arrived is not sent again, nor anything typed right after it.
#[test]
fn a_lost_record_leaves_what_the_connection_told() {
    let (commands, expected) = everything();
    for answered in 0..=commands.len() {
        for leaves in [false, true] {
            let mut service = Service::begin();
            service.type_all(&commands);
            let typed: Vec<_> = commands.iter().map(|_| service.typing()).collect();
            for (request, typing) in typed.into_iter().take(answered) {
                service.take(typing);
                service.reply(request);
            }
            service.end(leaves);
            service.forget();
            service.resume();
            service.meet();
            // The click at the end is nothing that was typed.
            let lost = !leaves && answered < commands.len() - 1;
            if leaves {
                service.serve(commands.len() - answered);
                assert_eq!(service.got, expected);
            } else {
                assert_eq!(service.got, expected[..answered]);
            }
            service.finish(lost);
        }
    }
}

/// A daemon killed while it wrote to the program can't say how much of that
/// arrived. The input goes to the next one all the same, which closes a paste
/// but writes nothing twice, and what followed it is not typed.
#[test]
fn what_followed_an_input_that_may_be_missing_is_not_typed() {
    let mut service = Service::begin();
    let (commands, _) = everything();
    service.type_all(&commands);
    let typed: Vec<_> = commands.iter().map(|_| service.typing()).collect();
    for (request, typing) in typed.into_iter().take(1) {
        service.take(typing);
        service.reply(request);
    }
    service.end(false);
    service.known.uncertain = 2;
    service.type_text("typed meanwhile");
    service.resume();
    service.meet();
    let (request, typing) = service.typing();
    assert_eq!(typing.first, 2);
    assert_eq!(typing.input.as_ref().map(|input| input.number), Some(2));
    service.take(typing);
    service.reply(request);
    service.finish(true);
}

/// The person knows of a click that did nothing without being told.
#[test]
fn a_click_that_may_be_missing_holds_nothing_back() {
    let mut service = Service::begin();
    let click = mouse(MouseAction::Press, Some(MouseButton::Left), 1.0);
    service.type_all(&[
        ClientCommand::Mouse(click),
        ClientCommand::Input(b"text".to_vec()),
    ]);
    service.typing();
    service.typing();
    service.end(false);
    service.known.uncertain = 1;
    service.resume();
    service.meet();
    service.serve(2);
    assert_eq!(
        service.got,
        [
            TypedInput::Mouse(click),
            TypedInput::Bytes(b"text".to_vec())
        ]
    );
    service.finish(false);
}

/// The terminal can run something else by the time a daemon has it again.
#[test]
fn input_for_a_program_that_is_gone_goes_to_no_other() {
    for sent in [false, true] {
        let mut service = Service::begin();
        if sent {
            service.type_text("rm -r build");
            service.typing();
        }
        service.end(true);
        service.type_all(&[
            ClientCommand::Key(pressed(TerminalKey::Enter, KeyModifiers::default())),
            ClientCommand::Mouse(mouse(MouseAction::Press, Some(MouseButton::Left), 1.0)),
        ]);
        service.forget();
        service.program = uuid::Uuid::from_u128(2);
        service.resume();
        service.meet();
        assert!(service.got.is_empty());
        service.finish(true);
    }
}

/// The program holds a key or button down of whose press the next daemon knows
/// nothing, so it is told to release it.
#[test]
fn a_release_says_that_an_earlier_daemon_had_the_press() {
    let press = pressed(TerminalKey::Character('a'), KeyModifiers::default());
    let release = released(&press);
    let left = Some(MouseButton::Left);
    let click = mouse(MouseAction::Press, left, 1.0);
    let unclick = mouse(MouseAction::Release, left, 2.0);
    let releases = [
        ClientCommand::Key(release.clone()),
        ClientCommand::Mouse(unclick),
    ];
    for taken in [false, true] {
        let mut service = Service::begin();
        service.type_all(&[
            ClientCommand::Key(press.clone()),
            ClientCommand::Mouse(click),
        ]);
        if taken {
            service.serve(2);
        } else {
            service.typing();
            service.typing();
        }
        service.end(true);
        service.type_all(&releases);
        service.resume();
        service.meet();
        service.serve(if taken { 2 } else { 4 });
        let released = if taken {
            [
                TypedInput::HeldKey(release.clone()),
                TypedInput::HeldButton(unclick),
            ]
        } else {
            [TypedInput::Key(release.clone()), TypedInput::Mouse(unclick)]
        };
        assert_eq!(
            service.got,
            [
                TypedInput::Key(press.clone()),
                TypedInput::Mouse(click),
                released[0].clone(),
                released[1].clone(),
            ]
        );
        service.finish(false);
    }
}

/// Where the mouse was before a button or key went down no longer counts once
/// that was typed, and an input says which one it must not overtake.
#[test]
fn what_is_sent_again_keeps_its_order() {
    let mut service = Service::begin();
    let left = Some(MouseButton::Left);
    service.type_all(&[
        ClientCommand::Mouse(mouse(MouseAction::Press, left, 1.0)),
        ClientCommand::Mouse(mouse(MouseAction::Motion, left, 2.0)),
        ClientCommand::Mouse(mouse(MouseAction::Release, left, 3.0)),
        ClientCommand::Input(vec![3]),
        ClientCommand::Input(b"after".to_vec()),
        ClientCommand::Mouse(mouse(MouseAction::Motion, None, 4.0)),
    ]);
    let after = |(_, typing): (u64, Typing)| typing.input.unwrap().after;
    assert_eq!(after(service.typing()), 0);
    assert!(matches!(
        service.mock.request().request,
        ClientRequest::Mouse { input, .. } if input.x == 2.0
    ));
    assert_eq!(after(service.typing()), 1);
    assert_eq!(after(service.typing()), 0, "an interrupt waits for nothing");
    assert_eq!(after(service.typing()), 3);
    service.mock.request();
    service.end(true);
    service.resume();
    service.meet();
    service.serve(4);
    assert_eq!(service.got.len(), 4);
    let moved = service.mock.request();
    assert!(matches!(
        moved.request,
        ClientRequest::Mouse { input, .. } if input.x == 4.0
    ));
    service
        .mock
        .response(moved.request_id, ServerResponse::Accepted);
    service.finish(false);
}

/// The next daemon can be an older one, or have no record of this terminal.
/// What the last one said it didn't take still arrives.
#[test]
fn a_daemon_that_records_nothing_gets_plain_requests() {
    for older in [false, true] {
        let mut service = Service::begin();
        for text in ["1", "2", "3"] {
            service.type_text(text);
        }
        service.serve(1);
        service.typing();
        service.typing();
        service.end(true);
        service.type_text("4");
        if older {
            service.mock.speaks = Capabilities::default();
            service.resume();
        } else {
            service.resume();
            let (request, _) = service.typing();
            service
                .mock
                .refuse(Some(request), ProtocolErrorCode::InvalidRequest, false);
        }
        for text in ["2", "3", "4"] {
            let asked = service.mock.request();
            assert!(matches!(
                asked.request,
                ClientRequest::Input { bytes, .. } if bytes == text.as_bytes()
            ));
            service
                .mock
                .response(asked.request_id, ServerResponse::Accepted);
        }
        service.finish(false);
    }
}

/// A daemon that is ending, or still taking over, turns typing away. The person
/// hears nothing of it.
#[test]
fn typing_that_was_turned_away_goes_to_the_next_daemon() {
    let mut service = Service::begin();
    service.type_text("1");
    service.type_text("2");
    service.serve(1);
    let (request, _) = service.typing();
    let ending = ServerMessage::Error(ProtocolError::daemon_shutdown_committed());
    service.mock.send(Some(request), ending);
    service.end(false);
    service.resume();
    let (request, _) = service.typing();
    service.turn_away(request);
    service.end(false);
    service.resume();
    service.meet();
    service.serve(1);
    assert_eq!(
        service.got,
        [
            TypedInput::Bytes(b"1".to_vec()),
            TypedInput::Bytes(b"2".to_vec())
        ]
    );
    service.finish(false);
}

/// What the terminal has no room for is told as such, and is not sent again.
#[test]
fn a_refused_input_is_told_and_forgotten() {
    let mut service = Service::begin();
    service.type_text("1");
    service.serve(1);
    service.type_text("2");
    let (request, _) = service.typing();
    service
        .mock
        .refuse(Some(request), ProtocolErrorCode::QueueFull, true);
    service.expect_rejection();
    service.end(false);
    service.resume();
    service.meet();
    service.type_text("3");
    service.serve(1);
    assert_eq!(
        service.got,
        [
            TypedInput::Bytes(b"1".to_vec()),
            TypedInput::Bytes(b"3".to_vec())
        ]
    );
    service.finish(false);
}

fn texts(texts: &[&str]) -> Vec<TypedInput> {
    texts
        .iter()
        .map(|text| TypedInput::Bytes(text.as_bytes().to_vec()))
        .collect()
}

/// A daemon can finish taking over while it reads what was typed. What it could
/// have taken by then has to wait for what it turned away.
#[test]
fn nothing_goes_ahead_of_what_was_turned_away() {
    let mut service = Service::begin();
    for text in ["1", "2", "3"] {
        service.type_text(text);
    }
    let (first, _) = service.typing();
    let (second, _) = service.typing();
    let (third, _) = service.typing();
    service.turn_away(first);
    service.lacks(second);
    service.lacks(third);
    service.end(false);
    service.resume();
    service.meet();
    service.serve(3);
    assert_eq!(service.got, texts(&["1", "2", "3"]));
    service.finish(false);
}

/// What followed an input that was refused was typed for what that would have
/// done, and is refused with it.
#[test]
fn what_followed_a_refused_input_is_refused_too() {
    let mut service = Service::begin();
    for text in ["1", "2"] {
        service.type_text(text);
    }
    let (first, _) = service.typing();
    let (second, _) = service.typing();
    service
        .mock
        .refuse(Some(first), ProtocolErrorCode::QueueFull, true);
    service.lacks(second);
    service.expect_rejection();
    service.expect_rejection();
    service.type_text("3");
    service.serve(1);
    assert_eq!(service.got, texts(&["3"]));
    service.finish(false);
}

/// A daemon remembers only so many writers. One that made room for others goes
/// on over the same connection.
#[test]
fn a_forgotten_view_introduces_itself_again() {
    let mut service = Service::begin();
    service.type_text("1");
    service.serve(1);
    service.type_text("2");
    service.type_text("3");
    let (second, _) = service.typing();
    let (third, _) = service.typing();
    service.forget();
    service.lacks(second);
    service.lacks(third);
    service.meet();
    service.serve(2);
    assert_eq!(service.got, texts(&["1", "2", "3"]));
    service.finish(false);
}

/// The program holds the key down whatever became of what was typed since.
#[test]
fn a_release_arrives_though_something_before_it_may_be_missing() {
    let press = pressed(TerminalKey::Character('a'), KeyModifiers::default());
    let release = released(&press);
    let mut service = Service::begin();
    service.type_all(&[ClientCommand::Key(press.clone())]);
    service.serve(1);
    service.type_all(&[
        ClientCommand::Input(b"2".to_vec()),
        ClientCommand::Key(release.clone()),
        ClientCommand::Input(b"4".to_vec()),
    ]);
    for _ in 0..3 {
        service.typing();
    }
    service.end(false);
    service.known.uncertain = 2;
    service.resume();
    service.meet();
    service.serve(2);
    assert_eq!(
        service.got,
        [
            TypedInput::Key(press),
            TypedInput::Bytes(b"2".to_vec()),
            TypedInput::HeldKey(release),
        ]
    );
    service.finish(true);
}

/// Ctrl+C drops what was typed before it, but the program saw that key go down.
/// The view hears of the drop from the answer or from the next daemon.
#[test]
fn a_release_arrives_though_an_interrupt_dropped_it() {
    let press = pressed(TerminalKey::Character('a'), KeyModifiers::default());
    let release = released(&press);
    for answered in [true, false] {
        let mut service = Service::begin();
        service.type_all(&[ClientCommand::Key(press.clone())]);
        service.serve(1);
        service.type_all(&[
            ClientCommand::Key(release.clone()),
            ClientCommand::Input(vec![3]),
        ]);
        let (second, _) = service.typing();
        let (third, interrupt) = service.typing();
        service.turn_away(second);
        service.take(interrupt);
        service.known.through = 3;
        if answered {
            service.reply(third);
        }
        service.end(false);
        service.resume();
        service.meet();
        service.serve(1);
        assert_eq!(
            service.got,
            [
                TypedInput::Key(press.clone()),
                TypedInput::Bytes(vec![3]),
                TypedInput::HeldKey(release.clone()),
            ]
        );
        service.finish(false);
    }
}

/// A paste that is part written goes on after Ctrl+C, so the daemon can't say
/// yet that everything before that is settled.
#[test]
fn a_release_arrives_though_a_paste_before_it_goes_on() {
    let press = pressed(TerminalKey::Character('a'), KeyModifiers::default());
    let release = released(&press);
    let mut service = Service::begin();
    service.type_all(&[ClientCommand::Key(press.clone())]);
    service.serve(1);
    service.type_all(&[
        ClientCommand::Paste("long".into(), PasteOrigin::Clipboard),
        ClientCommand::Key(release.clone()),
        ClientCommand::Input(vec![3]),
    ]);
    let (second, _) = service.typing();
    let (third, _) = service.typing();
    let (fourth, interrupt) = service.typing();
    service.reply(second);
    service.turn_away(third);
    service.take(interrupt);
    service.reply(fourth);
    service.end(false);
    service.resume();
    service.meet();
    service.serve(3);
    assert_eq!(
        service.got,
        [
            TypedInput::Key(press),
            TypedInput::Bytes(vec![3]),
            TypedInput::Paste {
                text: "long".into(),
                origin: PasteOrigin::Clipboard,
            },
            TypedInput::HeldKey(release),
        ]
    );
    service.finish(false);
}

/// What was typed after a refused input is refused only by the daemon that
/// refused that. The next one gets it, also if it has to be met twice.
#[test]
fn what_followed_a_refused_input_goes_to_the_next_daemon() {
    let mut service = Service::begin();
    for text in ["1", "2", "3"] {
        service.type_text(text);
    }
    service.serve(1);
    let (second, _) = service.typing();
    service.typing();
    service
        .mock
        .refuse(Some(second), ProtocolErrorCode::QueueFull, true);
    service.expect_rejection();
    service.end(true);
    service.resume();
    service.meet();
    let (third, _) = service.typing();
    service.forget();
    service.lacks(third);
    service.meet();
    service.serve(1);
    assert_eq!(service.got, texts(&["1", "3"]));
    service.finish(false);
}

/// The program holds the key down whatever was refused since.
#[test]
fn a_release_arrives_though_something_before_it_was_refused() {
    let press = pressed(TerminalKey::Character('a'), KeyModifiers::default());
    let release = released(&press);
    let mut service = Service::begin();
    service.type_all(&[ClientCommand::Key(press.clone())]);
    service.serve(1);
    service.type_all(&[
        ClientCommand::Input(b"2".to_vec()),
        ClientCommand::Key(release.clone()),
        ClientCommand::Input(b"4".to_vec()),
    ]);
    let (second, _) = service.typing();
    let (third, _) = service.typing();
    let (fourth, _) = service.typing();
    service
        .mock
        .refuse(Some(second), ProtocolErrorCode::QueueFull, true);
    service.lacks(third);
    service.lacks(fourth);
    service.expect_rejection();
    service.expect_rejection();
    service.meet();
    service.serve(1);
    assert_eq!(
        service.got,
        [TypedInput::Key(press), TypedInput::HeldKey(release)]
    );
    service.finish(false);
}

fn released(press: &KeyInput) -> KeyInput {
    KeyInput {
        action: KeyAction::Release,
        ..press.clone()
    }
}

/// A view that met its first daemon and then typed `commands`.
fn typist(commands: &[&KeyInput]) -> Typist {
    let mut typist = Typist::new();
    typist.met(says(Known::default()));
    for command in commands {
        typist.keep(ClientCommand::Key((*command).clone()));
    }
    typist
}

fn says(known: Known) -> TypingReply {
    TypingReply {
        execution: PROGRAM,
        taken: true,
        known,
    }
}

fn settled(through: u64) -> Known {
    Known {
        before: true,
        through,
        uncertain: 0,
    }
}

/// What goes out next, all of it.
fn sends(typist: &mut Typist) -> Vec<TypedInput> {
    let terminal = TerminalId::new();
    std::iter::from_fn(|| typist.send(terminal))
        .map(|(_, typing)| typing.input.unwrap().input)
        .collect()
}

#[test]
fn a_release_the_daemon_took_is_not_owed_again() {
    let press = pressed(TerminalKey::Character('a'), KeyModifiers::default());
    let mut typist = typist(&[&press, &released(&press)]);
    assert_eq!(sends(&mut typist).len(), 2);
    typist.answered(1, settled(1));
    typist.answered(2, settled(1));
    // The program gets it while the view meets the same daemon twice.
    for through in [1, 2] {
        typist.disconnected(false);
        typist.met(says(settled(through)));
    }
    assert_eq!(sends(&mut typist), []);
}

#[test]
fn a_release_is_owed_for_the_press_and_not_for_its_repeat() {
    let press = pressed(TerminalKey::Character('a'), KeyModifiers::default());
    let repeat = KeyInput {
        action: KeyAction::Repeat,
        ..press.clone()
    };
    let release = released(&press);
    let mut typist = typist(&[&press, &repeat, &release]);
    typist.keep(ClientCommand::Input(vec![3]));
    assert_eq!(sends(&mut typist).len(), 4);
    typist.answered(1, settled(1));
    typist.turned_away(2);
    typist.turned_away(3);
    // It dropped the two.
    typist.answered(4, settled(4));
    typist.disconnected(true);
    typist.met(says(settled(4)));
    assert_eq!(sends(&mut typist), [TypedInput::HeldKey(release)]);
}

#[test]
fn a_dropped_release_is_not_owed_once_the_key_is_down_again() {
    let press = pressed(TerminalKey::Character('a'), KeyModifiers::default());
    let release = released(&press);
    let mut typist = typist(&[&press, &release]);
    typist.keep(ClientCommand::Input(vec![3]));
    typist.keep(ClientCommand::Key(press.clone()));
    assert_eq!(sends(&mut typist).len(), 4);
    typist.answered(1, settled(1));
    typist.turned_away(2);
    typist.answered(3, settled(3));
    typist.disconnected(true);
    typist.keep(ClientCommand::Key(release.clone()));
    typist.met(says(settled(3)));
    assert_eq!(
        sends(&mut typist),
        [TypedInput::Key(press), TypedInput::Key(release)]
    );
}

#[test]
fn a_release_is_owed_though_the_key_went_down_again_in_what_was_dropped() {
    let press = pressed(TerminalKey::Character('a'), KeyModifiers::default());
    let release = released(&press);
    let mut typist = typist(&[&press, &release, &press, &release]);
    typist.keep(ClientCommand::Input(vec![3]));
    assert_eq!(sends(&mut typist).len(), 5);
    typist.answered(1, settled(1));
    for number in 2..=4 {
        typist.turned_away(number);
    }
    typist.answered(5, settled(5));
    assert_eq!(sends(&mut typist), [TypedInput::Key(release.clone())]);
    typist.disconnected(true);
    typist.met(says(settled(5)));
    assert_eq!(sends(&mut typist), [TypedInput::HeldKey(release)]);
}

#[test]
fn a_release_arrives_though_only_what_came_before_its_press_may_be_missing() {
    let press = pressed(TerminalKey::Character('a'), KeyModifiers::default());
    let release = released(&press);
    let mut typist = typist(&[]);
    typist.keep(ClientCommand::Input(b"1".to_vec()));
    typist.keep(ClientCommand::Key(press));
    typist.keep(ClientCommand::Key(release.clone()));
    assert_eq!(sends(&mut typist).len(), 3);
    typist.disconnected(false);
    let account = typist.met(says(Known {
        uncertain: 1,
        ..settled(2)
    }));
    assert!(account.lost);
    assert_eq!(sends(&mut typist), [TypedInput::HeldKey(release)]);
}
