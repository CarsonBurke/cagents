use super::super::sessions::tests::{entry, live};
use super::*;
use cagents::{
    agent::Provider,
    agent_execution::{
        Lineage, State,
        directory::{Context, Delegation},
    },
    model::{BootId, CardId, HostIncarnation, HostSessionId},
    terminal_ipc::ProtocolError,
    workspace_model::views::{Pane, View},
};
use std::sync::{Arc, Mutex};

const REPOSITORY: &str = "/repo/.git";

/// The three reads a close makes of what runs, answered as when nothing does.
pub(in crate::control) fn nothing_running(request: &ClientRequest) -> ServerResponse {
    match request {
        ClientRequest::Agent {
            operation:
                Operation::Context {
                    scope: directory::Scope::All,
                    ..
                },
            ..
        } => ServerResponse::Agent(Reply::Context(Context {
            sessions: Sessions {
                caller: None,
                scope: directory::Scope::All,
                sessions: Vec::new(),
            },
            lineage_channel: None,
        })),
        ClientRequest::ChatList => ServerResponse::ChatListed {
            sessions: Vec::new(),
        },
        ClientRequest::ListPage { after: None } => ServerResponse::ListedPage {
            terminals: Vec::new(),
            complete: true,
        },
        request => panic!("a close should not send {request:?} here"),
    }
}

/// A daemon with two channels, which keeps what a close asked of it.
struct Daemon {
    model: WorkspaceModel,
    caller: Option<Member>,
    members: Vec<Member>,
    chats: Vec<chat::Session>,
    terminals: Vec<TerminalDescriptor>,
    receipts: HashMap<uuid::Uuid, ChatCloseOutcome>,
    /// Sessions that refuse to stop.
    stuck: HashSet<TerminalId>,
    stopped: Vec<TerminalId>,
    edits: Vec<ModelEdit>,
}

impl Daemon {
    fn new() -> Self {
        let repository = PathBuf::from(REPOSITORY);
        let channels = ["work", "other"]
            .into_iter()
            .zip(1..)
            .map(|(title, ordinal)| ModelChannel {
                id: ChannelId::new(),
                repository: repository.clone(),
                title: title.into(),
                title_source: Default::default(),
                ordinal,
                checkout: None,
                internal: false,
                agent_title: None,
            })
            .collect::<Vec<_>>();
        let views = channels
            .iter()
            .map(|channel| View {
                scope: Scope::Channel(channel.id),
                revision: 1,
                panes: Vec::new(),
                retired: Vec::new(),
                chat_pane_successions: Vec::new(),
            })
            .collect();
        Self {
            model: WorkspaceModel {
                identity: uuid::Uuid::new_v4(),
                sequence: 1,
                projects: vec![ModelProject {
                    repository,
                    name: "repo".into(),
                    kind: Default::default(),
                    ordinal: 1,
                }],
                channels,
                views,
                ..Default::default()
            },
            caller: None,
            members: Vec::new(),
            chats: Vec::new(),
            terminals: Vec::new(),
            receipts: HashMap::new(),
            stuck: HashSet::new(),
            stopped: Vec::new(),
            edits: Vec::new(),
        }
    }

    fn channel(&self) -> ChannelId {
        self.model.channels[0].id
    }

    /// Shows a session in the channel at `view`.
    fn show(&mut self, view: usize, title: &str, kind: CardKind) {
        self.model.views[view].panes.push(Pane {
            id: CardId::new(),
            title: title.into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind,
            scope: None,
        });
    }

    /// A live chat in the first channel.
    fn chat(&mut self, title: &str, state: ActivityState, relation: Relation) -> TerminalId {
        let session = chat::Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider: Provider::Claude,
                recipe: recipe("claude"),
                session_id: None,
                draft_model: None,
            },
            proof: Some(proof()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let id = session.id;
        self.show(0, title, CardKind::Chat(session.clone()));
        self.chats.push(session);
        self.members.push(member(id, state, relation));
        id
    }

    /// A plain shell in the first channel, which the directory doesn't list.
    fn shell(&mut self, title: &str) -> TerminalId {
        let terminal = TerminalDescriptor::relaunchable(TerminalId::new(), recipe("sh"), None);
        let id = terminal.session.id;
        self.show(0, title, CardKind::Terminal(terminal.session.clone()));
        self.terminals.push(terminal);
        id
    }

    fn end(&mut self, id: TerminalId) {
        self.stopped.push(id);
        self.chats.retain(|chat| chat.id != id);
        self.terminals.retain(|terminal| terminal.session.id != id);
        self.members.retain(|member| member.session.id != id);
    }

