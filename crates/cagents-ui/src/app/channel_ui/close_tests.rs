use super::*;
use crate::agent_execution::{
    Agent, HostedSession, Origin, Placement, Spec, Surface, Target as AgentTarget,
};

fn conversation(continuity: crate::chat::NativeContinuity) -> crate::chat::Session {
    let mut session = crate::chat::fresh_session(
        crate::agent::Provider::Claude,
        TerminalId::new(),
        "/repo".into(),
        &crate::account::Account::system(crate::agent::Provider::Claude),
    )
    .unwrap();
    session.native_continuity = continuity;
    session
}

pub(in crate::app) fn agent(session: &crate::chat::Session) -> Agent {
    let placement = Placement::Channel(ChannelId::new());
    Agent {
        id: crate::model::AgentId::new(),
        name: None,
        origin: Origin::Automation {
            id: uuid::Uuid::new_v4(),
        },
        spec: Spec {
            provider: crate::agent::Provider::Claude,
            account: None,
            target: AgentTarget {
                repository: "/repo".into(),
                directory: "/repo".into(),
                placement: Some(placement.clone()),
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement,
        session: Some(HostedSession::Chat(session.clone())),
        console: None,
        created_ms: 0,
        closed: false,
    }
}

fn proof() -> crate::model::HostSessionProof {
    crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("session"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new("incarnation"),
    }
}

fn captured_source() -> crate::chat::Session {
    let mut source = conversation(crate::chat::NativeContinuity::ReconnectOnly);
    source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    source.proof = Some(proof());
    source
}

fn retained_claude() -> crate::chat::Session {
    let mut source = captured_source();
    source.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    source
}

pub(in crate::app) fn listed(
    sessions: Vec<crate::chat::Session>,
) -> crate::terminal::ipc::ServerResponse {
    crate::terminal::ipc::ServerResponse::ChatListed { sessions }
}

/// Close reads only the agent rows, not the whole workspace model.
fn read_agents() -> crate::terminal::ipc::ClientRequest {
    crate::terminal::ipc::ClientRequest::ReadWorkspaceMetadata {
        query: crate::workspace_model::metadata::Query::Agents,
    }
}

fn model(agents: Vec<Agent>) -> crate::terminal::ipc::ServerResponse {
    crate::terminal::ipc::ServerResponse::WorkspaceMetadata(
        crate::workspace_model::metadata::Reply::Agents {
            identity: uuid::Uuid::nil(),
            agents,
        },
    )
}

/// Actual control framing checks the entire request sequence, including
/// absence of replacement attach/close or ID-derived terminal cleanup.
fn captured_close(
    source: &crate::chat::Session,
    steps: Vec<(
        crate::terminal::ipc::ClientRequest,
        crate::terminal::ipc::ServerResponse,
    )>,
) -> Result<(), String> {
    let (mut client, server) = scripted_daemon(source, steps);
    let result = close_captured_chat_with(&mut client, source);
    drop(client);
    server.join().unwrap();
    result
}

/// A daemon that answers exactly `steps`, in order, and fails on any
/// request after them.
pub(in crate::app) fn scripted_daemon(
    source: &crate::chat::Session,
    steps: Vec<(
        crate::terminal::ipc::ClientRequest,
        crate::terminal::ipc::ServerResponse,
    )>,
) -> (crate::control::ControlClient, std::thread::JoinHandle<()>) {
    scripted_replies(source, replies(steps))
}

/// [`scripted_daemon`] where the daemon also refuses.
pub(in crate::app) fn scripted_replies(
    source: &crate::chat::Session,
    steps: Vec<(
        crate::terminal::ipc::ClientRequest,
        crate::terminal::ipc::ServerMessage,
    )>,
) -> (crate::control::ControlClient, std::thread::JoinHandle<()>) {
    let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let captured = source.clone();
    let server = std::thread::spawn(move || answer_with(peer, &captured, steps));
    (
        crate::control::ControlClient::from_stream(stream).unwrap(),
        server,
    )
}

fn replies(
    steps: Vec<(
        crate::terminal::ipc::ClientRequest,
        crate::terminal::ipc::ServerResponse,
    )>,
) -> Vec<(
    crate::terminal::ipc::ClientRequest,
    crate::terminal::ipc::ServerMessage,
)> {
    steps
        .into_iter()
        .map(|(request, response)| {
            let answer = crate::terminal::ipc::ServerMessage::Response { response };
            (request, answer)
        })
        .collect()
}

/// Answers exactly `steps`, in order, and fails on any request after them.
fn answer_with(
    mut peer: std::os::unix::net::UnixStream,
    captured: &crate::chat::Session,
    steps: Vec<(
        crate::terminal::ipc::ClientRequest,
        crate::terminal::ipc::ServerMessage,
    )>,
) {
    use crate::terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        ServerResponse, read_frame, write_frame,
    };
    peer.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    peer.set_write_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let connect: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
    assert!(matches!(connect.request, ClientRequest::Connect { .. }));
    let mut respond = |request_id, response| {
        write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request_id),
                proof: proof(),
                message: ServerMessage::Response { response },
            },
        )
        .unwrap();
    };
    respond(
        connect.request_id,
        ServerResponse::Connected {
            proof: proof(),
            resumed: Vec::new(),
        },
    );
    let mut terminal_inventory_read = false;
    for (expected, message) in steps {
        let request = loop {
            let request: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            assert_eq!(request.proof, Some(proof()));
            // Ordinary Close asks for terminal inventory too. Permit
            // that ordering so the old ID-substitution policy reaches
            // the ownership assertion, not a fixture protocol mismatch.
            if request.request == (ClientRequest::ListPage { after: None }) {
                assert_eq!(expected, ClientRequest::ChatList);
                assert!(
                    !terminal_inventory_read,
                    "terminal inventory may be read only once"
                );
                terminal_inventory_read = true;
                write_frame(
                    &mut peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request.request_id),
                        proof: proof(),
                        message: ServerMessage::Response {
                            response: ServerResponse::ListedPage {
                                terminals: Vec::new(),
                                complete: true,
                            },
                        },
                    },
                )
                .unwrap();
                continue;
            }
            break request;
        };
        assert_eq!(request.request, expected);
        write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: proof(),
                message,
            },
        )
        .unwrap();
    }
    if let Some(request) = read_frame::<ClientEnvelope>(&mut peer).unwrap() {
        if let ClientRequest::ChatAttach { session } = &request.request {
            assert_eq!(
                session, captured,
                "Fresh must never attach the replacement occupying the captured native ID"
            );
        }
        panic!(
            "unexpected cleanup after the captured source: {:?}",
            request.request
        );
    }
}

