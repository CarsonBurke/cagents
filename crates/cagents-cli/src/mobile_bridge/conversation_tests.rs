//! A watch against a scripted daemon on the other end of a socket pair.

use std::{
    io::Read as _,
    os::unix::net::UnixStream,
    sync::mpsc,
    time::{Duration, Instant},
};

use super::*;
use crate::mobile_bridge::{Lines, Outgoing};
use cagents::{
    agent::Provider,
    chat::{find::Earlier, own_window::Held},
    model::{BootId, HostIncarnation, HostSessionId},
    terminal::ipc::{ClientEnvelope, PROTOCOL_VERSION, read_frame},
};

const WAIT: Duration = Duration::from_secs(10);

fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("session"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    }
}

pub(in crate::mobile_bridge) fn session() -> chat::Session {
    chat::Session {
        id: TerminalId::new(),
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
        launch: chat::Launch {
            provider: Provider::Claude,
            session_id: None,
            recipe: cagents::model::LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: "/fixture/project".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        },
    }
}

/// The daemon's end of the connection.
struct Daemon(UnixStream);

impl Daemon {
    fn receive(&mut self) -> ClientEnvelope {
        read_frame::<ClientEnvelope>(&mut self.0)
            .unwrap()
            .expect("a request")
    }

    fn reply(&mut self, request: &ClientEnvelope, message: ServerMessage) {
        write_frame(
            &mut self.0,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: proof(),
                message,
            },
        )
        .unwrap();
    }

    /// Takes a read of the phone's own window, and its number.
    fn asked(&mut self) -> (u64, Ask) {
        let mut length = [0; 4];
        self.0.read_exact(&mut length).expect("a read");
        let mut payload = vec![0; u32::from_be_bytes(length) as usize];
        self.0.read_exact(&mut payload).unwrap();
        match Frame::<ClientEnvelope>::decode(&payload).unwrap() {
            Frame::Named(named) => {
                assert_eq!(named.capability(), Some(ChatOwnWindow::CAPABILITY));
                (
                    named.request_id,
                    named.decode_payload::<ChatOwnWindow>().unwrap().0,
                )
            }
            Frame::Baseline(request) => panic!("no read of its own: {:?}", request.request),
        }
    }

    fn show(&mut self, request_id: u64, scope: Scope, response: &ServerResponse) {
        let reply = Reply {
            scope,
            response: postcard::to_stdvec(response).unwrap(),
        };
        let envelope = NamedEnvelope::new(
            PROTOCOL_VERSION,
            request_id,
            proof(),
            ChatOwnWindow::CAPABILITY,
            reply,
        )
        .unwrap();
        write_frame(&mut self.0, &envelope.wire()).unwrap();
    }

    /// Answers a read with the whole of `snapshot`.
    fn show_whole(&mut self, request_id: u64, chat: TerminalId, scope: Scope, of: &Shown) {
        self.show(
            request_id,
            scope,
            &ServerResponse::ChatSnapshot {
                chat_id: chat,
                snapshot: Some(of.snapshot()),
            },
        );
    }

    fn respond(&mut self, request: &ClientEnvelope, response: ServerResponse) {
        self.reply(request, ServerMessage::Response { response });
    }

    /// Takes the watch's attach to `session`, which shows `snapshot`.
    fn attach(&mut self, session: &chat::Session, snapshot: chat::Snapshot) {
        let attach = self.receive();
        assert!(matches!(
            &attach.request,
            ClientRequest::ChatAttach { session: asked } if asked.id == session.id
        ));
        self.respond(
            &attach,
            ServerResponse::ChatAttached {
                session: session.clone(),
                snapshot,
            },
        );
        let visibility = self.receive();
        assert!(matches!(
            visibility.request,
            ClientRequest::ChatVisibility { visible: true, .. }
        ));
        self.respond(&visibility, ServerResponse::Accepted);
        self.approve_watch(session.id);
    }

    fn approve_watch(&mut self, chat_id: TerminalId) {
        let watch = self.receive();
        assert_eq!(
            watch.request,
            ClientRequest::WatchMobile {
                topic: MobileWatch::Conversation(chat_id),
            }
        );
        self.respond(&watch, ServerResponse::Accepted);
    }

    fn notify(&mut self, message: ServerMessage) {
        write_frame(
            &mut self.0,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: None,
                proof: proof(),
                message,
            },
        )
        .unwrap();
    }
}

fn start_scripted(
    id: u64,
    session: chat::Session,
    stream: UnixStream,
    proof: HostSessionProof,
    outbox: Outbox,
    notice: Option<uuid::Uuid>,
    ended: impl FnOnce(TerminalId, Option<String>) + Send + 'static,
) -> std::io::Result<Watch> {
    let mut first = Some((session.clone(), stream, proof));
    Watch::start(
        id,
        session.id,
        outbox,
        Arc::default(),
        Start::default(),
        move |stop, _, _| {
            let (session, stream, proof) = first.take().expect("the watch is opened once");
            stop.register(&stream)
                .map_err(|error| Failure::DaemonLost(error.to_string()))?;
            Ok(Opening {
                session,
                resume_note: None,
                notices: notice.into_iter().collect(),
                stream,
                protocol: PROTOCOL_VERSION,
                proof,
                next_request_id: 2,
                own_window: false,
            })
        },
        ended,
    )
}

/// How the daemon answers one more time the watch opens the conversation:
/// which it is asked for and whether to resume it, and what comes of it.
type Reopening = (
    (TerminalId, OpenFor<'static>),
    Result<(chat::Session, UnixStream), api::Error>,
);

/// Follows `session`, showing `snapshot`, up to the phone having it. What
/// opens it again gets the next of `reopenings`.
fn follow(
    session: &chat::Session,
    snapshot: chat::Snapshot,
    reopenings: Vec<Reopening>,
) -> (Watch, Daemon, Lines, api::ConversationUpdate) {
    follow_from(session, snapshot, reopenings, Start::default())
}

fn follow_from(
    session: &chat::Session,
    snapshot: chat::Snapshot,
    reopenings: Vec<Reopening>,
    from: Start,
) -> (Watch, Daemon, Lines, api::ConversationUpdate) {
    let (watch, daemon, lines, update, _, _) = follow_reading(session, snapshot, reopenings, from);
    (watch, daemon, lines, update)
}

/// [`follow_from`], with the read that is still to be answered and what the
/// watch says of the chat as it ends.
fn follow_reading(
    session: &chat::Session,
    snapshot: chat::Snapshot,
    reopenings: Vec<Reopening>,
    from: Start,
) -> (
    Watch,
    Daemon,
    Lines,
    api::ConversationUpdate,
    ClientEnvelope,
    mpsc::Receiver<TerminalId>,
) {
    let (over, ending) = mpsc::channel();
    let (bridge, daemon) = UnixStream::pair().unwrap();
    daemon.set_read_timeout(Some(WAIT)).unwrap();
    let mut daemon = Daemon(daemon);
    let (outbox, lines) = Outbox::new();
    let first: Reopening = ((session.id, OpenFor::Read), Ok((session.clone(), bridge)));
    let mut openings = std::iter::once(first).chain(reopenings);
    let watch = Watch::start(
        1,
        session.id,
        outbox,
        Arc::default(),
        from,
        move |stop, chat_id, resume| {
            let (asked, opened) = openings.next().expect("no further opening");
            assert_eq!((chat_id, resume), asked);
            let (session, stream) = opened.map_err(Failure::Refused)?;
            stop.register(&stream)
                .map_err(|error| Failure::DaemonLost(error.to_string()))?;
            Ok(Opening {
                session,
                resume_note: None,
                notices: Vec::new(),
                stream,
                protocol: PROTOCOL_VERSION,
                proof: proof(),
                next_request_id: 2,
                own_window: false,
            })
        },
        move |chat, _| {
            let _ = over.send(chat);
        },
    )
    .unwrap();
    daemon.attach(session, snapshot);
    assert!(matches!(
        next_line(&lines),
        api::ServerLine::Ok { id: 1, .. }
    ));
    let api::ServerLine::Event(api::Event::Conversation(update)) = next_line(&lines) else {
        panic!("the watch did not publish its first reset");
    };
    let read = daemon.receive();
    assert!(matches!(read.request, ClientRequest::ChatRead { .. }));
    (watch, daemon, lines, *update, read, ending)
}

/// What the phone's request `id` came to, past the changes sent meanwhile.
fn answer(lines: &Lines, id: u64) -> Result<(), api::Error> {
    loop {
        match next_line(lines) {
            api::ServerLine::Ok { id: answered, .. } if answered == id => return Ok(()),
            api::ServerLine::Error {
                id: Some(answered),
                error,
            } if answered == id => return Err(error),
            api::ServerLine::Event(api::Event::Conversation(_)) => {}
            line => panic!("unexpected line {line:?}"),
        }
    }
}

/// A conversation whose idle provider the daemon let go.
fn parked() -> chat::Snapshot {
    chat::Snapshot {
        generation: 5,
        exited: true,
        provider_parked: true,
        ..chat::Snapshot::default()
    }
}

fn message(id: u64, text: &str, key: chat::DeliveryKey) -> Command {
    Command::Chat {
        id,
        command: chat::Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        },
        key: Some(key),
    }
}

/// A second daemon connection: the bridge's end and the daemon's.
fn link() -> (UnixStream, Daemon) {
    let (bridge, daemon) = UnixStream::pair().unwrap();
    daemon.set_read_timeout(Some(WAIT)).unwrap();
    (bridge, Daemon(daemon))
}

