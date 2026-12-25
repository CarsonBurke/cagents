//! Atomic single-transaction `NewChannel` pane-move contracts and crash recovery.

use super::*;
use crate::{
    agent_execution::Lineage,
    host::model::{Pause, pause_at},
    model::{BrowserId, BrowserRestoreFidelity, BrowserSession, ChannelTitleSource},
    workspace_model::{
        PaneDestination, PaneMove,
        delta::{Mirror, ViewRevision},
    },
};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

fn browser_pane() -> Pane {
    let url = url::Url::parse("https://example.com/").unwrap();
    Pane {
        id: CardId::new(),
        title: "Browser".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: url.clone(),
            history: vec![url],
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            fidelity: BrowserRestoreFidelity::UrlOnly,
        }),
    }
}

fn edit_model(host: &SharedHost, client: ClientId, edit: ModelEdit) {
    process_request(host, client, ClientRequest::EditWorkspaceModel { edit }).unwrap();
}

fn current_model(host: &SharedHost) -> WorkspaceModel {
    snapshot(host, None).unwrap()
}

fn placed(host: &SharedHost, pane: CardId) -> Option<Scope> {
    current_model(host)
        .views
        .into_iter()
        .find(|view| view.panes.iter().any(|candidate| candidate.id == pane))
        .map(|view| view.scope)
}

fn move_pane_req(
    host: &SharedHost,
    client: ClientId,
    pane: Option<CardId>,
    destination: PaneDestination,
    operation: uuid::Uuid,
) -> Result<PaneMove, ProtocolError> {
    process_request(
        host,
        client,
        ClientRequest::MovePane {
            pane,
            destination,
            operation,
        },
    )
    .map(|(response, _, _)| match response {
        ServerResponse::PaneMoved(moved) => moved,
        response => panic!("unexpected move reply {response:?}"),
    })
}

fn move_fixture() -> (
    tempfile::TempDir,
    PathBuf,
    PathBuf,
    SharedHost,
    ChannelId,
    Pane,
) {
    let directory = crate::fixture_tempdir().unwrap();
    let db_path = directory.path().join("model.sqlite3");
    let project = directory.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("workspace-pane-move"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    });
    state.install_model(Registry::at(&db_path).unwrap());
    state.register_client(1);
    let host = Arc::new(HostLock::new(state));
    edit_model(&host, 1, open_project(&project));
    let home = ChannelId::new();
    edit_model(
        &host,
        1,
        ModelEdit::CreateChannel {
            id: home,
            repository: project.clone(),
            title: "Home".into(),
            title_source: ChannelTitleSource::Manual,
            checkout: None,
        },
    );
    let pane = browser_pane();
    edit_model(
        &host,
        1,
        ModelEdit::SeedView {
            scope: Scope::Channel(home),
            panes: vec![pane.clone()],
            closed: Vec::new(),
        },
    );
    (directory, db_path, project, host, home, pane)
}

fn reopen_host(db_path: &Path) -> SharedHost {
    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("workspace-pane-move-reopened"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("reopened"),
    });
    state.install_model(Registry::at(db_path).unwrap());
    state.register_client(1);
    Arc::new(HostLock::new(state))
}

#[test]
fn concurrent_create_channel_before_fused_move_uses_existing_channel_with_created_false() {
    let (_directory, _db_path, project, host, _home, pane) = move_fixture();

    // Transfer path: another request creates `destination` right before the fused TX.
    let destination = ChannelId::new();
    let shared = Arc::clone(&host);
    let repo = project.clone();
    let mut fired = false;
    before_transfer(Some(Box::new(move || {
        if !fired {
            fired = true;
            edit_model(
                &shared,
                1,
                ModelEdit::CreateChannel {
                    id: destination,
                    repository: repo.clone(),
                    title: "Preexisting".into(),
                    title_source: ChannelTitleSource::Manual,
                    checkout: None,
                },
            );
        }
    })));
    let moved = move_pane_req(
        &host,
        1,
        Some(pane.id),
        PaneDestination::NewChannel {
            id: destination,
            title: "Move title".into(),
        },
        uuid::Uuid::new_v4(),
    );
    before_transfer(None);
    let moved = moved.unwrap();
    assert!(!moved.created);
    assert_eq!(moved.channel.id, destination);
    assert_eq!(moved.channel.title, "Preexisting");
    assert_eq!(placed(&host, pane.id), Some(Scope::Channel(destination)));

    // Insert path: unshown live terminal into a concurrently created channel.
    let (session, _running) = terminal(&host, &project, "cat");
    let insert_target = ChannelId::new();
    let shared = Arc::clone(&host);
    let repo = project.clone();
    let mut fired = false;
    before_transfer(Some(Box::new(move || {
        if !fired {
            fired = true;
            edit_model(
                &shared,
                1,
                ModelEdit::CreateChannel {
                    id: insert_target,
                    repository: repo.clone(),
                    title: "Preexisting insert".into(),
                    title_source: ChannelTitleSource::Manual,
                    checkout: None,
                },
            );
        }
    })));
    let inserted = move_pane_req(
        &host,
        1,
        Some(CardId::from_uuid(session.id.as_uuid())),
        PaneDestination::NewChannel {
            id: insert_target,
            title: "Move insert title".into(),
        },
        uuid::Uuid::new_v4(),
    );
    before_transfer(None);
    let inserted = inserted.unwrap();
    assert!(!inserted.created);
    assert!(inserted.opened);
    assert_eq!(inserted.channel.id, insert_target);
    assert_eq!(inserted.channel.title, "Preexisting insert");
    assert_eq!(
        placed(&host, inserted.pane.id),
        Some(Scope::Channel(insert_target))
    );
}

