//! What a client is sent when it attaches again to a conversation of which it
//! still has messages.
use super::{fixture::host_proof, *};
use crate::chat::{
    Item, ItemContent, Phase, Role,
    held::{Held, Places},
};
use ipc::{
    ProtocolError, ProtocolErrorCode,
    capabilities::Hello,
    named::{ChatFind, ChatReattach, ChatReattachReply, Frame, NamedEnvelope},
};

fn conversation(ids: &[&str]) -> Snapshot {
    let said = |id: &&str| {
        Arc::new(Item {
            started_at: None,
            id: (*id).into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: format!("what {id} says"),
                thinking: false,
                phase: Phase::Final,
            },
            at: None,
        })
    };
    Snapshot {
        ready: true,
        items: ids.iter().map(said).collect(),
        ..Default::default()
    }
}

fn ids(snapshot: &Snapshot) -> Vec<&str> {
    snapshot.items.iter().map(|item| item.id.as_str()).collect()
}

/// What a client asks for as it attaches.
#[derive(Debug, PartialEq)]
enum Asked {
    Everything,
    AllBut(Held),
}

/// The daemon's end of a client's connection.
struct Daemon {
    /// The conversation the client attaches to.
    session: Session,
    stream: UnixStream,
    codec: FrameCodec,
}

impl Daemon {
    fn proof(&self) -> HostSessionProof {
        self.session.proof.clone().unwrap()
    }

    /// Answers the client's greeting, as one that can leave messages out or
    /// as one that predates that.
    fn greets(&mut self, leaves_out: bool) {
        let greeting = self
            .codec
            .read_decoding(&mut self.stream, Hello::<ClientEnvelope>::decode)
            .unwrap()
            .unwrap();
        let offer = greeting.capabilities.unwrap().unwrap();
        assert!(offer.contains(ChatReattach::CAPABILITY));
        let mut understood = Capabilities::only(ChatFind::CAPABILITY);
        if leaves_out {
            understood = understood.with(ChatReattach::CAPABILITY);
        }
        let answer = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(greeting.envelope.request_id),
            proof: self.proof(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: self.proof(),
                    resumed: Vec::new(),
                },
            },
        };
        ipc::write_frame(&mut self.stream, &understood.with_frame(answer)).unwrap();
    }

    /// The next request, and its ID.
    fn hears(&mut self) -> (u64, Asked) {
        let frame = self
            .codec
            .read_decoding(&mut self.stream, Frame::<ClientEnvelope>::decode)
            .unwrap()
            .unwrap();
        let (request_id, session, asked) = match frame {
            Frame::Baseline(envelope) => {
                let ClientRequest::ChatAttach { session } = envelope.request else {
                    panic!("it asked for something else than the conversation");
                };
                (envelope.request_id, session, Asked::Everything)
            }
            Frame::Named(envelope) => {
                assert_eq!(envelope.capability(), Some(ChatReattach::CAPABILITY));
                let ChatReattach { session, held } = envelope.decode_payload().unwrap();
                (envelope.request_id, session, Asked::AllBut(held))
            }
        };
        assert_eq!(session, self.session);
        (request_id, asked)
    }

    fn says(&mut self, request_id: Option<u64>, message: ServerMessage) {
        let envelope = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id,
            proof: self.proof(),
            message,
        };
        self.codec.write(&mut self.stream, &envelope).unwrap();
    }

    fn replies(&mut self, request_id: u64, places: Places) {
        let reply = NamedEnvelope::new(
            PROTOCOL_VERSION,
            request_id,
            self.proof(),
            ChatReattach::CAPABILITY,
            ChatReattachReply(places),
        )
        .unwrap();
        self.codec.write(&mut self.stream, &reply.wire()).unwrap();
    }

    fn attaches(&mut self, request_id: u64, snapshot: Snapshot) {
        let session = self.session.clone();
        self.says(
            Some(request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached { session, snapshot },
            },
        );
    }
}

/// Has a client that still has `held` attach to a conversation of `daemon`.
fn attach(
    held: Option<Arc<Snapshot>>,
    daemon: impl FnOnce(&mut Daemon) + Send + 'static,
) -> Result<ClientHandle, StartFailure> {
    let session = Session {
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: "/".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some("saved-conversation".into()),
            draft_model: None,
        },
        proof: Some(host_proof("live")),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    let (client, stream) = UnixStream::pair().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut peer = Daemon {
        session: session.clone(),
        stream,
        codec: FrameCodec::new(ipc::MAX_FRAME_BYTES),
    };
    let peer = thread::spawn(move || daemon(&mut peer));
    let attached = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        Reconnect { session, held },
        Intent::Restore,
        None,
        false,
        None,
        None,
        |_| {},
    );
    peer.join().unwrap();
    attached
}

