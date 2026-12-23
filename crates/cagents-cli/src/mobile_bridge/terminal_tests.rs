use std::{
    io,
    os::unix::net::{UnixListener, UnixStream},
};

use super::*;
use crate::mobile_bridge::{Lines, Outgoing, write_lines};
use cagents::{
    agent::ActivityState,
    agent_execution::{Lineage, Operation, Reply, directory},
    mobile::access::{self, Allowed},
    model::{BootId, HostIncarnation, HostSessionId, LaunchRecipe},
    terminal::{
        CellSnapshot, CellStyle, CellText, RowSnapshot,
        ipc::{
            ClientEnvelope, ClientRequest, FrameCodec, FrameError, MAX_FRAME_BYTES,
            PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode, ServerEnvelope, ServerMessage,
            ServerResponse, TerminalDescriptor, TerminalSnapshot, TerminalVisibility,
            WireTerminalEvent,
            capabilities::Capabilities,
            named::{Frame, NamedEnvelope, Operation as _},
            read_frame, write_frame,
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
        Outgoing::Line(line) => line,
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

/// The phone these tests serve.
pub(in crate::mobile_bridge) fn claim() -> Claim {
    Claim::Phone("SHA256:phone".into())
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
    let watch = Watch::start(1, TerminalId::new(), socket, proof.clone(), claim(), outbox).unwrap();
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

/// Accepts the watch itself, whose terminal runs Claude Code doing `state`,
/// up to its first snapshot. It says which phone it is for before it asks for
/// the terminal.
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
    let welcome = ServerEnvelope {
        version: PROTOCOL_VERSION,
        request_id: Some(connect.request_id),
        proof: daemon.proof.clone(),
        message: ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: daemon.proof.clone(),
                resumed: Vec::new(),
            },
        },
    };
    let offer = Capabilities::only(access::Request::CAPABILITY);
    write_frame(&mut daemon.stream, &offer.with_frame(welcome)).unwrap();
    let Frame::Named(asked) = FrameCodec::new(MAX_FRAME_BYTES)
        .read_decoding(&mut daemon.stream, Frame::<ClientEnvelope>::decode)
        .unwrap()
        .expect("the phone's claim")
    else {
        panic!("the terminal was asked for before the phone was named");
    };
    assert_eq!(
        asked.decode_payload::<access::Request>().unwrap(),
        access::Request::Connect { claim: claim() }
    );
    let allowed = NamedEnvelope::new(
        PROTOCOL_VERSION,
        asked.request_id,
        daemon.proof.clone(),
        access::Request::CAPABILITY,
        access::Reply::Connected(Allowed::asked()),
    )
    .unwrap();
    write_frame(&mut daemon.stream, &allowed.wire()).unwrap();
    let attach = daemon.receive();
    assert!(matches!(
        attach.request,
        ClientRequest::Attach { terminal_id, .. } if terminal_id == session
    ));
    daemon.reply(attach.request_id, ServerResponse::Attached { terminal });
    let visible = daemon.receive();
    assert!(matches!(
        visible.request,
        ClientRequest::SetVisibility { terminal_id, visibility: TerminalVisibility::Visible }
            if terminal_id == session
    ));
    daemon.reply(visible.request_id, ServerResponse::Accepted);
    daemon
}

/// What a terminal waits on, as Claude Code draws it at 60 columns.
const PERMISSION: &[&str] = &[
    "● I'll run the tests.",
    "",
    "────────────────────────────────────────────────────────────",
    " Bash command",
    "",
    "   cargo test",
    "",
    " Do you want to proceed?",
    " ❯ 1. Yes",
    "   2. Yes, and don't ask again for: cargo test in this",
    "      project",
    "   3. No",
    "",
    " Esc to cancel · Tab to amend",
];

fn rows(text: &[&str]) -> Vec<String> {
    text.iter().map(|row| (*row).to_owned()).collect()
}

fn labels(prompt: &api::TerminalPrompt) -> Vec<(u8, &str)> {
    prompt
        .choices
        .iter()
        .map(|choice| (choice.number, choice.label.as_str()))
        .collect()
}

fn prompt(lines: &[String], columns: u16) -> Option<api::TerminalPrompt> {
    Question::of(lines, columns).map(|question| question.prompt)
}

#[test]
fn a_question_on_screen_offers_its_answers() {
    let claude = prompt(&rows(PERMISSION), 60).unwrap();
    assert_eq!(
        labels(&claude),
        [
            (1, "Yes"),
            (
                2,
                "Yes, and don't ask again for: cargo test in this project"
            ),
            (3, "No"),
        ]
    );

    // Codex points with another glyph, and explains an answer under its name.
    let codex = prompt(
        &rows(&[
            "  Would you like to run the following command?",
            "",
            "  $ cargo test",
            "",
            "› 1. Yes, proceed (y)",
            "  2. No, and tell Codex what to do differently (esc)",
            "     It stops the turn.",
            "",
            "  Press enter to confirm or esc to cancel",
        ]),
        100,
    )
    .unwrap();
    assert_eq!(
        labels(&codex),
        [
            (1, "Yes, proceed (y)"),
            (2, "No, and tell Codex what to do differently (esc)"),
        ]
    );

    let boxed = prompt(
        &rows(&[
            "╭──────────────────╮",
            "│ Which one?       │",
            "│ ❯ 1. The first   │",
            "│   2. The second  │",
            "╰──────────────────╯",
        ]),
        80,
    )
    .unwrap();
    assert_eq!(labels(&boxed), [(1, "The first"), (2, "The second")]);
}

#[test]
fn a_list_nobody_points_into_is_not_a_question() {
    for screen in [
        // The agent's own words.
        &["Next:", "1. Read the code", "2. Fix it"][..],
        // One entry isn't a choice.
        &["❯ 1. Yes"],
        // Something typed at the input box after the agent's list.
        &["1. Read the code", "2. Fix it", "", "❯ 3 looks wrong"],
        &[],
    ] {
        assert_eq!(prompt(&rows(screen), 80), None, "{screen:?}");
    }
}

#[test]
fn another_question_with_the_same_answers_is_another_prompt() {
    let id = |text: &[&str]| prompt(&rows(text), 60).unwrap().id;
    let changed = |from: &str, to: &str| -> Vec<String> {
        PERMISSION.iter().map(|row| row.replace(from, to)).collect()
    };
    let first = id(PERMISSION);
    let other = changed("   cargo test", "   rm -rf target");
    assert_ne!(prompt(&other, 60).unwrap().id, first);
    // Nor can what it asks about be told from what is above it by a rule.
    let edit = |line: &str| {
        let rule = "╌".repeat(40);
        id(&[
            " Edit file",
            " src/totals.rs",
            &rule,
            line,
            &rule,
            " Do you want to make this edit to totals.rs?",
            " ❯ 1. Yes",
            "   2. No",
        ])
    };
    assert_ne!(edit(" 12 +    round(total)"), edit(" 12 +    total"));
    // The pointer moved on the desktop, and what is below the answers
    // changed: it asks the same.
    let mut moved = changed(" ❯ 1.", "   1.");
    moved[11] = " ❯ 3. No".into();
    *moved.last_mut().unwrap() = " Esc to cancel".into();
    assert_eq!(prompt(&moved, 60).unwrap().id, first);
}

#[test]
fn a_question_is_the_same_as_its_answers_change_and_unlike_a_list_someone_typed() {
    let question = |text: &[String]| Question::of(text, 60).unwrap();
    let asked = question(&rows(PERMISSION));
    // Typing into an answer pushed the top row off.
    let typed = PERMISSION[1..]
        .iter()
        .map(|row| row.replace("3. No", "3. No, run it with --release"))
        .collect::<Vec<_>>();
    assert!(asked.is(&question(&typed)) && question(&typed).is(&asked));
    let other = PERMISSION
        .iter()
        .map(|row| row.replace("cargo test", "rm -rf target"))
        .collect::<Vec<_>>();
    assert!(!asked.is(&question(&other)));
    // With nothing above it there is nothing to know it by.
    assert!(!asked.is(&question(&rows(&["❯ 1. Yes", "  2. No"]))));

    let list = question(&rows(&["❯ 1. Fix the export", "  2. Run the tests"]));
    assert!(list.is_in("Then:\n1. Fix the export\n 2. Run  the tests\n"));
    for text in [
        "1. Fix the export",
        "1. Fix the export\n2. Run the tests\n3. Commit",
        "1. Fix the export of 2024\n2. Run the tests",
        "Either 1. Fix the export or 2. Run the tests",
    ] {
        assert!(!list.is_in(text), "{text}");
    }
}

#[test]
fn enter_goes_to_a_list_someone_typed_but_not_to_an_agent_waiting_on_the_same_one() {
    let enter = Enter {
        text: "1. Yes\n2. No".into(),
        screen: 1,
    };
    let list = frame(2, &["❯ 1. Yes", "  2. No"]);
    let another = |activity| enter.would_answer_another(&list, &Shown::default(), activity);
    assert!(!another(api::Activity::Idle));
    assert!(another(api::Activity::Waiting));
}

#[test]
fn a_question_is_answered_only_from_a_screen_that_showed_it() {
    let question = |rows: &[&str]| Question::on(&frame(1, rows));
    let mut shown = Shown::default();
    let before = shown.next(None);
    let first = shown.next(question(PERMISSION));
    assert!(before > 1_600_000_000_000 && first > before);
    let asked = question(PERMISSION).unwrap();
    assert!(shown.asked(&asked, first));
    // Neither what showed before it nor a screen this watch didn't send.
    for screen in [0, before, first + 1] {
        assert!(!shown.asked(&asked, screen));
    }
    // The same question drawn again was there all along.
    let again = shown.next(question(&PERMISSION[1..]));
    assert!(shown.asked(&asked, first) && shown.asked(&asked, again));
    // Once it went away, a screen from before that doesn't answer it.
    shown.next(None);
    assert!(!shown.asked(&asked, again));
    let back = shown.next(question(PERMISSION));
    assert!(!shown.asked(&asked, again) && shown.asked(&asked, back));
}

#[test]
fn only_escape_and_ctrl_c_answer_nothing() {
    let ctrl = KeyModifiers {
        control: true,
        ..KeyModifiers::default()
    };
    let typed_on = |key, modifiers| Input::key(key, modifiers, 7).unwrap().may_answer_on();
    assert_eq!(typed_on(api::TerminalKey::Escape, ctrl), None);
    assert_eq!(typed_on(api::TerminalKey::Character('c'), ctrl), None);
    // Ctrl+M is Enter to a terminal.
    for (key, modifiers) in [
        (api::TerminalKey::Character('m'), ctrl),
        (api::TerminalKey::Character('c'), KeyModifiers::default()),
        (api::TerminalKey::Enter, ctrl),
    ] {
        assert_eq!(typed_on(key, modifiers), Some(7), "{key:?}");
    }
    let paste = Input::paste("1".into(), false, 7).unwrap();
    assert_eq!(paste.may_answer_on(), Some(7));
}

#[test]
fn keys_name_what_a_keyboard_would_press() {
    let key = |key, modifiers| match Input::key(key, modifiers, 1) {
        Ok(Input::Key { key, screen: 1 }) => key,
        other => panic!("{other:?}"),
    };
    let none = KeyModifiers::default();
    let control = KeyModifiers {
        control: true,
        ..none
    };
    let interrupt = key(api::TerminalKey::Character('c'), control);
    assert_eq!(interrupt.key, TerminalKey::Character('c'));
    assert_eq!(interrupt.text.as_deref(), Some("c"));
    assert!(interrupt.modifiers.control);
    let capital = key(api::TerminalKey::Character('A'), none);
    assert_eq!(capital.key, TerminalKey::Character('a'));
    assert_eq!(capital.text.as_deref(), Some("A"));
    assert_eq!(capital.unshifted_codepoint, Some('a'));
    assert!(capital.modifiers.shift);
    assert_eq!(
        key(api::TerminalKey::Up, none),
        named(TerminalKey::ArrowUp, none)
    );
    // An escape sequence can't be spelled a key at a time.
    assert!(Input::key(api::TerminalKey::Character('\u{1b}'), none, 1).is_err());
    assert!(Input::paste(String::new(), true, 1).is_err());
    assert!(Input::paste("\r\n".into(), false, 1).is_err());
    let line = Input::Paste {
        text: "run it".into(),
        submit: false,
        screen: 1,
    };
    assert_eq!(Input::paste("run it\n".into(), false, 1).unwrap(), line);
    assert!(Input::paste("x".repeat(MAX_INPUT_BYTES + 1), false, 1).is_err());
}

fn ok_id(line: api::ServerLine) -> u64 {
    match line {
        api::ServerLine::Ok { id, .. } => id,
        other => panic!("{other:?}"),
    }
}

fn refusal(line: api::ServerLine) -> (Option<u64>, api::ErrorCode) {
    match line {
        api::ServerLine::Error { id, error } => (id, error.code),
        other => panic!("{other:?}"),
    }
}

/// A phone watching a terminal that shows `rows`, and the daemon it types to.
struct Watched {
    _directory: tempfile::TempDir,
    watch: Watch,
    lines: Lines,
    daemon: FakeDaemon,
    session: TerminalId,
    screen: api::TerminalScreen,
}

impl Watched {
    fn showing(rows: &[&str], state: ActivityState) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = cagents::descriptor::bind(&socket).unwrap();
        let session = TerminalId::new();
        let proof = proof();
        let (outbox, lines) = Outbox::new();
        let watch = Watch::start(1, session, socket, proof.clone(), claim(), outbox).unwrap();
        let (mut lookup, request) = accept_directory_lookup(&listener, &proof);
        lookup.reply(request, listed_terminal(session));
        let mut daemon = accept_watch(&listener, proof, session, state);
        daemon.send(
            None,
            ServerMessage::Redraw {
                terminal_id: session,
                generation: 1,
            },
        );
        let read = daemon.receive();
        let mut shown = frame(1, rows);
        shown.columns = 60;
        daemon.reply(
            read.request_id,
            ServerResponse::Snapshot {
                terminal_id: session,
                snapshot: Some(TerminalSnapshot::full(&shown)),
            },
        );
        assert_eq!(ok_id(next_line(&lines)), 1);
        let screen = next_screen(&lines);
        let ack = daemon.receive();
        assert!(matches!(
            ack.request,
            ClientRequest::AcknowledgeRedraw { .. }
        ));
        daemon.reply(ack.request_id, ServerResponse::Accepted);
        Self {
            _directory: directory,
            watch,
            lines,
            daemon,
            session,
            screen,
        }
    }

    /// What the phone asks of the daemon, besides more frames.
    fn receive(&mut self) -> ClientEnvelope {
        loop {
            let sent = self.daemon.receive();
            if !matches!(sent.request, ClientRequest::AcknowledgeRedraw { .. }) {
                return sent;
            }
            self.daemon.reply(sent.request_id, ServerResponse::Accepted);
        }
    }

    /// The daemon takes a press of `expected` and its release.
    fn takes_key(&mut self, expected: TerminalKey) {
        for action in [KeyAction::Press, KeyAction::Release] {
            let sent = self.receive();
            assert!(
                matches!(&sent.request, ClientRequest::Key { terminal_id, input }
                    if *terminal_id == self.session
                        && input.action == action
                        && input.key == expected),
                "{:?}",
                sent.request
            );
            self.daemon.reply(sent.request_id, ServerResponse::Accepted);
        }
    }

    /// The daemon is given `expected` to paste, as the request this returns.
    fn is_given(&mut self, expected: &str) -> u64 {
        let sent = self.receive();
        assert!(
            matches!(&sent.request, ClientRequest::Paste { terminal_id, text, .. }
                if *terminal_id == self.session && text == expected),
            "{:?}",
            sent.request
        );
        sent.request_id
    }

    /// The terminal goes on to `rows`, and the phone shows them.
    fn shows(&mut self, generation: u64, rows: &[&str]) {
        let mut next = frame(generation, rows);
        next.columns = 60;
        self.daemon.send(
            None,
            ServerMessage::Snapshot {
                terminal_id: self.session,
                snapshot: TerminalSnapshot::full(&next),
            },
        );
        self.screen = next_screen(&self.lines);
    }

    /// The person sends `text` from the screen the phone shows.
    fn types(&self, id: u64, text: &str) {
        let screen = self.screen.number.unwrap();
        self.watch
            .input(id, Input::paste(text.into(), true, screen).unwrap());
    }

    /// The person presses Enter on the screen the phone shows.
    fn enters(&self, id: u64) {
        let screen = self.screen.number.unwrap();
        let enter = Input::key(api::TerminalKey::Enter, KeyModifiers::default(), screen);
        self.watch.input(id, enter.unwrap());
    }

    fn refusal(&self) -> (Option<u64>, api::ErrorCode) {
        refusal(next_line(&self.lines))
    }
}