#[test]
fn concurrent_create_and_delete_of_target_refuses_move_without_resurrecting() {
    let (_directory, _db_path, project, host, home, pane) = move_fixture();

    // Transfer path: target is created and deleted before the fused TX commits.
    let destination = ChannelId::new();
    let shared = Arc::clone(&host);
    let repo = project.clone();
    let mut fired = false;
    before_transfer(Some(Box::new(move || {
        if !fired {
            fired = true;
            edit_model(
                &shared,
                1,
                ModelEdit::CreateChannel {
                    id: destination,
                    repository: repo.clone(),
                    title: "Ephemeral".into(),
                    title_source: ChannelTitleSource::Manual,
                    checkout: None,
                },
            );
            edit_model(&shared, 1, ModelEdit::DeleteChannel { id: destination });
        }
    })));
    let result = move_pane_req(
        &host,
        1,
        Some(pane.id),
        PaneDestination::NewChannel {
            id: destination,
            title: "Should not revive".into(),
        },
        uuid::Uuid::new_v4(),
    );
    before_transfer(None);
    let error = result.unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
    assert_eq!(error.message, "That channel was closed; run the move again");
    assert!(current_model(&host).channel(destination).is_none());
    assert_eq!(placed(&host, pane.id), Some(Scope::Channel(home)));

    // Insert path: unshown terminal targeting a concurrently deleted channel ID.
    let (session, _running) = terminal(&host, &project, "cat");
    let insert_target = ChannelId::new();
    let shared = Arc::clone(&host);
    let repo = project.clone();
    let mut fired = false;
    before_transfer(Some(Box::new(move || {
        if !fired {
            fired = true;
            edit_model(
                &shared,
                1,
                ModelEdit::CreateChannel {
                    id: insert_target,
                    repository: repo.clone(),
                    title: "Ephemeral insert".into(),
                    title_source: ChannelTitleSource::Manual,
                    checkout: None,
                },
            );
            edit_model(&shared, 1, ModelEdit::DeleteChannel { id: insert_target });
        }
    })));
    let result = move_pane_req(
        &host,
        1,
        Some(CardId::from_uuid(session.id.as_uuid())),
        PaneDestination::NewChannel {
            id: insert_target,
            title: "Should not revive insert".into(),
        },
        uuid::Uuid::new_v4(),
    );
    before_transfer(None);
    let error = result.unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
    assert_eq!(error.message, "That channel was closed; run the move again");
    let after = current_model(&host);
    assert!(after.channel(insert_target).is_none());
    assert!(
        after
            .views
            .iter()
            .all(|view| view.scope != Scope::Channel(insert_target))
    );
}

