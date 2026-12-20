//! An agent arranges the panes, channels and projects it could rename, as a
//! window's drag would: a pane's place and width in its strip, a channel's
//! place in its project's sidebar list, and with Full approvals a project's
//! place among the projects.
use super::*;
use crate::{
    host::client::process_request,
    model::{
        BrowserId, BrowserRestoreFidelity, BrowserSession, CardId, CardKind, ChannelId,
        ChannelTitleSource, LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession,
    },
    terminal_ipc::{ProtocolError, ProtocolErrorCode, TerminalSpawnOptions},
    workspace_model::{
        WorkspaceModel,
        arrange::{Arranged, Arrangement, Place},
        views::{Pane, Scope},
    },
};
use std::path::PathBuf;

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
fn agents_arrange_what_they_could_rename() {
    if isolated("host::agent_execution::tests::arrange::agents_arrange_what_they_could_rename")
        .is_some()
    {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let project = root.join("project");
    let elsewhere = root.join("elsewhere");
    for directory in [&project, &elsewhere] {
        std::fs::create_dir_all(directory).unwrap();
    }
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
    const LIMITED: u64 = 3;
    for client in [USER, AGENT, LIMITED] {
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
        request_as(client, ClientRequest::EditWorkspaceModel { edit }).unwrap()
    };
    let model = || -> WorkspaceModel {
        match request_as(USER, ClientRequest::ReadWorkspaceModel).unwrap() {
            ServerResponse::WorkspaceModel { model } => model,
            response => panic!("unexpected read reply {response:?}"),
        }
    };
    let arrange_as = |client: u64, arrangement: Arrangement| {
        crate::host::workspace::arrange(&host, client, arrangement)
    };
    let refused = |result: Result<Arranged, ProtocolError>, code| {
        let error = result.unwrap_err();
        assert_eq!(error.code, code, "{}", error.message);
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
    let shell = spawn_as(
        USER,
        terminal("/bin/sh".into(), vec!["-c".into(), "cat".into()]),
    );
    authenticate(AGENT, agent.id);
    authenticate(LIMITED, shell.id);
    for (repository, name) in [(&project, "project"), (&elsewhere, "elsewhere")] {
        edit_as(
            USER,
            ModelEdit::OpenProject {
                repository: repository.clone(),
                name: name.into(),
                kind: Default::default(),
            },
        );
    }
    let key = |name: &str| -> PathBuf {
        model()
            .projects
            .iter()
            .find(|project| project.name == name)
            .unwrap()
            .repository
            .clone()
    };
    let (home, other, away) = (ChannelId::new(), ChannelId::new(), ChannelId::new());
    for (id, repository, title) in [
        (home, &project, "Home"),
        (other, &project, "Other"),
        (away, &elsewhere, "Away"),
    ] {
        edit_as(
            USER,
            ModelEdit::CreateChannel {
                id,
                repository: repository.clone(),
                title: title.into(),
                title_source: ChannelTitleSource::Manual,
                checkout: None,
            },
        );
    }
    let own = pane(CardKind::Terminal(agent.clone()));
    let limited = pane(CardKind::Terminal(shell.clone()));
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
    let stranger = pane(CardKind::Terminal(terminal("/bin/true".into(), vec![])));
    edit_as(
        USER,
        ModelEdit::SeedView {
            scope: Scope::Channel(home),
            panes: vec![own.clone(), limited.clone(), page.clone()],
            closed: vec![],
        },
    );
    edit_as(
        USER,
        ModelEdit::SeedView {
            scope: Scope::Channel(other),
            panes: vec![stranger.clone()],
            closed: vec![],
        },
    );
    let strip = || -> Vec<CardId> {
        model()
            .views
            .into_iter()
            .find(|view| view.scope == Scope::Channel(home))
            .unwrap()
            .panes
            .iter()
            .map(|pane| pane.id)
            .collect()
    };
    let width = |id: CardId| {
        model()
            .views
            .into_iter()
            .flat_map(|view| view.panes)
            .find(|pane| pane.id == id)
            .unwrap()
            .width_fraction
    };

    // An agent moves its own pane to the end, then after its neighbor, and
    // hears how the strip reads.
    let moved = arrange_as(
        AGENT,
        Arrangement::PaneOrder {
            pane: None,
            place: Place::Last,
        },
    )
    .unwrap();
    assert!(moved.changed);
    assert_eq!(strip(), [limited.id, page.id, own.id]);
    assert_eq!(moved.target, own.id.to_string());
    assert_eq!(
        moved
            .order
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>(),
        [limited.id, page.id, own.id].map(|id| id.to_string())
    );
    let again = arrange_as(
        AGENT,
        Arrangement::PaneOrder {
            pane: None,
            place: Place::Last,
        },
    )
    .unwrap();
    assert!(!again.changed);
    arrange_as(
        AGENT,
        Arrangement::PaneOrder {
            pane: None,
            place: Place::After(limited.id),
        },
    )
    .unwrap();
    assert_eq!(strip(), [limited.id, own.id, page.id]);
    // A Full agent moves another session's pane.
    arrange_as(
        AGENT,
        Arrangement::PaneOrder {
            pane: Some(limited.id),
            place: Place::Before(page.id),
        },
    )
    .unwrap();
    assert_eq!(strip(), [own.id, limited.id, page.id]);
    // But not a browser pane it didn't open.
    let message = refused(
        arrange_as(
            AGENT,
            Arrangement::PaneOrder {
                pane: Some(page.id),
                place: Place::First,
            },
        ),
        ProtocolErrorCode::PermissionDenied,
    );
    assert!(message.contains("browser pane"), "{message}");
    // A pane is placed only among the panes of its own strip, and never
    // beside itself.
    let message = refused(
        arrange_as(
            AGENT,
            Arrangement::PaneOrder {
                pane: None,
                place: Place::Before(stranger.id),
            },
        ),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.contains("channel move"), "{message}");
    refused(
        arrange_as(
            AGENT,
            Arrangement::PaneOrder {
                pane: None,
                place: Place::After(own.id),
            },
        ),
        ProtocolErrorCode::InvalidRequest,
    );
    // Limited approvals arrange only the panes of sessions it controls.
    arrange_as(
        LIMITED,
        Arrangement::PaneOrder {
            pane: None,
            place: Place::First,
        },
    )
    .unwrap();
    assert_eq!(strip(), [limited.id, own.id, page.id]);
    let message = refused(
        arrange_as(
            LIMITED,
            Arrangement::PaneOrder {
                pane: Some(own.id),
                place: Place::First,
            },
        ),
        ProtocolErrorCode::PermissionDenied,
    );
    assert!(message.contains("can't arrange it"), "{message}");
    assert_eq!(strip(), [limited.id, own.id, page.id]);
    // The person's connection names the pane it arranges.
    refused(
        arrange_as(
            USER,
            Arrangement::PaneOrder {
                pane: None,
                place: Place::First,
            },
        ),
        ProtocolErrorCode::InvalidRequest,
    );
    arrange_as(
        USER,
        Arrangement::PaneOrder {
            pane: Some(page.id),
            place: Place::First,
        },
    )
    .unwrap();
    assert_eq!(strip(), [page.id, limited.id, own.id]);

    // An agent sizes its own pane, within what a window lays out.
    let sized = arrange_as(
        AGENT,
        Arrangement::PaneWidth {
            pane: None,
            fraction: 0.75,
        },
    )
    .unwrap();
    assert!(sized.changed);
    assert_eq!(sized.width, Some(0.75));
    assert_eq!(width(own.id), 0.75);
    assert!(
        !arrange_as(
            AGENT,
            Arrangement::PaneWidth {
                pane: None,
                fraction: 0.75,
            },
        )
        .unwrap()
        .changed
    );
    for fraction in [0.05, 0.25, 1.5, f32::NAN] {
        refused(
            arrange_as(
                AGENT,
                Arrangement::PaneWidth {
                    pane: None,
                    fraction,
                },
            ),
            ProtocolErrorCode::InvalidRequest,
        );
    }
    refused(
        arrange_as(
            LIMITED,
            Arrangement::PaneWidth {
                pane: Some(own.id),
                fraction: 0.5,
            },
        ),
        ProtocolErrorCode::PermissionDenied,
    );
    assert_eq!(width(own.id), 0.75);
    // The person's later resize replaces it.
    arrange_as(
        USER,
        Arrangement::PaneWidth {
            pane: Some(own.id),
            fraction: 0.4,
        },
    )
    .unwrap();
    assert_eq!(width(own.id), 0.4);

    // Channels list newest first until someone moves one.
    let listed = || -> Vec<ChannelId> {
        model()
            .sidebar_channels(&key("project"))
            .into_iter()
            .map(|channel| channel.id)
            .collect()
    };
    assert_eq!(listed(), [other, home]);
    // An agent moves the channel its pane is in to the top.
    let moved = arrange_as(
        AGENT,
        Arrangement::ChannelOrder {
            channel: None,
            place: Place::First,
        },
    )
    .unwrap();
    assert!(moved.changed);
    assert_eq!(listed(), [home, other]);
    assert_eq!(moved.order[0].name, "Home");
    assert!(
        !arrange_as(
            AGENT,
            Arrangement::ChannelOrder {
                channel: Some(home),
                place: Place::Before(other),
            },
        )
        .unwrap()
        .changed
    );
    // Limited approvals move only a channel showing a pane it controls.
    arrange_as(
        LIMITED,
        Arrangement::ChannelOrder {
            channel: None,
            place: Place::After(other),
        },
    )
    .unwrap();
    assert_eq!(listed(), [other, home]);
    let message = refused(
        arrange_as(
            LIMITED,
            Arrangement::ChannelOrder {
                channel: Some(other),
                place: Place::Last,
            },
        ),
        ProtocolErrorCode::PermissionDenied,
    );
    assert!(message.contains("move it in the sidebar"), "{message}");
    // Full approvals move any, but only among its project's channels.
    arrange_as(
        AGENT,
        Arrangement::ChannelOrder {
            channel: Some(other),
            place: Place::Last,
        },
    )
    .unwrap();
    assert_eq!(listed(), [home, other]);
    let message = refused(
        arrange_as(
            AGENT,
            Arrangement::ChannelOrder {
                channel: Some(other),
                place: Place::Before(away),
            },
        ),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.contains("another project"), "{message}");

    // Projects move for the person and for Full approvals only.
    let projects = || -> Vec<PathBuf> {
        model()
            .projects_in_order()
            .into_iter()
            .map(|project| project.repository.clone())
            .collect()
    };
    let first = projects()[0].clone();
    let second = projects()[1].clone();
    let message = refused(
        arrange_as(
            LIMITED,
            Arrangement::ProjectOrder {
                repository: second.clone(),
                place: Place::First,
            },
        ),
        ProtocolErrorCode::PermissionDenied,
    );
    assert!(message.contains("Full approvals"), "{message}");
    let moved = arrange_as(
        AGENT,
        Arrangement::ProjectOrder {
            repository: second.clone(),
            place: Place::Before(first.clone()),
        },
    )
    .unwrap();
    assert!(moved.changed);
    assert_eq!(projects(), [second.clone(), first.clone()]);
    arrange_as(
        USER,
        Arrangement::ProjectOrder {
            repository: second.clone(),
            place: Place::After(first.clone()),
        },
    )
    .unwrap();
    assert_eq!(projects(), [first.clone(), second.clone()]);
    refused(
        arrange_as(
            USER,
            Arrangement::ProjectOrder {
                repository: root.join("closed"),
                place: Place::First,
            },
        ),
        ProtocolErrorCode::InvalidRequest,
    );
}

#[test]
fn limited_agent_arranges_and_renames_channels_it_created_even_after_its_panes_leave() {
    if isolated(
        "host::agent_execution::tests::arrange::limited_agent_arranges_and_renames_channels_it_created_even_after_its_panes_leave",
    )
    .is_some()
    {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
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
    const CREATOR: u64 = 2;
    const OTHER_LIMITED: u64 = 3;
    const FULL_AGENT: u64 = 4;
    const STARTED_CHILD: u64 = 5;
    for client in [USER, CREATOR, OTHER_LIMITED, FULL_AGENT, STARTED_CHILD] {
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
        request_as(client, ClientRequest::EditWorkspaceModel { edit }).unwrap()
    };
    let model = || -> WorkspaceModel {
        match request_as(USER, ClientRequest::ReadWorkspaceModel).unwrap() {
            ServerResponse::WorkspaceModel { model } => model,
            response => panic!("unexpected read reply {response:?}"),
        }
    };
    let arrange_as = |client: u64, arrangement: Arrangement| {
        crate::host::workspace::arrange(&host, client, arrangement)
    };
    let rename_as = |client: u64, channel: ChannelId, name: &str| {
        request_as(
            client,
            ClientRequest::Rename {
                target: crate::workspace_model::RenameTarget::Channel(Some(channel)),
                name: name.into(),
            },
        )
    };

    let creator_shell = spawn_as(
        USER,
        terminal("/bin/sh".into(), vec!["-c".into(), "cat".into()]),
    );
    let other_shell = spawn_as(
        USER,
        terminal("/bin/sh".into(), vec!["-c".into(), "cat".into()]),
    );
    let full_agent = spawn_as(
        USER,
        terminal(
            root.join("bin/claude").to_string_lossy().into_owned(),
            vec!["--dangerously-skip-permissions".into()],
        ),
    );
    let started_child = spawn_as(
        USER,
        terminal("/bin/sh".into(), vec!["-c".into(), "cat".into()]),
    );
    authenticate(CREATOR, creator_shell.id);
    authenticate(OTHER_LIMITED, other_shell.id);
    authenticate(FULL_AGENT, full_agent.id);
    authenticate(STARTED_CHILD, started_child.id);
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .own_terminal(
            crate::agent_execution::Lineage(started_child.id),
            crate::agent_execution::Lineage(creator_shell.id),
        )
        .unwrap();

    edit_as(
        USER,
        ModelEdit::OpenProject {
            repository: project.clone(),
            name: "project".into(),
            kind: Default::default(),
        },
    );
    let project_key = model()
        .projects
        .iter()
        .find(|p| p.name == "project")
        .unwrap()
        .repository
        .clone();
    let home = ChannelId::new();
    let person_channel = ChannelId::new();
    for (id, title) in [(home, "Home"), (person_channel, "Person")] {
        edit_as(
            USER,
            ModelEdit::CreateChannel {
                id,
                repository: project.clone(),
                title: title.into(),
                title_source: ChannelTitleSource::Manual,
                checkout: None,
            },
        );
    }
    let creator_pane = pane(CardKind::Terminal(creator_shell.clone()));
    let other_pane = pane(CardKind::Terminal(other_shell.clone()));
    let child_pane = pane(CardKind::Terminal(started_child.clone()));
    edit_as(
        USER,
        ModelEdit::SeedView {
            scope: Scope::Channel(home),
            panes: vec![creator_pane.clone(), child_pane.clone()],
            closed: vec![],
        },
    );
    edit_as(
        USER,
        ModelEdit::SeedView {
            scope: Scope::Channel(person_channel),
            panes: vec![other_pane.clone()],
            closed: vec![],
        },
    );

    // 1. Limited agent creates a channel via `channel move --new`, then moves
    // its pane back out so the created channel has zero panes.
    let made = match request_as(
        CREATOR,
        ClientRequest::MovePane {
            pane: None,
            destination: crate::workspace_model::PaneDestination::NewChannel {
                id: ChannelId::new(),
                title: "Scratch".into(),
            },
            operation: uuid::Uuid::new_v4(),
        },
    )
    .unwrap()
    {
        ServerResponse::PaneMoved(moved) => moved.channel.id,
        response => panic!("unexpected move reply {response:?}"),
    };
    assert_eq!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .channel_creator(made)
            .unwrap(),
        Some(crate::agent_execution::Lineage(creator_shell.id))
    );
    request_as(
        CREATOR,
        ClientRequest::MovePane {
            pane: None,
            destination: crate::workspace_model::PaneDestination::Channel(home),
            operation: uuid::Uuid::new_v4(),
        },
    )
    .unwrap();
    // Confirm the created channel now holds no pane at all.
    assert!(
        model()
            .views
            .iter()
            .find(|v| v.scope == Scope::Channel(made))
            .is_none_or(|v| v.panes.is_empty())
    );

    // Creator can STILL reorder, rename, and open files in the channel it
    // created even while it holds no panes.
    let listed = || -> Vec<ChannelId> {
        model()
            .sidebar_channels(&project_key)
            .into_iter()
            .map(|c| c.id)
            .collect()
    };
    assert_eq!(listed()[0], made);
    let moved = arrange_as(
        CREATOR,
        Arrangement::ChannelOrder {
            channel: Some(made),
            place: Place::Last,
        },
    )
    .unwrap();
    assert!(moved.changed);
    assert_eq!(*listed().last().unwrap(), made);
    rename_as(CREATOR, made, "Scratch v2").unwrap();
    let renamed = model().channel(made).unwrap().clone();
    assert_eq!(renamed.title, "Scratch v2");
    assert_eq!(renamed.agent_title.as_deref(), Some("Scratch v2"));
    let notes = project.join("notes.txt");
    std::fs::write(&notes, "hello\n").unwrap();
    request_as(
        CREATOR,
        ClientRequest::OpenFile(crate::workspace_model::FileOpen {
            path: notes.clone(),
            line: None,
            channel: Some(made),
        }),
    )
    .unwrap();
    // Another unrelated Limited agent STILL cannot open files in it.
    let err = request_as(
        OTHER_LIMITED,
        ClientRequest::OpenFile(crate::workspace_model::FileOpen {
            path: notes,
            line: None,
            channel: Some(made),
        }),
    )
    .unwrap_err();
    assert_eq!(err.code, ProtocolErrorCode::PermissionDenied);
    assert!(
        err.message.contains("can't open files in it"),
        "{}",
        err.message
    );

    // Another unrelated Limited agent STILL cannot reorder or rename it.
    let err = arrange_as(
        OTHER_LIMITED,
        Arrangement::ChannelOrder {
            channel: Some(made),
            place: Place::First,
        },
    )
    .unwrap_err();
    assert_eq!(err.code, ProtocolErrorCode::PermissionDenied);
    assert!(
        err.message.contains("move it in the sidebar"),
        "{}",
        err.message
    );
    let err = rename_as(OTHER_LIMITED, made, "Hijacked").unwrap_err();
    assert_eq!(err.code, ProtocolErrorCode::PermissionDenied);
    assert!(err.message.contains("can't rename it"), "{}", err.message);

    // A channel created by the person has no creator lineage, so CREATOR
    // still cannot reorder or rename it without a controlled pane inside.
    assert_eq!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .channel_creator(person_channel)
            .unwrap(),
        None
    );
    assert_eq!(
        arrange_as(
            CREATOR,
            Arrangement::ChannelOrder {
                channel: Some(person_channel),
                place: Place::First,
            },
        )
        .unwrap_err()
        .code,
        ProtocolErrorCode::PermissionDenied
    );

    // 2. A channel created via `CreateChannel` (as `cagents channel spawn`
    // sends) records the caller's lineage, and idempotent replay by another
    // client does not overwrite it.
    let spawned = ChannelId::new();
    edit_as(
        FULL_AGENT,
        ModelEdit::CreateChannel {
            id: spawned,
            repository: project.clone(),
            title: "Spawned".into(),
            title_source: ChannelTitleSource::Manual,
            checkout: None,
        },
    );
    assert_eq!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .channel_creator(spawned)
            .unwrap(),
        Some(crate::agent_execution::Lineage(full_agent.id))
    );
    edit_as(
        USER,
        ModelEdit::CreateChannel {
            id: spawned,
            repository: project.clone(),
            title: "Replay".into(),
            title_source: ChannelTitleSource::Manual,
            checkout: None,
        },
    );
    assert_eq!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .channel_creator(spawned)
            .unwrap(),
        Some(crate::agent_execution::Lineage(full_agent.id))
    );

    // 3. Parent lineage controls channels created by a terminal it started,
    // while the child does NOT control channels created by the parent.
    let child_made = match request_as(
        STARTED_CHILD,
        ClientRequest::MovePane {
            pane: None,
            destination: crate::workspace_model::PaneDestination::NewChannel {
                id: ChannelId::new(),
                title: "Child channel".into(),
            },
            operation: uuid::Uuid::new_v4(),
        },
    )
    .unwrap()
    {
        ServerResponse::PaneMoved(moved) => moved.channel.id,
        response => panic!("unexpected move reply {response:?}"),
    };
    request_as(
        STARTED_CHILD,
        ClientRequest::MovePane {
            pane: None,
            destination: crate::workspace_model::PaneDestination::Channel(home),
            operation: uuid::Uuid::new_v4(),
        },
    )
    .unwrap();
    // Parent (CREATOR) can reorder and rename the child's empty channel.
    arrange_as(
        CREATOR,
        Arrangement::ChannelOrder {
            channel: Some(child_made),
            place: Place::Last,
        },
    )
    .unwrap();
    rename_as(CREATOR, child_made, "Child renamed").unwrap();
    assert_eq!(
        model().channel(child_made).unwrap().agent_title.as_deref(),
        Some("Child renamed")
    );
    // Child cannot reorder the parent's empty channel `made`.
    assert_eq!(
        arrange_as(
            STARTED_CHILD,
            Arrangement::ChannelOrder {
                channel: Some(made),
                place: Place::First,
            },
        )
        .unwrap_err()
        .code,
        ProtocolErrorCode::PermissionDenied
    );

    // 4. Deleting a channel clears its creator_lineage record.
    edit_as(USER, ModelEdit::DeleteChannel { id: spawned });
    assert_eq!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .channel_creator(spawned)
            .unwrap(),
        None
    );
}

