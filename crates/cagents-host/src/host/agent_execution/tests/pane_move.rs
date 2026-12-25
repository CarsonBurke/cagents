//! An agent session moves its own pane, and the panes of what it started,
//! into another channel of their project. One with Full approvals moves
//! other sessions' panes too.
use super::*;
use crate::{
    host::client::process_request,
    model::{
        BrowserId, BrowserRestoreFidelity, BrowserSession, CardId, CardKind, ChannelId,
        LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession,
    },
    terminal_ipc::{ProtocolError, ProtocolErrorCode, TerminalSpawnOptions},
    workspace_model::{
        PaneDestination, PaneMove, WorkspaceModel,
        views::{Change, Pane, Scope},
    },
};
use std::{cell::Cell, rc::Rc};

fn pane(kind: CardKind) -> Pane {
    Pane {
        id: CardId::new(),
        title: "pane".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        kind,
        scope: None,
    }
}

fn page() -> Pane {
    let url = url::Url::parse("https://example.com/").unwrap();
    pane(CardKind::Browser(BrowserSession {
        id: BrowserId::new(),
        current_url: url.clone(),
        history: vec![url],
        history_index: 0,
        scroll_x: 0.0,
        scroll_y: 0.0,
        fidelity: BrowserRestoreFidelity::UrlOnly,
    }))
}

/// The person's window adds a page to `scope` at its current revision.
fn crowd(host: &SharedHost, client: u64, scope: Scope) {
    let ServerResponse::WorkspaceModel { model } =
        process_request(host, client, ClientRequest::ReadWorkspaceModel)
            .unwrap()
            .0
    else {
        panic!("unexpected read reply")
    };
    let expected_revision = model
        .views
        .iter()
        .find(|view| view.scope == scope)
        .map_or(0, |view| view.revision);
    let edit = ModelEdit::ChangeView {
        scope,
        expected_revision,
        operation: uuid::Uuid::new_v4(),
        change: Change::Insert {
            pane: page(),
            before: None,
        },
    };
    process_request(host, client, ClientRequest::EditWorkspaceModel { edit }).unwrap();
}