    fn answer(&mut self, request: ClientRequest) -> ServerMessage {
        let response = match request {
            ClientRequest::ReadWorkspaceModel => ServerResponse::WorkspaceModel {
                model: self.model.clone(),
            },
            ClientRequest::Agent {
                operation:
                    Operation::Context {
                        scope: directory::Scope::All,
                        ..
                    },
                ..
            } => ServerResponse::Agent(Reply::Context(Context {
                sessions: Sessions {
                    caller: self.caller.clone(),
                    scope: directory::Scope::All,
                    sessions: self.members.clone(),
                },
                lineage_channel: None,
            })),
            ClientRequest::ChatList => ServerResponse::ChatListed {
                sessions: self.chats.clone(),
            },
            ClientRequest::ListPage { after: None } => {
                let mut terminals = self.terminals.clone();
                terminals.sort_by_key(|terminal| terminal.session.id);
                ServerResponse::ListedPage {
                    terminals,
                    complete: true,
                }
            }
            ClientRequest::BeginChatClose { receipt, session } => {
                let outcome = if self.stuck.contains(&session.id) {
                    Err("Its process would not end".into())
                } else {
                    self.end(session.id);
                    Ok(())
                };
                self.receipts
                    .insert(receipt, ChatCloseOutcome::Finished(outcome));
                ServerResponse::Accepted
            }
            ClientRequest::ReadChatClose { receipt } => ServerResponse::ChatCloseOutcome(
                self.receipts
                    .get(&receipt)
                    .cloned()
                    .unwrap_or(ChatCloseOutcome::Missing),
            ),
            ClientRequest::AcknowledgeChatClose { receipt } => {
                self.receipts.remove(&receipt);
                ServerResponse::Accepted
            }
            ClientRequest::Attach { terminal_id, .. } => {
                if self.stuck.contains(&terminal_id) {
                    return ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::PermissionDenied,
                        "Its process would not end",
                        false,
                    ));
                }
                let terminal = self
                    .terminals
                    .iter()
                    .find(|terminal| terminal.session.id == terminal_id)
                    .unwrap();
                ServerResponse::Attached {
                    terminal: terminal.clone(),
                }
            }
            ClientRequest::CloseTerminalChecked {
                terminal_id,
                allow_active: true,
            } => {
                self.end(terminal_id);
                ServerResponse::TerminalCloseChecked {
                    terminal_id,
                    outcome: TerminalCloseResult::Closed,
                }
            }
            ClientRequest::EditWorkspaceModel { edit } => {
                self.edits.push(edit);
                ServerResponse::WorkspaceModel {
                    model: self.model.clone(),
                }
            }
            request => panic!("a close should not send {request:?}"),
        };
        ServerMessage::Response { response }
    }
}

fn recipe(program: &str) -> LaunchRecipe {
    LaunchRecipe {
        program: program.into(),
        arguments: Vec::new(),
        working_directory: "/repo".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    }
}

fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("closing"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("host"),
    }
}

fn member(id: TerminalId, state: ActivityState, relation: Relation) -> Member {
    let mut session = entry();
    session.id = id;
    session.lineage = Lineage(id);
    session.title = None;
    session.view_scope = None;
    session.delegation = None;
    session.state = state;
    session.relation = relation;
    live(session)
}

fn send(stream: &mut UnixStream, request_id: Option<u64>, message: ServerMessage) {
    write_frame(
        stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id,
            proof: proof(),
            message,
        },
    )
    .unwrap();
}

/// Runs `command` against `daemon`, and gives back what it left behind.
fn run(
    daemon: Daemon,
    command: impl FnOnce(&mut ControlClient) -> Result<CommandOutput, AppError>,
) -> (Result<CommandOutput, AppError>, Daemon) {
    let (client, mut stream) = UnixStream::pair().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let daemon = Arc::new(Mutex::new(daemon));
    let served = Arc::clone(&daemon);
    let server = thread::spawn(move || {
        while let Some(envelope) = read_frame::<ClientEnvelope>(&mut stream).unwrap() {
            let attached = match &envelope.request {
                ClientRequest::Attach { terminal_id, .. } => Some(*terminal_id),
                _ => None,
            };
            let message = match envelope.request {
                ClientRequest::Connect { .. } => ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof(),
                        resumed: Vec::new(),
                    },
                },
                request => served.lock().unwrap().answer(request),
            };
            let replays = matches!(message, ServerMessage::Response { .. });
            send(&mut stream, Some(envelope.request_id), message);
            if let Some(terminal_id) = attached.filter(|_| replays) {
                let synchronized = ServerMessage::Synchronized {
                    terminal_id,
                    generation: 0,
                    event_sequence: 0,
                };
                send(&mut stream, None, synchronized);
            }
        }
    });
    let mut client = ControlClient::from_stream(client).unwrap();
    let result = command(&mut client);
    drop(client);
    server.join().unwrap();
    let daemon = Arc::into_inner(daemon).unwrap().into_inner().unwrap();
    (result, daemon)
}