#[test]
fn single_fused_edge_derives_transfer_into_new_channel_in_mirror() {
    let (_directory, _db_path, _project, host, home, pane) = move_fixture();
    let before = current_model(&host);
    const WATCHER: ClientId = 2;
    let watcher = {
        let mut state = host.lock().unwrap();
        let queue = state.register_client(WATCHER);
        state.watch_model(WATCHER).unwrap();
        queue
    };

    let destination = ChannelId::new();
    let moved = move_pane_req(
        &host,
        1,
        Some(pane.id),
        PaneDestination::NewChannel {
            id: destination,
            title: "Fused".into(),
        },
        uuid::Uuid::new_v4(),
    )
    .unwrap();
    assert!(moved.created);
    assert_eq!(moved.sequence, before.sequence + 1);

    watcher.close_after_drain();
    let edges: Vec<_> = std::iter::from_fn(|| watcher.pop())
        .filter_map(|delivery| match delivery.into_message() {
            ServerMessage::WorkspaceModelEdited {
                sequence,
                edit,
                effects,
            } => Some((sequence, edit, effects)),
            _ => None,
        })
        .collect();
    assert_eq!(
        edges.len(),
        1,
        "NewChannel move must emit one fused model edge"
    );
    let (sequence, edit, effects) = edges.into_iter().next().unwrap();
    assert_eq!(sequence, moved.sequence);
    assert!(matches!(
        edit,
        ModelEdit::ChangeView {
            change: Change::Transfer { .. },
            ..
        }
    ));
    assert_eq!(effects.channels, vec![moved.channel.clone()]);
    assert!(effects.views.iter().any(|revision| matches!(
        revision,
        ViewRevision {
            scope,
            before: None,
            after: Some(_),
        } if *scope == Scope::Channel(destination)
    )));

    let mut mirror = Mirror::for_model(&before);
    let applied = mirror.apply(&edit, &effects);
    assert!(applied.unresolved.is_empty());
    assert_eq!(
        mirror
            .views()
            .find(|view| view.scope == Scope::Channel(destination))
            .unwrap()
            .panes,
        vec![moved.pane.clone()]
    );
    assert!(
        mirror
            .views()
            .find(|view| view.scope == Scope::Channel(home))
            .unwrap()
            .panes
            .is_empty()
    );
}

#[test]
fn agent_new_channel_move_sets_agent_title_source_and_creator_lineage() {
    let (_directory, _db_path, project, host, home, _pane) = move_fixture();
    const AGENT: ClientId = 3;
    host.lock().unwrap().register_client(AGENT);
    let (session, _running) = terminal(&host, &project, "cat");
    let live = host
        .lock()
        .unwrap()
        .descriptor_as(false, session.id)
        .unwrap()
        .session;
    let authority = writer(&host)
        .unwrap()
        .lock()
        .unwrap()
        .fresh_terminal_authority(live.clone(), false)
        .unwrap();
    process_request(&host, AGENT, ClientRequest::Authenticate { authority }).unwrap();

    let own_pane = Pane {
        id: CardId::new(),
        title: "Agent shell".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: Some(project.clone()),
        kind: CardKind::Terminal(live),
    };
    edit_model(
        &host,
        1,
        ModelEdit::SeedView {
            scope: Scope::Channel(home),
            panes: vec![own_pane.clone()],
            closed: Vec::new(),
        },
    );

    let target = ChannelId::new();
    let moved = move_pane_req(
        &host,
        AGENT,
        None,
        PaneDestination::NewChannel {
            id: target,
            title: "Agent workspace".into(),
        },
        uuid::Uuid::new_v4(),
    )
    .unwrap();
    assert!(moved.created);
    assert_eq!(moved.pane.id, own_pane.id);
    assert_eq!(moved.channel.id, target);
    assert_eq!(moved.channel.title, "Agent workspace");
    assert_eq!(moved.channel.title_source, ChannelTitleSource::Agent);
    assert_eq!(
        moved.channel.agent_title.as_deref(),
        Some("Agent workspace")
    );
    assert_eq!(placed(&host, own_pane.id), Some(Scope::Channel(target)));
    let creator = writer(&host)
        .unwrap()
        .lock()
        .unwrap()
        .channel_creator(target)
        .unwrap();
    assert_eq!(creator, Some(Lineage(session.id)));
}