#[test]
fn an_agent_moves_only_the_panes_it_controls_and_makes_a_channel_only_by_moving_one() {
    if isolated("host::agent_execution::tests::pane_move::an_agent_moves_only_the_panes_it_controls_and_makes_a_channel_only_by_moving_one").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let project = root.join("project");
    let elsewhere = root.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let terminal = |id, program, arguments| {
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program,
            arguments,
            working_directory: project.clone(),
            environment: Default::default(),
        };
        TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id,
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        }
    };
    let shell = |id| terminal(id, "/bin/sh".into(), vec!["-c".into(), "cat".into()]);
    const USER: u64 = 1;
    const AGENT: u64 = 2;
    const PEER: u64 = 3;
    const LONELY: u64 = 4;
    for client in [USER, AGENT, PEER, LONELY] {
        host.lock().unwrap().register_client(client);
    }
    let request_as = |client: u64, request: ClientRequest| {
        process_request(&host, client, request).map(|(response, _, _)| response)
    };
    let spawn_as = |client: u64, session: TerminalSession| match request_as(
        client,
        ClientRequest::Spawn {
            session,
            options: TerminalSpawnOptions::default(),
        },
    )
    .unwrap()
    {
        ServerResponse::Spawned { terminal } => terminal.session,
        response => panic!("unexpected spawn reply {response:?}"),
    };
    let authenticate = |client: u64, session: TerminalId| {
        let authority = registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(session)
            .unwrap();
        request_as(client, ClientRequest::Authenticate { authority }).unwrap();
    };
    let edit = |edit: ModelEdit| {
        request_as(USER, ClientRequest::EditWorkspaceModel { edit }).unwrap();
    };
    let model = || -> WorkspaceModel {
        match request_as(USER, ClientRequest::ReadWorkspaceModel).unwrap() {
            ServerResponse::WorkspaceModel { model } => model,
            response => panic!("unexpected read reply {response:?}"),
        }
    };
    let placed = |pane: CardId| {
        model()
            .views
            .into_iter()
            .find(|view| view.panes.iter().any(|candidate| candidate.id == pane))
            .map(|view| view.scope)
    };
    let move_as = |client: u64, pane: Option<CardId>, destination: PaneDestination| {
        request_as(
            client,
            ClientRequest::MovePane {
                pane,
                destination,
                operation: uuid::Uuid::new_v4(),
            },
        )
        .map(|response| match response {
            ServerResponse::PaneMoved(moved) => moved,
            response => panic!("unexpected move reply {response:?}"),
        })
    };
    let refused = |result: Result<PaneMove, ProtocolError>, code: ProtocolErrorCode| {
        let error = result.unwrap_err();
        assert_eq!(error.code, code, "{}", error.message);
        error.message
    };

    // Three sessions the person started, and a shell the agent started.
    // The fake provider runs with Full permission so it can start a raw shell.
    let agent = spawn_as(
        USER,
        terminal(
            TerminalId::new(),
            root.join("bin/claude").to_string_lossy().into_owned(),
            vec!["--dangerously-skip-permissions".into()],
        ),
    );
    let peer = spawn_as(USER, shell(TerminalId::new()));
    let lonely = spawn_as(USER, shell(TerminalId::new()));
    authenticate(AGENT, agent.id);
    authenticate(PEER, peer.id);
    authenticate(LONELY, lonely.id);
    let started = spawn_as(AGENT, shell(TerminalId::new()));

    let (home, other, foreign) = (ChannelId::new(), ChannelId::new(), ChannelId::new());
    edit(ModelEdit::OpenProject {
        repository: elsewhere.clone(),
        name: "Elsewhere".into(),
        kind: ProjectKind::Folder,
    });
    for (id, repository, title) in [
        (home, &project, "Home"),
        (other, &project, "Other"),
        (foreign, &elsewhere, "Foreign"),
    ] {
        edit(ModelEdit::CreateChannel {
            id,
            repository: repository.clone(),
            title: title.into(),
            title_source: Default::default(),
            checkout: None,
        });
    }
    let own = pane(CardKind::Terminal(agent.clone()));
    let peers = pane(CardKind::Terminal(peer.clone()));
    let child = pane(CardKind::Terminal(started.clone()));
    let page = page();
    edit(ModelEdit::SeedView {
        scope: Scope::Channel(home),
        panes: vec![own.clone(), peers.clone(), child.clone(), page.clone()],
        closed: vec![],
    });
    let channels = model().channels.len();

    // Its own pane, named or not, moves within its project.
    let moved = move_as(AGENT, None, PaneDestination::Channel(other)).unwrap();
    assert_eq!(moved.pane.id, own.id);
    assert_eq!(moved.from, Scope::Channel(home));
    assert_eq!(moved.channel.id, other);
    assert!(!moved.created);
    assert_eq!(placed(own.id), Some(Scope::Channel(other)));
    let again = move_as(AGENT, Some(own.id), PaneDestination::Channel(other)).unwrap();
    assert_eq!(
        again.from,
        Scope::Channel(other),
        "already there moves nothing"
    );
    // So does a terminal it started.
    move_as(AGENT, Some(child.id), PaneDestination::Channel(other)).unwrap();
    assert_eq!(placed(child.id), Some(Scope::Channel(other)));

    // A session whose approvals are limited, as a plain shell's are, never
    // moves another session's pane, nor one showing no session.
    for target in [own.id, page.id] {
        let before = placed(target);
        let message = refused(
            move_as(PEER, Some(target), PaneDestination::Channel(home)),
            ProtocolErrorCode::PermissionDenied,
        );
        assert!(message.contains("belongs to another session"), "{message}");
        assert!(
            message.contains("because its approvals are limited"),
            "{message}"
        );
        assert_eq!(placed(target), before);
    }
    // One with Full approvals moves another session's pane, as a lead
    // arranging its workers' panes does, but not a browser pane it did not
    // open: those follow the browser's own rules.
    let moved = move_as(AGENT, Some(peers.id), PaneDestination::Channel(other)).unwrap();
    assert_eq!(moved.from, Scope::Channel(home));
    assert_eq!(placed(peers.id), Some(Scope::Channel(other)));
    move_as(AGENT, Some(peers.id), PaneDestination::Channel(home)).unwrap();
    assert_eq!(placed(peers.id), Some(Scope::Channel(home)));
    let message = refused(
        move_as(AGENT, Some(page.id), PaneDestination::Channel(other)),
        ProtocolErrorCode::PermissionDenied,
    );
    assert!(message.contains("is a browser pane"), "{message}");
    assert_eq!(placed(page.id), Some(Scope::Channel(home)));
    // #6630: into another project's channel too, still working in its own
    // checkout, then back again from there.
    let away = move_as(AGENT, None, PaneDestination::Channel(foreign)).unwrap();
    assert_eq!(away.from, Scope::Channel(other));
    assert_eq!(away.channel.repository, elsewhere);
    assert_eq!(placed(own.id), Some(Scope::Channel(foreign)));
    let CardKind::Terminal(working) = &away.pane.kind else {
        panic!("the agent's pane is its terminal");
    };
    assert_eq!(working.launch.working_directory, project);
    move_as(AGENT, None, PaneDestination::Channel(other)).unwrap();
    assert_eq!(placed(own.id), Some(Scope::Channel(other)));
    // A session with no saved pane gets one where it moves itself.
    let moved = move_as(LONELY, None, PaneDestination::Channel(other)).unwrap();
    let CardKind::Terminal(shown) = &moved.pane.kind else {
        panic!("the session's pane is its terminal");
    };
    assert_eq!(shown.id, lonely.id);
    assert_eq!(placed(moved.pane.id), Some(Scope::Channel(other)));
    let again = move_as(LONELY, None, PaneDestination::Channel(home)).unwrap();
    assert_eq!(again.pane.id, moved.pane.id, "the same pane from then on");
    assert_eq!(placed(moved.pane.id), Some(Scope::Channel(home)));

    // It makes a channel only for a pane it moves, in that pane's project.
    let made = ChannelId::new();
    let created = move_as(
        AGENT,
        None,
        PaneDestination::NewChannel {
            id: made,
            title: "Split out".into(),
        },
    )
    .unwrap();
    assert!(created.created);
    assert_eq!(created.channel.title, "Split out");
    assert_eq!(
        created.channel.title_source,
        crate::model::ChannelTitleSource::Agent
    );
    assert_eq!(created.channel.agent_title.as_deref(), Some("Split out"));
    assert_eq!(created.channel.repository, project);
    assert_eq!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .channel_creator(made)
            .unwrap(),
        Some(crate::agent_execution::Lineage(agent.id))
    );
    assert_eq!(placed(own.id), Some(Scope::Channel(made)));
    assert_eq!(model().channels.len(), channels + 1);
    for (client, target, title) in [(PEER, Some(own.id), "Taken"), (AGENT, None, "   ")] {
        let id = ChannelId::new();
        move_as(
            client,
            target,
            PaneDestination::NewChannel {
                id,
                title: title.into(),
            },
        )
        .unwrap_err();
        assert!(
            model().channel(id).is_none(),
            "a refused move leaves no channel"
        );
    }
    assert_eq!(model().channels.len(), channels + 1);
    // No general right to edit the workspace comes with it for a session
    // whose approvals are limited; one with Full approvals edits it.
    let direct = |client: u64| {
        let id = ChannelId::new();
        request_as(
            client,
            ClientRequest::EditWorkspaceModel {
                edit: ModelEdit::CreateChannel {
                    id,
                    repository: project.clone(),
                    title: "Direct".into(),
                    title_source: Default::default(),
                    checkout: None,
                },
            },
        )
        .map(|_| id)
    };
    let error = direct(PEER).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert!(
        error.message.contains("because its approvals are limited"),
        "{}",
        error.message
    );
    assert_eq!(model().channels.len(), channels + 1);
    let made_directly = direct(AGENT).unwrap();
    assert!(model().channel(made_directly).is_some());

    // The peer moves its own pane; the person moves any pane, but names it.
    move_as(PEER, None, PaneDestination::Channel(other)).unwrap();
    assert_eq!(placed(peers.id), Some(Scope::Channel(other)));
    let message = refused(
        move_as(USER, None, PaneDestination::Channel(home)),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.contains("Name the pane to move"), "{message}");
    move_as(USER, Some(page.id), PaneDestination::Channel(other)).unwrap();
    move_as(USER, Some(own.id), PaneDestination::Channel(home)).unwrap();
    assert_eq!(placed(own.id), Some(Scope::Channel(home)));

    // A new channel in a named project: by a folder inside it, as
    // `channel move --new TITLE --project PATH` sends it.
    let inside = elsewhere.join("docs");
    std::fs::create_dir_all(&inside).unwrap();
    let there = ChannelId::new();
    let created = move_as(
        USER,
        Some(page.id),
        PaneDestination::NewChannelInProject {
            id: there,
            title: "Docs".into(),
            repository: inside,
        },
    )
    .unwrap();
    assert!(created.created);
    assert_eq!(
        created.channel.title_source,
        crate::model::ChannelTitleSource::Manual
    );
    assert!(created.channel.agent_title.is_none());
    assert_eq!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .channel_creator(there)
            .unwrap(),
        None
    );
    assert_eq!(created.channel.repository, elsewhere);
    assert_eq!(placed(page.id), Some(Scope::Channel(there)));
    let unopened = ChannelId::new();
    let message = refused(
        move_as(
            USER,
            Some(page.id),
            PaneDestination::NewChannelInProject {
                id: unopened,
                title: "Nowhere".into(),
                repository: root.join("closed-project"),
            },
        ),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.contains("No open project contains"), "{message}");
    assert!(model().channel(unopened).is_none());
    move_as(USER, Some(page.id), PaneDestination::Channel(other)).unwrap();

    // A pane in the project's own checkout moves into its channels too.
    let checkout = Scope::Worktree {
        repository: project.clone(),
        path: project.clone(),
    };
    let console = pane(CardKind::Terminal(spawn_as(
        AGENT,
        shell(TerminalId::new()),
    )));
    edit(ModelEdit::SeedView {
        scope: checkout.clone(),
        panes: vec![console.clone()],
        closed: vec![],
    });
    let moved = move_as(AGENT, Some(console.id), PaneDestination::Channel(other)).unwrap();
    assert_eq!(moved.from, checkout);
    assert_eq!(placed(console.id), Some(Scope::Channel(other)));

    // A window's edit between the read and the transfer is read again and
    // the move re-authorized against it.
    let transfers = Rc::new(Cell::new(0));
    let (counted, shared) = (transfers.clone(), host.clone());
    crate::host::workspace::before_transfer(Some(Box::new(move || {
        if counted.replace(counted.get() + 1) == 0 {
            crowd(&shared, USER, Scope::Channel(other));
        }
    })));
    move_as(AGENT, Some(child.id), PaneDestination::Channel(home)).unwrap();
    assert_eq!(transfers.get(), 2, "the conflict was retried once");
    assert_eq!(placed(child.id), Some(Scope::Channel(home)));

    // A move that keeps conflicting fails atomically: channel creation rolls
    // back with the transfer so no provisional empty channel is ever visible.
    let (crowded, quiet) = (ChannelId::new(), ChannelId::new());
    for (made, try_fill) in [(crowded, true), (quiet, false)] {
        let shared = host.clone();
        crate::host::workspace::before_transfer(Some(Box::new(move || {
            crowd(&shared, USER, Scope::Channel(home));
            if try_fill {
                crowd(&shared, USER, Scope::Channel(made));
            }
        })));
        let failed = move_as(
            AGENT,
            Some(child.id),
            PaneDestination::NewChannel {
                id: made,
                title: "Busy".into(),
            },
        );
        refused(failed, ProtocolErrorCode::ViewConflict);
        assert_eq!(placed(child.id), Some(Scope::Channel(home)));
        assert!(
            model().channel(made).is_none(),
            "a failed move leaves no channel behind"
        );
    }
    crate::host::workspace::before_transfer(None);
}