/// A conversation that changes accounts by itself after its channel's or
/// worktree's conversations were listed is closed in the process it goes to.
/// Until the move ends, the daemon can't say that it is closed.
#[test]
fn a_close_follows_a_conversation_that_changed_accounts() {
    use crate::terminal::ipc::{ClientRequest, ProtocolError, ServerMessage, ServerResponse};
    let source = captured_source();
    let next = crate::chat::Session {
        id: TerminalId::new(),
        ..source.clone()
    };
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (client, server) = scripted_daemon(
        &source,
        vec![
            (ClientRequest::ChatList, listed(vec![source.clone()])),
            // It left this process between the list and here.
            (
                ClientRequest::ChatAttach {
                    session: source.clone(),
                },
                ServerResponse::Accepted,
            ),
            (
                ClientRequest::ChatDetach { chat_id: source.id },
                ServerResponse::Detached,
            ),
        ],
    );
    let left = source.clone();
    let fresh = std::thread::spawn(move || {
        let (peer, _) = listener.accept().unwrap();
        let answer = |response| ServerMessage::Response { response };
        let close = ClientRequest::ChatClose { chat_id: left.id };
        let closed = ServerResponse::ChatClosed {
            chat_id: left.id,
            snapshot: Default::default(),
        };
        answer_with(
            peer,
            &next,
            vec![
                (
                    ClientRequest::ChatList,
                    answer(listed(vec![left.clone(), next.clone()])),
                ),
                (
                    close.clone(),
                    ServerMessage::Error(ProtocolError::daemon_busy()),
                ),
                (close, answer(closed)),
            ],
        );
    });
    close_sessions_through(
        client,
        &socket,
        &[CardKind::Chat(source.clone())],
        OpenAgents::Keep,
    )
    .unwrap();
    server.join().unwrap();
    fresh.join().unwrap();
}

