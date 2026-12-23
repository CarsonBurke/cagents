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

fn listed(sessions: Vec<crate::chat::Session>) -> crate::terminal::ipc::ServerResponse {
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
fn scripted_daemon(
    source: &crate::chat::Session,
    steps: Vec<(
        crate::terminal::ipc::ClientRequest,
        crate::terminal::ipc::ServerResponse,
    )>,
) -> (crate::control::ControlClient, std::thread::JoinHandle<()>) {
    use crate::terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        ServerResponse, read_frame, write_frame,
    };
    use std::os::unix::net::UnixStream;
    let (stream, mut peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    peer.set_write_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let captured = source.clone();
    let server = std::thread::spawn(move || {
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
        for (expected, response) in steps {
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
                    message: ServerMessage::Response { response },
                },
            )
            .unwrap();
        }
        if let Some(request) = read_frame::<ClientEnvelope>(&mut peer).unwrap() {
            if let ClientRequest::ChatAttach { session } = &request.request {
                assert_eq!(
                    session, &captured,
                    "Fresh must never attach the replacement occupying the captured native ID"
                );
            }
            panic!(
                "unexpected cleanup after the captured source: {:?}",
                request.request
            );
        }
    });
    (
        crate::control::ControlClient::from_stream(stream).unwrap(),
        server,
    )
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

#[test]
fn pane_close_without_a_daemon_only_settles_an_unretained_chat() {
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("daemon.sock");
    let mut source = captured_source();
    assert!(connect_for_chat_close(&socket, &source).unwrap().is_none());
    source.native_continuity = crate::chat::NativeContinuity::Durable {
        provider_version: "fixture".into(),
    };
    assert!(connect_for_chat_close(&socket, &source).is_err());
    source.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    assert!(connect_for_chat_close(&socket, &source).is_err());
    assert!(connect_for_chat_close(&socket, &paired_source()).is_err());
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