#[test]
fn a_message_to_a_paused_conversation_resumes_it_and_goes_to_what_took_its_place() {
    let paused = session();
    let successor = session();
    let (bridge, mut resumed) = link();
    let (watch, mut daemon, lines, shown) = follow(
        &paused,
        parked(),
        vec![(
            (paused.id, OpenFor::ResumeParked),
            Ok((successor.clone(), bridge)),
        )],
    );
    assert!(!shown.state.exited && shown.state.ready);
    assert_eq!(shown.state.activity, api::Activity::Idle);

    let key = uuid::Uuid::new_v4();
    assert!(watch.send(message(2, "Go on", key)));
    resumed.attach(&successor, chat::Snapshot::default());
    let sent = resumed.receive();
    assert!(
        matches!(
            &sent.request,
            ClientRequest::ChatDeliver {
                chat_id,
                command: chat::Command::Prompt { text, .. },
                delivery,
            } if *chat_id == successor.id && text == "Go on" && *delivery == key
        ),
        "{:?}",
        sent.request
    );
    resumed.respond(&sent, ServerResponse::Accepted);
    answer(&lines, 2).unwrap();
    // The paused conversation was sent nothing, and is let go.
    assert!(
        read_frame::<ClientEnvelope>(&mut daemon.0)
            .unwrap()
            .is_none()
    );
    // The watch goes on with the conversation it moved to.
    let read = resumed.receive();
    assert!(matches!(
        read.request,
        ClientRequest::ChatRead { chat_id, .. } if chat_id == successor.id
    ));
}

/// A conversation whose provider ended, which can be resumed.
fn ended() -> chat::Snapshot {
    chat::Snapshot {
        provider_parked: false,
        session_id: Some("resumable".into()),
        ..parked()
    }
}

#[test]
fn a_message_starts_an_ended_agent_again_for_a_phone_that_may_start_work() {
    let gone = session();
    let mut successor = session();
    successor.launch.session_id = ended().session_id;
    let (bridge, mut resumed) = link();
    let (watch, _daemon, lines, shown) = follow_from(
        &gone,
        ended(),
        vec![(
            (gone.id, OpenFor::Restart("resumable")),
            Ok((successor.clone(), bridge)),
        )],
        Start {
            starts_work: true,
            ..Start::default()
        },
    );
    assert!(!shown.state.exited && shown.state.ready);
    let key = uuid::Uuid::new_v4();
    assert!(watch.send(message(2, "Go on", key)));
    resumed.attach(
        &successor,
        chat::Snapshot {
            session_id: ended().session_id,
            ..Default::default()
        },
    );
    let sent = resumed.receive();
    assert!(
        matches!(
            &sent.request,
            ClientRequest::ChatDeliver { chat_id, delivery, .. }
                if *chat_id == successor.id && *delivery == key
        ),
        "{:?}",
        sent.request
    );
    resumed.respond(&sent, ServerResponse::Accepted);
    answer(&lines, 2).unwrap();
}

#[test]
fn an_ended_chat_keeps_the_reason_for_a_failed_start_until_a_retry_succeeds() {
    let gone = session();
    let mut successor = session();
    successor.launch.session_id = ended().session_id;
    let (bridge, mut resumed) = link();
    let start = (gone.id, OpenFor::Restart("resumable"));
    let reason = api_error(
        api::ErrorCode::NotAllowed,
        "Provider exited with exit status: 1",
    );
    let stopped = chat::Snapshot {
        error: Some("Provider exited with signal: 9 (SIGKILL)".into()),
        ..ended()
    };
    let (reading, mut still_stopped) = link();
    let (watch, mut daemon, lines, shown) = follow_from(
        &gone,
        stopped.clone(),
        vec![
            (start, Err(reason)),
            ((gone.id, OpenFor::Read), Ok((gone.clone(), reading))),
            (start, Ok((successor.clone(), bridge))),
        ],
        Start {
            starts_work: true,
            ..Start::default()
        },
    );
    assert_eq!(
        shown.state.error.as_deref(),
        Some("Claude Code was force-stopped")
    );
    assert_eq!(shown.state.standing, Some(api::Standing::Failed));
    let key = uuid::Uuid::new_v4();
    assert!(watch.send(message(2, "Try again", key)));
    let failed = change(&lines);
    let reason = api_error(
        api::ErrorCode::NotAllowed,
        "The agent couldn't start. Your message wasn't sent. Send it again to retry.",
    );
    assert_eq!(failed.state.error.as_ref(), Some(&reason.message));
    assert_eq!(failed.state.standing, Some(api::Standing::Failed));
    assert!(failed.state.ready && !failed.state.exited);
    assert_eq!(answer(&lines, 2).unwrap_err(), reason);

    // A change notification can reattach to the old provider. The phone
    // must not revert to the reason it stopped or announce that it's idle.
    daemon.notify(ServerMessage::MobileChanged {
        topic: MobileWatch::Conversation(gone.id),
    });
    still_stopped.attach(&gone, stopped);
    assert!(matches!(
        still_stopped.receive().request,
        ClientRequest::ChatRead { .. }
    ));
    assert!(lines.outgoing.try_recv().is_err());

    assert!(watch.send(message(3, "Try again", key)));
    resumed.attach(
        &successor,
        chat::Snapshot {
            session_id: ended().session_id,
            ready: true,
            ..Default::default()
        },
    );
    let restarted = change(&lines);
    assert_eq!(restarted.state.error, None);
    assert_ne!(restarted.state.standing, Some(api::Standing::Failed));
    let sent = resumed.receive();
    assert!(matches!(
        &sent.request,
        ClientRequest::ChatDeliver { chat_id, delivery, .. } if *chat_id == successor.id && *delivery == key
    ));
    resumed.respond(&sent, ServerResponse::Accepted);
    answer(&lines, 3).unwrap();
}

#[test]
fn a_refused_restart_preserves_recovery_advice_and_distinguishes_settings_from_messages() {
    let gone = session();
    let start = (gone.id, OpenFor::Restart("resumable"));
    let mut stopped = ended();
    stopped.capabilities.fast_mode = true;
    let revoked = super::super::not_allowed("start work");
    let (watch, _daemon, lines, _) = follow_from(
        &gone,
        stopped,
        vec![
            (start, Err(revoked.clone())),
            (
                start,
                Err(api_error(
                    api::ErrorCode::NotAllowed,
                    "Not logged in Please run /login",
                )),
            ),
            (
                start,
                Err(api_error(
                    api::ErrorCode::NotAllowed,
                    "Provider exited with exit status: 1",
                )),
            ),
        ],
        Start {
            starts_work: true,
            ..Start::default()
        },
    );
    for (id, expected) in [
        (2, revoked),
        (
            3,
            api_error(
                api::ErrorCode::NotAllowed,
                "Claude isn't signed in. Sign in to the account on your computer to continue.",
            ),
        ),
        (
            4,
            api_error(
                api::ErrorCode::NotAllowed,
                "The agent couldn't start. Try again or open this chat on your computer.",
            ),
        ),
    ] {
        assert!(watch.send(Command::Chat {
            id,
            command: chat::Command::SetFastMode { enabled: true },
            key: None,
        }));
        let failed = change(&lines);
        assert_eq!(failed.state.error.as_ref(), Some(&expected.message));
        assert_eq!(failed.state.standing, Some(api::Standing::Failed));
        assert_eq!(answer(&lines, id).unwrap_err(), expected);
    }
}

/// Waking a parked chat and restarting with actionable stderr both explain the
/// failure cleanly, keep specific causes, and avoid marking usage limits Failed.
#[test]
fn a_parked_wake_or_stderr_restart_failure_keeps_specific_causes_and_limits() {
    let parked_session = session();
    let wake = (parked_session.id, OpenFor::ResumeParked);
    let mut snapshot = ended();
    snapshot.provider_parked = true;
    snapshot.error = None;
    let (watch, _daemon, lines, _shown) = follow_from(
        &parked_session,
        snapshot,
        vec![
            (
                wake,
                Err(api_error(
                    api::ErrorCode::NotAllowed,
                    "Provider exited with exit status: 1",
                )),
            ),
            (
                wake,
                Err(api_error(
                    api::ErrorCode::NotAllowed,
                    "Provider exited with exit status: 1\nProvider stderr (last 16 KiB): error: no such model",
                )),
            ),
            (
                wake,
                Err(api_error(
                    api::ErrorCode::NotAllowed,
                    "Provider exited with exit status: 1. Last ignored output: You've hit your limit · resets 3pm",
                )),
            ),
        ],
        Start {
            starts_work: true,
            ..Start::default()
        },
    );

    assert!(watch.send(message(2, "Wake up", uuid::Uuid::new_v4())));
    let failed = change(&lines);
    assert_eq!(
        failed.state.error.as_deref(),
        Some("The agent couldn't start. Your message wasn't sent. Send it again to retry.")
    );
    assert_eq!(failed.state.standing, Some(api::Standing::Failed));
    let _ = answer(&lines, 2).unwrap_err();

    assert!(watch.send(message(3, "Try again", uuid::Uuid::new_v4())));
    let with_stderr = change(&lines);
    assert!(
        with_stderr
            .state
            .error
            .as_deref()
            .is_some_and(|e| e.contains("no such model")),
        "{:?}",
        with_stderr.state.error
    );
    assert_eq!(with_stderr.state.standing, Some(api::Standing::Failed));
    let _ = answer(&lines, 3).unwrap_err();

    assert!(watch.send(message(4, "One more", uuid::Uuid::new_v4())));
    let limited = change(&lines);
    assert_ne!(limited.state.standing, Some(api::Standing::Failed));
    let _ = answer(&lines, 4).unwrap_err();
}