/// A conversation about to change accounts is refused before its next process
/// shows. The close waits for the move, whichever way that ends.
#[test]
fn a_close_waits_for_a_conversation_that_is_about_to_change_accounts() {
    use crate::terminal::ipc::{
        ClientRequest, ProtocolError, ProtocolErrorCode, ServerMessage, ServerResponse,
    };
    let source = captured_source();
    let attach = ClientRequest::ChatAttach {
        session: source.clone(),
    };
    let close = ClientRequest::ChatClose { chat_id: source.id };
    let answer = |response| ServerMessage::Response { response };
    let closed = || {
        answer(ServerResponse::ChatClosed {
            chat_id: source.id,
            snapshot: Default::default(),
        })
    };
    let unavailable = |message: &str| {
        ServerMessage::Error(ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            message,
            true,
        ))
    };
    let run = |after| {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut steps = vec![
            (
                ClientRequest::ChatList,
                answer(listed(vec![source.clone()])),
            ),
            (
                close.clone(),
                ServerMessage::Error(ProtocolError::daemon_busy()),
            ),
        ];
        steps.extend(after);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let first = vec![
                    (
                        ClientRequest::ChatList,
                        answer(listed(vec![source.clone()])),
                    ),
                    (
                        attach.clone(),
                        unavailable("Native chat ownership is changing"),
                    ),
                ];
                answer_with(peer, &source, first);
            });
            scope.spawn(|| answer_with(listener.accept().unwrap().0, &source, steps));
            close_sessions_through(
                crate::control::ControlClient::from_stream(stream).unwrap(),
                &socket,
                &[CardKind::Chat(source.clone())],
                OpenAgents::Keep,
            )
        })
        .unwrap();
    };
    // The move ended the process the conversation arrived in, unseen.
    run(vec![
        (close.clone(), closed()),
        (read_agents(), answer(model(Vec::new()))),
    ]);
    // The close took the move back, so the conversation closes where it was.
    run(vec![
        (
            close.clone(),
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::PermissionDenied,
                "Client is not attached to this chat",
                false,
            )),
        ),
        (
            attach.clone(),
            answer(ServerResponse::ChatAttached {
                session: source.clone(),
                snapshot: Default::default(),
            }),
        ),
        (close.clone(), closed()),
    ]);
}

/// The process a conversation arrived in can refuse to close. The
/// conversation then isn't closed, though its old process is gone and nobody
/// had seen the new one.
#[test]
fn a_conversation_that_would_not_close_where_it_went_is_not_closed() {
    use crate::terminal::ipc::{ClientRequest, ProtocolError, ProtocolErrorCode, ServerMessage};
    let source = captured_source();
    let next = source.account_successor();
    let answer = |response| ServerMessage::Response { response };
    let refused = |message: &str, retryable| {
        ServerMessage::Error(ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            message,
            retryable,
        ))
    };
    let before = vec![
        (
            ClientRequest::ChatList,
            answer(listed(vec![source.clone()])),
        ),
        (
            ClientRequest::ChatAttach {
                session: source.clone(),
            },
            refused("Native chat ownership is changing", true),
        ),
    ];
    let during = vec![
        (
            ClientRequest::ChatList,
            answer(listed(vec![source.clone()])),
        ),
        (
            ClientRequest::ChatClose { chat_id: source.id },
            refused("The chat's process did not end", false),
        ),
        (read_agents(), answer(model(Vec::new()))),
    ];
    let after = vec![(ClientRequest::ChatList, answer(listed(vec![next.clone()])))];
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let source = &source;
    let closed = std::thread::scope(|scope| {
        scope.spawn(|| answer_with(peer, source, before));
        scope.spawn(|| {
            // The close leaves a connection only once the next one answered.
            for steps in [during, after] {
                let peer = listener.accept().unwrap().0;
                scope.spawn(move || answer_with(peer, source, steps));
            }
        });
        close_sessions_through(
            crate::control::ControlClient::from_stream(stream).unwrap(),
            &socket,
            &[CardKind::Chat(source.clone())],
            OpenAgents::Keep,
        )
    });
    let error = closed.unwrap_err();
    assert!(error.contains("did not end"), "{error}");
}

/// A saved conversation that no process runs under its old ID is closed where
/// the daemon moved it. Another process of the same conversation is one the
/// reader opened, or the original of a switch the daemon refused: giving that
/// switch's candidate up leaves it running.
#[test]
fn only_a_conversation_the_daemon_moved_is_closed_under_another_id() {
    use crate::terminal::ipc::{
        ClientRequest, ProtocolError, ProtocolErrorCode, ServerMessage, ServerResponse,
    };
    let original = captured_source();
    let candidate = original.account_successor();
    let close = |answer, open_agents| {
        let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let steps = vec![
            (
                ClientRequest::ChatList,
                ServerMessage::Response {
                    response: listed(vec![original.clone()]),
                },
            ),
            (
                ClientRequest::ChatClose {
                    chat_id: candidate.id,
                },
                answer,
            ),
        ];
        std::thread::scope(|scope| {
            let daemon = scope.spawn(|| answer_with(peer, &original, steps));
            let result = close_sessions_through(
                crate::control::ControlClient::from_stream(stream).unwrap(),
                std::path::Path::new("/nowhere/daemon.sock"),
                &[CardKind::Chat(candidate.clone())],
                open_agents,
            );
            daemon.join().unwrap();
            result
        })
    };
    for open_agents in [OpenAgents::Keep, OpenAgents::Spare] {
        let refused = |message: &str| {
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                message,
                false,
            ))
        };
        let not_hosted = "Exact native chat is not hosted; explicit recovery is required";
        close(refused(not_hosted), open_agents).unwrap();
        let moved = ServerResponse::ChatClosed {
            chat_id: candidate.id,
            snapshot: Default::default(),
        };
        close(ServerMessage::Response { response: moved }, open_agents).unwrap();
    }
}