/// The messages in the client's hands are the ones it had, and with them what
/// was prepared to show them.
#[test]
fn a_client_is_sent_only_the_messages_it_lacks() {
    let held = Arc::new(conversation(&["a", "b"]));
    let client = attach(Some(held.clone()), |daemon| {
        daemon.greets(true);
        let (request, Asked::AllBut(held)) = daemon.hears() else {
            panic!("it asked for all of the conversation");
        };
        let mut now = conversation(&["b", "c"]);
        let places = held.leave_out(&mut now, PROTOCOL_VERSION);
        assert_eq!(ids(&now), ["c"]);
        // What is told to everyone can come first.
        let chat_id = daemon.session.id;
        let limit = None;
        daemon.says(None, ServerMessage::ChatLimit { chat_id, limit });
        daemon.replies(request, places);
        daemon.attaches(request, now);
    })
    .unwrap();
    let now = client.snapshot();
    assert_eq!(ids(&now), ["b", "c"]);
    assert!(Arc::ptr_eq(&now.items[0], &held.items[1]));
}

#[test]
fn a_daemon_that_predates_this_is_asked_plainly() {
    let client = attach(Some(Arc::new(conversation(&["a"]))), |daemon| {
        daemon.greets(false);
        let (request, asked) = daemon.hears();
        assert_eq!(asked, Asked::Everything);
        daemon.attaches(request, conversation(&["a", "b"]));
    })
    .unwrap();
    assert_eq!(ids(&client.snapshot()), ["a", "b"]);
}

#[test]
fn a_client_with_nothing_left_asks_plainly() {
    for held in [None, Some(Arc::new(Snapshot::default()))] {
        let client = attach(held, |daemon| {
            daemon.greets(true);
            let (request, asked) = daemon.hears();
            assert_eq!(asked, Asked::Everything);
            daemon.attaches(request, conversation(&["a"]));
        })
        .unwrap();
        assert_eq!(ids(&client.snapshot()), ["a"]);
    }
}

/// A conversation is never shown with messages missing or in a wrong place.
#[test]
fn all_of_it_is_asked_for_when_the_messages_left_have_no_place_in_it() {
    let one_more = {
        let mut conversation = conversation(&["a", "b"]);
        Held::of(&conversation, PROTOCOL_VERSION).leave_out(&mut conversation, PROTOCOL_VERSION)
    };
    for places in [Some(one_more), None] {
        let client = attach(Some(Arc::new(conversation(&["a"]))), |daemon| {
            daemon.greets(true);
            let (request, _) = daemon.hears();
            if let Some(places) = places {
                daemon.replies(request, places);
            }
            daemon.attaches(request, conversation(&["c"]));
            assert_eq!(daemon.hears(), (request, Asked::Everything));
            daemon.attaches(request, conversation(&["a", "b", "c"]));
        })
        .unwrap();
        assert_eq!(ids(&client.snapshot()), ["a", "b", "c"]);
    }
}

/// Whatever stood in the way of leaving messages out needn't stand in the way
/// of the conversation. If something does, that is what the client is told.
#[test]
fn a_client_that_is_refused_asks_plainly() {
    let refusal = |why: &str| {
        ServerMessage::Error(ProtocolError::new(ProtocolErrorCode::Internal, why, false))
    };
    let refused = |granted: bool| {
        attach(Some(Arc::new(conversation(&["a"]))), move |daemon| {
            daemon.greets(true);
            let (request, _) = daemon.hears();
            daemon.says(Some(request), refusal("nothing can be left out"));
            assert_eq!(daemon.hears(), (request, Asked::Everything));
            if granted {
                daemon.attaches(request, conversation(&["a", "b"]));
            } else {
                daemon.says(Some(request), refusal("the conversation is gone"));
            }
        })
    };
    assert_eq!(ids(&refused(true).unwrap().snapshot()), ["a", "b"]);
    let failure = refused(false).err().unwrap();
    assert_eq!(failure.message, "the conversation is gone");
}