/// A conversation in a chat pane moves that pane and the panes of the agents
/// it delegated to, while its delegate moves only its own.
#[test]
fn a_chat_agent_moves_its_own_pane_and_its_delegates_but_a_delegate_not_its_parent() {
    if isolated("host::agent_execution::tests::pane_move::a_chat_agent_moves_its_own_pane_and_its_delegates_but_a_delegate_not_its_parent").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let project = path.parent().unwrap().join("project");
    const USER: u64 = 1;
    const PARENT: u64 = 2;
    const CHILD: u64 = 3;
    for client in [USER, PARENT, CHILD] {
        host.lock().unwrap().register_client(client);
    }
    let request_as = |client: u64, request: ClientRequest| {
        process_request(&host, client, request).map(|(response, _, _)| response)
    };
    let chat = |agent: AgentId| {
        let session = registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(agent)
            .unwrap()
            .session
            .unwrap();
        let crate::agent_execution::HostedSession::Chat(chat) = session else {
            panic!("the fixture runs a native chat")
        };
        chat
    };
    let authority = |session: TerminalId| {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(session)
            .unwrap()
    };
    let model = || -> WorkspaceModel {
        match request_as(USER, ClientRequest::ReadWorkspaceModel).unwrap() {
            ServerResponse::WorkspaceModel { model } => model,
            response => panic!("unexpected read reply {response:?}"),
        }
    };
    let placed = |pane: CardId| {
        model()
            .views
            .into_iter()
            .find(|view| view.panes.iter().any(|candidate| candidate.id == pane))
            .map(|view| view.scope)
    };
    let move_as = |client: u64, pane: Option<CardId>, destination: ChannelId| {
        request_as(
            client,
            ClientRequest::MovePane {
                pane,
                destination: PaneDestination::Channel(destination),
                operation: uuid::Uuid::new_v4(),
            },
        )
        .map(|response| match response {
            ServerResponse::PaneMoved(moved) => moved,
            response => panic!("unexpected move reply {response:?}"),
        })
    };

    // A conversation the person started, and one it delegated to.
    let parent = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, parent.run.id).state, State::Succeeded);
    let parent_chat = chat(parent.agent.id);
    let mut delegated = request;
    delegated.idempotency_key = "delegated".into();
    let child = submit(&host, &authority(parent_chat.id), delegated).unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    let child_chat = chat(child.agent.id);
    for (client, session) in [(PARENT, parent_chat.id), (CHILD, child_chat.id)] {
        request_as(
            client,
            ClientRequest::Authenticate {
                authority: authority(session),
            },
        )
        .unwrap();
    }

    let (home, other) = (ChannelId::new(), ChannelId::new());
    for (id, title) in [(home, "Home"), (other, "Other")] {
        request_as(
            USER,
            ClientRequest::EditWorkspaceModel {
                edit: ModelEdit::CreateChannel {
                    id,
                    repository: project.clone(),
                    title: title.into(),
                    title_source: Default::default(),
                    checkout: None,
                },
            },
        )
        .unwrap();
    }
    let parents = pane(CardKind::Chat(parent_chat));
    let childs = pane(CardKind::Chat(child_chat));
    request_as(
        USER,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::SeedView {
                scope: Scope::Channel(home),
                panes: vec![parents.clone(), childs.clone()],
                closed: vec![],
            },
        },
    )
    .unwrap();

    // The delegate moves its own chat pane, found by its session.
    let moved = move_as(CHILD, None, other).unwrap();
    assert_eq!(moved.pane.id, childs.id);
    assert_eq!(moved.from, Scope::Channel(home));
    assert_eq!(placed(childs.id), Some(Scope::Channel(other)));
    // But never its parent's.
    let error = move_as(CHILD, Some(parents.id), other).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert!(
        error.message.contains("belongs to another session"),
        "{}",
        error.message
    );
    assert_eq!(placed(parents.id), Some(Scope::Channel(home)));

    // The parent moves its delegate's pane back, and its own after it.
    move_as(PARENT, Some(childs.id), home).unwrap();
    assert_eq!(placed(childs.id), Some(Scope::Channel(home)));
    let moved = move_as(PARENT, None, other).unwrap();
    assert_eq!(moved.pane.id, parents.id);
    assert_eq!(placed(parents.id), Some(Scope::Channel(other)));
}