/// #3095: giving up a conversation that failed to start must not retire
/// the agent that runs as it, which the daemon's retained close does.
#[test]
fn giving_up_an_unhosted_conversation_keeps_the_agent_that_runs_as_it() {
    use crate::terminal::ipc::{ClientRequest, ServerResponse};
    let mut source = captured_source();
    source.launch.session_id = None;
    source.native_continuity = crate::chat::NativeContinuity::Durable {
        provider_version: "fixture".into(),
    };
    let close = |open_agents, steps| {
        let (client, server) = scripted_daemon(&source, steps);
        let result = close_sessions_through(
            client,
            std::path::Path::new("/nonexistent/daemon.sock"),
            &[CardKind::Chat(source.clone())],
            open_agents,
        );
        server.join().unwrap();
        result
    };
    let close_retained = || {
        (
            ClientRequest::ChatCloseRetained {
                session: source.clone(),
            },
            ServerResponse::Accepted,
        )
    };
    // The agent keeps its conversation and whatever still holds it.
    close(
        OpenAgents::Spare,
        vec![
            (ClientRequest::ChatList, listed(vec![])),
            (read_agents(), model(vec![agent(&source)])),
        ],
    )
    .unwrap();
    // Without an agent, the retained owner is still closed.
    close(
        OpenAgents::Spare,
        vec![
            (ClientRequest::ChatList, listed(vec![])),
            (read_agents(), model(vec![])),
            close_retained(),
        ],
    )
    .unwrap();
    // Closing the conversation for good still retires its agent, as does
    // any other give-up, such as a card closed while it was reopening.
    for open_agents in [OpenAgents::Retire, OpenAgents::Keep] {
        close(
            open_agents,
            vec![(ClientRequest::ChatList, listed(vec![])), close_retained()],
        )
        .unwrap();
    }
}

pub(super) fn paired_source() -> crate::chat::Session {
    let mut source = captured_source();
    let host = proof();
    source.terminal = Some(Box::new(crate::model::TerminalSession {
        id: source.id,
        launch: source.launch.recipe.clone(),
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        transcript_path: None,
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::Live {
            host_session_id: host.host_session_id,
            boot_id: host.boot_id,
            host_incarnation: host.host_incarnation,
        },
    }));
    source
}

/// With no daemon to ask, a chat whose provider can outlive it wasn't
/// refused: its stop is still to be sent, and is once a daemon answers.
#[test]
fn pane_close_without_a_daemon_only_settles_an_unretained_chat() {
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("daemon.sock");
    let mut source = captured_source();
    assert!(connect_for_chat_close(&socket, &source).unwrap().is_none());
    source.native_continuity = crate::chat::NativeContinuity::Durable {
        provider_version: "fixture".into(),
    };
    for source in [source, retained_claude(), paired_source()] {
        match connect_for_chat_close(&socket, &source) {
            Err(ChatCloseConnectError::Unanswered(reason)) => {
                assert!(awaits_service_to_stop(&reason), "{reason}");
            }
            Err(refused) => panic!("{refused:?}"),
            Ok(_) => panic!("nothing says it stopped"),
        }
    }
}

/// A stop an earlier release saved as unconfirmed is still one to send.
#[test]
fn an_unconfirmed_stop_is_known_in_the_words_of_an_earlier_release() {
    assert!(awaits_service_to_stop(STOP_UNCONFIRMED));
    assert!(awaits_service_to_stop(
        "Its agent may still be running, and only Cagents' background service can tell. \
         Try again once it answers"
    ));
    assert!(!awaits_service_to_stop("The agent refused to stop"));
}