fn escape() -> Input {
    Input::key(api::TerminalKey::Escape, KeyModifiers::default(), 0).unwrap()
}

#[test]
fn types_into_the_watched_terminal_and_answers_only_the_question_it_shows() {
    let mut phone = Watched::showing(PERMISSION, ActivityState::Approval);
    let question = phone.screen.prompt.take().expect("a question");

    // An answer to a question that isn't on screen presses nothing.
    let choose = |prompt: &str, number| Input::Choose {
        prompt: prompt.into(),
        number,
    };
    phone.watch.input(2, choose("0011223344556677", 1));
    assert_eq!(phone.refusal(), (Some(2), api::ErrorCode::BadRequest));
    phone.watch.input(3, choose(&question.id, 4));
    assert_eq!(phone.refusal(), (Some(3), api::ErrorCode::BadRequest));
    phone.watch.input(4, choose(&question.id, 3));
    phone.takes_key(TerminalKey::Character('3'));
    assert_eq!(ok_id(next_line(&phone.lines)), 4);

    // This terminal didn't ask for pastes to be marked, so each line of one
    // would be entered on its own.
    phone.types(5, "one\ntwo");
    assert_eq!(phone.refusal(), (Some(5), api::ErrorCode::BadRequest));

    // Once the agent leaves, what it leaves behind takes nothing.
    phone.daemon.send(
        None,
        ServerMessage::Event {
            terminal_id: phone.session,
            sequence: 3,
            event: WireTerminalEvent::AgentActivityChanged { activity: None },
        },
    );
    assert!(matches!(
        next_line(&phone.lines),
        api::ServerLine::Event(api::Event::TerminalEnded(_))
    ));
    phone.watch.input(6, escape());
    assert_eq!(phone.refusal(), (Some(6), api::ErrorCode::NotWatching));
}