/// #2073: a live conversation whose every pane is gone gets a new pane in
/// the channel the person names, with no provider started, and only when
/// no window still shows it and no agent owns it.
#[test]
fn a_live_chat_no_pane_shows_gets_a_pane_in_the_named_channel() {
    if isolated("host::agent_execution::tests::pane_move::a_live_chat_no_pane_shows_gets_a_pane_in_the_named_channel").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let project = path.parent().unwrap().join("project");
    let settings_path = crate::instance::settings_path().unwrap();
    let settings = crate::settings::AppSettings {
        default_column_fraction: 0.75,
        ..Default::default()
    };
    crate::settings::save(settings_path, &settings).unwrap();
    let elsewhere = path.parent().unwrap().join("elsewhere");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    const USER: u64 = 1;
    const WINDOW: u64 = 2;
    for client in [USER, WINDOW] {
        host.lock().unwrap().register_client(client);
    }
    let request_as = |request: ClientRequest| {
        process_request(&host, USER, request).map(|(response, _, _)| response)
    };
    let edit = |edit: ModelEdit| {
        request_as(ClientRequest::EditWorkspaceModel { edit }).unwrap();
    };
    let model = || -> WorkspaceModel {
        match request_as(ClientRequest::ReadWorkspaceModel).unwrap() {
            ServerResponse::WorkspaceModel { model } => model,
            response => panic!("unexpected read reply {response:?}"),
        }
    };
    let move_to = |session: TerminalId, channel: ChannelId| {
        request_as(ClientRequest::MovePane {
            pane: Some(CardId::from_uuid(session.as_uuid())),
            destination: PaneDestination::Channel(channel),
            operation: uuid::Uuid::new_v4(),
        })
        .map(|response| match response {
            ServerResponse::PaneMoved(moved) => moved,
            response => panic!("unexpected move reply {response:?}"),
        })
    };
    let refusal = |session: TerminalId, channel: ChannelId| {
        let error = move_to(session, channel).unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::InvalidRequest, "{error:?}");
        error.message
    };
    let showing = |session: TerminalId| -> Vec<(Scope, Pane)> {
        model()
            .views
            .into_iter()
            .flat_map(|view| {
                let scope = view.scope;
                view.panes
                    .into_iter()
                    .filter(move |pane| {
                        matches!(&pane.kind, CardKind::Chat(chat) if chat.id == session)
                    })
                    .map(move |pane| (scope.clone(), pane))
            })
            .collect()
    };

    // The agent's conversation, and two plain ones on the same actor that
    // no pane shows: one a window holds, as a pane it has not saved would.
    let agent_chat = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
        .id();
    let [plain, held, successor, ambiguous] = [(); 4].map(|_| TerminalId::new());
    {
        let mut state = host.lock().unwrap();
        let record = &state.chats[&agent_chat];
        let (source, handle) = (record.session(), record.handle());
        for (id, holder) in [
            (plain, None),
            (held, Some(USER)),
            (successor, None),
            (ambiguous, None),
        ] {
            let mut session = source.clone();
            session.id = id;
            state.chats.insert(id, {
                let __exec_instance = uuid::Uuid::new_v4();
                let __session = session;
                let __handle = handle.clone();
                let __stream = crate::host::chat::presentation::ChatStream::shared(
                    __handle.clone(),
                    __exec_instance,
                    &__session,
                    holder.into_iter().map(|client| (client, true)).collect(),
                    Default::default(),
                );
                crate::host::chat::Record {
                    console_recipe: None,
                    paired_terminal: None,
                    source_process: None,
                    completion_observed: false,
                    stream: __stream,
                }
            });
        }
    }
    edit(ModelEdit::OpenProject {
        repository: elsewhere.clone(),
        name: "Elsewhere".into(),
        kind: ProjectKind::Folder,
    });
    let (other, foreign) = (ChannelId::new(), ChannelId::new());
    for (id, repository) in [(other, &project), (foreign, &elsewhere)] {
        edit(ModelEdit::CreateChannel {
            id,
            repository: repository.clone(),
            title: "Channel".into(),
            title_source: Default::default(),
            checkout: None,
        });
    }

    // A window saves the same conversation first. Channel creation and pane
    // insertion are fused in one transaction, so the skipped insert rolls back
    // the entire transaction and leaves no destination channel behind.
    const INITIAL_TITLE: &str = "Lost race";
    let renames: [&[&str]; 2] = [&[], &["Keep for later"]];
    for renames in renames {
        let destination = ChannelId::new();
        let winner = pane(CardKind::Chat(
            host.lock().unwrap().chats[&plain].current_session(),
        ));
        let source = winner.clone();
        let shared = host.clone();
        let scope = Scope::Channel(other);
        crate::host::workspace::before_transfer(Some(Box::new(move || {
            let window_edit = |edit| {
                process_request(&shared, WINDOW, ClientRequest::EditWorkspaceModel { edit })
                    .unwrap();
            };
            for &title in renames {
                window_edit(ModelEdit::RetitleChannel {
                    id: destination,
                    title: title.into(),
                });
            }
            window_edit(ModelEdit::SeedView {
                scope: Scope::Channel(other),
                panes: vec![source.clone()],
                closed: vec![],
            });
        })));
        let lost = request_as(ClientRequest::MovePane {
            pane: Some(CardId::from_uuid(plain.as_uuid())),
            destination: PaneDestination::NewChannel {
                id: destination,
                title: INITIAL_TITLE.into(),
            },
            operation: uuid::Uuid::new_v4(),
        });
        crate::host::workspace::before_transfer(None);
        let error = lost.unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
        assert!(error.message.contains("A window showed this session"));
        assert_eq!(showing(plain), vec![(scope.clone(), winner.clone())]);
        let after = model();
        assert!(
            after.channel(destination).is_none(),
            "rolled-back insert must leave no destination channel"
        );
        edit(ModelEdit::ChangeView {
            expected_revision: after
                .views
                .iter()
                .find(|view| view.scope == scope)
                .unwrap()
                .revision,
            scope,
            operation: uuid::Uuid::new_v4(),
            change: Change::Remove { id: winner.id },
        });
    }

    // Into its own project's: a new pane showing the same conversation.
    let canonical = std::fs::canonicalize(&project).unwrap();
    let opened = move_to(plain, other).unwrap();
    assert_eq!(
        opened.from,
        Scope::Worktree {
            repository: canonical.clone(),
            path: canonical.clone(),
        }
    );
    assert_eq!(opened.channel.id, other);
    assert!(!opened.created);
    assert!(opened.opened);
    assert_eq!(opened.pane.width_fraction, settings.default_column_fraction);
    let CardKind::Chat(shown) = &opened.pane.kind else {
        panic!("not a chat pane: {:?}", opened.pane)
    };
    assert_eq!(shown.id, plain);
    // The conversation's own title, or the provider's default without one.
    let title = host.lock().unwrap().chats[&plain]
        .handle()
        .title()
        .filter(|title| !title.trim().is_empty());
    assert_eq!(opened.pane.title, title.as_deref().unwrap_or("Claude chat"));
    assert_eq!(opened.pane.scope.as_deref(), Some(canonical.as_path()));
    assert_eq!(
        showing(plain),
        vec![(Scope::Channel(other), opened.pane.clone())]
    );
    assert!(
        !host.lock().unwrap().chats[&plain].handle().is_completed(),
        "the conversation keeps running"
    );
    // Named again, it is the saved pane, already there.
    let again = move_to(plain, other).unwrap();
    assert_eq!(again.pane.id, opened.pane.id);
    assert_eq!(again.from, Scope::Channel(other));
    assert_eq!(showing(plain).len(), 1);

    // An account recovery can publish a successor before the window saves
    // its new source. Even when the older pane arrives between lookup and
    // insertion, the move retries and transfers that card.
    let older = |live: TerminalId, previous: TerminalId| {
        let mut descriptor = host.lock().unwrap().chats[&live].current_session();
        descriptor.id = previous;
        Pane {
            title: "Saved title".into(),
            user_title: Some("My title".into()),
            agent_title: None,
            width_fraction: 0.62,
            scope: Some(canonical.clone()),
            ..pane(CardKind::Chat(descriptor))
        }
    };
    let follow = |current, previous| {
        drop(
            registry(&host)
                .unwrap()
                .lock()
                .unwrap()
                .succeed(current, previous, None, |_| false)
                .unwrap(),
        );
    };
    let old = TerminalId::new();
    follow(successor, old);
    let predecessor = older(successor, old);
    let source = predecessor.clone();
    let shared = host.clone();
    let scope = Scope::Channel(other);
    let before = Rc::new(std::cell::RefCell::new(None));
    let pre_transfer = before.clone();
    crate::host::workspace::before_transfer(Some(Box::new(move || {
        process_request(
            &shared,
            WINDOW,
            ClientRequest::EditWorkspaceModel {
                edit: ModelEdit::SeedView {
                    scope: Scope::Channel(other),
                    panes: vec![source.clone()],
                    closed: vec![],
                },
            },
        )
        .unwrap();
        let ServerResponse::WorkspaceModel { model } =
            process_request(&shared, WINDOW, ClientRequest::ReadWorkspaceModel)
                .unwrap()
                .0
        else {
            panic!("expected the pre-transfer model")
        };
        pre_transfer.replace(Some(model));
    })));
    let watcher = model_watcher(&host);
    let destination = ChannelId::new();
    let moved = request_as(ClientRequest::MovePane {
        pane: Some(CardId::from_uuid(successor.as_uuid())),
        destination: PaneDestination::NewChannel {
            id: destination,
            title: "Resume".into(),
        },
        operation: uuid::Uuid::new_v4(),
    });
    crate::host::workspace::before_transfer(None);
    let ServerResponse::PaneMoved(moved) = moved.unwrap() else {
        panic!("expected the saved pane to move");
    };
    let live = host.lock().unwrap().chats[&successor].current_session();
    assert_eq!(
        moved.pane,
        Pane {
            kind: CardKind::Chat(live),
            ..predecessor
        }
    );
    assert_eq!(moved.from, scope);
    assert!(moved.created);
    assert!(!moved.opened);
    assert_eq!(
        showing(successor),
        [(Scope::Channel(destination), moved.pane.clone())]
    );
    assert!(showing(old).is_empty());

    watcher.close_after_drain();
    let (transfer, effects) = std::iter::from_fn(|| watcher.pop())
        .find_map(|delivery| match delivery.into_message() {
            crate::terminal_ipc::ServerMessage::WorkspaceModelEdited {
                sequence,
                edit,
                effects,
            } if sequence == moved.sequence => Some((edit, effects)),
            _ => None,
        })
        .expect("the committed transfer was published");
    assert!(matches!(
        transfer,
        ModelEdit::ChangeView {
            change: Change::Transfer { .. },
            ..
        }
    ));
    assert!(effects.closed.is_empty());
    assert_eq!(effects.channels, vec![moved.channel.clone()]);
    assert_eq!(effects.chat_transfer_source.as_ref().unwrap().previous, old);
    let mut mirror = crate::workspace_model::delta::Mirror::for_model(&before.take().unwrap());
    assert!(mirror.apply(&transfer, &effects).unresolved.is_empty());
    assert_eq!(
        mirror
            .views()
            .find(|view| view.scope == Scope::Channel(destination))
            .unwrap()
            .panes,
        vec![moved.pane.clone()],
    );
    let reopened = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .view_snapshot(&Scope::Channel(destination))
        .unwrap()
        .0
        .unwrap();
    assert_eq!(
        reopened.chat_pane_successions,
        [crate::workspace_model::views::ChatPaneSuccession {
            pane: moved.pane.id,
            previous: old,
            current: successor,
        }]
    );
    assert_eq!(
        mirror.views().find(|view| view.scope == reopened.scope),
        Some(&reopened)
    );
    assert_eq!(
        model()
            .views
            .iter()
            .find(|view| view.scope == reopened.scope),
        Some(&reopened),
    );
    let history = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .session_channels(&[old, successor])
        .unwrap();
    assert_eq!(history[&old].id, other);
    assert_eq!(history[&successor].id, destination);

    // Two proved predecessors in the same view are still two choices.
    // An explicit card ID can refresh the chosen card in its own channel.
    let first = TerminalId::new();
    let second = TerminalId::new();
    follow(second, first);
    follow(ambiguous, second);
    let first_pane = older(ambiguous, first);
    let second_pane = older(ambiguous, second);
    edit(ModelEdit::SeedView {
        scope: scope.clone(),
        panes: vec![first_pane.clone(), second_pane.clone()],
        closed: vec![],
    });
    use crate::agent_execution::directory::PanePlacement;
    let listing = || {
        super::super::directory::sessions_with_placement(
            &host,
            &Authority::default(),
            crate::agent_execution::directory::Scope::All,
        )
        .unwrap()
    };
    assert_eq!(listing().placement[&ambiguous], PanePlacement::Ambiguous);
    assert_eq!(listing().placement[&held], PanePlacement::Unshown);
    let sequence = model().sequence;
    let error = refusal(ambiguous, other);
    assert!(error.contains("more than one saved pane"), "{error}");
    for id in [first_pane.id, second_pane.id] {
        assert!(error.contains(&id.to_string()), "{error}");
    }
    assert_eq!(model().sequence, sequence);
    let operation = uuid::Uuid::new_v4();
    let refresh = || {
        request_as(ClientRequest::MovePane {
            pane: Some(first_pane.id),
            destination: PaneDestination::Channel(other),
            operation,
        })
        .unwrap()
    };
    let ServerResponse::PaneMoved(refreshed) = refresh() else {
        panic!("expected the selected pane to refresh");
    };
    assert_eq!(refreshed.sequence, sequence + 1);
    let live = host.lock().unwrap().chats[&ambiguous].current_session();
    assert_eq!(
        refreshed.pane,
        Pane {
            kind: CardKind::Chat(live),
            ..first_pane
        }
    );
    assert_eq!(
        showing(ambiguous),
        [(scope.clone(), refreshed.pane.clone())]
    );
    assert_eq!(showing(second), [(scope.clone(), second_pane)]);
    assert!(!listing().placement.contains_key(&ambiguous));
    let ServerResponse::PaneMoved(repeated) = refresh() else {
        panic!("expected the refreshed pane to remain in the channel");
    };
    assert_eq!(repeated.sequence, refreshed.sequence);
    assert_eq!(repeated.pane, refreshed.pane);

    // Never a conversation a window still shows, nor an agent's.
    let message = refusal(held, other);
    assert!(message.contains("Another client is showing"), "{message}");
    let message = refusal(agent_chat, other);
    assert!(message.contains("is agent"), "{message}");
    for session in [held, agent_chat] {
        assert!(showing(session).is_empty());
    }
    let message = refusal(TerminalId::new(), other);
    assert!(
        message.contains("No saved pane or live session"),
        "{message}"
    );

    // #6630: its saved pane moves on into another project's channel, and
    // the conversation keeps working where it did.
    let working = host.lock().unwrap().chats[&plain]
        .current_session()
        .launch
        .recipe
        .working_directory;
    let away = move_to(plain, foreign).unwrap();
    assert_eq!(away.channel.repository, elsewhere);
    let [(scope, pane)] = showing(plain).try_into().unwrap();
    assert_eq!(scope, Scope::Channel(foreign));
    let CardKind::Chat(session) = &pane.kind else {
        panic!("the conversation's pane is a chat");
    };
    assert_eq!(session.launch.recipe.working_directory, working);
    assert!(!host.lock().unwrap().chats[&plain].handle().is_completed());
}
