//! An agent session opens browser panes beside its own and controls only
//! those, and its delegates', until the person takes one over or the agent
//! closes.
use super::*;
use crate::{
    agent_execution::{Lineage, mailbox::Inbox},
    browser_agent::{BLANK_PAGE, BrowserControl, BrowserPane, Reply as Browser, Request},
    host::client::process_request,
    model::{
        BrowserId, CardId, CardKind, ChannelId, LaunchRecipe, TerminalContinuity, TerminalId,
        TerminalSession,
    },
    terminal_ipc::{ProtocolError, ProtocolErrorCode, TerminalSpawnOptions},
    workspace_model::{
        WorkspaceModel,
        views::{Pane, Scope},
    },
};

fn pane(title: &str, kind: CardKind) -> Pane {
    Pane {
        id: CardId::new(),
        title: title.into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        kind,
        scope: None,
    }
}

fn request_as(
    host: &SharedHost,
    client: u64,
    request: ClientRequest,
) -> Result<ServerResponse, ProtocolError> {
    process_request(host, client, request).map(|(response, _, _)| response)
}

fn browser_as(host: &SharedHost, client: u64, request: Request) -> Result<Browser, ProtocolError> {
    request_as(host, client, ClientRequest::Browser(request)).map(|response| match response {
        ServerResponse::Browser(reply) => reply,
        response => panic!("unexpected browser reply {response:?}"),
    })
}

fn open_as(host: &SharedHost, client: u64, url: &str) -> Result<BrowserPane, ProtocolError> {
    open_once(host, client, url, uuid::Uuid::new_v4())
}

fn open_once(
    host: &SharedHost,
    client: u64,
    url: &str,
    operation: uuid::Uuid,
) -> Result<BrowserPane, ProtocolError> {
    browser_as(
        host,
        client,
        Request::Open {
            url: Some(url.parse().unwrap()),
            operation,
        },
    )
    .map(|reply| match reply {
        Browser::Opened(pane) => pane,
        reply => panic!("unexpected open reply {reply:?}"),
    })
}

fn list_as(host: &SharedHost, client: u64) -> Vec<BrowserId> {
    match browser_as(host, client, Request::List).unwrap() {
        Browser::Listed(panes) => panes.into_iter().map(|pane| pane.browser).collect(),
        reply => panic!("unexpected list reply {reply:?}"),
    }
}

fn close_as(
    host: &SharedHost,
    client: u64,
    browser: BrowserId,
) -> Result<BrowserPane, ProtocolError> {
    browser_as(host, client, Request::Close { browser }).map(|reply| match reply {
        Browser::Closed(pane) => pane,
        reply => panic!("unexpected close reply {reply:?}"),
    })
}

fn control_as(
    host: &SharedHost,
    client: u64,
    browser: BrowserId,
    control: BrowserControl,
) -> Result<BrowserPane, ProtocolError> {
    browser_as(host, client, Request::SetControl { browser, control }).map(|reply| match reply {
        Browser::Controlled(pane) => pane,
        reply => panic!("unexpected control reply {reply:?}"),
    })
}

fn model(host: &SharedHost) -> WorkspaceModel {
    match request_as(host, PERSON, ClientRequest::ReadWorkspaceModel).unwrap() {
        ServerResponse::WorkspaceModel { model } => model,
        response => panic!("unexpected read reply {response:?}"),
    }
}

/// The panes of `scope`, in order.
fn strip(host: &SharedHost, scope: &Scope) -> Vec<CardId> {
    model(host)
        .views
        .into_iter()
        .find(|view| &view.scope == scope)
        .map(|view| view.panes.into_iter().map(|pane| pane.id).collect())
        .unwrap_or_default()
}

fn control_of(host: &SharedHost, browser: BrowserId) -> Option<BrowserControl> {
    model(host)
        .browser_agents
        .into_iter()
        .find(|agent| agent.browser == browser)
        .map(|agent| agent.control)
}

fn refusal(result: Result<BrowserPane, ProtocolError>, code: ProtocolErrorCode) -> String {
    let error = result.unwrap_err();
    assert_eq!(error.code, code, "{}", error.message);
    error.message
}

fn authenticate(host: &SharedHost, client: u64, session: TerminalId) {
    host.lock().unwrap().register_client(client);
    let authority = registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(session)
        .unwrap();
    request_as(host, client, ClientRequest::Authenticate { authority }).unwrap();
}