#[test]
fn what_is_typed_is_taken_only_once_the_daemon_says_so() {
    let mut phone = Watched::showing(&["❯"], ActivityState::Idle);

    // Enter follows only a text the terminal took.
    phone.types(2, "not taken");
    let given = phone.is_given("not taken");
    let refused = ProtocolError::new(
        ProtocolErrorCode::PermissionDenied,
        "This phone isn't allowed to type.",
        false,
    );
    phone
        .daemon
        .send(Some(given), ServerMessage::Error(refused));
    let api::ServerLine::Error { id, error } = next_line(&phone.lines) else {
        panic!("expected a refusal");
    };
    assert_eq!((id, error.code), (Some(2), api::ErrorCode::Unavailable));
    assert!(error.message.contains("isn't allowed to type"));

    // What is typed next waits for the text and its Enter.
    phone.types(3, "run it");
    phone.watch.input(4, escape());
    let given = phone.is_given("run it");
    phone.daemon.reply(given, ServerResponse::Accepted);
    phone.takes_key(TerminalKey::Enter);
    assert_eq!(ok_id(next_line(&phone.lines)), 3);
    phone.takes_key(TerminalKey::Escape);
    assert_eq!(ok_id(next_line(&phone.lines)), 4);
}

#[test]
fn nothing_typed_answers_a_question_the_phone_was_not_shown() {
    let mut phone = Watched::showing(&["❯"], ActivityState::Working);
    phone.types(2, "and then?");
    // It waits for the text and its Enter.
    phone.enters(3);
    let given = phone.is_given("and then?");
    // The question comes up as the text goes in.
    phone.shows(2, PERMISSION);
    phone.daemon.reply(given, ServerResponse::Accepted);
    let api::ServerLine::Error { id, error } = next_line(&phone.lines) else {
        panic!("expected a refusal");
    };
    assert_eq!((id, error.code), (Some(2), api::ErrorCode::Unavailable));
    assert!(error.message.contains("isn't entered"), "{}", error.message);
    // The phone shows the question by now, but not when this was pressed.
    assert_eq!(phone.refusal(), (Some(3), api::ErrorCode::BadRequest));

    // Nothing was pressed for either: the next key is the one the person
    // chose, now that they see the question.
    phone.enters(4);
    phone.takes_key(TerminalKey::Enter);
    assert_eq!(ok_id(next_line(&phone.lines)), 4);
}

