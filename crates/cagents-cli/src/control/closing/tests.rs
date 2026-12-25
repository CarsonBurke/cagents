use super::super::sessions::tests::{entry, live};
use super::*;
use cagents::{
    agent::Provider,
    agent_execution::{
        Lineage, State,
        directory::{Context, Delegation},
    },
    browser_agent::BrowserPane,
    model::{
        BootId, BrowserRestoreFidelity, BrowserSession, CardId, HostIncarnation, HostSessionId,
    },
    terminal_ipc::ProtocolError,
    workspace_model::{
        metadata,
        views::{Pane, View},
    },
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
    agents: Vec<Agent>,
    /// The pages agents opened.
    pages: Vec<BrowserPane>,
    receipts: HashMap<uuid::Uuid, ChatCloseOutcome>,
    /// Sessions that refuse to stop.
    stuck: HashSet<TerminalId>,
    /// Starts work once another session was stopped.
    wakes: Option<TerminalId>,
    /// The caller is an agent whose approvals are limited.
    limited: bool,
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
            agents: Vec::new(),
            pages: Vec::new(),
            receipts: HashMap::new(),
            stuck: HashSet::new(),
            wakes: None,
            limited: false,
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

    /// A page in the first channel: the person's own, or one that the agent
    /// session `opened` opened and `control` now has.
    fn page(&mut self, opened: Option<(TerminalId, BrowserControl)>) {
        let url: url::Url = "https://example.com/".parse().unwrap();
        let browser = BrowserId::new();
        self.show(
            0,
            "Example",
            CardKind::Browser(BrowserSession {
                id: browser,
                current_url: url.clone(),
                history: vec![url.clone()],
                history_index: 0,
                scroll_x: 0.0,
                scroll_y: 0.0,
                fidelity: BrowserRestoreFidelity::UrlOnly,
            }),
        );
        if let Some((session, control)) = opened {
            self.pages.push(BrowserPane {
                pane: self.model.views[0].panes.last().unwrap().id,
                browser,
                scope: Scope::Channel(self.channel()),
                url,
                title: "Example".into(),
                control,
                owner: "helper".into(),
                lineage: Lineage(session),
            });
        }
    }

    /// Whether the first channel shows a page the calling agent doesn't
    /// control, for which the daemon refuses to delete it.
    fn keeps_a_page(&self) -> bool {
        self.model.views[0].panes.iter().any(|pane| {
            matches!(&pane.kind, CardKind::Browser(shown) if !self.pages.iter().any(|page| {
                page.browser == shown.id && page.control == BrowserControl::Agent
            }))
        })
    }

    /// The chat of an open agent that an earlier daemon hosted.
    fn lost_agent(&mut self, title: &str, origin: Origin) -> TerminalId {
        let session = conversation();
        let id = session.id;
        self.show(0, title, CardKind::Chat(session.clone()));
        let mut agent = Agent::fixture_placed_in(self.channel());
        agent.origin = origin;
        agent.session = Some(HostedSession::Chat(session));
        self.agents.push(agent);
        id
    }

    /// A live chat in the first channel.
    fn chat(&mut self, title: &str, state: ActivityState, relation: Relation) -> TerminalId {
        let session = conversation();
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
        self.agents.retain(|agent| !runs_as(agent, id));
        for page in &mut self.pages {
            if page.lineage == Lineage(id) {
                page.control = BrowserControl::Ended;
            }
        }
        for member in &mut self.members {
            if Some(member.session.id) == self.wakes {
                member.session.state = ActivityState::Working;
            }
        }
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
            ClientRequest::ChatList if self.limited => {
                return denied("This agent's approvals are limited");
            }
            ClientRequest::ChatList => ServerResponse::ChatListed {
                sessions: self.chats.clone(),
            },
            ClientRequest::ReadWorkspaceMetadata {
                query: metadata::Query::Agents,
            } => ServerResponse::WorkspaceMetadata(metadata::Reply::Agents {
                identity: self.model.identity,
                agents: self.agents.clone(),
            }),
            ClientRequest::Browser(browser_agent::Request::List) => {
                ServerResponse::Browser(browser_agent::Reply::Listed(self.pages.clone()))
            }
            ClientRequest::Browser(browser_agent::Request::Close { browser }) => {
                let index = self
                    .pages
                    .iter()
                    .position(|page| page.browser == browser)
                    .unwrap();
                let page = self.pages.remove(index);
                assert_eq!(page.control, BrowserControl::Agent);
                self.model.views[0]
                    .panes
                    .retain(|pane| pane.id != page.pane);
                ServerResponse::Browser(browser_agent::Reply::Closed(page))
            }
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
            ClientRequest::ChatCloseRetained { session } => {
                self.end(session.id);
                ServerResponse::Accepted
            }
            ClientRequest::Attach { terminal_id, .. } => {
                if self.stuck.contains(&terminal_id) {
                    return denied("Its process would not end");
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
            ClientRequest::EditWorkspaceModel { .. } if self.limited || self.keeps_a_page() => {
                return denied("The channel isn't this agent's to delete");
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

fn denied(reason: &str) -> ServerMessage {
    ServerMessage::Error(ProtocolError::new(
        ProtocolErrorCode::PermissionDenied,
        reason,
        false,
    ))
}

fn conversation() -> chat::Session {
    chat::Session {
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
fn an_idle_agents_terminal_is_named_and_left_alone_until_confirmed() {
    let mut daemon = Daemon::new();
    daemon.chat("Finished", ActivityState::Idle, Relation::Peer);
    let terminal = daemon.shell("Claude");
    daemon
        .members
        .push(member(terminal, ActivityState::Idle, Relation::Peer));
    let (result, daemon) = close(daemon, Authority::default(), false);
    let error = refused(result);
    assert_eq!(error.kind, "confirmation");
    assert!(
        error
            .message
            .contains(&format!("{terminal}\tterminal\tidle\tClaude")),
        "{}",
        error.message
    );
    assert!(daemon.stopped.is_empty(), "not even the idle chat");
    assert!(daemon.edits.is_empty());
}

#[test]
fn a_chat_that_starts_work_during_the_close_is_not_stopped_unasked() {
    let mut daemon = Daemon::new();
    let first = daemon.chat("First", ActivityState::Idle, Relation::Peer);
    let second = daemon.chat("Second", ActivityState::Idle, Relation::Peer);
    daemon.wakes = Some(second);
    let (result, daemon) = close(daemon, Authority::default(), false);
    let error = refused(result);
    assert_eq!(error.kind, "confirmation");
    assert!(
        error
            .message
            .contains(&format!("{second}\tchat\tworking\tSecond")),
        "{}",
        error.message
    );
    assert_eq!(error.details.unwrap()["stopped"][0]["id"], json!(first));
    assert_eq!(daemon.stopped, [first]);
    assert!(daemon.edits.is_empty());
}

#[test]
fn an_agent_a_restarted_daemon_does_not_host_is_named_then_closed() {
    let mut daemon = Daemon::new();
    let lost = daemon.lost_agent("Reviewer", Origin::User);
    let (result, daemon) = close(daemon, Authority::default(), false);
    let error = refused(result);
    assert_eq!(error.kind, "confirmation");
    assert!(
        error
            .message
            .contains(&format!("{lost}\tchat\tnot connected\tReviewer")),
        "{}",
        error.message
    );
    assert_eq!(daemon.agents.len(), 1);
    assert!(daemon.edits.is_empty());

    let (result, daemon) = close(daemon, Authority::default(), true);
    assert_eq!(result.unwrap().data["stopped"][0]["id"], json!(lost));
    assert!(daemon.agents.is_empty());
    assert_eq!(daemon.edits, deleted(&daemon));

    let mut daemon = Daemon::new();
    let id = uuid::Uuid::new_v4();
    let run = daemon.lost_agent("Nightly", Origin::Automation { id });
    let (result, daemon) = close(daemon, Authority::default(), false);
    assert_eq!(result.unwrap().data["left_running"][0]["id"], json!(run));
    assert_eq!(daemon.agents.len(), 1);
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

/// The daemon judges each; nothing here refuses the others first.
#[test]
fn an_agent_stops_others_chats_as_the_person_does() {
    let agent = || Authority::session("fixture-agent".into());
    let fill = || {
        let mut daemon = Daemon::new();
        let stops = [
            daemon.chat("Helper", ActivityState::Working, Relation::Child),
            daemon.chat("Theirs", ActivityState::Idle, Relation::Peer),
            daemon.lost_agent("Reviewer", Origin::User),
        ];
        (daemon, stops)
    };
    let (daemon, _) = fill();
    let (result, daemon) = close(daemon, agent(), false);
    assert_eq!(refused(result).kind, "confirmation");
    assert!(daemon.stopped.is_empty() && daemon.edits.is_empty());

    let (daemon, stops) = fill();
    let (result, daemon) = close(daemon, agent(), true);
    result.unwrap();
    assert_eq!(daemon.stopped, stops);
    assert_eq!(daemon.edits, deleted(&daemon));
}

#[test]
fn an_agent_closes_its_helpers_pages_before_the_helper() {
    let mut daemon = Daemon::new();
    let helper = daemon.chat("Helper", ActivityState::Working, Relation::Child);
    daemon.page(Some((helper, BrowserControl::Agent)));
    let (result, daemon) = close(daemon, Authority::session("fixture-agent".into()), true);
    result.unwrap();
    assert!(daemon.pages.is_empty());
    assert_eq!(daemon.stopped, [helper]);
    assert_eq!(daemon.edits, deleted(&daemon));
}

#[test]
fn a_page_the_agent_may_not_close_keeps_everything_running() {
    for control in [
        None,
        Some(BrowserControl::Person),
        Some(BrowserControl::Ended),
    ] {
        let mut daemon = Daemon::new();
        let helper = daemon.chat("Helper", ActivityState::Working, Relation::Child);
        daemon.shell("server");
        daemon.page(Some((helper, BrowserControl::Agent)));
        daemon.page(control.map(|control| (helper, control)));
        let (result, daemon) = close(daemon, Authority::session("fixture-agent".into()), true);
        let error = refused(result);
        assert_eq!(error.kind, "permission_denied");
        assert!(
            error.message.contains("example.com") && error.message.contains("ask the person"),
            "{}",
            error.message
        );
        assert!(daemon.stopped.is_empty());
        assert_eq!(daemon.model.views[0].panes.len(), 4, "its own page stays");
        assert!(daemon.edits.is_empty());
    }
}

#[test]
fn an_agent_that_may_not_delete_the_channel_stops_nothing_in_it() {
    let mut daemon = Daemon::new();
    daemon.shell("its own");
    daemon.limited = true;
    let (result, daemon) = close(daemon, Authority::session("fixture-agent".into()), true);
    let error = refused(result);
    assert!(error.message.contains("limited"), "{}", error.message);
    assert!(daemon.stopped.is_empty());
    assert!(daemon.edits.is_empty());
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
    assert!(
        output.human.contains("left to their automations"),
        "{}",
        output.human
    );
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