/// What a stop sent some time after it was asked for ends, `asked_at` as
/// [`chat_to_stop`] takes it, with a daemon that answers `steps`.
fn stops_now(
    source: &crate::chat::Session,
    asked_at: Option<std::time::SystemTime>,
    steps: Vec<(
        crate::terminal::ipc::ClientRequest,
        crate::terminal::ipc::ServerResponse,
    )>,
) -> Result<ChatToStop, ChatCloseConnectError> {
    let (mut client, server) = scripted_daemon(source, steps);
    let result = chat_to_stop(&mut client, source, asked_at);
    drop(client);
    server.join().unwrap();
    result
}

/// The requests that read what `live` holds, answered with `snapshot`.
pub(in crate::app) fn reads_chat(
    live: &crate::chat::Session,
    snapshot: crate::chat::Snapshot,
) -> Vec<(
    crate::terminal::ipc::ClientRequest,
    crate::terminal::ipc::ServerResponse,
)> {
    use crate::terminal::ipc::{ClientRequest, ServerResponse};
    vec![
        (ClientRequest::ChatList, listed(vec![live.clone()])),
        (
            ClientRequest::ChatAttach {
                session: live.clone(),
            },
            ServerResponse::ChatAttached {
                session: live.clone(),
                snapshot,
            },
        ),
        (
            ClientRequest::ChatDetach { chat_id: live.id },
            ServerResponse::Detached,
        ),
    ]
}

/// `chat` as a daemon that started since hosts it: under its own proof.
fn hosted_again(chat: &crate::chat::Session) -> crate::chat::Session {
    let mut live = chat.clone();
    live.proof.as_mut().unwrap().host_incarnation =
        crate::model::HostIncarnation::new("the next daemon");
    live
}

/// A stop kept while no daemon ran names the chat as the next daemon hosts
/// it, which refuses any other name for it, or as it closed when none does.
#[test]
fn a_kept_stop_ends_the_chat_the_next_daemon_hosts() {
    use crate::terminal::ipc::ClientRequest;
    let source = retained_claude();
    let live = hosted_again(&source);
    let asked_at = std::time::SystemTime::now();
    assert_eq!(
        stops_now(
            &source,
            Some(asked_at),
            reads_chat(&live, Default::default())
        ),
        Ok(ChatToStop::Here(live.clone()))
    );
    assert_eq!(
        stops_now(
            &source,
            Some(asked_at),
            vec![(ClientRequest::ChatList, listed(vec![]))]
        ),
        Ok(ChatToStop::Here(source.clone()))
    );
    // Asked for again by the person, it goes to the same chat unread.
    assert_eq!(
        stops_now(
            &source,
            None,
            vec![(ClientRequest::ChatList, listed(vec![live.clone()]))]
        ),
        Ok(ChatToStop::Here(live))
    );
}

/// A kept stop never ends another conversation, or one that went on without
/// it: opened again or moved to another account. One that runs as another
/// process alone isn't ended, or said to have, when the person asks either.
#[test]
fn a_kept_stop_leaves_a_chat_that_went_on_alone() {
    use crate::terminal::ipc::ClientRequest;
    let source = retained_claude();
    let live = hosted_again(&source);
    let mut replaced = live.clone();
    replaced.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    let mut moved = live.clone();
    moved
        .launch
        .recipe
        .environment
        .insert("CLAUDE_CONFIG_DIR".into(), "/accounts/other".into());
    let mut elsewhere = live.clone();
    elsewhere.id = TerminalId::new();
    for asked_at in [Some(std::time::SystemTime::now()), None] {
        assert_eq!(
            stops_now(
                &source,
                asked_at,
                vec![(ClientRequest::ChatList, listed(vec![elsewhere.clone()]))]
            ),
            Ok(ChatToStop::Elsewhere(elsewhere.clone()))
        );
    }
    for (chats, reason) in [
        (vec![replaced], CHAT_REPLACED),
        (vec![moved], CHAT_WENT_ON),
        (vec![live, elsewhere], CHAT_WENT_ON),
    ] {
        assert_eq!(
            stops_now(
                &source,
                Some(std::time::SystemTime::now()),
                vec![(ClientRequest::ChatList, listed(chats))]
            ),
            Err(ChatCloseConnectError::Refused(reason.into()))
        );
    }
}