#[test]
fn typing_a_lost_connection_leaves_unanswered_is_unknown_and_the_rest_not_typed() {
    let mut phone = Watched::showing(&["❯"], ActivityState::Idle);
    phone.types(2, "run it");
    phone.is_given("run it");

    // The daemon says nothing for so long that no more may wait behind it.
    let waiting = 3..3 + MAX_INPUTS as u64;
    for id in waiting.clone() {
        phone.watch.input(id, escape());
    }
    phone.watch.input(waiting.end, escape());
    assert_eq!(
        phone.refusal(),
        (Some(waiting.end), api::ErrorCode::Unavailable)
    );

    let Watched { daemon, lines, .. } = &phone;
    daemon.stream.shutdown(std::net::Shutdown::Both).unwrap();
    assert_eq!(
        refusal(next_line(lines)),
        (Some(2), api::ErrorCode::OutcomeUnknown)
    );
    for id in waiting {
        assert_eq!(
            refusal(next_line(lines)),
            (Some(id), api::ErrorCode::NotWatching)
        );
    }
    assert!(matches!(
        next_line(lines),
        api::ServerLine::Event(api::Event::TerminalEnded(_))
    ));
}

#[test]
fn typing_before_the_first_screen_goes_nowhere() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = cagents::descriptor::bind(&socket).unwrap();
    let proof = proof();
    let (outbox, lines) = Outbox::new();
    let watch = Watch::start(1, TerminalId::new(), socket, proof.clone(), claim(), outbox).unwrap();
    let (_lookup, _) = accept_directory_lookup(&listener, &proof);
    watch.input(2, Input::paste("too soon".into(), true, 0).unwrap());
    drop(watch);
    let mut refused = [refusal(next_line(&lines)), refusal(next_line(&lines))];
    refused.sort_by_key(|(id, _)| *id);
    assert_eq!(
        refused,
        [
            (Some(1), api::ErrorCode::Unavailable),
            (Some(2), api::ErrorCode::NotWatching),
        ]
    );
}