/// No opening is offered, so asking the daemon to resume it would fail here.
#[test]
fn a_phone_that_may_not_start_work_is_told_so_when_it_writes_to_an_ended_agent() {
    let gone = session();
    let mut snapshot = ended();
    snapshot.capabilities.model_selection = true;
    snapshot.capabilities.permission_modes = vec!["plan".into()];
    snapshot.capabilities.fast_mode = true;
    snapshot.capabilities.compact = true;
    snapshot.models = vec![chat::Model {
        id: "opus".into(),
        label: "Opus".into(),
        reasoning: Vec::new(),
    }];
    let (watch, mut daemon, lines, shown) = follow(&gone, snapshot, Vec::new());
    assert!(!shown.state.exited && shown.state.ready);
    assert!(watch.send(message(2, "Go on", uuid::Uuid::new_v4())));
    let failed = change(&lines);
    let refused = answer(&lines, 2).unwrap_err();
    assert_eq!(failed.state.standing, Some(api::Standing::Failed));
    assert_eq!(failed.state.error.as_ref(), Some(&refused.message));
    assert_eq!(refused.code, api::ErrorCode::NotAllowed);
    assert!(refused.message.contains("start work"), "{refused:?}");

    for (id, command) in (3..).zip([
        chat::Command::SetModel {
            model: "opus".into(),
            reasoning: None,
        },
        chat::Command::SetPermissionMode {
            mode: "plan".into(),
        },
        chat::Command::SetFastMode { enabled: true },
        chat::Command::Compact,
    ]) {
        assert!(watch.send(Command::Chat {
            id,
            command,
            key: None
        }));
        assert_eq!(answer(&lines, id).unwrap_err(), refused);
    }
    // It goes on following the conversation, and the daemon was sent nothing.
    assert!(watch.send(Command::Chat {
        id: 7,
        command: chat::Command::Interrupt,
        key: None,
    }));
    let next = daemon.receive();
    assert!(matches!(
        next.request,
        ClientRequest::ChatCommand {
            command: chat::Command::Interrupt,
            ..
        }
    ));
}

#[test]
fn a_chat_whose_agent_ends_stays_followed_only_while_a_message_starts_it_again() {
    let live = session();
    let over = Err(api_error(
        api::ErrorCode::NotWatchable,
        "The chat has ended",
    ));
    // The daemon hadn't noted the end when the first read of it was answered.
    let (still, _other) = UnixStream::pair().unwrap();
    let (_watch, mut daemon, lines, shown, read, ending) = follow_reading(
        &live,
        chat::Snapshot::default(),
        vec![
            ((live.id, OpenFor::Read), Ok((live.clone(), still))),
            ((live.id, OpenFor::Read), over),
        ],
        Start::default(),
    );
    assert!(!shown.state.exited);
    daemon.respond(
        &read,
        ServerResponse::ChatSnapshot {
            chat_id: live.id,
            snapshot: Some(chat::Snapshot {
                generation: 9,
                ..ended()
            }),
        },
    );
    let kept = change(&lines);
    assert!(!kept.state.exited && kept.state.ready, "{:?}", kept.state);

    daemon.notify(ServerMessage::ChatChanged { chat_id: live.id });
    let read = daemon.receive();
    daemon.respond(
        &read,
        ServerResponse::ChatSnapshot {
            chat_id: live.id,
            snapshot: None,
        },
    );
    let last = change(&lines);
    assert!(last.state.exited && !last.state.ready, "{:?}", last.state);
    assert_eq!(ending.recv_timeout(WAIT).unwrap(), live.id);
}

