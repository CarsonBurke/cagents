//! A watch against a scripted daemon on the other end of a socket pair.

use std::{os::unix::net::UnixStream, sync::mpsc, time::Duration};

use super::*;
use crate::mobile_bridge::{Lines, Outgoing};
use cagents::{
    agent::Provider,
    model::{BootId, HostIncarnation, HostSessionId},
    terminal::ipc::ClientEnvelope,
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
        move |stop, _, _| {
            let (session, stream, proof) = first.take().expect("the watch is opened once");
            stop.register(&stream)
                .map_err(|error| Failure::DaemonLost(error.to_string()))?;
            Ok(Opening {
                session,
                notice,
                stream,
                proof,
                next_request_id: 2,
            })
        },
        ended,
    )
}

/// How the daemon answers one more time the watch opens the conversation:
/// which it is asked for and whether to resume it, and what comes of it.
type Reopening = (
    (TerminalId, bool),
    Result<(chat::Session, UnixStream), api::Error>,
);

/// Follows `session`, showing `snapshot`, up to the phone having it. What
/// opens it again gets the next of `reopenings`.
fn follow(
    session: &chat::Session,
    snapshot: chat::Snapshot,
    reopenings: Vec<Reopening>,
) -> (Watch, Daemon, Lines, api::ConversationUpdate) {
    let (bridge, daemon) = UnixStream::pair().unwrap();
    daemon.set_read_timeout(Some(WAIT)).unwrap();
    let mut daemon = Daemon(daemon);
    let (outbox, lines) = Outbox::new();
    let first: Reopening = ((session.id, false), Ok((session.clone(), bridge)));
    let mut openings = std::iter::once(first).chain(reopenings);
    let watch = Watch::start(
        1,
        session.id,
        outbox,
        Arc::default(),
        move |stop, chat_id, resume| {
            let (asked, opened) = openings.next().expect("no further opening");
            assert_eq!((chat_id, resume), asked);
            let (session, stream) = opened.map_err(Failure::Refused)?;
            stop.register(&stream)
                .map_err(|error| Failure::DaemonLost(error.to_string()))?;
            Ok(Opening {
                session,
                notice: None,
                stream,
                proof: proof(),
                next_request_id: 2,
            })
        },
        |_, _| {},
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
    (watch, daemon, lines, *update)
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
        vec![((paused.id, true), Ok((successor.clone(), bridge)))],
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
        vec![((paused.id, true), Err(reason.clone()))],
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
        vec![((paused.id, true), Ok((successor.clone(), bridge)))],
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
        vec![((paused.id, false), Ok((paused.clone(), bridge)))],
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
    match lines
        .outgoing
        .recv_timeout(WAIT)
        .expect("a line for the phone")
    {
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
    use cagents::notifications::{Event, Evidence, Kind, Notice, Snapshot};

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
    daemon.respond(
        &refresh,
        ServerResponse::Notifications {
            snapshot: Snapshot {
                notices: vec![notice.clone()],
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
    let dismiss = daemon.receive();
    assert_eq!(
        dismiss.request,
        ClientRequest::AcknowledgeNotification { id: notice.id }
    );
    daemon.respond(&dismiss, ServerResponse::Accepted);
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