#[test]
fn watches_a_terminal_with_daemon_push_until_the_provider_leaves() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = cagents::descriptor::bind(&socket).unwrap();
    let session = TerminalId::new();
    let proof = proof();
    let (outbox, lines) = Outbox::new();
    let _watch = Watch::start(1, session, socket, proof.clone(), claim(), outbox).unwrap();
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

/// The daemon ends all of a phone's connections when what it may do changes.
/// A terminal the phone was told had ended isn't followed when it reconnects.
#[test]
fn a_lost_connection_is_not_a_finished_terminal_while_the_bridge_may_be_ending() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = cagents::descriptor::bind(&socket).unwrap();
    let session = TerminalId::new();
    let proof = proof();
    let (outbox, lines) = Outbox::new();
    let watch = Watch::start(1, session, socket, proof.clone(), claim(), outbox).unwrap();
    let (mut lookup, request) = accept_directory_lookup(&listener, &proof);
    lookup.reply(request, listed_terminal(session));
    let mut daemon = accept_watch(&listener, proof, session, ActivityState::Working);
    daemon.send(
        None,
        ServerMessage::Redraw {
            terminal_id: session,
            generation: 1,
        },
    );
    let read = daemon.receive();
    daemon.reply(
        read.request_id,
        ServerResponse::Snapshot {
            terminal_id: session,
            snapshot: Some(TerminalSnapshot::full(&frame(1, &["running"]))),
        },
    );
    assert_eq!(ok_id(next_line(&lines)), 1);
    next_screen(&lines);

    drop(daemon);
    assert!(lines.outgoing.recv_timeout(BRIDGE_ENDS / 2).is_err());
    // Only that connection was lost.
    let api::ServerLine::Event(api::Event::TerminalEnded(ending)) = next_line(&lines) else {
        panic!("expected the terminal's end");
    };
    assert_eq!(ending.message, "The terminal connection ended.");
    drop(watch);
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
        inputs: unbounded().0,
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