#[test]
fn a_message_does_not_go_to_another_conversation_that_took_the_chats_place() {
    let gone = session();
    for id in [None, Some("another".into()), ended().session_id] {
        let mut other = session();
        other.launch.session_id = id;
        let (bridge, mut resumed) = link();
        let (watch, _daemon, lines, _) = follow_from(
            &gone,
            ended(),
            vec![(
                (gone.id, OpenFor::Restart("resumable")),
                Ok((other.clone(), bridge)),
            )],
            Start {
                starts_work: true,
                ..Start::default()
            },
        );
        assert!(watch.send(message(2, "Go on", uuid::Uuid::new_v4())));
        if other.launch.session_id == ended().session_id {
            // The descriptor matched but the provider has moved on.
            resumed.attach(
                &other,
                chat::Snapshot {
                    session_id: Some("another".into()),
                    ..Default::default()
                },
            );
        }
        assert_eq!(
            answer(&lines, 2).unwrap_err().code,
            api::ErrorCode::NotWatchable
        );
        assert!(
            read_frame::<ClientEnvelope>(&mut resumed.0)
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn a_message_that_cannot_resume_a_paused_conversation_is_refused_with_the_daemons_reason() {
    let paused = session();
    let reason = api_error(
        api::ErrorCode::NotAllowed,
        "Claude is signed out of this account.",
    );
    let (watch, mut daemon, lines, _) = follow(
        &paused,
        parked(),
        vec![((paused.id, OpenFor::ResumeParked), Err(reason.clone()))],
    );
    assert!(watch.send(message(2, "Go on", uuid::Uuid::new_v4())));
    assert_eq!(answer(&lines, 2).unwrap_err(), reason);

    // Nothing was sent, and the conversation is still followed.
    assert!(watch.send(Command::Chat {
        id: 3,
        command: chat::Command::Interrupt,
        key: None,
    }));
    let next = daemon.receive();
    assert!(matches!(
        next.request,
        ClientRequest::ChatCommand {
            chat_id,
            command: chat::Command::Interrupt,
        } if chat_id == paused.id
    ));
    daemon.respond(&next, ServerResponse::Accepted);
    answer(&lines, 3).unwrap();
}

/// The provider can pause between the phone's last look and its message.
#[test]
fn messages_the_provider_paused_before_taking_are_each_delivered_once_more_in_order() {
    let paused = session();
    let successor = session();
    let (bridge, mut resumed) = link();
    let (watch, mut daemon, lines, _) = follow(
        &paused,
        chat::Snapshot::default(),
        vec![(
            (paused.id, OpenFor::ResumeParked),
            Ok((successor.clone(), bridge)),
        )],
    );
    let keys = [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()];
    assert!(watch.send(message(2, "First", keys[0])));
    assert!(watch.send(message(3, "Second", keys[1])));
    let refused = daemon.receive();
    daemon.receive();
    let before_input = || {
        ServerMessage::Error(ProtocolError {
            code: ProtocolErrorCode::NotAdmitted,
            message: chat::failure::PARKED_BEFORE_INPUT.into(),
            retryable: false,
        })
    };
    daemon.reply(&refused, before_input());

    resumed.attach(&successor, chat::Snapshot::default());
    let again = keys.map(|key| {
        let sent = resumed.receive();
        assert!(
            matches!(
                &sent.request,
                ClientRequest::ChatDeliver { chat_id, delivery, .. }
                    if *chat_id == successor.id && *delivery == key
            ),
            "{:?}",
            sent.request
        );
        sent
    });
    resumed.respond(&again[1], ServerResponse::Accepted);
    answer(&lines, 3).unwrap();
    // Refused a second time, the message stays with the person.
    resumed.reply(&again[0], before_input());
    assert_eq!(
        answer(&lines, 2).unwrap_err().code,
        api::ErrorCode::NotAllowed
    );
}

#[test]
fn a_paused_conversation_resumed_elsewhere_under_its_own_identity_stays_followed() {
    let paused = session();
    let (bridge, mut resumed) = link();
    let (watch, mut daemon, lines, _) = follow(
        &paused,
        parked(),
        vec![((paused.id, OpenFor::Read), Ok((paused.clone(), bridge)))],
    );
    daemon.notify(ServerMessage::MobileChanged {
        topic: MobileWatch::Conversation(paused.id),
    });
    resumed.attach(&paused, chat::Snapshot::default());
    let read = resumed.receive();
    assert!(matches!(read.request, ClientRequest::ChatRead { .. }));
    assert!(watch.send(Command::Chat {
        id: 2,
        command: chat::Command::Interrupt,
        key: None,
    }));
    let interrupt = resumed.receive();
    resumed.respond(&interrupt, ServerResponse::Accepted);
    answer(&lines, 2).unwrap();
}

fn next_line(lines: &Lines) -> api::ServerLine {
    match lines.next(WAIT).expect("a line for the phone") {
        Outgoing::Line(line) => *line,
        Outgoing::Exit => panic!("the bridge exited"),
        Outgoing::TerminalScreen(_) => panic!("unexpected terminal screen"),
    }
}

#[test]
fn a_completed_conversation_publishes_its_final_state_and_answers_pending_requests() {
    finish_watch(false);
}

#[test]
fn an_explicit_close_does_not_show_a_recovery_error() {
    finish_watch(true);
}

fn finish_watch(removed: bool) {
    let (bridge, daemon) = UnixStream::pair().unwrap();
    let (outbox, lines) = Outbox::new();
    let (ended, ending) = mpsc::channel();
    let session = session();
    let chat_id = session.id;
    let expected_ack = uuid::Uuid::new_v4();
    let watch = start_scripted(
        1,
        session.clone(),
        bridge,
        proof(),
        outbox,
        Some(expected_ack),
        move |chat, unfollowable| ended.send((chat, unfollowable)).unwrap(),
    )
    .unwrap();
    let mut daemon = Daemon(daemon);
    let attach = daemon.receive();
    assert!(matches!(attach.request, ClientRequest::ChatAttach { .. }));
    daemon.respond(
        &attach,
        ServerResponse::ChatAttached {
            session,
            snapshot: chat::Snapshot {
                generation: 1,
                ..chat::Snapshot::default()
            },
        },
    );
    let visibility = daemon.receive();
    assert!(matches!(
        visibility.request,
        ClientRequest::ChatVisibility { visible: true, .. }
    ));
    daemon.respond(&visibility, ServerResponse::Accepted);
    daemon.approve_watch(chat_id);
    assert_eq!(
        next_line(&lines),
        api::ServerLine::Ok {
            id: 1,
            reply: api::Reply::default()
        }
    );
    let api::ServerLine::Event(api::Event::Conversation(update)) = next_line(&lines) else {
        panic!("the watch did not publish its first reset");
    };
    assert!(update.reset);
    let checkpoint = update.read_checkpoint.as_deref().unwrap().parse().unwrap();

    // Rewatching while hidden reads the next presentation and does not
    // acknowledge. A delayed read from another watch is refused.
    let read = daemon.receive();
    assert!(matches!(read.request, ClientRequest::ChatRead { .. }));
    assert!(watch.send(Command::Read {
        id: 2,
        checkpoint: uuid::Uuid::new_v4(),
    }));
    assert!(matches!(
        next_line(&lines),
        api::ServerLine::Error { id: Some(2), error } if error.code == api::ErrorCode::NotWatching
    ));
    assert!(watch.send(Command::Read { id: 3, checkpoint }));
    let acknowledge = daemon.receive();
    assert!(matches!(
        acknowledge.request,
        ClientRequest::ChatAcknowledge { chat_id: id, epoch: 1 } if id == chat_id
    ));
    assert!(lines.outgoing.try_recv().is_err());
    daemon.respond(&acknowledge, ServerResponse::Accepted);
    let dismiss = daemon.receive();
    assert!(matches!(
        dismiss.request,
        ClientRequest::AcknowledgeNotification { id } if id == expected_ack
    ));
    assert!(lines.outgoing.try_recv().is_err());
    daemon.respond(&dismiss, ServerResponse::Accepted);
    assert_eq!(
        next_line(&lines),
        api::ServerLine::Ok {
            id: 3,
            reply: api::Reply::default()
        }
    );
    assert!(watch.send(Command::Chat {
        id: 7,
        command: chat::Command::Interrupt,
        key: None,
    }));
    let interrupt = daemon.receive();
    assert!(matches!(
        interrupt.request,
        ClientRequest::ChatCommand { .. }
    ));
    // A close from elsewhere arrives while a presentation is already in
    // flight. The bridge lets that read finish and asks once more.
    daemon.notify(ServerMessage::MobileChanged {
        topic: MobileWatch::Conversation(chat_id),
    });
    daemon.respond(
        &read,
        ServerResponse::ChatSnapshot {
            chat_id,
            snapshot: None,
        },
    );
    let final_read = daemon.receive();
    assert!(matches!(final_read.request, ClientRequest::ChatRead { .. }));
    let message = if removed {
        daemon.reply(
            &final_read,
            ServerMessage::Error(ProtocolError {
                code: ProtocolErrorCode::TerminalUnavailable,
                message: "Exact native chat is not hosted; explicit recovery is required".into(),
                retryable: false,
            }),
        );
        "The chat was closed."
    } else {
        daemon.respond(
            &final_read,
            ServerResponse::ChatSnapshot {
                chat_id,
                snapshot: Some(chat::Snapshot {
                    generation: 2,
                    exited: true,
                    ..chat::Snapshot::default()
                }),
            },
        );
        assert!(matches!(
            next_line(&lines),
            api::ServerLine::Event(api::Event::Conversation(update)) if update.state.exited
        ));
        "The chat ended."
    };
    assert_eq!(
        ending.recv_timeout(WAIT).unwrap(),
        (chat_id, Some(message.into())),
        "the bridge is told why after publishing any final state"
    );
    let api::ServerLine::Error { id: Some(7), error } = next_line(&lines) else {
        panic!("the interrupt is answered");
    };
    assert_eq!(error.code, api::ErrorCode::OutcomeUnknown);
}

#[test]
fn refreshing_a_read_checkpoint_keeps_pending_commands_on_the_same_watch() {
    refresh_read_checkpoint(false);
}

#[test]
fn a_retryable_read_keeps_the_checkpoint_for_the_next_retained_presentation() {
    refresh_read_checkpoint(true);
}

fn refresh_read_checkpoint(transient_read: bool) {
    use cagents::{
        model::RunId,
        notifications::{Event, Evidence, Kind, Notice, Snapshot, Target},
    };

    let (bridge, daemon) = UnixStream::pair().unwrap();
    daemon.set_read_timeout(Some(WAIT)).unwrap();
    let (outbox, lines) = Outbox::new();
    let mut daemon = Daemon(daemon);
    let session = session();
    let chat_id = session.id;
    let watch =
        start_scripted(1, session.clone(), bridge, proof(), outbox, None, |_, _| {}).unwrap();
    let attach = daemon.receive();
    daemon.respond(
        &attach,
        ServerResponse::ChatAttached {
            session,
            snapshot: chat::Snapshot::default(),
        },
    );
    let visibility = daemon.receive();
    daemon.respond(&visibility, ServerResponse::Accepted);
    daemon.approve_watch(chat_id);
    assert_eq!(
        next_line(&lines),
        api::ServerLine::Ok {
            id: 1,
            reply: api::Reply::default()
        }
    );
    let api::ServerLine::Event(api::Event::Conversation(initial)) = next_line(&lines) else {
        panic!("the watch did not publish its reset");
    };
    let old_checkpoint = initial.read_checkpoint.unwrap().parse().unwrap();
    let initial_read = daemon.receive();
    assert!(matches!(
        initial_read.request,
        ClientRequest::ChatRead { .. }
    ));

    assert!(watch.send(Command::Chat {
        id: 2,
        command: chat::Command::Interrupt,
        key: None,
    }));
    let interrupt = daemon.receive();
    assert!(matches!(
        interrupt.request,
        ClientRequest::ChatCommand { .. }
    ));

    assert!(watch.send(Command::RefreshReadCheckpoint { id: 3 }));
    let refresh = daemon.receive();
    assert_eq!(refresh.request, ClientRequest::ReadNotifications);
    let notice = Notice {
        id: uuid::Uuid::new_v4(),
        event: Event::session(
            chat_id,
            Provider::Claude,
            "/fixture/project".into(),
            Evidence {
                key: "new".into(),
                kind: Kind::Waiting,
            },
        ),
        delivered: true,
        acknowledged: false,
        window: None,
    };
    // An automation's run in this chat is told of by the run.
    let run = Notice {
        id: uuid::Uuid::new_v4(),
        event: Event {
            target: Target::AgentRun(RunId::new()),
            ..notice.event.clone()
        },
        ..notice.clone()
    };
    let elsewhere = Notice {
        id: uuid::Uuid::new_v4(),
        event: Event {
            source_session: Some(TerminalId::new()),
            ..run.event.clone()
        },
        ..notice.clone()
    };
    daemon.respond(
        &refresh,
        ServerResponse::Notifications {
            snapshot: Snapshot {
                notices: vec![notice.clone(), elsewhere, run.clone()],
                diagnostic: None,
            },
        },
    );
    daemon.respond(
        &initial_read,
        ServerResponse::ChatSnapshot {
            chat_id,
            snapshot: None,
        },
    );
    let expected_read = ClientRequest::ChatRead {
        chat_id,
        after_generation: None,
    };
    let presentation = daemon.receive();
    assert_eq!(presentation.request, expected_read);
    assert!(
        lines.outgoing.try_recv().is_err(),
        "a journal receipt alone is not a presentation"
    );
    let (presentation, pending_command, command_id) = if transient_read {
        daemon.reply(
            &presentation,
            ServerMessage::Error(ProtocolError {
                code: ProtocolErrorCode::TerminalUnavailable,
                message: "Retained provider presentation is temporarily unavailable.".into(),
                retryable: true,
            }),
        );
        daemon.respond(&interrupt, ServerResponse::Accepted);
        assert_eq!(
            next_line(&lines),
            api::ServerLine::Ok {
                id: 2,
                reply: api::Reply::default()
            }
        );

        // Commands can still use the watch while the actor waits to publish
        // its scheduled reread, and no extra presentation request races them.
        let key = uuid::Uuid::new_v4();
        assert!(watch.send(Command::Chat {
            id: 6,
            command: chat::Command::Interrupt,
            key: Some(key),
        }));
        let pending_command = daemon.receive();
        assert!(matches!(
            pending_command.request,
            ClientRequest::ChatDeliver { delivery, .. } if delivery == key
        ));
        daemon.notify(ServerMessage::ChatChanged { chat_id });
        let presentation = daemon.receive();
        assert_eq!(presentation.request, expected_read);
        assert!(lines.outgoing.try_recv().is_err());
        (presentation, pending_command, 6)
    } else {
        (presentation, interrupt, 2)
    };
    daemon.respond(
        &presentation,
        ServerResponse::ChatSnapshot {
            chat_id,
            snapshot: Some(chat::Snapshot {
                generation: 2,
                title: Some("The refreshed conversation".into()),
                ..chat::Snapshot::default()
            }),
        },
    );
    assert_eq!(
        next_line(&lines),
        api::ServerLine::Ok {
            id: 3,
            reply: api::Reply::default()
        }
    );
    let api::ServerLine::Event(api::Event::Conversation(fresh)) = next_line(&lines) else {
        panic!("the watch did not publish a refreshed presentation");
    };
    assert_eq!(fresh.session, chat_id.to_string());
    assert!(fresh.reset);
    // The phone calls a conversation what its list does, not what the
    // conversation's provider does.
    assert_eq!(fresh.state.title, None);
    let checkpoint = fresh.read_checkpoint.unwrap().parse().unwrap();
    assert_ne!(old_checkpoint, checkpoint);

    assert!(watch.send(Command::Read {
        id: 4,
        checkpoint: old_checkpoint
    }));
    assert!(matches!(
        next_line(&lines),
        api::ServerLine::Error { id: Some(4), error } if error.code == api::ErrorCode::NotWatching
    ));
    assert!(watch.send(Command::Read { id: 5, checkpoint }));
    let read = daemon.receive();
    assert!(matches!(
        read.request,
        ClientRequest::ChatAcknowledge { .. }
    ));
    daemon.respond(&read, ServerResponse::Accepted);
    for read in [run.id, notice.id] {
        assert!(lines.outgoing.try_recv().is_err(), "not all are read yet");
        let dismiss = daemon.receive();
        assert_eq!(
            dismiss.request,
            ClientRequest::AcknowledgeNotification { id: read }
        );
        daemon.respond(&dismiss, ServerResponse::Accepted);
    }
    assert_eq!(
        next_line(&lines),
        api::ServerLine::Ok {
            id: 5,
            reply: api::Reply::default()
        }
    );

    daemon.respond(&pending_command, ServerResponse::Accepted);
    assert_eq!(
        next_line(&lines),
        api::ServerLine::Ok {
            id: command_id,
            reply: api::Reply::default()
        }
    );
}

/// Taken for refusals, these would have the person ask for them twice.
#[test]
fn a_change_the_provider_never_confirmed_may_have_been_made() {
    use chat::failure::{
        COMMAND_UNACKNOWLEDGED, PARKED_BEFORE_INPUT,
        delivery::{DELIVERY_NOT_SENT, LOST_DELIVERY_OUTCOME},
    };
    let read = |code, message: &str| {
        not_done(&ProtocolError {
            code,
            message: message.into(),
            retryable: false,
        })
        .code
    };
    for unknown in [COMMAND_UNACKNOWLEDGED, LOST_DELIVERY_OUTCOME] {
        assert_eq!(
            read(ProtocolErrorCode::TerminalUnavailable, unknown),
            api::ErrorCode::OutcomeUnknown
        );
    }
    assert_eq!(
        read(ProtocolErrorCode::TerminalUnavailable, DELIVERY_NOT_SENT),
        api::ErrorCode::Unavailable
    );
    assert_eq!(
        read(ProtocolErrorCode::NotAdmitted, PARKED_BEFORE_INPUT),
        api::ErrorCode::NotAllowed
    );
    assert_eq!(
        read(ProtocolErrorCode::TerminalUnavailable, chat::PROMPT_GONE),
        api::ErrorCode::NotFound
    );
}

#[test]
fn a_chat_left_in_the_inventory_for_cleanup_does_not_override_the_phone_lookup() {
    use cagents::terminal::ipc::{
        FrameCodec, MAX_FRAME_BYTES, capabilities::Capabilities, named::HostedChat,
    };

    let (stream, mut daemon) = link();
    let id = TerminalId::new();
    let server = thread::spawn(move || {
        let hello = daemon.receive();
        let welcome = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(hello.request_id),
            proof: proof(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof(),
                    resumed: vec![],
                },
            },
        };
        write_frame(
            &mut daemon.0,
            &Capabilities::only(HostedChat::CAPABILITY).with_frame(welcome),
        )
        .unwrap();
        let Frame::Named(request) = FrameCodec::new(MAX_FRAME_BYTES)
            .read_decoding(&mut daemon.0, Frame::<ClientEnvelope>::decode)
            .unwrap()
            .expect("a lookup")
        else {
            panic!("the inventory does not say which chats a phone can follow")
        };
        assert_eq!(
            request.decode_payload::<HostedChat>().unwrap(),
            HostedChat {
                chat: id,
                resume: false
            }
        );
        write_frame(
            &mut daemon.0,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: proof(),
                message: ServerMessage::Error(ProtocolError {
                    code: ProtocolErrorCode::TerminalNotFound,
                    message: "The chat has ended".into(),
                    retryable: false,
                }),
            },
        )
        .unwrap();
    });
    let mut control = ControlClient::from_stream(stream).unwrap();
    // An older peer can look up a chat and wake it from idle, but must
    // receive no request to start an ended agent.
    assert_eq!(control.restart_hosted_chat(id, "resumable").unwrap(), None);
    assert_eq!(hosted(&mut control, id).unwrap(), None);
    server.join().unwrap();
}