const PERSON: u64 = 1;

#[test]
fn an_agent_opens_and_closes_its_own_browser_panes_until_the_person_takes_one_over() {
    if isolated("host::agent_execution::tests::browser_panes::an_agent_opens_and_closes_its_own_browser_panes_until_the_person_takes_one_over").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let project = root.join("project");
    let terminal = |program: String, arguments: Vec<String>| {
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
            id: TerminalId::new(),
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        }
    };
    // Two sessions running with Full permission, and a plain shell, which
    // may run in a sandbox.
    let full = || {
        terminal(
            root.join("bin/claude").to_string_lossy().into_owned(),
            vec!["--dangerously-skip-permissions".into()],
        )
    };
    const AGENT: u64 = 2;
    const OTHER: u64 = 3;
    const LIMITED: u64 = 4;
    host.lock().unwrap().register_client(PERSON);
    let spawn = |session: TerminalSession| match request_as(
        &host,
        PERSON,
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
    let agent = spawn(full());
    let other = spawn(full());
    let limited = spawn(terminal("/bin/sh".into(), vec!["-c".into(), "cat".into()]));
    authenticate(&host, AGENT, agent.id);
    authenticate(&host, OTHER, other.id);
    authenticate(&host, LIMITED, limited.id);

    let home = ChannelId::new();
    request_as(
        &host,
        PERSON,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::CreateChannel {
                id: home,
                repository: project.clone(),
                title: "Home".into(),
                title_source: Default::default(),
                checkout: None,
            },
        },
    )
    .unwrap();
    let scope = Scope::Channel(home);
    let own = pane("Scout", CardKind::Terminal(agent.clone()));
    let others = pane("Other", CardKind::Terminal(other.clone()));
    let limiteds = pane("Shell", CardKind::Terminal(limited.clone()));
    request_as(
        &host,
        PERSON,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![own.clone(), others.clone(), limiteds.clone()],
                closed: vec![],
            },
        },
    )
    .unwrap();

    // It opens directly right of the agent's own pane, under its control,
    // and a retry reports the same pane.
    let operation = uuid::Uuid::new_v4();
    let opened = open_once(&host, AGENT, "https://example.com/docs", operation).unwrap();
    assert_eq!(opened.scope, scope);
    assert_eq!(opened.title, "example.com");
    assert_eq!(opened.owner, "Scout");
    assert_eq!(opened.lineage, Lineage(agent.id));
    assert_eq!(opened.control, BrowserControl::Agent);
    assert_eq!(
        strip(&host, &scope),
        vec![own.id, opened.pane, others.id, limiteds.id]
    );
    let again = open_once(&host, AGENT, "https://example.com/docs", operation).unwrap();
    assert_eq!(again, opened);
    // Another session's retry of that operation learns nothing of the pane.
    let message = refusal(
        open_once(&host, OTHER, "https://example.com/docs", operation),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.contains("already opened another pane"), "{message}");
    let published = model(&host).browser_agents;
    assert_eq!(published.len(), 1, "{published:?}");
    assert_eq!(published[0].browser, opened.browser);
    assert_eq!(published[0].lineage, Lineage(agent.id));
    assert_eq!(published[0].name, "Scout");
    assert_eq!(list_as(&host, AGENT), vec![opened.browser]);

    // Web pages, files on this computer and the blank page, nothing else.
    for (url, refused) in [
        ("file://fileserver/share/report.html", "not on fileserver"),
        ("chrome://settings", "not chrome: URLs"),
    ] {
        let message = refusal(
            open_as(&host, AGENT, url),
            ProtocolErrorCode::InvalidRequest,
        );
        assert!(message.contains(refused), "{message}");
    }
    // Not by a session that may run in a sandbox, nor by the person.
    let message = refusal(
        open_as(&host, LIMITED, "https://example.com/"),
        ProtocolErrorCode::PermissionDenied,
    );
    assert!(message.contains("may keep it in a sandbox"), "{message}");
    let message = refusal(
        open_as(&host, PERSON, "https://example.com/"),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(
        message.contains("People open pages from the app"),
        "{message}"
    );

    // Another lineage doesn't list it, and closes it only with Full
    // approvals, as the person could.
    assert!(list_as(&host, OTHER).is_empty());
    assert!(list_as(&host, LIMITED).is_empty());
    refusal(
        close_as(&host, LIMITED, opened.browser),
        ProtocolErrorCode::PermissionDenied,
    );
    let extra = open_as(&host, AGENT, "https://example.com/extra").unwrap();
    assert_eq!(
        close_as(&host, OTHER, extra.browser).unwrap().pane,
        extra.pane
    );
    assert_eq!(list_as(&host, AGENT), vec![opened.browser]);
    // An agent never hands a pane over or opens a popup.
    for request in [
        Request::SetControl {
            browser: opened.browser,
            control: BrowserControl::Person,
        },
        Request::Popup {
            opener: opened.browser,
            url: "https://example.com/login".parse().unwrap(),
            operation: uuid::Uuid::new_v4(),
        },
    ] {
        let error = browser_as(&host, AGENT, request).unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    }

    // A popup from the page opens beside it, for the same lineage.
    let popup = match browser_as(
        &host,
        PERSON,
        Request::Popup {
            opener: opened.browser,
            url: "https://example.com/login".parse().unwrap(),
            operation: uuid::Uuid::new_v4(),
        },
    )
    .unwrap()
    {
        Browser::Opened(pane) => pane,
        reply => panic!("unexpected popup reply {reply:?}"),
    };
    assert_eq!(popup.lineage, Lineage(agent.id));
    assert_eq!(popup.control, BrowserControl::Agent);
    assert_eq!(
        strip(&host, &scope),
        vec![own.id, opened.pane, popup.pane, others.id, limiteds.id]
    );

    // Successive opens read left to right, after the lineage's panes beside
    // its own.
    let third = open_as(&host, AGENT, "https://example.com/third").unwrap();
    assert_eq!(
        strip(&host, &scope),
        vec![
            own.id,
            opened.pane,
            popup.pane,
            third.pane,
            others.id,
            limiteds.id
        ]
    );
    close_as(&host, AGENT, third.browser).unwrap();

    // The person takes the first over: the agent still lists it, and gets no
    // message, which would start a chat agent's turn.
    let taken = control_as(&host, PERSON, opened.browser, BrowserControl::Person).unwrap();
    assert_eq!(taken.control, BrowserControl::Person);
    assert_eq!(
        control_of(&host, opened.browser),
        Some(BrowserControl::Person)
    );
    let notices = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .peek_messages(
            Some(Lineage(agent.id)),
            &Inbox {
                all: true,
                replies_to: None,
            },
        )
        .unwrap();
    assert!(notices.is_empty(), "{notices:?}");
    assert_eq!(list_as(&host, AGENT), vec![opened.browser, popup.browser]);
    // What the page shows is the person's now: code the agent left in it
    // can't hand back what they type through its address or title.
    assert_eq!(taken.url.as_str(), BLANK_PAGE);
    let Browser::Listed(listed) = browser_as(&host, AGENT, Request::List).unwrap() else {
        panic!("a list answers with the panes");
    };
    assert_eq!(listed[0].url.as_str(), BLANK_PAGE);
    assert_eq!(listed[0].title, "");
    assert_eq!(listed[1].url.as_str(), "https://example.com/login");
    let message = refusal(
        control_as(&host, PERSON, opened.browser, BrowserControl::Ended),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(
        message.contains("ends when the session that opened it closes"),
        "{message}"
    );
    control_as(&host, PERSON, opened.browser, BrowserControl::Agent).unwrap();

    // Taking it over detaches the agent even when the pane can't be read
    // back, and so does taking it over again.
    let bridge = crate::host::browser_cdp::bridge(&host);
    let before = bridge.take_overs();
    let workspace = host.services().workspace_registry();
    host.services().set_workspace_registry(None);
    let failed = control_as(&host, PERSON, opened.browser, BrowserControl::Person);
    host.services().set_workspace_registry(workspace);
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(
        control_of(&host, opened.browser),
        Some(BrowserControl::Person)
    );
    assert_eq!(bridge.take_overs(), before + 1);
    control_as(&host, PERSON, opened.browser, BrowserControl::Person).unwrap();
    assert_eq!(bridge.take_overs(), before + 2);
    control_as(&host, PERSON, opened.browser, BrowserControl::Agent).unwrap();
    assert_eq!(bridge.take_overs(), before + 2);

    // Returned, the agent closes it, and its record goes with the pane.
    let closed = close_as(&host, AGENT, opened.browser).unwrap();
    assert_eq!(closed.pane, opened.pane);
    // A retry reports the same pane, to whoever could have closed it.
    assert_eq!(close_as(&host, AGENT, opened.browser).unwrap(), closed);
    assert_eq!(close_as(&host, OTHER, opened.browser).unwrap(), closed);
    assert_eq!(
        strip(&host, &scope),
        vec![own.id, popup.pane, others.id, limiteds.id]
    );
    assert_eq!(control_of(&host, opened.browser), None);
    assert_eq!(list_as(&host, AGENT), vec![popup.browser]);
    // It moves a pane it controls to another channel, as it would its own,
    // and not once the person has taken it over.
    let elsewhere = ChannelId::new();
    request_as(
        &host,
        PERSON,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::CreateChannel {
                id: elsewhere,
                repository: project.clone(),
                title: "Elsewhere".into(),
                title_source: Default::default(),
                checkout: None,
            },
        },
    )
    .unwrap();
    let move_as = |pane: CardId, destination: ChannelId| {
        request_as(
            &host,
            AGENT,
            ClientRequest::MovePane {
                pane: Some(pane),
                destination: crate::workspace_model::PaneDestination::Channel(destination),
                operation: uuid::Uuid::new_v4(),
            },
        )
    };
    move_as(popup.pane, elsewhere).unwrap();
    assert_eq!(strip(&host, &Scope::Channel(elsewhere)), vec![popup.pane]);
    control_as(&host, PERSON, popup.browser, BrowserControl::Person).unwrap();
    let error = move_as(popup.pane, home).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert!(error.message.contains("The person took over"), "{error:?}");
    assert_eq!(strip(&host, &Scope::Channel(elsewhere)), vec![popup.pane]);
    // Nor does an edit to the workspace move it, though an agent with Full
    // approvals arranges other panes: not for the lineage that opened it, nor
    // for another. Closing it, by itself or with its channel or project, is
    // open to both, as it is to the person.
    let away = Scope::Channel(elsewhere);
    let change =
        |change: crate::workspace_model::views::Change| ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::ChangeView {
                scope: away.clone(),
                expected_revision: 0,
                operation: uuid::Uuid::new_v4(),
                change,
            },
        };
    use crate::workspace_model::views::Change;
    for request in [
        change(Change::Transfer {
            id: popup.pane,
            destination: scope.clone(),
            before: None,
        }),
        change(Change::Move {
            id: popup.pane,
            before: None,
        }),
    ] {
        let error = request_as(&host, AGENT, request.clone()).unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
        assert!(error.message.contains("The person took over"), "{error:?}");
        let error = request_as(&host, OTHER, request).unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
        assert!(error.message.contains("is a browser pane"), "{error:?}");
    }
    for request in [
        change(Change::Remove { id: popup.pane }),
        ClientRequest::ApplyWorkspaceEdit {
            edit: ModelEdit::DeleteChannel { id: elsewhere },
        },
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::CloseProject {
                repository: project.clone(),
            },
        },
        ClientRequest::ApplyWorkspaceEdit {
            edit: ModelEdit::CloseConfirmedProject {
                repository: project.clone(),
                channels: [home, elsewhere].into(),
            },
        },
    ] {
        for client in [AGENT, OTHER] {
            super::terminals::admit(&host, client, &request).unwrap();
        }
        let error = super::terminals::admit(&host, LIMITED, &request).unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    }
    assert_eq!(strip(&host, &away), vec![popup.pane]);
    // A popup from a page the person took over is theirs to use as well.
    let taken = match browser_as(
        &host,
        PERSON,
        Request::Popup {
            opener: popup.browser,
            url: "https://example.com/consent".parse().unwrap(),
            operation: uuid::Uuid::new_v4(),
        },
    )
    .unwrap()
    {
        Browser::Opened(pane) => pane,
        reply => panic!("unexpected popup reply {reply:?}"),
    };
    assert_eq!(taken.lineage, Lineage(agent.id));
    assert_eq!(taken.control, BrowserControl::Person);
    assert_eq!(
        control_of(&host, taken.browser),
        Some(BrowserControl::Person)
    );
    // Another session's agent with Full approvals closes that one too.
    close_as(&host, OTHER, taken.browser).unwrap();
    assert_eq!(control_of(&host, taken.browser), None);
    // Closing the session's own pane ends its panes: no session of its
    // lineage remains.
    let ServerResponse::WorkspaceModel { model: current } =
        request_as(&host, PERSON, ClientRequest::ReadWorkspaceModel).unwrap()
    else {
        unreachable!()
    };
    let revision = current
        .views
        .iter()
        .find(|view| view.scope == scope)
        .unwrap()
        .revision;
    request_as(
        &host,
        PERSON,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: revision,
                operation: uuid::Uuid::new_v4(),
                change: crate::workspace_model::views::Change::Remove { id: own.id },
            },
        },
    )
    .unwrap();
    assert_eq!(
        control_of(&host, popup.browser),
        Some(BrowserControl::Ended)
    );
    assert!(list_as(&host, AGENT).is_empty());
    // The person closes any agent's pane, and a close the agent retries
    // says so rather than reporting the pane closed.
    let closed = close_as(&host, PERSON, popup.browser).unwrap();
    assert_eq!(close_as(&host, PERSON, popup.browser).unwrap(), closed);
    let message = refusal(
        close_as(&host, AGENT, popup.browser),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(
        message.starts_with(crate::browser_agent::refusals::CLOSED_BY_PERSON),
        "{message}"
    );
    assert!(model(&host).browser_agents.is_empty());
    assert!(list_as(&host, PERSON).is_empty());
}

