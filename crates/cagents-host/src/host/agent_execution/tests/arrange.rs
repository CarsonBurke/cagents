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