#[test]
fn crash_before_commit_on_new_channel_move_leaves_no_orphan_and_replay_succeeds() {
    let (_directory, db_path, project, host, home, pane) = move_fixture();

    // Transfer path: simulated crash right before SQLite commit.
    let target = ChannelId::new();
    let operation = uuid::Uuid::new_v4();
    let before_seq = current_model(&host).sequence;
    pause_at(Pause::BeforeCommit, || {
        panic!("simulated crash at workspace_edit_before_commit");
    });
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = move_pane_req(
            &host,
            1,
            Some(pane.id),
            PaneDestination::NewChannel {
                id: target,
                title: "Atomic transfer".into(),
            },
            operation,
        );
    }));
    assert!(crashed.is_err());
    drop(host);

    let reopened = reopen_host(&db_path);
    let after_crash = current_model(&reopened);
    assert_eq!(after_crash.sequence, before_seq);
    assert!(
        after_crash.channel(target).is_none(),
        "rollback before commit must leave zero orphaned empty channel"
    );
    assert!(
        after_crash
            .views
            .iter()
            .all(|view| view.scope != Scope::Channel(target))
    );
    assert_eq!(placed(&reopened, pane.id), Some(Scope::Channel(home)));

    let replayed = move_pane_req(
        &reopened,
        1,
        Some(pane.id),
        PaneDestination::NewChannel {
            id: target,
            title: "Atomic transfer".into(),
        },
        operation,
    )
    .unwrap();
    assert!(replayed.created);
    assert_eq!(replayed.channel.id, target);
    assert_eq!(replayed.channel.title, "Atomic transfer");
    assert_eq!(replayed.pane.id, pane.id);
    assert_eq!(placed(&reopened, pane.id), Some(Scope::Channel(target)));

    // Insert path: unshown terminal with simulated crash before SQLite commit.
    let (session, _running) = terminal(&reopened, &project, "cat");
    let insert_target = ChannelId::new();
    let insert_op = uuid::Uuid::new_v4();
    let before_insert_seq = current_model(&reopened).sequence;
    pause_at(Pause::BeforeCommit, || {
        panic!("simulated crash at workspace_edit_before_commit on insert");
    });
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = move_pane_req(
            &reopened,
            1,
            Some(CardId::from_uuid(session.id.as_uuid())),
            PaneDestination::NewChannel {
                id: insert_target,
                title: "Atomic insert".into(),
            },
            insert_op,
        );
    }));
    assert!(crashed.is_err());

    let disk_after_crash = Registry::at(&db_path).unwrap().model().unwrap();
    assert_eq!(disk_after_crash.sequence, before_insert_seq);
    assert!(
        disk_after_crash.channel(insert_target).is_none(),
        "rollback before commit on insert must leave zero orphaned empty channel"
    );
    assert!(
        disk_after_crash
            .views
            .iter()
            .all(|view| view.scope != Scope::Channel(insert_target))
    );
    assert!(disk_after_crash.views.iter().all(|view| {
        view.panes.iter().all(
            |candidate| !matches!(&candidate.kind, CardKind::Terminal(t) if t.id == session.id),
        )
    }));

    let replayed = move_pane_req(
        &reopened,
        1,
        Some(CardId::from_uuid(session.id.as_uuid())),
        PaneDestination::NewChannel {
            id: insert_target,
            title: "Atomic insert".into(),
        },
        insert_op,
    )
    .unwrap();
    assert!(replayed.created);
    assert!(replayed.opened);
    assert_eq!(replayed.channel.id, insert_target);
    assert_eq!(replayed.channel.title, "Atomic insert");
    assert_eq!(
        placed(&reopened, replayed.pane.id),
        Some(Scope::Channel(insert_target))
    );
    let disk_after_replay = Registry::at(&db_path).unwrap().model().unwrap();
    assert!(disk_after_replay.channel(insert_target).is_some());
    assert_eq!(
        disk_after_replay
            .views
            .iter()
            .find(|view| view.scope == Scope::Channel(insert_target))
            .unwrap()
            .panes
            .len(),
        1
    );
}