/// A message sent since the person ended the chat, from any window, or one
/// still waiting in it, means someone wants it: a kept stop leaves it. What
/// they sent before, or what the agent said since, doesn't.
#[test]
fn a_kept_stop_leaves_a_chat_that_got_a_message_since() {
    use crate::chat::{Item, ItemContent, QueuedMessage, Role, Snapshot};
    const NOW: u64 = 1_000_000_000;
    let source = retained_claude();
    let live = hosted_again(&source);
    let asked_at = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    let said = |role, seconds_ago: u64| Snapshot {
        sampled_at: Some(NOW),
        items: vec![std::sync::Arc::new(Item {
            started_at: Some(NOW - seconds_ago * 1000),
            id: "said".into(),
            role,
            content: ItemContent::Text {
                text: "carry on".into(),
                thinking: false,
                phase: Default::default(),
            },
            at: None,
        })],
        ..Default::default()
    };
    let queued = Snapshot {
        queued_messages: vec![QueuedMessage {
            id: "queued".into(),
            text: "then this".into(),
            editable: true,
            delivery: Default::default(),
            attachments: Vec::new(),
        }],
        ..said(Role::User, 90)
    };
    for (snapshot, left_for) in [
        (said(Role::User, 90), None),
        (said(Role::Assistant, 5), None),
        (said(Role::User, 5), Some(CHAT_MESSAGED_SINCE)),
        (queued, Some(CHAT_HAS_QUEUE)),
    ] {
        assert_eq!(
            stops_now(&source, Some(asked_at), reads_chat(&live, snapshot)),
            left_for.map_or_else(
                || Ok(ChatToStop::Here(live.clone())),
                |reason| Err(ChatCloseConnectError::Refused(reason.into()))
            )
        );
    }
}

/// A daemon that takes the connection and goes before answering was never
/// asked to stop anything, so nothing was refused.
#[test]
fn a_daemon_that_does_not_answer_has_not_refused_the_stop() {
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("daemon.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let daemon = std::thread::spawn(move || drop(listener.accept().unwrap()));
    let answer = connect_for_chat_close(&socket, &captured_source());
    daemon.join().unwrap();
    match answer {
        Err(ChatCloseConnectError::Unanswered(_)) => {}
        Err(refused) => panic!("{refused:?}"),
        Ok(_) => panic!("nothing answered"),
    }
}

/// Only a daemon that is slow, away or busy is worth asking again.
#[test]
fn a_slow_daemon_is_told_apart_from_one_that_refuses() {
    use crate::{
        control::ControlError,
        terminal::{
            HostedTerminalStartError,
            ipc::{FrameError, ProtocolErrorCode},
        },
    };
    use std::{io, time::Duration};
    let timeout = || ControlError::ReplyTimeout {
        timeout: Duration::from_secs(5),
        error: FrameError::Io(io::ErrorKind::WouldBlock.into()),
    };
    let rejected = |retryable| ControlError::ConnectionRejected {
        code: ProtocolErrorCode::DaemonBusy,
        message: String::new(),
        retryable,
    };
    for slow in [
        timeout(),
        ControlError::NotSent(Box::new(timeout())),
        ControlError::ConnectionClosed,
        ControlError::Connect(io::ErrorKind::WouldBlock.into()),
        rejected(true),
        ControlError::Remote {
            code: ProtocolErrorCode::DaemonShutdownCommitted,
            message: String::new(),
            retryable: false,
        },
    ] {
        assert!(unanswered(&slow), "{slow}");
    }
    for refused in [
        ControlError::UnsupportedVersion { actual: 1 },
        ControlError::Connect(io::ErrorKind::PermissionDenied.into()),
        rejected(false),
    ] {
        assert!(!unanswered(&refused), "{refused}");
    }

    // A later try first makes sure a daemon runs, which can be as slow.
    for slow in [
        HostedTerminalStartError::HostProtocol(timeout()),
        HostedTerminalStartError::HostReadyTimeout {
            path: "daemon.sock".into(),
            timeout: Duration::from_secs(5),
        },
        HostedTerminalStartError::HostStartup("the service manager is busy".into()),
        HostedTerminalStartError::LaunchHost {
            path: "cagentsd".into(),
            source: std::io::ErrorKind::OutOfMemory.into(),
        },
    ] {
        assert!(matches!(
            ChatCloseConnectError::from(slow),
            ChatCloseConnectError::Unanswered(_)
        ));
    }
    assert!(matches!(
        ChatCloseConnectError::from(HostedTerminalStartError::HostIncompatible { actual: 1 }),
        ChatCloseConnectError::Refused(_)
    ));
}

#[test]
fn fresh_close_requires_receipt_for_absent_retained_owner_or_pair() {
    use crate::terminal::ipc::{ClientRequest, ServerResponse};
    let mut retained = captured_source();
    retained.native_continuity = crate::chat::NativeContinuity::Durable {
        provider_version: "fixture".into(),
    };
    for source in [retained, retained_claude(), paired_source()] {
        assert!(no_daemon_captured_close_result(&source).is_err());
        assert!(
            captured_close(
                &source,
                vec![
                    (ClientRequest::ChatList, listed(vec![])),
                    (read_agents(), model(vec![])),
                    (
                        ClientRequest::ChatCloseRetained {
                            session: source.clone()
                        },
                        ServerResponse::Accepted
                    ),
                ]
            )
            .is_ok()
        );
        assert!(
            captured_close(
                &source,
                vec![
                    (ClientRequest::ChatList, listed(vec![])),
                    (read_agents(), model(vec![])),
                    (
                        ClientRequest::ChatCloseRetained {
                            session: source.clone()
                        },
                        ServerResponse::Detached
                    ),
                ]
            )
            .is_err()
        );
    }
    assert!(no_daemon_captured_close_result(&captured_source()).is_ok());
}

#[test]
fn fresh_close_refuses_same_id_replacement_before_attachment() {
    use crate::terminal::ipc::ClientRequest;
    let source = captured_source();
    for change in 0..5 {
        let mut replacement = source.clone();
        match change {
            0 => replacement.launch.session_id = Some(uuid::Uuid::new_v4().to_string()),
            1 => replacement.launch.recipe.arguments.push("--changed".into()),
            2 => {
                replacement
                    .launch
                    .recipe
                    .environment
                    .insert("ACCOUNT".into(), "other".into());
            }
            3 => {
                replacement.proof.as_mut().unwrap().host_incarnation =
                    crate::model::HostIncarnation::new("new-owner")
            }
            _ => {
                replacement.native_continuity =
                    crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 }
            }
        }
        assert!(
            captured_close(
                &source,
                vec![(ClientRequest::ChatList, listed(vec![replacement]))]
            )
            .is_err(),
            "replacement variant {change}"
        );
    }
}

