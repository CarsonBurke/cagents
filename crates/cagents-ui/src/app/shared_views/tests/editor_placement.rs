use super::*;
use crate::editor::{FileContent, LoadedFile};
use crate::operation_recovery::Action;
use crate::repository_widget::AsyncIdentity;
use cosmic::iced::futures::StreamExt;

#[tokio::test]
async fn a_peer_move_keeps_the_recovering_editor_at_its_original_scope_until_settlement() {
    for from_worktree in [false, true] {
        for destination_first in [false, true] {
            check_editor_move(from_worktree, destination_first).await;
        }
    }
}

async fn check_editor_move(from_worktree: bool, destination_first: bool) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let worktree = root.join("work");
    let peer_worktree = root.join("peer");
    for checkout in [&worktree, &peer_worktree] {
        std::fs::create_dir(checkout).unwrap();
    }

    let (mut app, channel, _, mut pane) = fixture();
    let leases = root.join("leases");
    std::fs::create_dir(&leases).unwrap();
    app.worktree_protections.use_fixture_runtime(leases);
    let project = app.durable.channels[0].project_id;
    let repository = root.join(".git");
    app.workspace_model.projects[0].repository = repository.clone();
    for channel in &mut app.workspace_model.channels {
        channel.repository = repository.clone();
    }
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "repo".into(),
        repository.clone(),
        [worktree.clone(), peer_worktree.clone()]
            .into_iter()
            .map(|path| {
                crate::sidebar::SidebarWorktree::new(
                    crate::model::WorktreeId::new(),
                    path,
                    None,
                    false,
                    false,
                    None,
                    None,
                    None,
                )
            })
            .collect(),
        vec![],
    ));

    let worktree_scope = Scope::Worktree {
        repository: repository.clone(),
        path: if from_worktree {
            worktree.clone()
        } else {
            peer_worktree.clone()
        },
    };
    app.shared_views.initialized.insert(worktree_scope.clone());
    let (source, destination) = if from_worktree {
        (worktree_scope, Scope::Channel(channel))
    } else {
        (Scope::Channel(channel), worktree_scope)
    };
    app.active_workspace = Some(worktree.clone());
    Arc::make_mut(&mut app.durable).active_channel = (!from_worktree).then_some(channel);
    let descriptor = RepositoryView {
        project,
        repository,
        worktree: worktree.clone(),
        selected_file: Some("notes.txt".into()),
        reveal: None,
    };
    let neighbor = Pane {
        id: CardId::new(),
        title: "Neighboring browser".into(),
        scope: Some(worktree.clone()),
        ..pane.clone()
    };
    pane.kind = views::shared_kind(&CardKind::Repository(descriptor.clone()));
    pane.scope = Some(worktree.clone());
    let mut original = View::empty(source.clone());
    original.panes.extend([neighbor.clone(), pane.clone()]);
    app.workspace_model.views = vec![original, View::empty(destination.clone())];
    drop(app.reconcile_shared_views());

    let mut runtime = RepositoryRuntime::file_list_fixture(descriptor.clone(), &["notes.txt"]);
    drop(runtime.update(RepositoryAction::OpenFile {
        card: pane.id,
        path: "notes.txt".into(),
    }));
    let file = AsyncIdentity {
        card: pane.id,
        worktree: worktree.clone(),
        path: "notes.txt".into(),
        generation: 1,
    };
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity: file.clone(),
        result: Ok(LoadedFile {
            source: file.path.clone(),
            content: FileContent::Editable {
                text: "saved text\n".into(),
                content_hash: blake3::hash(b"saved text\n"),
                markdown: false,
            },
        }),
    }));
    let authority = crate::recovery_authority::RecoverySlot::reserve()
        .unwrap()
        .retain("pending editor cleanup".into(), || Ok(()));
    let runtime = Box::new(runtime);
    let original_runtime = std::ptr::from_ref(&*runtime);
    app.cards.insert(pane.id, CardRuntime::Repository(runtime));
    drop(
        app.update_repository(RepositoryAction::RetainedSaveFinished {
            identity: file,
            ticket: 0,
            revision: 0,
            saved_text: "saved text\n".into(),
            result: Err(crate::editor::retained_save::RetainedSaveError::Recovery {
                message: "pending editor cleanup".into(),
                authority: authority.clone(),
            }),
        }),
    );
    let Some(CardRuntime::Repository(runtime)) = app.cards.get(&pane.id) else {
        panic!("the editor must remain attached");
    };
    assert!(!runtime.is_dirty() && !runtime.is_saving());
    assert!(runtime.has_editor_recovery());
    assert!(app.local_view_cards(&source).contains(&pane.id));
    assert!(app.workspace.card(pane.id).is_some());

    let (sender, _requests) = test_model_channel();
    app.workspace_model_tx = sender;
    let mut replacement = descriptor;
    replacement.worktree = peer_worktree.clone();
    replacement.selected_file = Some("peer.txt".into());
    let mut incoming = pane.clone();
    incoming.kind = views::shared_kind(&CardKind::Repository(replacement.clone()));
    incoming.scope = Some(peer_worktree.clone());
    let mut moved = View::empty(destination.clone());
    moved.panes.push(incoming);
    let mut held_source = View::empty(source.clone());
    held_source.panes.push(neighbor.clone());
    app.workspace_model.views = if destination_first {
        vec![moved, held_source]
    } else {
        vec![held_source, moved]
    };

    for title in ["shared", "Peer renamed the moved pane"] {
        let view = app
            .workspace_model
            .views
            .iter_mut()
            .find(|view| view.scope == destination)
            .unwrap();
        view.revision += 1;
        view.panes[0].title = title.into();
        let neighbor_title = format!("Neighboring browser: {title}");
        let source_view = app
            .workspace_model
            .views
            .iter_mut()
            .find(|view| view.scope == source)
            .unwrap();
        source_view.revision += 1;
        source_view.panes[0].title = neighbor_title.clone();
        drop(app.reconcile_shared_views());
        let Some(CardRuntime::Repository(editor)) = app.cards.get(&pane.id) else {
            panic!("the recovering editor must remain attached");
        };
        assert!(std::ptr::eq(original_runtime, &**editor));
        assert_eq!(editor.editor_text().as_deref(), Some("saved text\n"));
        assert!(editor.has_editor_recovery());
        assert_eq!(app.local_view_cards(&source), [neighbor.id, pane.id]);
        assert_eq!(app.card_state(neighbor.id).unwrap().title, neighbor_title);
        assert!(!app.local_view_cards(&destination).contains(&pane.id));
        assert!(app.workspace.card(pane.id).is_some());
        assert_eq!(app.durable.card_scopes.get(&pane.id), Some(&worktree));
        assert!(
            !app.shared_views
                .pending
                .iter()
                .any(|(_, _, change)| change.pane_id() == pane.id)
        );
    }

    let retry = app.update(Message::OperationRecovery(Action::Retry(authority)));
    let mut stream = iced::runtime::task::into_stream(retry).unwrap();
    let finished = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(cosmic::Action::App(
                message @ Message::OperationRecovery(Action::Finished { result: Ok(()), .. }),
            )) = action
            {
                return message;
            }
        }
        panic!("the file recovery did not complete");
    })
    .await
    .unwrap();
    drop(app.update(finished));
    assert!(!app.local_view_cards(&source).contains(&pane.id));
    assert!(app.local_view_cards(&destination).contains(&pane.id));
    assert_eq!(
        app.card_state(pane.id).unwrap().kind,
        CardKind::Repository(replacement)
    );
    assert_eq!(app.durable.card_scopes.get(&pane.id), Some(&peer_worktree));
}