#[test]
fn crash_after_commit_before_reply_on_new_channel_move_is_atomic_and_replay_idempotent() {
    let (_directory, db_path, project, host, home, pane) = move_fixture();

    // Transfer path: crash immediately after commit, before any reply reaches the client.
    let target = ChannelId::new();
    let operation = uuid::Uuid::new_v4();
    pause_at(Pause::AfterCommit, || {
        panic!("simulated crash after commit before reply");
    });
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = move_pane_req(
            &host,
            1,
            Some(pane.id),
            PaneDestination::NewChannel {
                id: target,
                title: "Durable transfer".into(),
            },
            operation,
        );
    }));
    assert!(crashed.is_err());
    drop(host);

    let reopened = reopen_host(&db_path);
    let committed = current_model(&reopened);
    assert_eq!(
        committed.channel(target).map(|c| c.title.as_str()),
        Some("Durable transfer")
    );
    assert_eq!(placed(&reopened, pane.id), Some(Scope::Channel(target)));
    assert!(
        committed
            .views
            .iter()
            .find(|view| view.scope == Scope::Channel(home))
            .unwrap()
            .panes
            .is_empty()
    );
    let committed_seq = committed.sequence;
    let channel_count = committed.channels.len();

    let replay = move_pane_req(
        &reopened,
        1,
        Some(pane.id),
        PaneDestination::NewChannel {
            id: target,
            title: "Durable transfer".into(),
        },
        operation,
    )
    .unwrap();
    assert!(!replay.created);
    assert_eq!(replay.channel.id, target);
    assert_eq!(replay.pane.id, pane.id);
    assert_eq!(replay.from, Scope::Channel(target));
    assert_eq!(replay.sequence, committed_seq);
    let after_replay = current_model(&reopened);
    assert_eq!(after_replay.channels.len(), channel_count);
    assert_eq!(
        after_replay
            .views
            .iter()
            .find(|view| view.scope == Scope::Channel(target))
            .unwrap()
            .panes
            .len(),
        1
    );

    // Direct Registry replay of the already-seen operation with `create_channel: Some`
    // must remain a strict no-op with zero channel or pane duplication.
    let mut direct = Registry::at(&db_path).unwrap();
    let direct_replay = direct
        .apply_chat_source_delta_with_channel(
            &ModelEdit::ChangeView {
                scope: Scope::Channel(home),
                expected_revision: 0,
                operation,
                change: Change::Transfer {
                    id: pane.id,
                    destination: Scope::Channel(target),
                    before: None,
                },
            },
            None,
            None,
            Some(&CreateChannelSpec {
                id: target,
                repository: project.clone(),
                title: "Durable transfer".into(),
                title_source: ChannelTitleSource::Manual,
                checkout: None,
            }),
            false,
            |_, _| Ok(((), None)),
        )
        .unwrap();
    assert!(!direct_replay.changed);
    assert!(!direct_replay.channel_created);
    assert_eq!(direct_replay.receipt.sequence, committed_seq);
    drop(direct);

    // Insert path: unshown terminal crashes after commit before reply.
    let (session, _running) = terminal(&reopened, &project, "cat");
    let insert_target = ChannelId::new();
    let insert_op = uuid::Uuid::new_v4();
    pause_at(Pause::AfterCommit, || {
        panic!("simulated crash after commit before reply on insert");
    });
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = move_pane_req(
            &reopened,
            1,
            Some(CardId::from_uuid(session.id.as_uuid())),
            PaneDestination::NewChannel {
                id: insert_target,
                title: "Durable insert".into(),
            },
            insert_op,
        );
    }));
    assert!(crashed.is_err());

    let disk = Registry::at(&db_path).unwrap().model().unwrap();
    assert_eq!(
        disk.channel(insert_target).map(|c| c.title.as_str()),
        Some("Durable insert")
    );
    let inserted_view = disk
        .views
        .iter()
        .find(|view| view.scope == Scope::Channel(insert_target))
        .unwrap();
    assert_eq!(inserted_view.panes.len(), 1);
    let inserted_pane_id = inserted_view.panes[0].id;
    assert!(matches!(
        &inserted_view.panes[0].kind,
        CardKind::Terminal(terminal) if terminal.id == session.id
    ));
    let insert_seq = disk.sequence;
    let insert_channel_count = disk.channels.len();

    let replay = move_pane_req(
        &reopened,
        1,
        Some(CardId::from_uuid(session.id.as_uuid())),
        PaneDestination::NewChannel {
            id: insert_target,
            title: "Durable insert".into(),
        },
        insert_op,
    )
    .unwrap();
    assert!(!replay.created);
    assert!(!replay.opened);
    assert_eq!(replay.pane.id, inserted_pane_id);
    assert_eq!(replay.channel.id, insert_target);
    assert_eq!(replay.sequence, insert_seq);

    let disk_after = Registry::at(&db_path).unwrap().model().unwrap();
    assert_eq!(disk_after.channels.len(), insert_channel_count);
    assert_eq!(
        disk_after
            .views
            .iter()
            .find(|view| view.scope == Scope::Channel(insert_target))
            .unwrap()
            .panes
            .len(),
        1
    );
}

