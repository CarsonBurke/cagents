//! An agent names panes and channels under the person's names: its name
//! shows only while the person has given none, and never changes theirs.
use super::*;
use crate::{
    host::client::process_request,
    model::{
        BrowserId, BrowserRestoreFidelity, BrowserSession, CardId, CardKind, ChannelId,
        ChannelTitleSource, LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession,
    },
    terminal_ipc::{
        ProtocolError, ProtocolErrorCode, TerminalSpawnOptions, named::RemoveAgentName,
    },
    workspace_model::{
        ModelChannel, RenameTarget, Renamed, WorkspaceModel,
        views::{Change, Pane, Scope},
    },
};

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

#[test]
fn agents_name_panes_and_channels_beneath_the_persons_names() {
    if isolated("host::agent_execution::tests::pane_names::agents_name_panes_and_channels_beneath_the_persons_names").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let project = root.join("project");
    let terminal = |program, arguments| {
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
    const USER: u64 = 1;
    const AGENT: u64 = 2;
    const PEER: u64 = 3;
    for client in [USER, AGENT, PEER] {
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
    let edit_as = |client: u64, edit: ModelEdit| {
        request_as(client, ClientRequest::EditWorkspaceModel { edit })
    };
    let model = || -> WorkspaceModel {
        match request_as(USER, ClientRequest::ReadWorkspaceModel).unwrap() {
            ServerResponse::WorkspaceModel { model } => model,
            response => panic!("unexpected read reply {response:?}"),
        }
    };
    let saved = |id: CardId| -> Pane {
        model()
            .views
            .into_iter()
            .flat_map(|view| view.panes)
            .find(|pane| pane.id == id)
            .unwrap()
    };
    let channel = |id: ChannelId| -> ModelChannel { model().channel(id).unwrap().clone() };
    let rename_as = |client: u64, target: RenameTarget, name: &str| {
        request_as(
            client,
            ClientRequest::Rename {
                target,
                name: name.into(),
            },
        )
        .map(|response| match response {
            ServerResponse::Renamed(renamed) => renamed,
            response => panic!("unexpected rename reply {response:?}"),
        })
    };
    let refused = |result: Result<Renamed, ProtocolError>| {
        let error = result.unwrap_err();
        assert_eq!(
            error.code,
            ProtocolErrorCode::PermissionDenied,
            "{}",
            error.message
        );
        error.message
    };

    // An agent with Full approvals, and a shell whose approvals are limited.
    let agent = spawn_as(
        USER,
        terminal(
            root.join("bin/claude").to_string_lossy().into_owned(),
            vec!["--dangerously-skip-permissions".into()],
        ),
    );
    let peer = spawn_as(
        USER,
        terminal("/bin/sh".into(), vec!["-c".into(), "cat".into()]),
    );
    authenticate(AGENT, agent.id);
    authenticate(PEER, peer.id);
    let (home, other) = (ChannelId::new(), ChannelId::new());
    for (id, title) in [(home, ""), (other, "Other")] {
        edit_as(
            USER,
            ModelEdit::CreateChannel {
                id,
                repository: project.clone(),
                title: title.into(),
                title_source: ChannelTitleSource::Prompt,
                checkout: None,
            },
        )
        .unwrap();
    }
    let own = pane(CardKind::Terminal(agent.clone()));
    let peers = pane(CardKind::Terminal(peer.clone()));
    let url = url::Url::parse("https://example.com/").unwrap();
    let page = pane(CardKind::Browser(BrowserSession {
        id: BrowserId::new(),
        current_url: url.clone(),
        history: vec![url],
        history_index: 0,
        scroll_x: 0.0,
        scroll_y: 0.0,
        fidelity: BrowserRestoreFidelity::UrlOnly,
    }));
    edit_as(
        USER,
        ModelEdit::SeedView {
            scope: Scope::Channel(home),
            panes: vec![own.clone(), peers.clone(), page.clone()],
            closed: vec![],
        },
    )
    .unwrap();

    // An agent names its own pane as itself.
    let named = rename_as(AGENT, RenameTarget::Pane(None), "  Lead\nreview ").unwrap();
    assert!(named.by_agent);
    let shown = named.pane.unwrap();
    assert_eq!(shown.id, own.id);
    assert_eq!(shown.agent_title.as_deref(), Some("Lead review"));
    assert_eq!(shown.user_title, None);
    assert_eq!(saved(own.id).agent_title.as_deref(), Some("Lead review"));

    // The person's name ranks above it, and the agent's later name stays
    // beneath the person's rather than replacing it.
    let named = rename_as(USER, RenameTarget::Pane(Some(own.id)), "Mine").unwrap();
    assert!(!named.by_agent);
    rename_as(AGENT, RenameTarget::Pane(None), "Lead again").unwrap();
    let current = saved(own.id);
    assert_eq!(current.user_title.as_deref(), Some("Mine"));
    assert_eq!(current.agent_title.as_deref(), Some("Lead again"));

    // No edit of its own changes the person's name, whatever its approvals.
    let mut renamed = current.clone();
    renamed.user_title = Some("Taken".into());
    let revision = |scope: &Scope| {
        model()
            .views
            .iter()
            .find(|view| &view.scope == scope)
            .unwrap()
            .revision
    };
    let error = edit_as(
        AGENT,
        ModelEdit::ChangeView {
            scope: Scope::Channel(home),
            expected_revision: revision(&Scope::Channel(home)),
            operation: uuid::Uuid::new_v4(),
            change: Change::Update {
                before: current.clone(),
                pane: renamed,
            },
        },
    )
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert!(
        error.message.contains("Only the person"),
        "{}",
        error.message
    );
    assert_eq!(saved(own.id).user_title.as_deref(), Some("Mine"));

    // A window that publishes a pane as it last heard it, before the
    // agent's latest name, keeps that name.
    let mut stale = current.clone();
    stale.agent_title = Some("Lead review".into());
    let mut widened = stale.clone();
    widened.width_fraction = 0.7;
    edit_as(
        USER,
        ModelEdit::ChangeView {
            scope: Scope::Channel(home),
            expected_revision: revision(&Scope::Channel(home)),
            operation: uuid::Uuid::new_v4(),
            change: Change::Update {
                before: stale,
                pane: widened,
            },
        },
    )
    .unwrap();
    let current = saved(own.id);
    assert_eq!(current.width_fraction, 0.7);
    assert_eq!(current.agent_title.as_deref(), Some("Lead again"));

    // Clearing gives each caller's own name back.
    rename_as(USER, RenameTarget::Pane(Some(own.id)), "").unwrap();
    assert_eq!(saved(own.id).user_title, None);
    assert_eq!(saved(own.id).agent_title.as_deref(), Some("Lead again"));
    rename_as(AGENT, RenameTarget::Pane(None), " ").unwrap();
    assert_eq!(saved(own.id).agent_title, None);

    // Limited approvals name only the panes of sessions it controls.
    rename_as(PEER, RenameTarget::Pane(None), "Worker").unwrap();
    assert_eq!(saved(peers.id).agent_title.as_deref(), Some("Worker"));
    let message = refused(rename_as(PEER, RenameTarget::Pane(Some(own.id)), "Taken"));
    assert!(message.contains("can't rename it"), "{message}");
    assert_eq!(saved(own.id).agent_title, None);
    // Full approvals name another session's pane.
    rename_as(AGENT, RenameTarget::Pane(Some(peers.id)), "Worker one").unwrap();
    assert_eq!(saved(peers.id).agent_title.as_deref(), Some("Worker one"));
    // But not a browser pane it didn't open, whose own rules govern it.
    let message = refused(rename_as(AGENT, RenameTarget::Pane(Some(page.id)), "Docs"));
    assert!(
        message.contains("browser pane") && message.contains("rename"),
        "{message}"
    );
    assert_eq!(saved(page.id).agent_title, None);
    // Nor through a raw edit of the workspace.
    let mut docs = saved(page.id);
    docs.agent_title = Some("Docs".into());
    let error = edit_as(
        AGENT,
        ModelEdit::ChangeView {
            scope: Scope::Channel(home),
            expected_revision: revision(&Scope::Channel(home)),
            operation: uuid::Uuid::new_v4(),
            change: Change::Update {
                before: saved(page.id),
                pane: docs,
            },
        },
    )
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert!(
        error.message.contains("browser pane") && error.message.contains("rename"),
        "{}",
        error.message
    );
    assert_eq!(saved(page.id).agent_title, None);
    // A name with nothing that shows is refused, not taken as a clear.
    rename_as(AGENT, RenameTarget::Pane(None), "Lead").unwrap();
    for target in [RenameTarget::Pane(None), RenameTarget::Channel(None)] {
        let error = rename_as(AGENT, target, "\u{200e}\u{7}").unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
        assert!(error.message.contains("--clear"), "{}", error.message);
    }
    assert_eq!(saved(own.id).agent_title.as_deref(), Some("Lead"));
    rename_as(AGENT, RenameTarget::Pane(None), "").unwrap();
    // The person's connection names a pane only by its ID.
    let error = rename_as(USER, RenameTarget::Pane(None), "Mine").unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
    let error = rename_as(USER, RenameTarget::Channel(None), "Mine").unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
    assert!(error.message.contains("--channel"), "{}", error.message);

    // An agent names the channel its pane is in, as itself.
    let unnamed = channel(home);
    let named = rename_as(AGENT, RenameTarget::Channel(None), "Release").unwrap();
    let named = named.channel.unwrap();
    assert_eq!(named.id, home);
    assert_eq!(named.title, "Release");
    assert_eq!(named.title_source, ChannelTitleSource::Agent);
    assert_eq!(named.agent_title.as_deref(), Some("Release"));
    // Clearing it gives the channel back the name it had.
    rename_as(AGENT, RenameTarget::Channel(None), "").unwrap();
    let current = channel(home);
    assert_eq!(current.agent_title, None);
    assert_eq!(
        (current.title, current.title_source),
        (unnamed.title.clone(), unnamed.title_source)
    );
    rename_as(AGENT, RenameTarget::Channel(None), "Release").unwrap();
    // The person's name hides it, and clearing that shows it again.
    rename_as(USER, RenameTarget::Channel(Some(home)), "Shipping").unwrap();
    let current = channel(home);
    assert_eq!(current.title, "Shipping");
    assert_eq!(current.title_source, ChannelTitleSource::Manual);
    rename_as(AGENT, RenameTarget::Channel(None), "Release two").unwrap();
    assert_eq!(channel(home).title, "Shipping");
    let error = edit_as(
        AGENT,
        ModelEdit::RetitleChannel {
            id: home,
            title: "Taken".into(),
        },
    )
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    rename_as(USER, RenameTarget::Channel(Some(home)), "").unwrap();
    let current = channel(home);
    assert_eq!(current.title, "Release two");
    assert_eq!(current.title_source, ChannelTitleSource::Agent);
    // Clearing it then leaves what the person's clearing left.
    rename_as(AGENT, RenameTarget::Channel(None), "").unwrap();
    let current = channel(home);
    assert_eq!(current.agent_title, None);
    assert_eq!(current.title, "");
    assert_ne!(current.title_source, ChannelTitleSource::Agent);

    // Limited approvals name only a channel showing a pane it controls.
    rename_as(PEER, RenameTarget::Channel(Some(home)), "Workers").unwrap();
    assert_eq!(channel(home).title, "Workers");
    let message = refused(rename_as(PEER, RenameTarget::Channel(Some(other)), "Taken"));
    assert!(message.contains("can't rename it"), "{message}");
    assert_eq!(channel(other).agent_title, None);

    // The person removes the name an agent gave, once its session no longer
    // has to; an agent can't remove one for them.
    let remove_as = |client: u64, target: RemoveAgentName| {
        crate::host::workspace::remove_agent_name(&host, client, target)
    };
    rename_as(AGENT, RenameTarget::Pane(None), "Lead").unwrap();
    let error = remove_as(AGENT, RemoveAgentName::Pane(own.id)).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert_eq!(saved(own.id).agent_title.as_deref(), Some("Lead"));
    let removed = remove_as(USER, RemoveAgentName::Pane(own.id)).unwrap();
    assert!(removed.removed);
    assert_eq!(removed.person, None);
    assert_eq!(saved(own.id).agent_title, None);
    assert!(
        !remove_as(USER, RemoveAgentName::Pane(own.id))
            .unwrap()
            .removed
    );
    // Under the person's own name, which stays.
    rename_as(USER, RenameTarget::Pane(Some(own.id)), "Mine").unwrap();
    rename_as(AGENT, RenameTarget::Pane(None), "Lead again").unwrap();
    let removed = remove_as(USER, RemoveAgentName::Pane(own.id)).unwrap();
    assert!(removed.removed);
    assert_eq!(removed.person.as_deref(), Some("Mine"));
    let current = saved(own.id);
    assert_eq!(
        (current.user_title.as_deref(), current.agent_title),
        (Some("Mine"), None)
    );
    // An agent may name it again afterwards.
    rename_as(AGENT, RenameTarget::Pane(None), "Lead later").unwrap();
    assert_eq!(saved(own.id).agent_title.as_deref(), Some("Lead later"));
    // A channel's goes back to the name it had without one.
    assert_eq!(channel(home).agent_title.as_deref(), Some("Workers"));
    let removed = remove_as(USER, RemoveAgentName::Channel(home)).unwrap();
    assert!(removed.removed);
    assert_eq!(removed.person, None);
    let current = channel(home);
    assert_eq!(current.agent_title, None);
    assert_ne!(current.title_source, ChannelTitleSource::Agent);
}