#[test]
fn fresh_close_checks_attached_descriptor_before_close() {
    use crate::terminal::ipc::{ClientRequest, ServerResponse};
    let source = captured_source();
    let mut replacement = source.clone();
    replacement.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    assert!(
        captured_close(
            &source,
            vec![
                (ClientRequest::ChatList, listed(vec![source.clone()])),
                (read_agents(), model(vec![])),
                (
                    ClientRequest::ChatAttach {
                        session: source.clone()
                    },
                    ServerResponse::ChatAttached {
                        session: replacement,
                        snapshot: Default::default()
                    }
                ),
                (
                    ClientRequest::ChatDetach { chat_id: source.id },
                    ServerResponse::Detached
                ),
            ]
        )
        .is_err()
    );
}

/// Closing an open agent's conversation retires the agent and removes its
/// pane, so Fresh would start in a card that no longer exists. It refuses
/// before closing anything, and again if an agent claims it mid-close.
#[test]
fn fresh_close_refuses_a_conversation_an_open_agent_runs_as() {
    use crate::terminal::ipc::{ClientRequest, ServerResponse};
    let source = captured_source();
    for live in [false, true] {
        assert_eq!(
            captured_close(
                &source,
                vec![
                    (
                        ClientRequest::ChatList,
                        listed(if live { vec![source.clone()] } else { vec![] })
                    ),
                    (read_agents(), model(vec![agent(&source)])),
                ]
            ),
            Err(agent_owned_conversation())
        );
    }
    assert_eq!(
        captured_close(
            &source,
            vec![
                (ClientRequest::ChatList, listed(vec![source.clone()])),
                (read_agents(), model(vec![])),
                (
                    ClientRequest::ChatAttach {
                        session: source.clone()
                    },
                    ServerResponse::ChatAttached {
                        session: source.clone(),
                        snapshot: Default::default()
                    }
                ),
                (
                    ClientRequest::ChatClose { chat_id: source.id },
                    ServerResponse::ChatClosed {
                        chat_id: source.id,
                        snapshot: Default::default()
                    }
                ),
                (read_agents(), model(vec![agent(&source)])),
            ]
        ),
        Err(agent_owned_conversation())
    );
}