#[test]
fn arrange_retries_pane_order_and_pane_width_on_view_conflict() {
    if isolated(
        "host::agent_execution::tests::arrange::arrange_retries_pane_order_and_pane_width_on_view_conflict",
    )
    .is_some()
    {
        return;
    }

    struct ClearHook;
    impl Drop for ClearHook {
        fn drop(&mut self) {
            crate::host::workspace::before_arrange_commit(None);
        }
    }
    let _clear = ClearHook;

    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();

    const USER: u64 = 1;
    const AGENT: u64 = 2;
    for client in [USER, AGENT] {
        host.lock().unwrap().register_client(client);
    }
    let request_as = |client: u64, request: ClientRequest| {
        process_request(&host, client, request).map(|(response, _, _)| response)
    };
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: root.join("bin/claude").to_string_lossy().into_owned(),
        arguments: vec!["--dangerously-skip-permissions".into()],
        working_directory: project.clone(),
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
            recipe,
            last_exit: None,
        },
    };
    let agent = match request_as(
        USER,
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
    let authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(agent.id)
        .unwrap();
    request_as(AGENT, ClientRequest::Authenticate { authority }).unwrap();

    let edit_as = |client: u64, edit: ModelEdit| {
        request_as(client, ClientRequest::EditWorkspaceModel { edit }).unwrap()
    };
    let model = || -> WorkspaceModel {
        match request_as(USER, ClientRequest::ReadWorkspaceModel).unwrap() {
            ServerResponse::WorkspaceModel { model } => model,
            response => panic!("unexpected read reply {response:?}"),
        }
    };
    edit_as(
        USER,
        ModelEdit::OpenProject {
            repository: project.clone(),
            name: "project".into(),
            kind: Default::default(),
        },
    );
    let channel = ChannelId::new();
    edit_as(
        USER,
        ModelEdit::CreateChannel {
            id: channel,
            repository: project.clone(),
            title: "Review".into(),
            title_source: ChannelTitleSource::Manual,
            checkout: None,
        },
    );
    let scope = Scope::Channel(channel);
    let first = pane(CardKind::Terminal(agent));
    let mut second = pane(CardKind::Repository(crate::model::RepositoryView {
        project: crate::model::ProjectId::from_uuid(uuid::Uuid::nil()),
        repository: project.clone(),
        worktree: project.clone(),
        selected_file: Some(PathBuf::from("plan.md")),
        reveal: None,
    }));
    second.title = "plan.md".into();
    let mut third = pane(CardKind::Repository(crate::model::RepositoryView {
        project: crate::model::ProjectId::from_uuid(uuid::Uuid::nil()),
        repository: project.clone(),
        worktree: project.clone(),
        selected_file: Some(PathBuf::from("notes.md")),
        reveal: None,
    }));
    third.title = "notes.md".into();
    edit_as(
        USER,
        ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![first.clone(), second.clone(), third.clone()],
            closed: Vec::new(),
        },
    );

    let bump_pane_title = {
        let host = host.clone();
        let scope = scope.clone();
        let target_id = first.id;
        move |label: &str| {
            let current = match process_request(&host, USER, ClientRequest::ReadWorkspaceModel)
                .unwrap()
                .0
            {
                ServerResponse::WorkspaceModel { model } => model,
                response => panic!("unexpected read reply {response:?}"),
            };
            let view = current
                .views
                .iter()
                .find(|view| view.scope == scope)
                .unwrap();
            let before = view
                .panes
                .iter()
                .find(|pane| pane.id == target_id)
                .unwrap()
                .clone();
            let mut updated = before.clone();
            updated.user_title = Some(label.into());
            process_request(
                &host,
                USER,
                ClientRequest::EditWorkspaceModel {
                    edit: ModelEdit::ChangeView {
                        scope: scope.clone(),
                        expected_revision: view.revision,
                        operation: uuid::Uuid::new_v4(),
                        change: crate::workspace_model::views::Change::Update {
                            before,
                            pane: updated,
                        },
                    },
                },
            )
            .unwrap();
        }
    };

    // 1. PaneOrder conflicts once with a concurrent pane rename -> retries once,
    // preserves the concurrent rename, and commits the reordered strip.
    let order_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let calls = order_calls.clone();
        let bump = bump_pane_title.clone();
        crate::host::workspace::before_arrange_commit(Some(Box::new(move || {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                bump("Concurrent order rename");
            }
        })));
    }
    let arranged = crate::host::workspace::arrange(
        &host,
        AGENT,
        Arrangement::PaneOrder {
            pane: Some(third.id),
            place: Place::First,
        },
    )
    .unwrap();
    crate::host::workspace::before_arrange_commit(None);
    assert_eq!(order_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(arranged.changed);
    assert_eq!(
        arranged
            .order
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec![
            third.id.to_string(),
            first.id.to_string(),
            second.id.to_string()
        ]
    );
    let current = model();
    let view = current
        .views
        .iter()
        .find(|view| view.scope == scope)
        .unwrap();
    assert_eq!(
        view.panes
            .iter()
            .find(|pane| pane.id == first.id)
            .unwrap()
            .user_title
            .as_deref(),
        Some("Concurrent order rename"),
        "retrying PaneOrder must preserve the concurrent edit"
    );

    // 2. PaneWidth conflicts once with a concurrent pane rename -> retries once,
    // preserves the rename, and applies the requested width.
    let width_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let calls = width_calls.clone();
        let bump = bump_pane_title.clone();
        crate::host::workspace::before_arrange_commit(Some(Box::new(move || {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                bump("Concurrent width rename");
            }
        })));
    }
    let sized = crate::host::workspace::arrange(
        &host,
        AGENT,
        Arrangement::PaneWidth {
            pane: Some(first.id),
            fraction: 0.4,
        },
    )
    .unwrap();
    crate::host::workspace::before_arrange_commit(None);
    assert_eq!(width_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(sized.changed);
    assert_eq!(sized.width, Some(0.4));
    let current = model();
    let view = current
        .views
        .iter()
        .find(|view| view.scope == scope)
        .unwrap();
    let first_pane = view.panes.iter().find(|pane| pane.id == first.id).unwrap();
    assert_eq!(first_pane.width_fraction, 0.4);
    assert_eq!(
        first_pane.user_title.as_deref(),
        Some("Concurrent width rename"),
        "retrying PaneWidth must preserve the concurrent rename"
    );

    // 3. PaneWidth conflicts once with a concurrent edit that ALREADY sets the
    // requested width -> retry re-reads the view and returns changed == false.
    let noop_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let calls = noop_calls.clone();
        let host = host.clone();
        let scope = scope.clone();
        let target_id = first.id;
        crate::host::workspace::before_arrange_commit(Some(Box::new(move || {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                let current = match process_request(&host, USER, ClientRequest::ReadWorkspaceModel)
                    .unwrap()
                    .0
                {
                    ServerResponse::WorkspaceModel { model } => model,
                    response => panic!("unexpected read reply {response:?}"),
                };
                let view = current
                    .views
                    .iter()
                    .find(|view| view.scope == scope)
                    .unwrap();
                let before = view
                    .panes
                    .iter()
                    .find(|pane| pane.id == target_id)
                    .unwrap()
                    .clone();
                let mut updated = before.clone();
                updated.width_fraction = 0.6;
                process_request(
                    &host,
                    USER,
                    ClientRequest::EditWorkspaceModel {
                        edit: ModelEdit::ChangeView {
                            scope: scope.clone(),
                            expected_revision: view.revision,
                            operation: uuid::Uuid::new_v4(),
                            change: crate::workspace_model::views::Change::Update {
                                before,
                                pane: updated,
                            },
                        },
                    },
                )
                .unwrap();
            }
        })));
    }
    let already_sized = crate::host::workspace::arrange(
        &host,
        AGENT,
        Arrangement::PaneWidth {
            pane: Some(first.id),
            fraction: 0.6,
        },
    )
    .unwrap();
    crate::host::workspace::before_arrange_commit(None);
    assert_eq!(noop_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(!already_sized.changed);
    assert_eq!(already_sized.width, Some(0.6));

    // 4. Persistent ViewConflict on every attempt -> exhausts ATTEMPTS (3) and
    // returns retryable ViewConflict.
    let exhausted_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let calls = exhausted_calls.clone();
        let bump = bump_pane_title;
        crate::host::workspace::before_arrange_commit(Some(Box::new(move || {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            bump(&format!("Persistent conflict {n}"));
        })));
    }
    let error = crate::host::workspace::arrange(
        &host,
        AGENT,
        Arrangement::PaneWidth {
            pane: Some(first.id),
            fraction: 0.75,
        },
    )
    .unwrap_err();
    crate::host::workspace::before_arrange_commit(None);
    assert_eq!(exhausted_calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert_eq!(error.code, ProtocolErrorCode::ViewConflict);
    assert!(error.retryable);
    let current = model();
    let view = current
        .views
        .iter()
        .find(|view| view.scope == scope)
        .unwrap();
    let first_pane = view.panes.iter().find(|pane| pane.id == first.id).unwrap();
    assert_eq!(first_pane.width_fraction, 0.6);
    assert_eq!(
        first_pane.user_title.as_deref(),
        Some("Persistent conflict 2")
    );
}