#[test]
fn concurrent_destination_project_close_refuses_fused_move_without_orphan() {
    let (directory, _db_path, _project, host, home, pane) = move_fixture();
    let other_project = directory.path().join("other-project");
    std::fs::create_dir_all(&other_project).unwrap();
    edit_model(&host, 1, open_project(&other_project));

    let destination = ChannelId::new();
    let shared = Arc::clone(&host);
    let closed_repo = other_project.clone();
    let mut fired = false;
    before_transfer(Some(Box::new(move || {
        if !fired {
            fired = true;
            edit_model(
                &shared,
                1,
                ModelEdit::CloseProject {
                    repository: closed_repo.clone(),
                },
            );
        }
    })));
    let result = move_pane_req(
        &host,
        1,
        Some(pane.id),
        PaneDestination::NewChannelInProject {
            id: destination,
            title: "Vanished project".into(),
            repository: other_project.clone(),
        },
        uuid::Uuid::new_v4(),
    );
    before_transfer(None);
    let error = result.unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
    assert_eq!(error.message, "The destination project is no longer open");
    let after = current_model(&host);
    assert!(after.channel(destination).is_none());
    assert!(
        after
            .views
            .iter()
            .all(|view| view.scope != Scope::Channel(destination))
    );
    assert_eq!(placed(&host, pane.id), Some(Scope::Channel(home)));
}

#[test]
fn concurrent_create_channel_in_other_project_refuses_repository_pane_transfer_in_tx() {
    let (directory, _db_path, project, host, home, _pane) = move_fixture();
    let other_project = directory.path().join("other-project");
    std::fs::create_dir_all(&other_project).unwrap();
    edit_model(&host, 1, open_project(&other_project));

    let files_pane = Pane {
        id: CardId::new(),
        title: "Files".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: CardKind::Repository(crate::model::RepositoryView {
            project: crate::model::ProjectId::new(),
            repository: project.clone(),
            worktree: project.clone(),
            selected_file: None,
            reveal: None,
        }),
    };
    edit_model(
        &host,
        1,
        ModelEdit::SeedView {
            scope: Scope::Channel(home),
            panes: vec![files_pane.clone()],
            closed: Vec::new(),
        },
    );

    let destination = ChannelId::new();
    let shared = Arc::clone(&host);
    let foreign_repo = other_project.clone();
    let mut fired = false;
    before_transfer(Some(Box::new(move || {
        if !fired {
            fired = true;
            edit_model(
                &shared,
                1,
                ModelEdit::CreateChannel {
                    id: destination,
                    repository: foreign_repo.clone(),
                    title: "Foreign".into(),
                    title_source: ChannelTitleSource::Manual,
                    checkout: None,
                },
            );
        }
    })));
    let result = move_pane_req(
        &host,
        1,
        Some(files_pane.id),
        PaneDestination::NewChannel {
            id: destination,
            title: "Same project".into(),
        },
        uuid::Uuid::new_v4(),
    );
    before_transfer(None);
    let error = result.unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
    assert!(
        error.message.contains("stays in that project's channels"),
        "{}",
        error.message
    );
    assert_eq!(placed(&host, files_pane.id), Some(Scope::Channel(home)));
    assert_eq!(
        current_model(&host)
            .channel(destination)
            .unwrap()
            .repository,
        other_project
    );
}

#[test]
fn concurrent_unseeded_create_channel_before_fused_insert_reuses_existing_in_tx() {
    let (_directory, _db_path, project, host, _home, _pane) = move_fixture();
    let (session, _running) = terminal(&host, &project, "cat");
    let destination = ChannelId::new();
    let shared = Arc::clone(&host);
    let repo = project.clone();
    let attempts = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&attempts);
    before_transfer(Some(Box::new(move || {
        if counted.fetch_add(1, Ordering::Relaxed) == 0 {
            // An empty-titled channel leaves view revision at 0 so the fused
            // Insert enters `commit_delta` on attempt 1 without a ViewConflict
            // retry and hits `ChannelInsert::AlreadyExists` directly inside TX.
            edit_model(
                &shared,
                1,
                ModelEdit::CreateChannel {
                    id: destination,
                    repository: repo.clone(),
                    title: String::new(),
                    title_source: ChannelTitleSource::Manual,
                    checkout: None,
                },
            );
        }
    })));
    let inserted = move_pane_req(
        &host,
        1,
        Some(CardId::from_uuid(session.id.as_uuid())),
        PaneDestination::NewChannel {
            id: destination,
            title: "Move insert title".into(),
        },
        uuid::Uuid::new_v4(),
    );
    before_transfer(None);
    let inserted = inserted.unwrap();
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    assert!(!inserted.created);
    assert!(inserted.opened);
    assert_eq!(inserted.channel.id, destination);
    assert_eq!(inserted.channel.title, "");
    assert_eq!(
        placed(&host, inserted.pane.id),
        Some(Scope::Channel(destination))
    );
}
