//! An agent session opens browser panes beside its own and controls only
//! those, and its delegates', until the person takes one over or the agent
//! closes.
use super::*;
use crate::{
    agent_execution::{Lineage, mailbox::Inbox},
    browser_agent::{BrowserControl, BrowserPane, Reply as Browser, Request},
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
    // Two sessions running with Full permission, and a plain shell, whose
    // approvals are limited.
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

    // Only web pages and the blank page.
    let message = refusal(
        open_as(&host, AGENT, "file:///etc/passwd"),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.contains("not file: URLs"), "{message}");
    // Not by a session whose approvals are limited, nor by the person.
    let message = refusal(
        open_as(&host, LIMITED, "https://example.com/"),
        ProtocolErrorCode::PermissionDenied,
    );
    assert!(message.contains("approvals are limited"), "{message}");
    let message = refusal(
        open_as(&host, PERSON, "https://example.com/"),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(
        message.contains("People open pages from the app"),
        "{message}"
    );

    // Another lineage neither lists nor closes it.
    assert!(list_as(&host, OTHER).is_empty());
    assert!(list_as(&host, LIMITED).is_empty());
    let message = refusal(
        close_as(&host, OTHER, opened.browser),
        ProtocolErrorCode::PermissionDenied,
    );
    assert!(message.contains("belongs to another session"), "{message}");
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

    // The person takes the first over: the agent is told, still lists it,
    // and can't close it until it is returned.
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
    assert!(
        notices.iter().any(|notice| notice.body
            == format!(
                "The person took over browser pane {} (https://example.com/docs). Leave it alone until they return it.",
                opened.browser
            )),
        "{notices:?}"
    );
    assert_eq!(list_as(&host, AGENT), vec![opened.browser, popup.browser]);
    let message = refusal(
        close_as(&host, AGENT, opened.browser),
        ProtocolErrorCode::PermissionDenied,
    );
    assert!(message.contains("The person took over"), "{message}");
    let message = refusal(
        control_as(&host, PERSON, opened.browser, BrowserControl::Ended),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(
        message.contains("ends when the session that opened it closes"),
        "{message}"
    );
    control_as(&host, PERSON, opened.browser, BrowserControl::Agent).unwrap();

    // Returned, the agent closes it, and its record goes with the pane.
    let closed = close_as(&host, AGENT, opened.browser).unwrap();
    assert_eq!(closed.pane, opened.pane);
    // A retry reports the same pane, to that session only.
    assert_eq!(close_as(&host, AGENT, opened.browser).unwrap(), closed);
    let message = refusal(
        close_as(&host, OTHER, opened.browser),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(
        message.contains("it closed, or no agent opened it"),
        "{message}"
    );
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
    assert_eq!(strip(&host, &Scope::Channel(elsewhere)), vec![popup.pane]);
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
    // The person closes any agent's pane.
    close_as(&host, PERSON, popup.browser).unwrap();
    assert!(model(&host).browser_agents.is_empty());
    assert!(list_as(&host, PERSON).is_empty());
}

#[test]
fn a_parent_controls_its_delegates_panes_and_a_closed_agents_panes_become_the_persons() {
    if isolated("host::agent_execution::tests::browser_panes::a_parent_controls_its_delegates_panes_and_a_closed_agents_panes_become_the_persons").is_some() {
        return;
    }
    let (host, request, _) = fixture();
    let start = |authority: &Authority, key: &str| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some("bypassPermissions".into());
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
    let parent = start(&Authority::default(), "parent");
    let parent_session = parent.session.as_ref().unwrap().id();
    let parents = agent_authority(&host, parent.id);
    let child = start(&parents, "child");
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
    authenticate(&host, PARENT, parent_session);
    authenticate(&host, CHILD, child_session);
    let chat = |agent: &crate::agent_execution::Agent, title: &str| {
        let HostedSession::Chat(session) = agent.session.as_ref().unwrap() else {
            unreachable!()
        };
        pane(title, CardKind::Chat(session.clone()))
    };
    let scope = Scope::Channel(parent.channel().unwrap());
    let (parents_pane, childs_pane) = (chat(&parent, "Lead"), chat(&child, "Helper"));
    request_as(
        &host,
        PERSON,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![parents_pane.clone(), childs_pane.clone()],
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
            childs_page.pane
        ]
    );

    // The parent controls its delegate's pane; the delegate never its
    // parent's.
    assert_eq!(
        list_as(&host, PARENT),
        vec![parents_page.browser, childs_page.browser]
    );
    assert_eq!(list_as(&host, CHILD), vec![childs_page.browser]);
    let message = refusal(
        close_as(&host, CHILD, parents_page.browser),
        ProtocolErrorCode::PermissionDenied,
    );
    assert!(message.contains("belongs to another session"), "{message}");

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
    // A popup from it opens as an ordinary page instead.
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
    // The person still closes it.
    close_as(&host, PERSON, childs_page.browser).unwrap();
    assert_eq!(control_of(&host, childs_page.browser), None);
}