#[test]
fn a_parent_controls_its_delegates_panes_and_a_closed_agents_panes_become_the_persons() {
    if isolated("host::agent_execution::tests::browser_panes::a_parent_controls_its_delegates_panes_and_a_closed_agents_panes_become_the_persons").is_some() {
        return;
    }
    let (host, request, _) = fixture();
    let start = |authority: &Authority, key: &str, mode: &str| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some(mode.into());
        request.idempotency_key = key.into();
        let accepted = submit(&host, authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
    };
    let parent = start(&Authority::default(), "parent", "bypassPermissions");
    let parent_session = parent.session.as_ref().unwrap().id();
    let parents = agent_authority(&host, parent.id);
    let child = start(&parents, "child", "bypassPermissions");
    // One whose approvals are limited.
    let limited = start(&Authority::default(), "limited", "default");
    let child_session = child.session.as_ref().unwrap().id();
    assert_eq!(
        child.origin,
        Origin::Child {
            parent: Lineage(parent_session)
        }
    );

    host.lock().unwrap().register_client(PERSON);
    const PARENT: u64 = 2;
    const CHILD: u64 = 3;
    const LIMITED: u64 = 4;
    authenticate(&host, PARENT, parent_session);
    authenticate(&host, CHILD, child_session);
    authenticate(&host, LIMITED, limited.session.as_ref().unwrap().id());
    let chat = |agent: &crate::agent_execution::Agent, title: &str| {
        let HostedSession::Chat(session) = agent.session.as_ref().unwrap() else {
            unreachable!()
        };
        pane(title, CardKind::Chat(session.clone()))
    };
    let scope = Scope::Channel(parent.channel().unwrap());
    let (parents_pane, childs_pane) = (chat(&parent, "Lead"), chat(&child, "Helper"));
    let limiteds_pane = chat(&limited, "Limited");
    request_as(
        &host,
        PERSON,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![
                    parents_pane.clone(),
                    childs_pane.clone(),
                    limiteds_pane.clone(),
                ],
                closed: vec![],
            },
        },
    )
    .unwrap();

    let parents_page = open_as(&host, PARENT, "https://example.com/").unwrap();
    let childs_page = open_as(&host, CHILD, "https://example.org/").unwrap();
    assert_eq!(childs_page.lineage, Lineage(child_session));
    assert_eq!(
        strip(&host, &scope),
        vec![
            parents_pane.id,
            parents_page.pane,
            childs_pane.id,
            childs_page.pane,
            limiteds_pane.id
        ]
    );

    // The parent controls its delegate's pane; the delegate never its
    // parent's. Limited approvals close no other session's, nor one of
    // their own that the person took over.
    assert_eq!(
        list_as(&host, PARENT),
        vec![parents_page.browser, childs_page.browser]
    );
    assert_eq!(list_as(&host, CHILD), vec![childs_page.browser]);
    let message = refusal(
        close_as(&host, LIMITED, parents_page.browser),
        ProtocolErrorCode::PermissionDenied,
    );
    assert!(message.contains("belongs to another session"), "{message}");
    let limiteds_page = open_as(&host, LIMITED, "https://example.net/").unwrap();
    control_as(&host, PERSON, limiteds_page.browser, BrowserControl::Person).unwrap();
    let message = refusal(
        close_as(&host, LIMITED, limiteds_page.browser),
        ProtocolErrorCode::PermissionDenied,
    );
    assert!(message.contains("The person took over"), "{message}");

    // Closing the delegate ends its pane: it stays open and the person's,
    // and no one hands it back to an agent.
    assert!(close(&host, &parents, child.id).unwrap().closed);
    assert_eq!(
        control_of(&host, childs_page.browser),
        Some(BrowserControl::Ended)
    );
    assert!(strip(&host, &scope).contains(&childs_page.pane));
    assert_eq!(list_as(&host, PARENT), vec![parents_page.browser]);
    let message = refusal(
        control_as(&host, PERSON, childs_page.browser, BrowserControl::Agent),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.contains("yours for good"), "{message}");
    assert_eq!(
        control_of(&host, childs_page.browser),
        Some(BrowserControl::Ended)
    );
    // A popup from it opens no pane; the window blocks it.
    let error = browser_as(
        &host,
        PERSON,
        Request::Popup {
            opener: childs_page.browser,
            url: "https://example.org/login".parse().unwrap(),
            operation: uuid::Uuid::new_v4(),
        },
    )
    .unwrap_err();
    assert!(error.message.contains("is no agent's"), "{}", error.message);
    // An agent with Full approvals still closes it, as the person may.
    close_as(&host, PARENT, childs_page.browser).unwrap();
    assert_eq!(control_of(&host, childs_page.browser), None);
}