#[test]
fn a_stopped_conversation_lookup_closes_its_socket_and_answers_pending_commands() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("daemon");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let (outbox, lines) = Outbox::new();
    let (ended, ending) = mpsc::channel();
    let chat_id = TerminalId::new();
    let shared = Arc::<details::Shared>::default();
    let watch = Watch::connect(
        1,
        chat_id,
        path,
        proof(),
        outbox,
        shared.clone(),
        Start::default(),
        move |chat, why| ended.send((chat, why)).unwrap(),
    )
    .unwrap();
    let (stream, _) = listener.accept().unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut daemon = Daemon(stream);
    let hello = daemon.receive();
    assert!(matches!(hello.request, ClientRequest::Connect { .. }));
    daemon.respond(
        &hello,
        ServerResponse::Connected {
            proof: proof(),
            resumed: Vec::new(),
        },
    );
    let list = daemon.receive();
    assert_eq!(list.request, ClientRequest::ChatList);

    assert!(watch.send(Command::Chat {
        id: 2,
        command: chat::Command::Interrupt,
        key: None,
    }));
    assert!(watch.send(Command::Detail {
        id: 3,
        request: details::Request::Output {
            item: "command".into(),
            cursor: None,
        },
        slot: shared.reserve().unwrap(),
    }));
    assert!(shared.reserve().is_none());
    let upload_slot = Arc::new(());
    assert!(watch.send(Command::AttachedPrompt {
        id: 4,
        text: String::new(),
        images: vec![api::ImageUpload {
            name: "photo.png".into(),
            png_base64: String::new(),
        }],
        files: files::Taken::default(),
        mode: api::SendMode::Send,
        key: None,
        slot: upload_slot.clone(),
    }));
    drop(watch);
    assert!(
        read_frame::<ClientEnvelope>(&mut daemon.0)
            .unwrap()
            .is_none()
    );
    assert_eq!(ending.recv_timeout(WAIT).unwrap(), (chat_id, None));
    assert!(matches!(
        next_line(&lines),
        api::ServerLine::Error { id: Some(1), error } if error.code == api::ErrorCode::NotWatching
    ));
    for request in [2, 3, 4] {
        assert!(matches!(
            next_line(&lines),
            api::ServerLine::Error { id: Some(id), error }
                if id == request && error.code == api::ErrorCode::Unavailable
        ));
    }
    assert_eq!(Arc::strong_count(&upload_slot), 1);
    assert!(shared.reserve().is_some());
}

#[test]
fn a_watch_stopped_while_attaching_answers_once_and_sends_no_conversation() {
    let (bridge, daemon) = UnixStream::pair().unwrap();
    let (outbox, lines) = Outbox::new();
    let (ended, ending) = mpsc::channel();
    let watch = start_scripted(
        1,
        session(),
        bridge,
        proof(),
        outbox,
        None,
        move |chat, unfollowable| ended.send((chat, unfollowable)).unwrap(),
    )
    .unwrap();
    let mut daemon = Daemon(daemon);
    let attach = daemon.receive();
    assert!(matches!(attach.request, ClientRequest::ChatAttach { .. }));
    drop(watch);
    // The daemon sees detach before it replies to the pending attach.
    assert!(
        read_frame::<ClientEnvelope>(&mut daemon.0)
            .unwrap()
            .is_none()
    );

    let api::ServerLine::Error { id: Some(1), error } = next_line(&lines) else {
        panic!("the watch is answered with an error");
    };
    assert_eq!(error.code, api::ErrorCode::NotWatching);
    assert_eq!(ending.recv_timeout(WAIT).unwrap().1, None);
    assert!(
        lines
            .outgoing
            .recv_timeout(Duration::from_millis(200))
            .is_err(),
        "nothing more reaches the phone"
    );
}

/// Messages `from..to` of a long conversation, as a window shows them.
#[derive(Clone)]
struct Shown {
    generation: u64,
    from: usize,
    to: usize,
    has_later: bool,
    /// What the newest says.
    newest: String,
}

impl Shown {
    fn new(generation: u64, from: usize, to: usize) -> Self {
        Self {
            generation,
            from,
            to,
            has_later: false,
            newest: "An answer".into(),
        }
    }

    fn snapshot(&self) -> chat::Snapshot {
        chat::Snapshot {
            generation: self.generation,
            has_earlier: self.from > 0,
            has_later: self.has_later,
            items: (self.from..self.to)
                .map(|n| {
                    Arc::new(chat::Item {
                        started_at: None,
                        id: row(n),
                        role: chat::Role::Assistant,
                        content: chat::ItemContent::Text {
                            text: if n + 1 == self.to {
                                self.newest.clone()
                            } else {
                                "An answer".into()
                            },
                            thinking: false,
                            phase: Default::default(),
                        },
                        at: None,
                    })
                })
                .collect(),
            ..chat::Snapshot::default()
        }
    }
}

fn row(n: usize) -> String {
    format!("message-{n}")
}

const OWN: Scope = own(false, Earlier::None);
const FULL: Scope = own(true, Earlier::None);

const fn own(full: bool, earlier: Earlier) -> Scope {
    Scope::Own {
        full,
        earlier,
        rows: 1,
    }
}

fn load_earlier(id: u64) -> Command {
    Command::Chat {
        id,
        command: chat::Command::LoadEarlier,
        key: None,
    }
}

fn show_latest(id: u64, following: bool) -> Command {
    Command::Latest { id, following }
}