fn close(
    daemon: Daemon,
    authority: Authority,
    confirmed: bool,
) -> (Result<CommandOutput, AppError>, Daemon) {
    let channel = daemon.channel();
    run(daemon, |client| {
        close_channel(client, authority, channel, confirmed)
    })
}

fn refused(result: Result<CommandOutput, AppError>) -> AppError {
    match result {
        Ok(output) => panic!("the close was not refused: {}", output.human),
        Err(error) => error,
    }
}

fn deleted(daemon: &Daemon) -> Vec<ModelEdit> {
    vec![ModelEdit::DeleteChannel {
        id: daemon.channel(),
    }]
}

#[test]
fn running_sessions_are_named_and_left_alone_until_confirmed() {
    let mut daemon = Daemon::new();
    let working = daemon.chat("Fix login", ActivityState::Working, Relation::Peer);
    daemon.chat("Finished", ActivityState::Idle, Relation::Peer);
    let shell = daemon.shell("server");
    let (result, daemon) = close(daemon, Authority::default(), false);
    let error = refused(result);
    assert_eq!(error.kind, "confirmation");
    assert!(error.message.contains("--yes"), "{}", error.message);
    assert!(
        error
            .message
            .contains(&format!("{working}\tchat\tworking\tFix login")),
        "{}",
        error.message
    );
    assert!(
        !error.message.contains("Finished"),
        "an idle chat isn't running: {}",
        error.message
    );
    let details = error.details.unwrap();
    assert_eq!(details["sessions"][0]["id"], json!(working));
    assert_eq!(details["sessions"][1]["id"], json!(shell));
    assert!(daemon.stopped.is_empty());
    assert!(daemon.edits.is_empty());
}

#[test]
fn a_confirmed_close_stops_everything_then_deletes_the_channel() {
    let mut daemon = Daemon::new();
    let working = daemon.chat("Fix login", ActivityState::Working, Relation::Peer);
    let idle = daemon.chat("Finished", ActivityState::Idle, Relation::Peer);
    let shell = daemon.shell("server");
    let (result, daemon) = close(daemon, Authority::default(), true);
    let output = result.unwrap();
    assert_eq!(daemon.stopped, [working, idle, shell]);
    assert!(
        daemon.receipts.is_empty(),
        "each chat's close was acknowledged"
    );
    assert_eq!(daemon.edits, deleted(&daemon));
    assert_eq!(output.command, "channel.close");
    assert_eq!(output.data["closed"], true);
    assert_eq!(output.data["stopped"].as_array().unwrap().len(), 3);
    assert_eq!(output.data["left_running"], json!([]));
    assert!(output.human.contains("Resume chat"), "{}", output.human);
}

#[test]
fn an_idle_or_empty_channel_closes_without_a_question() {
    let (result, daemon) = close(Daemon::new(), Authority::default(), false);
    assert_eq!(
        result.unwrap().human,
        format!("closed {}", daemon.channel())
    );
    assert_eq!(daemon.edits, deleted(&daemon));

    let mut daemon = Daemon::new();
    let idle = daemon.chat("Finished", ActivityState::Idle, Relation::Peer);
    let (result, daemon) = close(daemon, Authority::default(), false);
    result.unwrap();
    assert_eq!(daemon.stopped, [idle]);
    assert_eq!(daemon.edits, deleted(&daemon));
}

#[test]
fn a_chat_also_shown_in_another_channel_keeps_running() {
    let mut daemon = Daemon::new();
    daemon.chat("Shared", ActivityState::Working, Relation::Peer);
    let pane = daemon.model.views[0].panes[0].kind.clone();
    daemon.show(1, "Shared", pane);
    let (result, daemon) = close(daemon, Authority::default(), true);
    assert_eq!(result.unwrap().data["stopped"], json!([]));
    assert!(daemon.stopped.is_empty());
    assert_eq!(daemon.edits, deleted(&daemon));
}