#[test]
fn fresh_close_never_follows_agent_replacement_before_or_after_close() {
    use crate::terminal::ipc::{ClientRequest, ServerResponse};
    let source = captured_source();
    let mut replacement = source.clone();
    replacement.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    for live in [false, true] {
        assert!(
            captured_close(
                &source,
                vec![
                    (
                        ClientRequest::ChatList,
                        listed(if live { vec![source.clone()] } else { vec![] })
                    ),
                    (read_agents(), model(vec![agent(&replacement)])),
                ]
            )
            .is_err()
        );
    }
    assert!(
        captured_close(
            &source,
            vec![
                (ClientRequest::ChatList, listed(vec![source.clone()])),
                (read_agents(), model(vec![])),
                (
                    ClientRequest::ChatAttach {
                        session: source.clone()
                    },
                    ServerResponse::ChatAttached {
                        session: source.clone(),
                        snapshot: Default::default()
                    }
                ),
                (
                    ClientRequest::ChatClose { chat_id: source.id },
                    ServerResponse::ChatClosed {
                        chat_id: source.id,
                        snapshot: Default::default()
                    }
                ),
                (read_agents(), model(vec![agent(&replacement)])),
            ]
        )
        .is_err()
    );
}

#[test]
fn fresh_close_of_an_absent_unretained_conversation_asks_nothing_more() {
    use crate::terminal::ipc::ClientRequest;
    let source = captured_source();
    assert!(
        captured_close(
            &source,
            vec![
                (ClientRequest::ChatList, listed(vec![])),
                (read_agents(), model(vec![])),
            ]
        )
        .is_ok()
    );
}

/// A conversation a stopped daemon left without a live actor still runs
/// as its open agent, so closing it retires that agent.
#[test]
fn a_conversation_an_open_agent_runs_as_is_closed_through_the_daemon() {
    for continuity in [
        crate::chat::NativeContinuity::ReconnectOnly,
        crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
    ] {
        let session = conversation(continuity);
        let mut bound = agent(&session);
        assert!(bound_to_open_agent(&session, &[bound.clone()]));

        let other = conversation(crate::chat::NativeContinuity::ReconnectOnly);
        assert!(!bound_to_open_agent(&other, &[bound.clone()]));
        assert!(!bound_to_open_agent(&session, &[]));
        bound.closed = true;
        assert!(!bound_to_open_agent(&session, &[bound]));
    }
}

/// #1852: a retained Claude helper outlives the daemon's actor, so a channel
/// whose conversation the daemon no longer lists is deleted only once the
/// daemon confirms that exact conversation stopped.
#[test]
fn an_unlisted_retained_claude_conversation_closes_only_on_the_daemons_word() {
    use crate::terminal::ipc::{ClientRequest, ServerResponse};
    let source = retained_claude();
    // Another conversation of the same kind, which nobody asked to close.
    let other = retained_claude();
    for (answer, closed) in [
        (ServerResponse::Accepted, true),
        (ServerResponse::Detached, false),
    ] {
        let (client, server) = scripted_daemon(
            &source,
            vec![
                (ClientRequest::ChatList, listed(vec![other.clone()])),
                (
                    ClientRequest::ChatCloseRetained {
                        session: source.clone(),
                    },
                    answer,
                ),
            ],
        );
        let result = close_sessions_through(
            client,
            std::path::Path::new("/nonexistent/daemon.sock"),
            &[CardKind::Chat(source.clone())],
            OpenAgents::Retire,
        );
        server.join().unwrap();
        assert_eq!(result.is_ok(), closed, "{result:?}");
    }
}

/// The retained close also ends an open agent that runs as the conversation,
/// so nothing but closing the conversation for good sends it.
#[test]
fn giving_up_a_retained_claude_conversation_leaves_its_agent_open() {
    use crate::terminal::ipc::{ClientRequest, ServerResponse};
    let source = retained_claude();
    let close = |open_agents, steps| {
        let (client, server) = scripted_daemon(&source, steps);
        let result = close_sessions_through(
            client,
            std::path::Path::new("/nonexistent/daemon.sock"),
            &[CardKind::Chat(source.clone())],
            open_agents,
        );
        server.join().unwrap();
        result.unwrap();
    };
    for open_agents in [OpenAgents::Keep, OpenAgents::Spare] {
        close(open_agents, vec![(ClientRequest::ChatList, listed(vec![]))]);
    }
    // Once its own close confirmed the stop, only an agent is left to end.
    close(
        OpenAgents::RetireStopped,
        vec![
            (ClientRequest::ChatList, listed(vec![])),
            (read_agents(), model(vec![])),
        ],
    );
    close(
        OpenAgents::RetireStopped,
        vec![
            (ClientRequest::ChatList, listed(vec![])),
            (read_agents(), model(vec![agent(&source)])),
            (
                ClientRequest::ChatCloseRetained {
                    session: source.clone(),
                },
                ServerResponse::Accepted,
            ),
        ],
    );
}