/// The next change sent to the phone.
fn change(lines: &Lines) -> api::ConversationUpdate {
    match next_line(lines) {
        api::ServerLine::Event(api::Event::Conversation(update)) => *update,
        line => panic!("no change to the conversation: {line:?}"),
    }
}

fn answered(lines: &Lines, id: u64) {
    assert!(matches!(
        next_line(lines),
        api::ServerLine::Ok { id: answered, .. } if answered == id
    ));
}

/// A phone opens `session` from `from`, before the daemon lets it attach.
fn own_watch(
    session: &chat::Session,
    from: Start,
    ended: impl FnOnce(TerminalId, Option<String>) + Send + 'static,
) -> (Watch, Daemon, Lines) {
    let (bridge, daemon) = link();
    let (outbox, lines) = Outbox::new();
    let mut first = Some((session.clone(), bridge));
    let watch = Watch::start(
        1,
        session.id,
        outbox,
        Arc::default(),
        from,
        move |stop, _, _| {
            let (session, stream) = first.take().expect("the watch is opened once");
            stop.register(&stream)
                .map_err(|error| Failure::DaemonLost(error.to_string()))?;
            Ok(Opening {
                session,
                resume_note: None,
                notices: Vec::new(),
                stream,
                protocol: PROTOCOL_VERSION,
                proof: proof(),
                next_request_id: 2,
                own_window: true,
            })
        },
        ended,
    )
    .unwrap();
    (watch, daemon, lines)
}

/// What the phone is shown first.
fn opened(lines: &Lines) -> Vec<String> {
    answered(lines, 1);
    let update = change(lines);
    assert!(update.reset);
    update.order.unwrap()
}

fn rows(range: std::ops::Range<usize>) -> Vec<String> {
    range.map(row).collect()
}

/// A phone that follows messages 172 to 299 of `session` as every reader does,
/// with the read its first answer led to.
fn follow_own(session: &chat::Session, from: Start) -> (Watch, Daemon, Lines) {
    let shown = Shown::new(5, 172, 300);
    let (watch, mut daemon, lines) = own_watch(session, from, |_, _| {});
    daemon.attach(session, shown.snapshot());
    assert_eq!(opened(&lines), rows(172..300));
    let (request, ask) = daemon.asked();
    assert!(ask.opening());
    assert_eq!(ask.after, None, "nothing was read yet that a change fits");
    daemon.show_whole(request, session.id, Scope::Shared, &shown);
    (watch, daemon, lines)
}

/// Loads the messages before those [`follow_own`] shows.
fn went_back(session: &chat::Session, from: Start) -> (Watch, Daemon, Lines, Shown) {
    let (watch, mut daemon, lines) = follow_own(session, from);
    assert!(watch.send(load_earlier(2)));
    let (request, ask) = daemon.asked();
    assert_eq!((ask.rows, ask.from, ask.before), (256, None, None));
    assert!(ask.more);
    let shown = Shown::new(5, 44, 300);
    daemon.show_whole(request, session.id, OWN, &shown);
    let update = change(&lines);
    assert!(!update.reset);
    assert_eq!(
        update.order.unwrap(),
        (44..300).map(row).collect::<Vec<_>>()
    );
    let sent: Vec<_> = update.items.into_iter().map(|item| item.id).collect();
    assert_eq!(sent, (44..172).map(row).collect::<Vec<_>>());
    answered(&lines, 2);
    (watch, daemon, lines, shown)
}

#[test]
fn a_reply_after_loading_earlier_messages_sends_the_phone_only_its_new_words() {
    let session = session();
    let (_watch, mut daemon, lines, mut shown) = went_back(&session, Start::default());
    for (generation, words) in [(6, " that"), (7, " goes on")] {
        shown.generation = generation;
        shown.newest.push_str(words);
        daemon.notify(ServerMessage::ChatChanged {
            chat_id: session.id,
        });
        let (request, ask) = daemon.asked();
        // Rows that arrive don't push out what the phone loaded.
        assert_eq!(ask.from, Some(row(44)));
        assert_eq!(ask.after, None);
        daemon.show_whole(request, session.id, OWN, &shown);
        let update = change(&lines);
        assert!(!update.reset);
        assert_eq!(update.order, None);
        assert_eq!(update.items, Vec::new());
        assert_eq!(update.catalog, None);
        let [append] = update.appends.as_slice() else {
            panic!("one message grew: {:?}", update.appends);
        };
        assert_eq!(
            (append.id.as_str(), append.text.as_str()),
            ("message-299", words)
        );
    }
}

/// The app keeps the row being read, and what the reader opened, by identity.
#[test]
fn rows_keep_their_identity_and_order_from_changes_to_whole_windows_and_back() {
    let session = session();
    let (_watch, mut daemon, lines) = follow_own(&session, Start::default());
    let changed = |daemon: &mut Daemon| {
        daemon.notify(ServerMessage::ChatChanged {
            chat_id: session.id,
        });
        daemon.asked()
    };
    // A change to the window readers share.
    let held = Shown::new(5, 172, 300);
    let mut grown = Shown::new(6, 172, 300);
    grown.newest = "An answer that".into();
    let (request, ask) = changed(&mut daemon);
    assert_eq!(ask.after, Some(5));
    let mut metadata = grown.snapshot();
    let items = std::mem::take(&mut metadata.items);
    let update = chat::presentation::Presentation {
        base_generation: 5,
        file_changes_unchanged: false,
        metadata,
        order: items.iter().map(|item| item.id.clone()).collect(),
        changes: vec![chat::presentation::ItemChange::between(
            held.snapshot().items.last().map(|item| &**item),
            &items[127],
        )],
        children: Vec::new(),
    };
    daemon.show(
        request,
        Scope::Shared,
        &ServerResponse::ChatUpdate {
            chat_id: session.id,
            update,
        },
    );
    let update = change(&lines);
    assert!(!update.reset && update.order.is_none() && update.items.is_empty());
    assert_eq!(update.appends.len(), 1);

    // A desktop goes elsewhere, so the phone's window is its own: the same
    // rows, and one more word.
    grown.generation = 7;
    grown.newest.push_str(" goes on");
    let (request, ask) = changed(&mut daemon);
    assert_eq!(ask.after, Some(6));
    daemon.show_whole(request, session.id, OWN, &grown);
    let update = change(&lines);
    assert!(!update.reset && update.order.is_none() && update.items.is_empty());
    assert_eq!(update.appends.len(), 1);

    // The desktop returns. Only a whole window fits now, with a new message.
    let (request, ask) = changed(&mut daemon);
    assert!(ask.opening());
    assert_eq!(ask.after, None);
    let mut back = Shown::new(8, 173, 301);
    back.newest = "Another".into();
    let mut snapshot = back.snapshot();
    snapshot.items[126] = grown.snapshot().items[127].clone();
    daemon.show(
        request,
        Scope::Shared,
        &ServerResponse::ChatSnapshot {
            chat_id: session.id,
            snapshot: Some(snapshot),
        },
    );
    let update = change(&lines);
    assert!(!update.reset && update.appends.is_empty());
    assert_eq!(
        update.order.unwrap(),
        (173..301).map(row).collect::<Vec<_>>()
    );
    let sent: Vec<_> = update.items.into_iter().map(|item| item.id).collect();
    assert_eq!(sent, [row(300)]);
    let (_, ask) = changed(&mut daemon);
    assert_eq!(ask.after, Some(8));
}

/// Goes on from [`went_back`] until the newest messages are left out.
fn moved_back(session: &chat::Session, from: Start) -> (Watch, Daemon, Lines, Shown) {
    let (watch, mut daemon, lines, _) = went_back(session, from);
    assert!(watch.send(load_earlier(3)));
    let (request, ask) = daemon.asked();
    assert_eq!((ask.rows, ask.from), (384, Some(row(44))));
    // It fills up before it gets any further, and moves at once.
    daemon.show_whole(request, session.id, FULL, &Shown::new(5, 44, 300));
    let (request, ask) = daemon.asked();
    assert_eq!((ask.rows, ask.from), (256, None));
    assert_eq!(ask.before, Some(row(172)));
    let mut moved = Shown::new(5, 0, 172);
    moved.has_later = true;
    daemon.show_whole(request, session.id, OWN, &moved);
    let update = change(&lines);
    assert!(!update.reset && update.state.has_later);
    let order = update.order.unwrap();
    assert_eq!(order[..172], rows(0..172));
    let [notice] = &order[172..] else {
        panic!("one row says that newer messages are left out: {order:?}");
    };
    assert!(update.items.iter().any(|item| item.id == *notice));
    answered(&lines, 3);
    (watch, daemon, lines, moved)
}

/// What arrives at the end leaves a place that moved as it is, and its rows
/// are not sent again for that. A message brings back the newest.
#[test]
fn a_full_window_moves_back_until_the_phone_sends_a_message() {
    let session = session();
    let (watch, mut daemon, lines, mut moved) = moved_back(&session, Start::default());
    daemon.notify(ServerMessage::ChatChanged {
        chat_id: session.id,
    });
    let (request, ask) = daemon.asked();
    assert_eq!(ask.before, Some(row(172)));
    assert_eq!(
        ask.held,
        Some(Held {
            last: row(171),
            rows: 1
        })
    );
    moved.generation = 6;
    let mut state = moved.snapshot();
    state.items.clear();
    state.has_later = false;
    state.selected_model = Some("haiku".into());
    daemon.show(
        request,
        Scope::Kept,
        &ServerResponse::ChatSnapshot {
            chat_id: session.id,
            snapshot: Some(state),
        },
    );
    let update = change(&lines);
    assert!(!update.reset && update.state.has_later);
    assert_eq!(update.state.model.as_deref(), Some("haiku"));
    assert_eq!((update.order, update.items), (None, Vec::new()));

    assert!(watch.send(message(4, "Go on", uuid::Uuid::new_v4())));
    let sent = daemon.receive();
    assert!(matches!(sent.request, ClientRequest::ChatDeliver { .. }));
    let (request, ask) = daemon.asked();
    assert!(ask.opening());
    assert_eq!(ask.held, None);
    daemon.show_whole(request, session.id, Scope::Shared, &Shown::new(7, 172, 300));
    let update = change(&lines);
    assert!(!update.reset && !update.state.has_later);
    assert_eq!(update.order.unwrap(), rows(172..300));
    daemon.respond(&sent, ServerResponse::Accepted);
    answered(&lines, 4);
}