/// Inserts a page at the end of `scope`, as a window's edit would.
fn crowd(host: &SharedHost, scope: &Scope) {
    let expected_revision = model(host)
        .views
        .into_iter()
        .find(|view| &view.scope == scope)
        .map_or(0, |view| view.revision);
    let url: url::Url = "https://example.net/".parse().unwrap();
    let page = pane(
        "example.net",
        CardKind::Browser(crate::model::BrowserSession {
            id: BrowserId::new(),
            history: vec![url.clone()],
            current_url: url,
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
        }),
    );
    request_as(
        host,
        PERSON,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision,
                operation: uuid::Uuid::new_v4(),
                change: crate::workspace_model::views::Change::Insert {
                    pane: page,
                    before: None,
                },
            },
        },
    )
    .unwrap();
}

/// An agent controls the panes of the terminals it started, as it controls
/// those terminals, but not those of the terminals they started. Its opens
/// read left to right, survive a window's edit arriving meanwhile, and stop
/// at the limit, which says who can free a pane.
#[test]
fn an_agent_controls_the_panes_of_the_terminals_it_started_within_the_limits() {
    if isolated("host::agent_execution::tests::browser_panes::an_agent_controls_the_panes_of_the_terminals_it_started_within_the_limits").is_some() {
        return;
    }
    use crate::browser_agent::{MAX_BROWSERS_PER_LINEAGE, MAX_URL_LENGTH, refusals};
    use std::{cell::Cell, rc::Rc};
    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let project = root.join("project");
    // A provider running with Full permission.
    let full = || {
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: root.join("bin/claude").to_string_lossy().into_owned(),
            arguments: vec!["--dangerously-skip-permissions".into()],
            working_directory: project.clone(),
            environment: Default::default(),
        };
        TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        }
    };
    const AGENT: u64 = 2;
    const STARTED: u64 = 3;
    const GRANDCHILD: u64 = 4;
    host.lock().unwrap().register_client(PERSON);
    let spawn_as = |client: u64| match request_as(
        &host,
        client,
        ClientRequest::Spawn {
            session: full(),
            options: TerminalSpawnOptions::default(),
        },
    )
    .unwrap()
    {
        ServerResponse::Spawned { terminal } => terminal.session,
        response => panic!("unexpected spawn reply {response:?}"),
    };
    let agent = spawn_as(PERSON);
    authenticate(&host, AGENT, agent.id);
    // The agent starts a terminal, which starts one of its own.
    let started = spawn_as(AGENT);
    authenticate(&host, STARTED, started.id);
    let grandchild = spawn_as(STARTED);
    authenticate(&host, GRANDCHILD, grandchild.id);

    let home = ChannelId::new();
    request_as(
        &host,
        PERSON,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::CreateChannel {
                id: home,
                repository: project.clone(),
                title: "Home".into(),
                title_source: Default::default(),
                checkout: None,
            },
        },
    )
    .unwrap();
    let scope = Scope::Channel(home);
    let own = pane("Scout", CardKind::Terminal(agent.clone()));
    let starteds = pane("Helper", CardKind::Terminal(started.clone()));
    let grandchilds = pane("Grandchild", CardKind::Terminal(grandchild.clone()));
    request_as(
        &host,
        PERSON,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![own.clone(), starteds.clone(), grandchilds.clone()],
                closed: vec![],
            },
        },
    )
    .unwrap();

    let first = open_as(&host, AGENT, "https://example.com/1").unwrap();
    let second = open_as(&host, AGENT, "https://example.com/2").unwrap();
    let helpers = open_as(&host, STARTED, "https://example.com/helper").unwrap();
    let grandchilds_page = open_as(&host, GRANDCHILD, "https://example.com/grand").unwrap();
    assert_eq!(
        strip(&host, &scope),
        vec![
            own.id,
            first.pane,
            second.pane,
            starteds.id,
            helpers.pane,
            grandchilds.id,
            grandchilds_page.pane
        ]
    );
    // The agent controls its terminal's pane, as it controls the terminal;
    // neither controls the grandchild's, nor the terminal its parent's.
    assert_eq!(
        list_as(&host, AGENT),
        vec![first.browser, second.browser, helpers.browser]
    );
    assert_eq!(
        list_as(&host, STARTED),
        vec![helpers.browser, grandchilds_page.browser]
    );
    assert_eq!(list_as(&host, GRANDCHILD), vec![grandchilds_page.browser]);
    assert_eq!(
        close_as(&host, AGENT, helpers.browser).unwrap().pane,
        helpers.pane
    );
    // A retry of that close reports it to its own lineage too.
    assert_eq!(
        close_as(&host, STARTED, helpers.browser).unwrap().pane,
        helpers.pane
    );

    // A window's edit between the read and the edit is read again, for an
    // open and for a close alike.
    let edits = Rc::new(Cell::new(0));
    let (counted, shared, crowded) = (edits.clone(), host.clone(), scope.clone());
    crate::host::workspace::before_browser_edit(Some(Box::new(move || {
        if counted.replace(counted.get() + 1) == 0 {
            crowd(&shared, &crowded);
        }
    })));
    let third = open_as(&host, AGENT, "https://example.com/3").unwrap();
    assert_eq!(edits.get(), 2, "the conflict was retried once");
    assert_eq!(strip(&host, &scope)[3], third.pane);
    edits.set(0);
    close_as(&host, AGENT, third.browser).unwrap();
    assert_eq!(edits.get(), 2, "the conflict was retried once");
    assert!(!strip(&host, &scope).contains(&third.pane));
    // One that keeps conflicting fails and leaves nothing behind.
    let shared = host.clone();
    let crowded = scope.clone();
    crate::host::workspace::before_browser_edit(Some(Box::new(move || {
        crowd(&shared, &crowded);
    })));
    let error = open_as(&host, AGENT, "https://example.com/busy").unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::ViewConflict, "{error:?}");
    let error = close_as(&host, AGENT, second.browser).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::ViewConflict, "{error:?}");
    crate::host::workspace::before_browser_edit(None);
    assert_eq!(list_as(&host, AGENT), vec![first.browser, second.browser]);

    // A URL past the limit opens nothing.
    let long = format!("data:text/html,{}", "a".repeat(MAX_URL_LENGTH));
    let message = refusal(
        open_as(&host, AGENT, &long),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.contains("at most 8192 bytes"), "{message}");

    // The limit, through the daemon, names who can free a pane.
    let mut opened = vec![first.browser, second.browser];
    while opened.len() < MAX_BROWSERS_PER_LINEAGE {
        opened.push(
            open_as(&host, AGENT, "https://example.com/more")
                .unwrap()
                .browser,
        );
    }
    let message = refusal(
        open_as(&host, AGENT, "https://example.com/over"),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.starts_with(refusals::LIMIT), "{message}");
    assert!(message.ends_with("first"), "{message}");
    control_as(&host, PERSON, opened[0], BrowserControl::Person).unwrap();
    let message = refusal(
        open_as(&host, AGENT, "https://example.com/over"),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(
        message.ends_with("or ask the person to close one of the 1 they took over"),
        "{message}"
    );
    // The person's close frees one.
    close_as(&host, PERSON, opened[0]).unwrap();
    open_as(&host, AGENT, "https://example.com/freed").unwrap();

    // A session whose pane is in a worktree's old strip has no channel to
    // open beside.
    let checkout = Scope::Worktree {
        repository: project.clone(),
        path: project.clone(),
    };
    let elsewhere = spawn_as(PERSON);
    const ELSEWHERE: u64 = 5;
    authenticate(&host, ELSEWHERE, elsewhere.id);
    request_as(
        &host,
        PERSON,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::SeedView {
                scope: checkout.clone(),
                panes: vec![pane("Checkout", CardKind::Terminal(elsewhere))],
                closed: vec![],
            },
        },
    )
    .unwrap();
    let message = refusal(
        open_as(&host, ELSEWHERE, "https://example.com/"),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.starts_with(refusals::NO_SESSION_PANE), "{message}");
    assert_eq!(strip(&host, &checkout).len(), 1);
}