#[test]
fn a_session_that_does_not_stop_keeps_the_channel_and_is_named() {
    for terminal in [false, true] {
        let mut daemon = Daemon::new();
        let first = daemon.chat("First", ActivityState::Working, Relation::Peer);
        let stuck = if terminal {
            daemon.shell("Stuck")
        } else {
            daemon.chat("Stuck", ActivityState::Working, Relation::Peer)
        };
        let last = daemon.shell("Last");
        daemon.stuck.insert(stuck);
        // Terminals are listed by ID, so either shell may come first.
        let (result, daemon) = close(daemon, Authority::default(), true);
        let error = refused(result);
        assert_eq!(error.kind, "stop_failed");
        assert!(
            error.message.contains("the channel was kept")
                && error.message.contains("Its process would not end"),
            "{}",
            error.message
        );
        let details = error.details.unwrap();
        assert_eq!(details["sessions"][0]["id"], json!(stuck));
        assert_eq!(details["stopped"][0]["id"], json!(first));
        assert_eq!(daemon.stopped[0], first);
        assert!(!daemon.stopped.contains(&stuck));
        if !daemon.stopped.contains(&last) {
            assert_eq!(details["sessions"][1]["id"], json!(last));
        }
        assert!(daemon.edits.is_empty(), "the channel stays");
    }
}

#[test]
fn an_agent_stops_its_own_agents_and_nobody_elses() {
    let agent = || Authority::session("fixture-agent".into());
    let mut daemon = Daemon::new();
    daemon.chat("Helper", ActivityState::Working, Relation::Child);
    let theirs = daemon.chat("Theirs", ActivityState::Idle, Relation::Peer);
    let (result, daemon) = close(daemon, agent(), true);
    let error = refused(result);
    assert_eq!(error.kind, "permission_denied");
    assert_eq!(error.details.unwrap()["sessions"][0]["id"], json!(theirs));
    assert!(daemon.stopped.is_empty(), "not even its own");
    assert!(daemon.edits.is_empty());

    let mut daemon = Daemon::new();
    let helper = daemon.chat("Helper", ActivityState::Working, Relation::Child);
    let (result, daemon) = close(daemon, agent(), true);
    result.unwrap();
    assert_eq!(daemon.stopped, [helper]);
    assert_eq!(daemon.edits, deleted(&daemon));
}

#[test]
fn the_session_running_the_command_is_not_stopped() {
    let mut daemon = Daemon::new();
    let shell = daemon.shell("here");
    daemon.caller = Some(member(shell, ActivityState::Unknown, Relation::Myself));
    let (result, daemon) = close(daemon, Authority::session("fixture-shell".into()), true);
    assert_eq!(refused(result).kind, "own_session");
    assert!(daemon.stopped.is_empty());
    assert!(daemon.edits.is_empty());
}

#[test]
fn an_automations_unfinished_run_goes_on() {
    let mut daemon = Daemon::new();
    let run = daemon.chat("Nightly", ActivityState::Idle, Relation::Peer);
    daemon.members[0].session.delegation = Some(Delegation {
        agent: cagents::model::AgentId::new(),
        owner: Owner::Automation(uuid::Uuid::new_v4()),
        run: None,
        run_state: Some(State::Waiting),
    });
    let (result, daemon) = close(daemon, Authority::default(), false);
    let output = result.unwrap();
    assert_eq!(output.data["left_running"][0]["id"], json!(run));
    assert!(output.human.contains("still running"), "{}", output.human);
    assert!(daemon.stopped.is_empty());
    assert_eq!(daemon.edits, deleted(&daemon));
}

#[test]
fn closing_a_project_stops_what_runs_in_its_channels() {
    let close = |daemon, confirmed| {
        run(daemon, |client| {
            close_project(client, REPOSITORY.into(), confirmed)
        })
    };
    let mut daemon = Daemon::new();
    let working = daemon.chat("Fix login", ActivityState::Working, Relation::Child);
    let (result, daemon) = close(daemon, false);
    let error = refused(result);
    assert_eq!(error.kind, "confirmation");
    assert!(error.message.contains("Fix login"), "{}", error.message);
    let details = error.details.unwrap();
    assert_eq!(details["channels"].as_array().unwrap().len(), 2);
    assert_eq!(details["sessions"][0]["id"], json!(working));
    assert!(daemon.stopped.is_empty());
    assert!(daemon.edits.is_empty());

    let (result, daemon) = close(daemon, true);
    assert_eq!(result.unwrap().data["stopped"][0]["id"], json!(working));
    assert_eq!(daemon.stopped, [working]);
    assert!(matches!(
        daemon.edits[..],
        [ModelEdit::CloseConfirmedProject { .. }]
    ));
}