/// The person can also ask for the newest messages by themselves.
#[test]
fn a_place_that_moved_back_returns_to_the_newest_messages_when_asked() {
    let session = session();
    let (watch, mut daemon, lines, _) = moved_back(&session, Start::default());
    assert!(watch.send(show_latest(4, false)));
    let (request, ask) = daemon.asked();
    assert!(ask.opening());
    daemon.show_whole(request, session.id, Scope::Shared, &Shown::new(5, 172, 300));
    let update = change(&lines);
    assert!(!update.reset && !update.state.has_later);
    assert_eq!(update.order.unwrap(), rows(172..300));
    answered(&lines, 4);
    // They are shown already.
    assert!(watch.send(show_latest(5, false)));
    answered(&lines, 5);
}

/// A full place whose first row the phone holds leaves out the newest without
/// having moved, and returns to them the same way.
#[test]
fn a_full_place_keeps_its_first_row_and_can_return_to_the_newest() {
    let session = session();
    let (watch, mut daemon, lines, mut shown) = went_back(&session, Start::default());
    let changed = |daemon: &mut Daemon| {
        daemon.notify(ServerMessage::ChatChanged {
            chat_id: session.id,
        });
        daemon.asked()
    };
    let (request, _) = changed(&mut daemon);
    shown.generation = 6;
    shown.has_later = true;
    daemon.show_whole(request, session.id, FULL, &shown);
    let update = change(&lines);
    assert!(update.state.has_later);
    assert_eq!(update.order.unwrap()[..256], rows(44..300));
    let (request, ask) = changed(&mut daemon);
    assert_eq!((ask.from, ask.before), (Some(row(44)), None));
    assert!(ask.held.is_some());
    daemon.show_whole(request, session.id, FULL, &shown);
    assert!(watch.send(show_latest(4, false)));
    let (request, ask) = daemon.asked();
    assert!(ask.opening());
    daemon.show_whole(request, session.id, Scope::Shared, &Shown::new(7, 200, 328));
    assert_eq!(change(&lines).order.unwrap(), rows(200..328));
    answered(&lines, 4);
}

/// A message and its answer go past what a full place holds. Only the app
/// knows whether the person is still at the end, so it asks for them.
#[test]
fn a_place_that_fills_after_a_message_was_sent_stays_until_the_app_asks() {
    let session = session();
    let (watch, mut daemon, lines, _) = filled_after_sending(&session);
    assert!(watch.send(show_latest(5, true)));
    let (request, ask) = daemon.asked();
    assert!(ask.opening());
    daemon.show_whole(request, session.id, Scope::Shared, &Shown::new(7, 173, 301));
    let update = change(&lines);
    assert!(!update.reset && !update.state.has_later);
    assert_eq!(update.order.unwrap(), rows(173..301));
    answered(&lines, 5);
}

/// The answer to the first request doesn't undo the second.
#[test]
fn the_newest_messages_show_when_asked_for_while_going_back() {
    let session = session();
    let (watch, mut daemon, lines, full) = filled_after_sending(&session);
    assert!(watch.send(load_earlier(5)));
    let (request, ask) = daemon.asked();
    assert_eq!(ask.before, Some(row(172)));
    assert!(watch.send(show_latest(6, false)));
    let page = Shown { to: 172, ..full };
    daemon.show_whole(request, session.id, FULL, &page);
    change(&lines);
    answered(&lines, 5);
    let (request, ask) = daemon.asked();
    assert!(ask.opening());
    daemon.show_whole(request, session.id, Scope::Shared, &Shown::new(7, 173, 301));
    assert_eq!(change(&lines).order.unwrap(), rows(173..301));
    answered(&lines, 6);
}

/// A phone that sent a message from a place that then left it out.
fn filled_after_sending(session: &chat::Session) -> (Watch, Daemon, Lines, Shown) {
    let (watch, mut daemon, lines, mut shown) = went_back(session, Start::default());
    assert!(watch.send(message(4, "Go on", uuid::Uuid::new_v4())));
    let sent = daemon.receive();
    assert!(matches!(sent.request, ClientRequest::ChatDeliver { .. }));
    daemon.respond(&sent, ServerResponse::Accepted);
    answered(&lines, 4);
    daemon.notify(ServerMessage::ChatChanged {
        chat_id: session.id,
    });
    let (request, ask) = daemon.asked();
    assert_eq!((ask.from, ask.before), (Some(row(44)), None));
    shown.generation = 6;
    shown.has_later = true;
    daemon.show_whole(request, session.id, FULL, &shown);
    let update = change(&lines);
    assert!(update.state.has_later);
    assert_eq!(update.order.unwrap()[..256], rows(44..300));
    (watch, daemon, lines, shown)
}

/// What a conversation left when it ended can be another page of it. The
/// phone's rows stay, with the newest ones added where they join.
#[test]
fn a_conversation_that_ended_keeps_the_rows_the_phone_loaded() {
    let session = session();
    let (watch, mut daemon, lines, _) = went_back(&session, Start::default());
    let changed = |daemon: &mut Daemon| {
        daemon.notify(ServerMessage::ChatChanged {
            chat_id: session.id,
        });
        daemon.asked()
    };
    // A page that a desktop went to, which has no row of the phone's.
    let (request, _) = changed(&mut daemon);
    let mut page = Shown::new(6, 0, 20);
    page.has_later = true;
    daemon.show_whole(request, session.id, Scope::Ended, &page);

    let (request, ask) = changed(&mut daemon);
    assert_eq!(ask.after, None);
    daemon.show_whole(request, session.id, Scope::Ended, &Shown::new(7, 180, 308));
    let update = change(&lines);
    assert!(!update.reset && update.state.has_earlier && !update.state.has_later);
    assert_eq!(update.order.unwrap(), rows(44..308));
    let sent: Vec<_> = update.items.into_iter().map(|item| item.id).collect();
    assert_eq!(sent, rows(300..308));

    // Nothing gives the messages before them any more, and the phone says so.
    assert!(watch.send(load_earlier(3)));
    let (request, _) = daemon.asked();
    let mut left = Shown::new(7, 180, 308).snapshot();
    left.exited = true;
    daemon.show(
        request,
        Scope::Ended,
        &ServerResponse::ChatSnapshot {
            chat_id: session.id,
            snapshot: Some(left),
        },
    );
    assert!(change(&lines).state.exited);
    assert_eq!(
        answer(&lines, 3).unwrap_err().code,
        api::ErrorCode::NotAllowed
    );
}

/// The person who comes back to a chat finds the rows they loaded, and one who
/// opens it finds the newest. An app that doesn't say which has no other way
/// back to the newest where they are left out.
#[test]
fn a_phone_that_comes_back_to_a_conversation_finds_its_place() {
    for (moved, returning, keeps) in [
        (false, Some(true), true),
        (true, Some(true), true),
        (false, Some(false), false),
        (true, Some(false), false),
        (false, None, true),
        (true, None, false),
    ] {
        let session = session();
        let place = Place::default();
        let from = |returning| Start {
            place: place.clone(),
            returning,
            starts_work: false,
        };
        let (watch, daemon, lines, shown) = if moved {
            moved_back(&session, from(None))
        } else {
            went_back(&session, from(None))
        };
        drop((watch, daemon, lines));

        let (_watch, mut daemon, lines) = own_watch(&session, from(returning), |_, _| {});
        daemon.attach(&session, Shown::new(5, 172, 300).snapshot());
        if !keeps {
            assert_eq!(opened(&lines), rows(172..300));
            assert!(daemon.asked().1.opening());
            continue;
        }
        let (request, ask) = daemon.asked();
        if moved {
            assert_eq!((ask.rows, ask.before), (172, Some(row(172))));
        } else {
            assert_eq!((ask.rows, ask.from), (256, Some(row(44))));
        }
        assert_eq!(ask.held, None, "the daemon sends them all again");
        daemon.show_whole(request, session.id, OWN, &shown);
        assert_eq!(
            opened(&lines)[..shown.to - shown.from],
            rows(shown.from..shown.to)
        );
    }
}

/// The provider can be asked for earlier messages and not give them.
#[test]
fn earlier_messages_the_provider_does_not_give_are_said_to_have_failed() {
    let session = session();
    let (watch, mut daemon, lines) = follow_own(&session, Start::default());
    let shown = Shown::new(5, 172, 300);
    assert!(watch.send(load_earlier(2)));
    let (request, ask) = daemon.asked();
    assert!(ask.more);
    daemon.show_whole(request, session.id, own(false, Earlier::Loading), &shown);
    // Nothing announces the failure.
    let (request, ask) = daemon.asked();
    assert!(!ask.more && ask.rows == 256);
    assert!(lines.outgoing.try_recv().is_err(), "the phone waits");
    daemon.show_whole(request, session.id, own(false, Earlier::Failed), &shown);
    assert_eq!(
        answer(&lines, 2).unwrap_err().code,
        api::ErrorCode::Unavailable
    );
}