/// A terminal relaunched after it exited keeps its lineage's panes: the
/// window shows the relaunch in the session's pane before it starts, then
/// starts it, and the relaunch controls them as the session did.
#[test]
fn a_relaunched_terminal_keeps_its_browser_panes() {
    if isolated("host::agent_execution::tests::browser_panes::a_relaunched_terminal_keeps_its_browser_panes").is_some() {
        return;
    }
    use crate::workspace_model::views::Change;
    use std::time::{Duration, Instant};
    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: root.join("bin/claude").to_string_lossy().into_owned(),
        arguments: vec!["--dangerously-skip-permissions".into()],
        working_directory: root.join("project"),
        environment: Default::default(),
    };
    let session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: recipe.clone(),
            last_exit: None,
        },
    };
    const AGENT: u64 = 2;
    const RELAUNCHED: u64 = 3;
    host.lock().unwrap().register_client(PERSON);
    let spawn = |session: TerminalSession| {
        request_as(
            &host,
            PERSON,
            ClientRequest::Spawn {
                session,
                options: TerminalSpawnOptions::default(),
            },
        )
        .unwrap()
    };
    spawn(session.clone());
    authenticate(&host, AGENT, session.id);
    let home = ChannelId::new();
    request_as(
        &host,
        PERSON,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::CreateChannel {
                id: home,
                repository: root.join("project"),
                title: "Home".into(),
                title_source: Default::default(),
                checkout: None,
            },
        },
    )
    .unwrap();
    let scope = Scope::Channel(home);
    let own = pane("Scout", CardKind::Terminal(session.clone()));
    request_as(
        &host,
        PERSON,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![own.clone()],
                closed: vec![],
            },
        },
    )
    .unwrap();
    let page = open_as(&host, AGENT, "https://example.com/").unwrap();

    // The session exits; its pane still shows it.
    request_as(
        &host,
        PERSON,
        ClientRequest::ShutdownTerminal {
            terminal_id: session.id,
        },
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while host.lock().unwrap().any_live(&[session.id]) {
        assert!(Instant::now() < deadline, "the session never exited");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(control_of(&host, page.browser), Some(BrowserControl::Agent));

    // The window shows the relaunch first, as its Relaunch does, then
    // starts it.
    let relaunched = TerminalSession {
        recovery_origin: Some(session.id),
        predecessor: Some(session.id),
        id: TerminalId::new(),
        ..session.clone()
    };
    let shown = model(&host)
        .views
        .into_iter()
        .find(|view| view.scope == scope)
        .unwrap();
    let before = shown.panes[0].clone();
    let mut after = before.clone();
    after.kind = CardKind::Terminal(relaunched.clone());
    request_as(
        &host,
        PERSON,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: shown.revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update {
                    before,
                    pane: after,
                },
            },
        },
    )
    .unwrap();
    assert_eq!(control_of(&host, page.browser), Some(BrowserControl::Agent));
    spawn(relaunched.clone());
    assert_eq!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .session_lineage(relaunched.id)
            .unwrap(),
        Some(Lineage(session.id))
    );
    assert_eq!(control_of(&host, page.browser), Some(BrowserControl::Agent));
    authenticate(&host, RELAUNCHED, relaunched.id);
    assert_eq!(list_as(&host, RELAUNCHED), vec![page.browser]);
    close_as(&host, RELAUNCHED, page.browser).unwrap();
}