/// A chat between two processes goes on, and one the provider is slow with
/// may still get them.
#[test]
fn the_phone_hears_why_earlier_messages_do_not_come() {
    let mut window = OwnWindow::new();
    let mut held = Shown::new(5, 172, 300).snapshot();
    window.changed(own(false, Earlier::Loading));
    let slow = nothing_earlier(&window, &held).unwrap();
    assert_eq!(slow.code, api::ErrorCode::Unavailable);
    assert!(slow.message.contains("still loading"));

    window.changed(own(false, Earlier::NeedsResume));
    let paused = nothing_earlier(&window, &held).unwrap();
    assert_eq!(paused.message, RESUME_FOR_EARLIER);
    held.exited = true;
    let stopped = nothing_earlier(&window, &held).unwrap();
    assert!(stopped.message.contains("ended"));
    held.exited = false;

    window.changed(Scope::Ended);
    let moving = nothing_earlier(&window, &held).unwrap();
    assert_eq!(moving.code, api::ErrorCode::Unavailable);
    assert!(!moving.message.contains("ended"));
    held.exited = true;
    let ended = nothing_earlier(&window, &held).unwrap();
    assert_eq!(ended.code, api::ErrorCode::NotAllowed);
    assert!(ended.message.contains("ended"));
}

/// The daemon can say that a conversation ended while the phone's window is
/// read for the first time.
#[test]
fn a_conversation_that_ends_while_it_opens_ends_its_watch() {
    let session = session();
    let (ended, ending) = mpsc::channel();
    let (_watch, mut daemon, lines) = own_watch(&session, Start::default(), move |_, why| {
        ended.send(why).unwrap();
    });
    let mut elsewhere = Shown::new(5, 0, 128);
    elsewhere.has_later = true;
    daemon.attach(&session, elsewhere.snapshot());
    daemon.asked();
    daemon.notify(ServerMessage::MobileChanged {
        topic: MobileWatch::Conversation(session.id),
    });
    opened(&lines);
    for _ in 0..2 {
        let (request, _) = daemon.asked();
        daemon.show_whole(request, session.id, OWN, &Shown::new(5, 172, 300));
    }
    assert!(ending.recv_timeout(WAIT).unwrap().is_some());
}

/// An answer that has nothing new still says which window the phone is given.
#[test]
fn an_answer_with_nothing_new_still_says_whose_window_it_is() {
    let session = session();
    let (watch, mut daemon, lines) = follow_own(&session, Start::default());
    let changed = |daemon: &mut Daemon| {
        daemon.notify(ServerMessage::ChatChanged {
            chat_id: session.id,
        });
        daemon.asked()
    };
    let (request, ask) = changed(&mut daemon);
    assert_eq!(ask.after, Some(5));
    let nothing = ServerResponse::ChatSnapshot {
        chat_id: session.id,
        snapshot: None,
    };
    daemon.show(request, Scope::SharedOnly, &nothing);
    // Asked again, so that answer was taken.
    let (request, _) = changed(&mut daemon);
    let moves = |daemon: &mut Daemon, asked: Command, id, moves: chat::Command| {
        assert!(watch.send(asked));
        let sent = daemon.receive();
        assert_eq!(
            sent.request,
            ClientRequest::ChatCommand {
                chat_id: session.id,
                command: moves,
            }
        );
        daemon.respond(&sent, ServerResponse::Accepted);
        answered(&lines, id);
    };
    moves(&mut daemon, load_earlier(2), 2, chat::Command::LoadEarlier);
    let mut page = Shown::new(6, 0, 128);
    page.has_later = true;
    daemon.show_whole(request, session.id, Scope::SharedOnly, &page);
    assert!(change(&lines).state.has_later);
    // The app following along moves nobody: the next request is the tap's.
    assert!(watch.send(show_latest(4, true)));
    answered(&lines, 4);
    moves(
        &mut daemon,
        show_latest(3, false),
        3,
        chat::Command::Seek { index: 127 },
    );
}

#[test]
fn whole_windows_are_read_one_at_a_time_and_not_for_every_word() {
    let session = session();
    let (watch, mut daemon, lines, shown) = went_back(&session, Start::default());
    let changed = |daemon: &mut Daemon| {
        daemon.notify(ServerMessage::ChatChanged {
            chat_id: session.id,
        });
    };
    changed(&mut daemon);
    let (request, _) = daemon.asked();
    changed(&mut daemon);
    changed(&mut daemon);
    let shown_at = Instant::now();
    daemon.show_whole(request, session.id, OWN, &shown);
    let (request, _) = daemon.asked();
    assert!(shown_at.elapsed() >= Duration::from_millis(200));
    daemon.show_whole(request, session.id, OWN, &shown);
    // Both changes were in that read.
    daemon
        .0
        .set_read_timeout(Some(Duration::from_millis(600)))
        .unwrap();
    assert!(daemon.0.read_exact(&mut [0]).is_err());
    daemon.0.set_read_timeout(Some(WAIT)).unwrap();
    assert!(lines.outgoing.try_recv().is_err());

    // A request that is refused is answered with why.
    assert!(watch.send(load_earlier(3)));
    let (request_id, _) = daemon.asked();
    write_frame(
        &mut daemon.0,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: proof(),
            message: ServerMessage::Error(ProtocolError {
                code: ProtocolErrorCode::TerminalUnavailable,
                message: "The provider is busy.".into(),
                retryable: true,
            }),
        },
    )
    .unwrap();
    answer(&lines, 3).unwrap_err();
}

#[test]
fn a_conversation_opened_while_a_desktop_is_elsewhere_shows_its_newest_messages_first() {
    let session = session();
    let (_watch, mut daemon, lines) = own_watch(&session, Start::default(), |_, _| {});
    let mut elsewhere = Shown::new(5, 0, 128);
    elsewhere.has_later = true;
    daemon.attach(&session, elsewhere.snapshot());
    let (request, ask) = daemon.asked();
    assert!(ask.opening());
    daemon.show_whole(request, session.id, OWN, &Shown::new(5, 172, 300));
    answered(&lines, 1);
    let update = change(&lines);
    assert!(update.reset);
    assert_eq!(
        update.order.unwrap(),
        (172..300).map(row).collect::<Vec<_>>()
    );
}

/// As one has that an older process keeps.
#[test]
fn a_conversation_with_one_window_goes_back_with_all_its_readers() {
    let session = session();
    let (watch, mut daemon, lines) = follow_own(&session, Start::default());
    assert!(watch.send(load_earlier(2)));
    let (request, _) = daemon.asked();
    daemon.show_whole(
        request,
        session.id,
        Scope::SharedOnly,
        &Shown::new(5, 172, 300),
    );
    for id in [2, 3] {
        let sent = daemon.receive();
        assert!(matches!(
            sent.request,
            ClientRequest::ChatCommand {
                command: chat::Command::LoadEarlier,
                ..
            }
        ));
        daemon.respond(&sent, ServerResponse::Accepted);
        answered(&lines, id);
        // From then on the phone's request goes there at once.
        if id == 2 {
            assert!(watch.send(load_earlier(3)));
        }
    }
}

#[test]
fn a_daemon_without_windows_of_ones_own_is_asked_as_before() {
    let session = session();
    let mut page = Shown::new(5, 172, 300);
    page.has_later = true;
    let (watch, mut daemon, lines, _) = follow(&session, page.snapshot(), Vec::new());
    assert!(watch.send(load_earlier(2)));
    let sent = daemon.receive();
    assert!(matches!(
        sent.request,
        ClientRequest::ChatCommand {
            command: chat::Command::LoadEarlier,
            ..
        }
    ));
    daemon.respond(&sent, ServerResponse::Accepted);
    answered(&lines, 2);
    // The app following along moves nobody: the next request is the tap's.
    assert!(watch.send(show_latest(3, true)));
    answered(&lines, 3);
    assert!(watch.send(show_latest(4, false)));
    assert!(matches!(
        daemon.receive().request,
        ClientRequest::ChatCommand {
            command: chat::Command::Seek { index: 127 },
            ..
        }
    ));
}

/// A provider that exited has the rest, so the phone says what brings it.
#[test]
fn messages_only_an_exited_provider_has_are_refused_with_what_brings_them() {
    let session = session();
    let (watch, mut daemon, lines) = follow_own(&session, Start::default());
    assert!(watch.send(load_earlier(2)));
    let (request, _) = daemon.asked();
    let resume = own(false, Earlier::NeedsResume);
    daemon.show_whole(request, session.id, resume, &Shown::new(5, 172, 300));
    assert_eq!(
        answer(&lines, 2).unwrap_err().code,
        api::ErrorCode::NotAllowed
    );
}

/// The phone is shown that there are earlier messages, so it isn't told that
/// there are none.
#[test]
fn earlier_messages_of_a_closed_chat_are_refused_with_what_became_of_them() {
    for (paused, reason) in [
        (
            true,
            "Send a message to resume this chat, then load earlier messages.",
        ),
        (
            false,
            "This chat ended. Its earlier messages can't be loaded here.",
        ),
    ] {
        let session = session();
        let closed = chat::Snapshot {
            exited: true,
            provider_parked: paused,
            ..Shown::new(5, 172, 300).snapshot()
        };
        let (watch, mut daemon, lines, _) = follow(&session, closed, Vec::new());
        assert!(watch.send(load_earlier(2)));
        let sent = daemon.receive();
        daemon.reply(
            &sent,
            ServerMessage::Error(ProtocolError {
                code: ProtocolErrorCode::TerminalUnavailable,
                message: chat::failure::NO_EARLIER_TRANSCRIPT.into(),
                retryable: false,
            }),
        );
        let refused = answer(&lines, 2).unwrap_err();
        assert_eq!(refused.code, api::ErrorCode::NotAllowed);
        assert_eq!(refused.message, reason);
    }
}
