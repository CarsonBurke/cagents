use super::*;
use crate::repository::SystemProcessExecutor;
use crate::sidebar::RowDeletion;

#[test]
fn a_device_worktree_is_named_by_its_folder() {
    let main = Path::new("/srv/device-only/demo");
    assert_eq!(
        device_worktree_name(main, &main.join(".worktrees/feature")).as_deref(),
        Some("feature")
    );
    for outside in [
        main.to_path_buf(),
        main.join(".worktrees"),
        main.join(".worktrees/nested/deeper"),
        PathBuf::from("/srv/device-only/elsewhere"),
        // Names the device refuses are refused before any session closes.
        main.join(".worktrees/my wt"),
        main.join(".worktrees/-flag"),
        main.join(format!(".worktrees/{}", "a".repeat(81))),
    ] {
        assert_eq!(device_worktree_name(main, &outside), None, "{outside:?}");
    }
}

fn removal_callback_test(case: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move { case() });
        })
        .unwrap()
        .join()
        .unwrap();
}

fn avatar_availability(owner: &str, repository: &str) -> GitHubAvailability {
    GitHubAvailability::Ready {
        repository_key: GitHubRepoKey::new("github.com", None, owner, repository).unwrap(),
        pull_requests: vec![],
        read: None,
    }
}

fn add_avatar_project(app: &mut Cagents, repository: &str) -> ProjectId {
    let project = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        repository.into(),
        PathBuf::from("/fixture").join(repository).join(".git"),
        vec![],
        vec![],
    ));
    project
}

fn load_avatar(app: &mut Cagents, project: ProjectId) -> usize {
    let row = app
        .sidebar_model
        .projects
        .iter_mut()
        .find(|row| row.id == project)
        .unwrap();
    let availability = avatar_availability("octocat", &row.name);
    app.project_ui
        .project_avatar_task(row, &availability, None)
        .units()
}

fn close_avatar_project(app: &mut Cagents, project: ProjectId) {
    let repository = app
        .sidebar_model
        .project(project)
        .unwrap()
        .repository
        .clone();
    app.project_ui.closing.insert(project, repository.clone());
    drop(app.finish_closed_project(project, ProjectSessionClosure::for_roots(vec![repository])));
    assert!(app.sidebar_model.project(project).is_none());
}

fn avatar_request<'a>(app: &'a Cagents, owner: &OwnerKey) -> &'a AvatarRequest {
    let AvatarLoad::Loading(request) = &app.project_ui.avatar_owners[owner].load else {
        panic!("expected an in-flight avatar request");
    };
    request
}

fn refresh_avatar_project(
    app: &mut Cagents,
    project: ProjectId,
    availability: GitHubAvailability,
    binding: Option<review_request_ui::RepositoryBinding>,
) {
    app.repository_load.generations.insert(project, 1);
    drop(app.update_git(git_ui::Action::Remote {
        project,
        generation: 1,
        result: Ok(git_ui::RemoteRead {
            availability,
            archived: Default::default(),
            binding: binding.map(Box::new),
        }),
    }));
}

#[test]
fn avatar_lifetime_follows_the_last_project_and_rejects_abandoned_loads() {
    removal_callback_test(|| {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let first = add_avatar_project(&mut app, "first");
        let second = add_avatar_project(&mut app, "second");
        assert_eq!(load_avatar(&mut app, first), 1);
        let owner = app.project_ui.avatar_projects[&first].clone();
        let pending = avatar_request(&app, &owner);
        let request = pending.id;
        let cancellation = pending.cancellation.clone();
        assert_eq!(load_avatar(&mut app, second), 0);
        assert_eq!(load_avatar(&mut app, second), 0);

        close_avatar_project(&mut app, first);
        assert!(!cancellation.is_cancelled());
        let image = iced::advanced::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
        drop(app.handle_project_action(Action::AvatarLoaded {
            owner: owner.clone(),
            request,
            image: Some(image.clone()),
        }));
        assert_eq!(
            app.sidebar_model.project(second).unwrap().avatar,
            Some(image.clone())
        );
        assert_eq!(load_avatar(&mut app, second), 0);
        close_avatar_project(&mut app, second);
        assert!(!app.project_ui.avatar_owners.contains_key(&owner));

        let pending = add_avatar_project(&mut app, "pending");
        assert_eq!(load_avatar(&mut app, pending), 1);
        let request = avatar_request(&app, &owner);
        let abandoned = request.id;
        let cancellation = request.cancellation.clone();
        close_avatar_project(&mut app, pending);
        assert!(cancellation.is_cancelled());
        drop(app.handle_project_action(Action::AvatarLoaded {
            owner: owner.clone(),
            request: abandoned,
            image: Some(image.clone()),
        }));
        assert!(!app.project_ui.avatar_owners.contains_key(&owner));

        let closing = add_avatar_project(&mut app, "pending");
        assert_eq!(load_avatar(&mut app, closing), 1);
        let abandoned = avatar_request(&app, &owner).id;
        close_avatar_project(&mut app, closing);
        let reopened = add_avatar_project(&mut app, "pending");
        assert_eq!(load_avatar(&mut app, reopened), 1);
        let active = avatar_request(&app, &owner).id;
        drop(app.handle_project_action(Action::AvatarLoaded {
            owner: owner.clone(),
            request: abandoned,
            image: Some(image),
        }));
        assert_eq!(avatar_request(&app, &owner).id, active);
        assert!(
            app.sidebar_model
                .project(reopened)
                .unwrap()
                .avatar
                .is_none()
        );

        drop(app.handle_project_action(Action::AvatarLoaded {
            owner: owner.clone(),
            request: active,
            image: None,
        }));
        assert_eq!(load_avatar(&mut app, reopened), 0);
        close_avatar_project(&mut app, reopened);
        assert!(app.project_ui.avatar_owners.is_empty());
        assert!(app.project_ui.avatar_projects.is_empty());
    });
}

#[test]
fn avatar_failure_retries_once_per_owner_after_backoff_on_ready_refresh() {
    removal_callback_test(|| {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let first = add_avatar_project(&mut app, "first");
        let second = add_avatar_project(&mut app, "second");
        assert_eq!(load_avatar(&mut app, first), 1);
        assert_eq!(load_avatar(&mut app, second), 0);
        let owner = app.project_ui.avatar_projects[&first].clone();
        let failed = avatar_request(&app, &owner).id;
        let before_failure = Instant::now();
        drop(app.handle_project_action(Action::AvatarLoaded {
            owner: owner.clone(),
            request: failed,
            image: None,
        }));
        let ready = avatar_availability("octocat", "first");
        refresh_avatar_project(&mut app, first, ready.clone(), None);
        let AvatarLoad::Failed { retry_at } =
            &mut app.project_ui.avatar_owners.get_mut(&owner).unwrap().load
        else {
            panic!("refresh retried during backoff");
        };
        assert!(*retry_at >= before_failure + AVATAR_RETRY_DELAY);
        *retry_at = before_failure;
        refresh_avatar_project(
            &mut app,
            first,
            GitHubAvailability::Failed {
                detail: "offline".into(),
            },
            None,
        );
        assert!(matches!(
            app.project_ui.avatar_owners[&owner].load,
            AvatarLoad::Failed { .. }
        ));
        refresh_avatar_project(&mut app, first, ready, None);
        let retry = avatar_request(&app, &owner).id;
        assert_ne!(retry, failed);
        refresh_avatar_project(
            &mut app,
            second,
            avatar_availability("octocat", "second"),
            None,
        );
        assert_eq!(avatar_request(&app, &owner).id, retry);
        assert_eq!(app.project_ui.avatar_owners[&owner].projects, 2);

        let image = iced::advanced::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
        drop(app.handle_project_action(Action::AvatarLoaded {
            owner,
            request: retry,
            image: Some(image.clone()),
        }));
        for project in [first, second] {
            assert_eq!(
                app.sidebar_model.project(project).unwrap().avatar,
                Some(image.clone())
            );
        }
    });
}

#[test]
fn avatar_binding_follows_confirmed_owner_changes_on_github_refresh() {
    removal_callback_test(|| {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project = add_avatar_project(&mut app, "repo");
        assert_eq!(load_avatar(&mut app, project), 1);
        let old_owner = app.project_ui.avatar_projects[&project].clone();
        let request = avatar_request(&app, &old_owner).id;
        let image = iced::advanced::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
        drop(app.handle_project_action(Action::AvatarLoaded {
            owner: old_owner.clone(),
            request,
            image: Some(image.clone()),
        }));
        refresh_avatar_project(
            &mut app,
            project,
            GitHubAvailability::Failed {
                detail: "offline".into(),
            },
            None,
        );
        assert_eq!(
            app.sidebar_model.project(project).unwrap().avatar,
            Some(image)
        );
        let ready = avatar_availability("new-owner", "repo");
        let mut binding =
            review_request_ui::RepositoryBinding::from_remotes(Path::new("/fixture/repo"), &[]);
        binding.resolved = Some(review_request_ui::ResolvedRepository {
            key: ready.repository_key().unwrap().clone(),
            authenticated: true,
        });
        refresh_avatar_project(
            &mut app,
            project,
            GitHubAvailability::Failed {
                detail: "listing failed".into(),
            },
            Some(binding.clone()),
        );
        assert!(!app.project_ui.avatar_owners.contains_key(&old_owner));
        assert!(app.sidebar_model.project(project).unwrap().avatar.is_none());

        let new_owner = app.project_ui.avatar_projects[&project].clone();
        assert_ne!(old_owner, new_owner);
        let request = avatar_request(&app, &new_owner);
        let (id, cancellation) = (request.id, request.cancellation.clone());

        refresh_avatar_project(&mut app, project, GitHubAvailability::NotAssociated, None);
        assert!(cancellation.is_cancelled());
        drop(app.handle_project_action(Action::AvatarLoaded {
            owner: new_owner,
            request: id,
            image: None,
        }));
        assert!(app.project_ui.avatar_projects.is_empty());
        assert!(app.project_ui.avatar_owners.is_empty());

        for (authenticated, availability) in [
            (true, GitHubAvailability::Unauthenticated),
            (
                false,
                GitHubAvailability::Failed {
                    detail: "auth check failed".into(),
                },
            ),
        ] {
            let mut binding = binding.clone();
            binding.resolved.as_mut().unwrap().authenticated = authenticated;
            refresh_avatar_project(&mut app, project, availability, Some(binding));
            assert!(app.project_ui.avatar_projects.is_empty());
            assert!(app.project_ui.avatar_owners.is_empty());
        }
    });
}

#[test]
fn repository_loaded_preserves_the_owner_avatar_and_project_count_on_reload() {
    removal_callback_test(|| {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let project = ProjectId::new();
        let mut loaded = load_project(
            directory.path(),
            Some(project),
            CancellationToken::new(),
            true,
            Some(ProjectKind::Folder),
            |_| None,
        )
        .unwrap();
        loaded.github = avatar_availability("octocat", "repo");
        let load = |app: &mut Cagents, generation| {
            app.repository_load.generations.insert(project, generation);
            drop(app.update(Message::RepositoryLoaded {
                open_cards: false,
                project_id: project,
                generation,
                result: Ok(Box::new(loaded.clone())),
            }));
        };
        load(&mut app, 1);
        let owner = app.project_ui.avatar_projects[&project].clone();
        let request = avatar_request(&app, &owner).id;
        let image = iced::advanced::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
        drop(app.handle_project_action(Action::AvatarLoaded {
            owner: owner.clone(),
            request,
            image: Some(image.clone()),
        }));

        load(&mut app, 2);
        assert_eq!(
            app.sidebar_model.project(project).unwrap().avatar,
            Some(image)
        );
        assert_eq!(app.project_ui.avatar_owners[&owner].projects, 1);
        close_avatar_project(&mut app, project);
        assert!(!app.project_ui.avatar_owners.contains_key(&owner));
    });
}

fn removal_receipt_app() -> (
    Cagents,
    PathBuf,
    uuid::Uuid,
    crate::workspace_model::views::Scope,
) {
    use crate::workspace_model::{
        ModelProject, WorkspaceModel,
        views::{Scope, View},
    };
    let mut app = super::super::tests::context_inspector_test_app(false);
    let repository = PathBuf::from("/repo/.git");
    let project = ProjectId::new();
    let identity = uuid::Uuid::new_v4();
    let scope = Scope::Worktree {
        repository: repository.clone(),
        path: "/repo".into(),
    };
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "repo".into(),
        repository.clone(),
        vec![],
        vec![],
    ));
    let model = WorkspaceModel {
        identity,
        sequence: 10,
        projects: vec![ModelProject {
            repository: repository.clone(),
            name: "repo".into(),
            kind: ProjectKind::Git,
            ordinal: 0,
        }],
        views: vec![View {
            revision: 10,
            ..View::empty(scope.clone())
        }],
        ..Default::default()
    };
    drop(app.apply_workspace_model_update(
        super::super::workspace_model_sync::ModelUpdate::ConnectedClosed {
            proof: None,
            model,
            closed: vec![],
        },
    ));
    (app, repository, identity, scope)
}

/// Remove on an unavailable row asks as a listed project's Remove does,
/// naming the registry's channels, and a project that loads while the
/// dialog is open is asked about again as a listed one (#6523).
#[test]
fn an_unavailable_shared_project_is_removed_through_the_same_confirmation() {
    use crate::workspace_model::{ModelChannel, ModelProject, WorkspaceModel};

    let mut app = super::super::tests::context_inspector_test_app(false);
    let repository = PathBuf::from("/mnt/docs");
    let channel = ChannelId::new();
    app.workspace_model = WorkspaceModel {
        identity: uuid::Uuid::new_v4(),
        projects: vec![ModelProject {
            repository: repository.clone(),
            name: "docs".into(),
            kind: ProjectKind::Folder,
            ordinal: 1,
        }],
        channels: vec![ModelChannel {
            id: channel,
            repository: repository.clone(),
            title: "Notes".into(),
            title_source: Default::default(),
            ordinal: 1,
            checkout: None,
            internal: false,
            agent_title: None,
        }],
        ..Default::default()
    }
    .into();
    app.sidebar_model
        .unavailable_projects
        .push(crate::sidebar::UnavailableProject {
            name: "docs".into(),
            repository: repository.clone(),
            reason: "No folder found at /mnt/docs".into(),
            reloading: false,
        });

    drop(
        app.update(Message::Sidebar(SidebarAction::RemoveUnavailableProject(
            repository.clone(),
        ))),
    );
    let removal = app
        .project_ui
        .remove_dialog
        .as_ref()
        .expect("Remove asks first");
    assert_eq!(removal.project, None);
    assert_eq!(removal.repository, repository);
    assert_eq!(removal.name, "docs");
    assert_eq!(removal.kind, ProjectKind::Folder);
    assert_eq!(removal.channels, BTreeSet::from([channel]));
    assert!(removal.local_channels.is_empty());
    assert_eq!(removal.registry, app.workspace_model.identity);
    // The folder is gone, so the dialog says so rather than promising
    // that it stays on disk (#7465).
    assert_eq!(
        app.project_removal_note(removal),
        "Terminals and chats in this folder, including detached sessions, will close. \
             Couldn’t read this project. No folder found at /mnt/docs. Any project files stay on disk."
    );

    // The checkout loads while the dialog is open.
    let project = ProjectId::new();
    app.sidebar_model.unavailable_projects.clear();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "docs".into(),
        repository.clone(),
        vec![],
        vec![],
    ));
    assert_eq!(
        app.project_removal_note(app.project_ui.remove_dialog.as_ref().unwrap()),
        "Terminals and chats in this folder, including detached sessions, will close. \
             The folder and its files stay on disk.",
        "a folder that loaded is kept again"
    );
    drop(app.handle_project_action(Action::ConfirmRemove));
    let removal = app
        .project_ui
        .remove_dialog
        .as_ref()
        .expect("asked again about the listed project");
    assert_eq!(removal.project, Some(project));
    assert!(
        app.project_ui.removing.is_empty(),
        "nothing removed unasked"
    );
}

#[test]
fn project_removal_receipt_preserves_a_peer_reopen_that_overtook_the_reply() {
    removal_callback_test(|| {
        use super::super::workspace_model_sync::{EdgeChanges, ModelUpdate};
        use crate::workspace_model::{
            ModelEdit,
            delta::{EditEffects, EditReceipt, ViewChanges, ViewRevision},
            views::View,
        };
        let (mut app, repository, identity, scope) = removal_receipt_app();
        let request = uuid::Uuid::new_v4();
        app.project_ui
            .remove_requests
            .insert(repository.clone(), request);
        app.project_ui
            .removing
            .insert(repository.clone(), vec!["/repo".into()]);
        let reopened = app.workspace_model.project(&repository).unwrap().clone();
        drop(app.apply_workspace_model_update(ModelUpdate::Changed {
            sequence: 13,
            edit: ModelEdit::ReopenProject {
                repository: repository.clone(),
                name: reopened.name.clone(),
                kind: reopened.kind,
            },
            changes: EdgeChanges {
                identity: Some(identity),
                views: ViewChanges {
                    sequence: 13,
                    views: vec![View {
                        revision: 13,
                        ..View::empty(scope.clone())
                    }],
                    ..Default::default()
                },
                effects: EditEffects {
                    projects: vec![reopened.clone()],
                    ..Default::default()
                },
            },
        }));
        drop(app.apply_workspace_model_update(ModelUpdate::Changed {
            sequence: 14,
            edit: ModelEdit::AgentsChanged,
            changes: EdgeChanges::default(),
        }));
        drop(app.handle_project_action(Action::RemovedProject {
            repository: repository.clone(),
            request,
            result: Ok(Box::new(EditReceipt {
                identity,
                sequence: 12,
                effects: EditEffects {
                    removed_projects: vec![repository.clone()],
                    views: vec![ViewRevision {
                        scope: scope.clone(),
                        before: Some(10),
                        after: None,
                    }],
                    ..Default::default()
                },
            })),
        }));
        assert!(app.workspace_model.project(&repository).is_some());
        assert!(!app.workspace_model.closed_projects.contains(&repository));
        assert!(!app.project_ui.closed.contains(&repository));
        assert!(!app.project_ui.removing.contains_key(&repository));
        assert_eq!(
            app.workspace_model
                .views
                .iter()
                .find(|view| view.scope == scope)
                .unwrap()
                .revision,
            13
        );
        let mut renamed = reopened;
        renamed.name = "Name after reopen".into();
        drop(app.apply_workspace_model_update(ModelUpdate::Changed {
            sequence: 13,
            edit: ModelEdit::AgentsChanged,
            changes: EdgeChanges {
                identity: Some(identity),
                effects: EditEffects {
                    projects: vec![renamed.clone()],
                    ..Default::default()
                },
                ..Default::default()
            },
        }));
        assert_eq!(
            app.workspace_model.project(&repository),
            Some(&renamed),
            "the close receipt must not be relabeled with an unrelated later snapshot sequence"
        );
    });
}

#[test]
fn peer_project_close_preserves_work_whose_publication_is_held() {
    removal_callback_test(|| {
        use super::super::workspace_model_sync::{EdgeChanges, ModelUpdate};
        use crate::workspace_model::{ModelChannel, ModelEdit, delta::EditEffects};

        let (mut app, repository, identity, _) = removal_receipt_app();
        let project = app.sidebar_model.projects.last().unwrap().id;
        let reopened = app.workspace_model.project(&repository).unwrap().clone();
        let checkout = repository.parent().unwrap();
        let registered = ChannelId::new();
        // The creator has not seen this channel's successful creation yet.
        app.workspace_model.channels.push(ModelChannel {
            id: registered,
            repository: repository.clone(),
            title: "Registered in the daemon".into(),
            title_source: Default::default(),
            ordinal: 1,
            checkout: None,
            internal: false,
            agent_title: None,
        });

        let (queued, publisher) = crate::app::workspace_model_sync::model_channel();
        app.workspace_model_tx = queued;
        let unpublished = app
            .create_channel(project, "Unpublished work".into(), Default::default(), None)
            .unwrap();
        let publication = std::iter::from_fn(|| publisher.try_recv().ok())
            .find(|request| matches!(request.edit, ModelEdit::CreateChannel { id, .. } if id == unpublished))
            .expect("the creator queued publication, which the test holds");
        drop(app.select_channel(unpublished));
        drop(app.add_terminal(checkout.to_path_buf()));
        let card = app.durable.cards.last().unwrap().id;
        let state = app.card_state(card).unwrap().clone();
        let CardKind::Terminal(session) = &state.kind else {
            panic!("terminal");
        };
        let session = session.id;
        let editor = CardId::new();
        let mut file = state.clone();
        file.id = editor;
        file.kind = CardKind::Repository(RepositoryView {
            project,
            repository: checkout.to_path_buf(),
            worktree: checkout.to_path_buf(),
            selected_file: None,
            reveal: None,
        });
        let _ = app
            .workspace
            .add_card(
                WorkspaceCard::new(
                    editor,
                    file.title.clone(),
                    CardWidth::Fraction(file.width_fraction),
                )
                .unwrap(),
                app.workspace.cards().len(),
                false,
            )
            .unwrap();
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(file);
        durable
            .channels
            .iter_mut()
            .find(|row| row.id == unpublished)
            .unwrap()
            .cards
            .push(editor);
        Arc::make_mut(&mut app.durable)
            .channels
            .push(crate::model::ProjectChannel {
                id: registered,
                project_id: project,
                title: String::new(),
                title_source: Default::default(),
                ordinal: 1,
                shared: false,
                checkout: None,
                cards: Vec::new(),
                focused: None,
            });

        // Hold the view publication behind the original create as the
        // publisher would. Subsequent requests came from the close.
        std::iter::from_fn(|| publisher.try_recv().ok()).for_each(drop);

        // The peer confirms precisely what the daemon has while the
        // creator's CreateChannel is still held.
        drop(app.apply_workspace_model_update(ModelUpdate::Changed {
            sequence: 11,
            edit: ModelEdit::CloseProject {
                repository: repository.clone(),
            },
            changes: EdgeChanges {
                identity: Some(identity),
                effects: EditEffects {
                    removed_projects: vec![repository.clone()],
                    removed_channels: vec![registered],
                    ..Default::default()
                },
                ..Default::default()
            },
        }));
        assert!(app.workspace_model.project(&repository).is_none());
        assert!(app.workspace_model.channel(registered).is_none());
        assert!(app.durable.channels.iter().all(|row| row.id != registered));
        assert!(app.project_ui.close_in_flight.contains(&project));

        let scope = ProjectSessionScope::new(vec![checkout.to_path_buf()], Vec::new());
        let ownership = app.project_session_ownership(project);
        assert!(!ownership.contains(session, checkout, &scope));
        let generation = app.project_ui.close_generation[&project];
        drop(app.handle_project_action(Action::ProjectSessionsClosed(
            project,
            generation,
            Ok(ProjectSessionClosure { scope, ownership }),
        )));
        assert!(app.sidebar_model.project(project).is_none());
        assert_ne!(app.durable.active_channel, Some(unpublished));
        assert_eq!(app.card_state(card), Some(&state));

        // Release the queued create against the closed project. A final
        // refusal has no metadata effect. Closed snapshots also cannot
        // republish the creation.
        assert!(
            matches!(publication.edit, ModelEdit::CreateChannel { id, .. } if id == unpublished)
        );
        let closed = app.workspace_model.clone();
        drop(app.apply_workspace_model_update(ModelUpdate::Read(closed)));
        assert!(std::iter::from_fn(|| publisher.try_recv().ok()).all(|request| {
            !matches!(request.edit,
                ModelEdit::CreateChannel { id, .. }
                | ModelEdit::SeedView { scope: crate::workspace_model::views::Scope::Channel(id), .. }
                    if id == unpublished)
        }));
        assert!(app.workspace_model.closed_projects.contains(&repository));
        assert_eq!(app.card_state(card), Some(&state));
        let channel_scope = crate::workspace_model::views::Scope::Channel(unpublished);
        assert!(!app.local_view_scopes().contains(&channel_scope));

        // Startup reconstructs the parked ownership from the closed
        // catalog row and the channel still in the workspace snapshot.
        let closed_project = ProjectState {
            id: project,
            repository: repository.clone(),
            name: reopened.name.clone(),
            kind: reopened.kind,
            generation: 1,
            existence: removed_existence("project removed by user"),
        };
        app.project_ui = State::for_workspace(&app.durable, &[closed_project]);
        assert!(!app.local_view_scopes().contains(&channel_scope));

        // A reopened repository gets a fresh local project ID. Recover
        // against its authoritative row, with exactly the saved card.
        let fresh = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            fresh,
            RepositoryId::new(),
            reopened.name.clone(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        ));
        drop(app.apply_workspace_model_update(ModelUpdate::Changed {
            sequence: 12,
            edit: ModelEdit::ReopenProject {
                repository: repository.clone(),
                name: reopened.name.clone(),
                kind: reopened.kind,
            },
            changes: EdgeChanges {
                identity: Some(identity),
                effects: EditEffects {
                    projects: vec![reopened],
                    ..Default::default()
                },
                ..Default::default()
            },
        }));
        let recovered = app
            .durable
            .channels
            .iter()
            .find(|row| row.id == unpublished)
            .unwrap();
        assert_eq!(recovered.project_id, fresh);
        assert!(recovered.cards.contains(&card));
        assert!(recovered.cards.contains(&editor));
        assert!(matches!(
            &app.card_state(editor).unwrap().kind,
            CardKind::Repository(view) if view.project == fresh
        ));
        assert!(matches!(
            app.cards.get(&editor),
            Some(CardRuntime::Repository(runtime)) if runtime.descriptor.project == fresh
        ));
        assert!(
            std::iter::from_fn(|| publisher.try_recv().ok()).any(|request| {
                matches!(request.edit, ModelEdit::CreateChannel { id, .. } if id == unpublished)
            })
        );
        assert!(app.durable.channels.iter().all(|row| row.id != registered));
    });
}

#[test]
fn project_removal_receipt_is_bound_to_its_registry() {
    removal_callback_test(|| {
        use crate::workspace_model::delta::{EditEffects, EditReceipt, ViewRevision};
        let (mut app, repository, _, scope) = removal_receipt_app();
        let before = app.workspace_model.clone();
        drop(app.handle_project_action(Action::RemovedProject {
            repository: repository.clone(),
            request: uuid::Uuid::new_v4(),
            result: Ok(Box::new(EditReceipt {
                identity: uuid::Uuid::new_v4(),
                sequence: 900,
                effects: EditEffects {
                    removed_projects: vec![repository.clone()],
                    closed: vec![CardId::new()],
                    views: vec![ViewRevision {
                        scope,
                        before: Some(10),
                        after: None,
                    }],
                    ..Default::default()
                },
            })),
        }));
        assert_eq!(app.workspace_model, before);
        assert!(!app.project_ui.closed.contains(&repository));
        assert!(app.shared_views.closed.is_empty());
    });
}

#[test]
fn project_removal_conflict_requires_a_fresh_confirmation_of_the_channel_ids() {
    removal_callback_test(|| {
        use crate::workspace_model::ModelChannel;

        let (mut app, repository, identity, _) = removal_receipt_app();
        let project = app.sidebar_model.projects.last().unwrap().id;
        let confirmed = ChannelId::new();
        let replacement = ChannelId::new();
        let row = |id| ModelChannel {
            id,
            repository: repository.clone(),
            title: "Review".into(),
            title_source: Default::default(),
            ordinal: 1,
            checkout: None,
            internal: false,
            agent_title: None,
        };
        app.workspace_model.channels.push(row(confirmed));
        drop(app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: None,
            command: ProjectCommand::Remove,
        }));
        assert_eq!(
            app.project_ui.remove_dialog.as_ref().unwrap().channels,
            [confirmed].into()
        );

        // The count is unchanged, but the confirmation refers to the
        // original channel. Do not update it from observation on confirm.
        app.workspace_model.channels = vec![row(replacement)];
        app.workspace_model.sequence += 1;
        assert_eq!(
            app.project_ui.remove_dialog.as_ref().unwrap().channels,
            [confirmed].into()
        );
        drop(app.handle_project_action(Action::ConfirmRemove));
        let request = app.project_ui.remove_requests[&repository];
        assert!(app.project_ui.remove_dialog.is_none());

        drop(app.handle_project_action(Action::RemovedProject {
            repository: repository.clone(),
            request,
            result: Err(ProjectRemovalError::ChannelsChanged {
                registry: identity,
                channels: Some([replacement].into()),
            }),
        }));
        assert_eq!(
            app.project_ui.remove_dialog.as_ref().unwrap().channels,
            [replacement].into()
        );
        assert!(app.workspace_model.project(&repository).is_some());
        assert!(app.project_ui.closing.is_empty());
        assert!(app.project_ui.removing.is_empty());
        assert!(app.project_ui.remove_requests.is_empty());
        drop(app.handle_project_action(Action::Dismiss));
        assert!(app.project_ui.remove_dialog.is_none());
    });
}

#[test]
fn old_project_removal_callbacks_cannot_clear_a_newer_request() {
    removal_callback_test(|| {
        use crate::workspace_model::delta::{EditEffects, EditReceipt};
        let (mut app, repository, identity, _) = removal_receipt_app();
        let current = uuid::Uuid::new_v4();
        let old = uuid::Uuid::new_v4();
        app.project_ui
            .remove_requests
            .insert(repository.clone(), current);
        app.project_ui
            .removing
            .insert(repository.clone(), vec!["/repo".into()]);
        drop(app.handle_project_action(Action::RemovedProject {
            repository: repository.clone(),
            request: old,
            result: Ok(Box::new(EditReceipt {
                identity,
                sequence: 8,
                effects: EditEffects {
                    removed_projects: vec![repository.clone()],
                    ..Default::default()
                },
            })),
        }));
        drop(app.handle_project_action(Action::RemovedProject {
            repository: repository.clone(),
            request: old,
            result: Err(ProjectRemovalError::Failed("old refusal".into())),
        }));
        assert_eq!(
            app.project_ui.remove_requests.get(&repository),
            Some(&current)
        );
        assert!(app.project_ui.removing.contains_key(&repository));
        assert!(app.workspace_model.project(&repository).is_some());
        let reason = "the daemon closed the connection before responding";
        drop(app.handle_project_action(Action::RemovedProject {
            repository: repository.clone(),
            request: current,
            result: Err(ProjectRemovalError::Failed(reason.into())),
        }));
        assert!(!app.project_ui.remove_requests.contains_key(&repository));
        assert!(!app.project_ui.removing.contains_key(&repository));
        let notice = app.status.take().expect("the current request answers");
        app.report_notice_under(
            notice,
            &crate::daemon_health::State::Unreachable {
                since: std::time::SystemTime::UNIX_EPOCH,
            },
        );
        let notice = &app.notices.recent().next().unwrap().notice;
        assert_eq!(notice.message, "Could not remove project");
        assert_eq!(
            notice.details.as_deref(),
            Some(
                "Try again once cagents reconnects.\nthe daemon closed the connection before responding"
            )
        );
    });
}

#[test]
fn project_cleanup_transport_failure_answers_only_a_local_removal() {
    use crate::app::tests::{DAEMON_OUTAGE, DAEMON_OUTAGE_ERROR};

    removal_callback_test(|| {
        for confirmed in [false, true] {
            let (mut app, repository, _, _) = removal_receipt_app();
            let project = app.sidebar_model.projects[0].id;
            if confirmed {
                app.project_ui
                    .confirmed_local_channels
                    .insert(repository.clone(), BTreeSet::new());
            }
            drop(app.close_shared_project(&repository, &[]));
            let generation = app.project_ui.close_generation[&project];
            drop(app.handle_project_action(Action::ProjectSessionsClosed(
                project,
                generation,
                Err(DAEMON_OUTAGE_ERROR.into()),
            )));
            assert!(app.project_ui.close_failed.contains(&project));
            let notice = app.status.take().unwrap();
            assert_eq!(notice.replaced_by(&DAEMON_OUTAGE), !confirmed);

            // A peer's failed cleanup can be retried in this window.
            if !confirmed {
                drop(app.ask_project_removal(project, BTreeSet::new()));
                drop(app.handle_project_action(Action::ConfirmRemove));
                drop(app.handle_project_action(Action::ProjectSessionsClosed(
                    project,
                    generation,
                    Err(DAEMON_OUTAGE_ERROR.into()),
                )));
                assert!(!app.status.take().unwrap().replaced_by(&DAEMON_OUTAGE));
            }
        }
    });
}

#[test]
fn channel_cleanup_transport_failure_answers_the_confirmed_project_removal() {
    use crate::app::tests::{DAEMON_OUTAGE, DAEMON_OUTAGE_ERROR};

    removal_callback_test(|| {
        let (mut app, channel, _, _) =
            super::super::channel_ui::tests::channel_with_a_conversation();
        let project = app.sidebar_model.projects[0].id;
        let repository = app.sidebar_model.projects[0].repository.clone();
        app.project_ui
            .confirmed_local_channels
            .insert(repository.clone(), BTreeSet::from([channel]));
        drop(app.close_shared_project(&repository, &[channel]));
        assert!(app.project_cleanup_requested_here(project));
        drop(
            app.handle_channel_ui(super::super::channel_ui::Action::SessionsClosed(
                channel,
                app.channel_ui.close_operation(channel),
                Err(DAEMON_OUTAGE_ERROR.into()),
            )),
        );
        let notice = app.status.take().expect("failed channel cleanup");
        assert_eq!(notice.key, Some(NoticeKey::ChannelDelete(channel)));
        assert!(!notice.replaced_by(&DAEMON_OUTAGE));
    });
}

fn removal_lsp_app() -> (Cagents, tempfile::TempDir, Target) {
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().join("repository");
    let worktree = root.path().join("linked");
    std::fs::create_dir_all(&repository).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), Some("main".into()));
    let linked =
        SidebarWorktree::from_durable(WorktreeId::new(), worktree.clone(), Some("feature".into()));
    let mut app = super::super::tests::context_inspector_test_app(false);
    let project = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "repo".into(),
        repository.clone(),
        vec![primary, linked.clone()],
        vec![],
    ));
    let servers = vec![crate::settings::LanguageServerSettings {
        id: "removal-callback".into(),
        languages: vec![crate::settings::LanguageServerLanguage {
            language_id: "rust".into(),
            extensions: vec!["rs".into(), "txt".into()],
        }],
        // Discovery is deliberately not delivered in these synchronous
        // callback cases. The real pending registration is enough; this
        // command is never started. Framed session retirement is tested by LSP.
        command: vec!["unused-before-discovery-delivery".into()],
        root_markers: vec![],
        initialization_options: None,
    }];
    app.settings.language_servers = servers.clone();
    app.lsp_ui.manager = LspManager::new(servers);
    (
        app,
        root,
        Target {
            project,
            worktree: Some(linked.id),
            repository,
            path: worktree,
            label: "feature".into(),
        },
    )
}

fn removal_editor(app: &mut Cagents, target: &Target, dirty: bool) -> (CardId, LspDocumentId) {
    removal_editor_at(app, target, dirty, "main.rs")
}

fn removal_editor_at(
    app: &mut Cagents,
    target: &Target,
    dirty: bool,
    file: &str,
) -> (CardId, LspDocumentId) {
    let card = removal_pane(app, target, dirty, file);
    let doc = app.lsp_document(card).unwrap();
    assert_eq!(app.lsp_ui.manager.status(doc), LspStatus::Starting);
    (card, doc)
}

fn removal_pane(app: &mut Cagents, target: &Target, dirty: bool, file: &str) -> CardId {
    let card = CardId::new();
    let mut runtime = if dirty {
        repository_widget::RepositoryRuntime::dirty_fixture(card)
    } else {
        repository_widget::RepositoryRuntime::open_fixture(card, file, "replacement buffer\n").0
    };
    let selected = runtime.selected_path().unwrap().to_owned();
    let view = RepositoryView {
        project: target.project,
        repository: target.repository.clone(),
        worktree: target.path.clone(),
        selected_file: Some(selected.clone()),
        reveal: None,
    };
    runtime.descriptor = view.clone();
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(runtime)));
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(CardState {
        id: card,
        generation: durable.generation,
        title: "Editor".into(),
        width_fraction: 0.7,
        existence: Existence::Open,
        kind: CardKind::Repository(view),
    });
    durable.card_scopes.insert(card, target.path.clone());
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    drop(app.open_lsp_document(
        card,
        &target.path.join(selected),
        &target.path,
        1,
        &"buffer\n".into(),
    ));
    card
}

/// A window on no worktree, as when the candidates list is open before
/// any project is chosen, stays there when a worktree it isn't showing
/// is deleted: the deletion has nothing of the window's to retire.
#[test]
fn deleting_a_worktree_leaves_a_window_on_no_worktree_where_it_is() {
    let (mut app, _root, target) = removal_lsp_app();
    assert_eq!(app.active_workspace, None);
    drop(app.open_candidates(None));
    let list = app.workspace.focused();
    let capture = app.capture_worktree_removal(&target);
    std::fs::remove_dir(&target.path).unwrap();
    drop(app.handle_project_action(Action::Deleted {
        target,
        capture: Box::new(capture),
        result: Ok(()),
    }));
    assert_eq!(
        app.active_workspace, None,
        "the window stays on no worktree"
    );
    assert!(list.is_some() && app.workspace.focused() == list);
    assert!(app.work_ui.shows_candidates());
}

#[test]
fn deleting_a_worktree_recovers_its_unsent_chat_in_the_surviving_checkout() {
    let (mut app, _root, target) = removal_lsp_app();
    drop(app.new_native_chat(crate::agent::Provider::Claude, Some(target.path.clone())));
    let chat = app.workspace.focused().unwrap();
    super::super::chat_ui::tests::write(&mut app, chat, "Worktree draft");
    let CardKind::Chat(source) = &mut app.card_state_mut(chat).unwrap().kind else {
        unreachable!();
    };
    source
        .launch
        .recipe
        .arguments
        .extend(["--mcp-config".into(), "removed-worktree-tools.json".into()]);
    let capture = app.capture_worktree_removal(&target);
    std::fs::remove_dir(&target.path).unwrap();
    let repository = target.repository.clone();
    drop(app.handle_project_action(Action::Deleted {
        target,
        capture: Box::new(capture),
        result: Ok(()),
    }));
    assert!(!app.card_state(chat).unwrap().existence.is_open());
    assert_eq!(
        app.persistent_workspace().kept_chat_drafts[&chat].text,
        "Worktree draft"
    );

    drop(app.select_worktree(repository.clone(), false));
    drop(app.run_workspace_command(
        crate::workspace_widget::GlobalShortcut::ReopenPane,
        keyboard::Modifiers::empty(),
    ));
    let reopened = app.workspace.focused().unwrap();
    assert_ne!(reopened, chat);
    assert!(!app.chat_start_pending(reopened));
    let CardKind::Chat(session) = &app.card_state(reopened).unwrap().kind else {
        panic!("expected a new chat draft");
    };
    assert_eq!(session.launch.recipe.working_directory, repository);
    assert!(
        !session
            .launch
            .recipe
            .arguments
            .iter()
            .any(|arg| arg == "removed-worktree-tools.json")
    );
    let saved = app.persistent_workspace();
    assert_eq!(saved.chat_drafts[&reopened], "Worktree draft");
    assert!(!saved.kept_chat_drafts.contains_key(&chat));
}

#[test]
fn removing_a_project_keeps_an_unstarted_chat_in_the_window_store() {
    let (mut app, _root, target) = removal_lsp_app();
    drop(app.new_native_chat(
        crate::agent::Provider::Claude,
        Some(target.repository.clone()),
    ));
    let chat = app.workspace.focused().unwrap();
    super::super::chat_ui::tests::write(&mut app, chat, "Project draft");

    let closure = ProjectSessionClosure {
        scope: app.project_session_scope(target.project),
        ownership: app.project_session_ownership(target.project),
    };
    app.project_ui
        .closing
        .insert(target.project, target.repository);
    drop(app.finish_closed_project(target.project, closure));
    assert!(!app.card_state(chat).unwrap().existence.is_open());
    assert!(app.recently_closed.is_empty());
    assert_eq!(
        app.persistent_workspace().kept_chat_drafts[&chat].text,
        "Project draft"
    );
    assert!(app.kept_chat_entry(chat).is_some());
}

/// A pane refused language tools for another pane's file can still take
/// them once that owner's worktree is gone.
#[test]
fn a_pane_refused_language_tools_recovers_after_the_owner_is_removed() {
    removal_callback_test(|| {
        let (mut app, _root, target) = removal_lsp_app();
        let (owner, _) = removal_editor(&mut app, &target, false);
        let capture = app.capture_worktree_removal(&target);
        let refused = removal_pane(&mut app, &target, false, "main.rs");
        assert_eq!(app.lsp_document(refused), None);
        drop(app.update(Message::ProjectUi(Action::Deleted {
            target,
            capture: Box::new(capture),
            result: Ok(()),
        })));
        assert_eq!(app.lsp_document(owner), None);
        drop(app.update(Message::ContextInspector(
            InspectorAction::RestartLanguageServer(refused),
        )));
        assert!(app.lsp_document(refused).is_some());
    });
}

#[test]
fn worktree_removal_callback_retires_only_original_documents_and_preserves_same_worktree_successor()
{
    removal_callback_test(|| {
        let (mut app, _root, target) = removal_lsp_app();
        let (original, old_doc) = removal_editor(&mut app, &target, false);
        let empty = CardId::new();
        let view = RepositoryView {
            project: target.project,
            repository: target.repository.clone(),
            worktree: target.path.clone(),
            selected_file: None,
            reveal: None,
        };
        let mut empty_state = app.card_state(original).unwrap().clone();
        empty_state.id = empty;
        empty_state.kind = CardKind::Repository(view.clone());
        Arc::make_mut(&mut app.durable).cards.push(empty_state);
        app.cards.insert(
            empty,
            CardRuntime::Repository(Box::new(
                repository_widget::RepositoryRuntime::file_list_fixture(view, &[]),
            )),
        );
        let capture = app.capture_worktree_removal(&target);
        // Another file: one file's language tools have one owning pane.
        let (successor, new_doc) = removal_editor_at(&mut app, &target, false, "lib.rs");
        let before = app.card_state(successor).unwrap().clone();
        let scope = app.durable.card_scopes[&successor].clone();
        let action = Action::Deleted {
            target,
            capture: Box::new(capture),
            result: Ok(()),
        };
        drop(app.update(Message::ProjectUi(action)));
        assert_eq!(app.lsp_ui.manager.status(old_doc), LspStatus::Disabled);
        assert!(
            !app.card_state(empty).unwrap().existence.is_open(),
            "unchanged captured empty card is retired"
        );
        assert!(!app.cards.contains_key(&empty));
        assert_eq!(app.lsp_document(original), None);
        assert!(
            app.card_state(original).unwrap().existence.is_open(),
            "the original loaded buffer remains recoverable"
        );
        assert_eq!(app.lsp_ui.manager.status(new_doc), LspStatus::Starting);
        assert_eq!(app.lsp_document(successor), Some(new_doc));
        let current = app.card_state(successor).unwrap();
        assert_eq!(current.kind, before.kind);
        assert_eq!(current.generation, before.generation);
        assert!(current.existence.is_open());
        assert_eq!(app.durable.card_scopes.get(&successor), Some(&scope));
        let runtime = crate::app::tests::repository_runtime(&app, successor);
        assert_eq!(runtime.lsp_document(), Some(new_doc));
        assert_eq!(
            runtime.editor_text().as_deref(),
            Some("replacement buffer\n")
        );
    });
}

#[test]
fn merged_worktree_notice_fingerprint_tracks_reported_checkout_changes() {
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().join("repo");
    std::fs::create_dir(&repository).unwrap();
    git(&repository, &["init", "-q", "-b", "main"]);
    std::fs::write(repository.join(".gitignore"), ".env*\ntarget/\n.next/\n").unwrap();
    std::fs::write(repository.join("README.md"), "fixture\n").unwrap();
    git(&repository, &["add", "."]);
    git(&repository, &["commit", "-q", "-m", "init"]);
    let service = crate::repository::RepositoryService::system("git");
    let head = || {
        service
            .resolve_head(&repository, &crate::process::CancellationToken::new())
            .unwrap()
            .unwrap()
            .to_string()
    };
    let source = crate::github::GitHubRepoKey::new("github.com", None, "fixture", "repo").unwrap();
    let mut request = crate::worktree_cleanup::RemovalRequest {
        repository: repository.clone(),
        path: repository.clone(),
        branch: "main".into(),
        head_oid: head(),
        source_repository: source.clone(),
        pull_request: crate::github::PullRequestKey {
            repository: source,
            number: 1,
        },
    };
    let checked = |request: &crate::worktree_cleanup::RemovalRequest, created| {
        let MergedWorktreeInspection::Checked {
            contents,
            fingerprint,
        } = inspect_merged_worktree_notice(request, Some(created))
        else {
            panic!("the checkout must be inspected");
        };
        (contents, fingerprint)
    };
    let (contents, clean) = checked(&request, 1);
    assert!(!contents.uncommitted);
    assert!(contents.ignored.is_empty());
    for cache in ["target/debug", ".next"] {
        std::fs::create_dir_all(repository.join(cache)).unwrap();
        std::fs::write(repository.join(cache).join("artifact"), "x").unwrap();
    }
    assert_eq!(checked(&request, 1).1, clean);
    assert_ne!(checked(&request, 2).1, clean);

    std::fs::write(repository.join(".env"), "SECRET=1\n").unwrap();
    std::fs::write(repository.join("README.md"), "edited\n").unwrap();
    let (contents, edited) = checked(&request, 1);
    assert_ne!(edited, clean);
    assert!(contents.uncommitted);
    assert_eq!(contents.ignored, vec![".env".to_owned()]);
    std::fs::write(repository.join(".env.other"), "SECRET=2\n").unwrap();
    assert_ne!(checked(&request, 1).1, edited);

    git(&repository, &["commit", "-q", "-am", "second"]);
    assert!(matches!(
        inspect_merged_worktree_notice(&request, Some(1)),
        MergedWorktreeInspection::Changed
    ));
    request.head_oid = head();
    assert_ne!(checked(&request, 1).1, clean);
    request.path = repository.join("missing");
    assert!(matches!(
        inspect_merged_worktree_notice(&request, Some(1)),
        MergedWorktreeInspection::Unavailable
    ));
}

#[test]
fn merged_worktree_notice_names_what_deletion_would_discard() {
    let contents = |uncommitted, ignored: Vec<String>| MergedWorktreeContents {
        uncommitted,
        ignored,
    };
    let clean = merged_worktree_notice("feature", Some(&contents(false, Vec::new())));
    assert!(
        clean
            .message
            .contains("delete its worktree from its menu in Projects")
    );
    assert!(!clean.message.contains("kept"));
    assert_eq!(clean.details, None);

    let dirty = merged_worktree_notice("feature", Some(&contents(true, Vec::new())));
    assert!(
        dirty
            .message
            .contains("still has uncommitted changes, which deleting it")
    );

    let unknown = merged_worktree_notice("feature", None);
    assert!(unknown.message.contains("could not be checked"));
    assert!(!unknown.message.contains("delete its worktree from"));

    let files: Vec<String> = (0..60).map(|index| format!("file-{index}.db")).collect();
    let many = merged_worktree_notice("feature", Some(&contents(true, files)));
    assert!(many.message.contains(
        "uncommitted changes and ignored files (file-0.db, file-1.db, file-2.db and 57 more)"
    ));
    let details = many.details.unwrap();
    assert_eq!(details.lines().count(), 51);
    assert!(details.starts_with("file-0.db\n"));
    assert!(details.ends_with("file-49.db\n… and 10 more"));
}

#[test]
fn merged_worktree_notice_keeps_editor_documents_and_cards() {
    removal_callback_test(|| {
        let (mut app, _root, target) = removal_lsp_app();
        let (original, original_doc) = removal_editor(&mut app, &target, false);
        let (successor, successor_doc) = removal_editor(&mut app, &target, true);
        let states = [original, successor].map(|id| app.card_state(id).unwrap().clone());
        let source =
            crate::github::GitHubRepoKey::new("github.com", None, "fixture", "repo").unwrap();
        app.sidebar_model.projects[0]
            .worktrees
            .iter_mut()
            .find(|row| Some(row.id) == target.worktree)
            .unwrap()
            .head_repository = Some(source.clone());
        let request = crate::worktree_cleanup::RemovalRequest {
            repository: target.repository.clone(),
            path: target.path.clone(),
            branch: "feature".into(),
            head_oid: "a".repeat(40),
            source_repository: source.clone(),
            pull_request: crate::github::PullRequestKey {
                repository: source,
                number: 1,
            },
        };
        app.project_ui.automatic_attempts.insert(
            target.worktree.unwrap(),
            AutomaticAttempt {
                project: target.project,
                generation: 1,
                at: Instant::now(),
                request: request.clone(),
                created_at_unix_ms: None,
                retained: false,
            },
        );
        drop(app.update(Message::ProjectUi(Action::MergedWorktreeKept {
            target: target.clone(),
            generation: 1,
            request: Box::new(request),
            inspection: Box::new(checked_notice(vec![".env".into()])),
        })));
        assert!(app.project_ui.automatic_attempts[&target.worktree.unwrap()].retained);
        assert!(app.project_ui.deletions.is_empty());
        assert!(row(&app, target.worktree.unwrap()).is_some());
        for state in states {
            assert_eq!(app.card_state(state.id).unwrap(), &state);
            assert!(app.cards.contains_key(&state.id));
        }
        assert_eq!(app.lsp_document(original), Some(original_doc));
        assert_eq!(app.lsp_document(successor), Some(successor_doc));
        assert_eq!(app.lsp_ui.manager.status(original_doc), LspStatus::Starting);
        assert_eq!(
            app.lsp_ui.manager.status(successor_doc),
            LspStatus::Starting
        );
    });
}

#[test]
fn worktree_removal_callback_retains_dirty_buffer_but_clears_original_language_state() {
    removal_callback_test(|| {
        let (mut app, _root, target) = removal_lsp_app();
        let (card, doc) = removal_editor(&mut app, &target, true);
        let capture = app.capture_worktree_removal(&target);
        app.lsp_ui.contexts.get_mut(&card).unwrap().failure = Some("old attachment failure".into());
        drop(app.update(Message::ProjectUi(Action::Deleted {
            target,
            capture: Box::new(capture),
            result: Ok(()),
        })));
        assert_eq!(app.lsp_ui.manager.status(doc), LspStatus::Disabled);
        assert!(!app.lsp_ui.documents.contains_key(&doc));
        assert!(app.lsp_ui.contexts[&card].failure.is_none());
        assert!(app.card_state(card).unwrap().existence.is_open());
        let runtime = crate::app::tests::repository_runtime(&app, card);
        assert!(runtime.is_dirty());
        assert_eq!(runtime.editor_text().as_deref(), Some("unsaved\n"));
        assert_eq!(runtime.lsp_document(), None);
    });
}

#[test]
fn worktree_removal_callback_failure_retains_owner_and_old_success_cannot_clear_reopened_card() {
    removal_callback_test(|| {
        let (mut app, _root, target) = removal_lsp_app();
        let (card, original_doc) = removal_editor(&mut app, &target, false);
        let capture = app.capture_worktree_removal(&target);
        drop(app.update(Message::ProjectUi(Action::Deleted {
            target: target.clone(),
            capture: Box::new(capture.clone()),
            result: Err("removal refused".into()),
        })));
        assert_eq!(app.lsp_ui.manager.status(original_doc), LspStatus::Starting);
        assert_eq!(app.lsp_document(card), Some(original_doc));
        assert!(app.card_state(card).unwrap().existence.is_open());
        drop(app.open_lsp_document(
            card,
            &target.path.join("main.rs"),
            &target.path,
            2,
            &"new incarnation\n".into(),
        ));
        let reopened = app.lsp_document(card).unwrap();
        assert_ne!(original_doc, reopened);
        assert_eq!(app.lsp_ui.manager.status(original_doc), LspStatus::Disabled);
        drop(app.update(Message::ProjectUi(Action::Deleted {
            target,
            capture: Box::new(capture),
            result: Ok(()),
        })));
        assert_eq!(app.lsp_ui.manager.status(reopened), LspStatus::Starting);
        assert_eq!(app.lsp_document(card), Some(reopened));
        assert_eq!(app.lsp_ui.documents.get(&reopened), Some(&card));
        assert!(app.card_state(card).unwrap().existence.is_open());
        let runtime = crate::app::tests::repository_runtime(&app, card);
        assert_eq!(runtime.lsp_document(), Some(reopened));
    });
}

#[test]
fn worktree_removal_callback_retires_original_terminal_after_normal_exit() {
    removal_callback_test(|| {
        for (changed_source, changed_generation) in [(false, false), (true, false), (false, true)] {
            let (mut app, _root, target) = removal_lsp_app();
            let mut card = super::super::tests::terminal_card_state();
            let id = card.id;
            let CardKind::Terminal(session) = &mut card.kind else {
                panic!("terminal fixture")
            };
            session.launch.working_directory = target.path.clone();
            session.continuity = TerminalContinuity::Live {
                host_session_id: "removal-fixture".into(),
                boot_id: "removal-boot".into(),
                host_incarnation: "removal-host".into(),
            };
            let original = card.kind.clone();
            let durable = Arc::make_mut(&mut app.durable);
            durable.cards.push(card);
            durable.card_scopes.insert(id, target.path.clone());
            app.set_residency(id, Residency::Hot);
            app.cards.insert(id, CardRuntime::Loading);
            app.workspace = Cagents::rebuild_workspace(&app.durable);
            let capture = app.capture_worktree_removal(&target);
            assert_eq!(capture.cards.len(), 1);

            if changed_source {
                let CardKind::Terminal(session) = &mut app.card_state_mut(id).unwrap().kind else {
                    unreachable!()
                };
                session.id = TerminalId::new();
            }
            if changed_generation {
                app.card_state_mut(id).unwrap().generation += 1;
            }
            // This is the production transition used by Completed and
            // nonclean Exited events, before the queued Deleted callback.
            app.retire_ended_terminal(id, 0, None, true);
            assert_ne!(app.card_state(id).unwrap().kind, original);
            assert!(matches!(app.cards.get(&id), Some(CardRuntime::Loading)));
            assert!(matches!(
                app.card_state(id).unwrap().kind,
                CardKind::Terminal(TerminalSession {
                    continuity: TerminalContinuity::RelaunchAvailable { .. },
                    ..
                })
            ));
            drop(app.update(Message::ProjectUi(Action::Deleted {
                target: target.clone(),
                capture: Box::new(capture),
                result: Ok(()),
            })));
            let replacement = changed_source || changed_generation;
            assert_eq!(app.card_state(id).unwrap().existence.is_open(), replacement);
            assert_eq!(app.cards.contains_key(&id), replacement);
            assert_eq!(app.durable.card_scopes.contains_key(&id), replacement);
            if replacement {
                assert_eq!(app.durable.card_scopes.get(&id), Some(&target.path));
            }
        }
    });
}

/// A window with session storage and one project at `repository` whose
/// linked worktree is `linked`, both of them saved.
pub(in crate::app) fn deletable_app(
    repository: &Path,
    linked: &SidebarWorktree,
    primary: &SidebarWorktree,
) -> (Cagents, tempfile::TempDir, ProjectId) {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let directory = tempfile::tempdir().unwrap();
    let (session, _) = SessionRuntime::open(
        directory.path().join("state.sqlite3"),
        crate::model::BootId::new("test"),
    )
    .unwrap();
    let project = ProjectId::new();
    session.save_project(ProjectState {
        kind: Default::default(),
        id: project,
        generation: 0,
        name: "repo".into(),
        repository: repository.to_path_buf(),
        existence: Existence::Open,
    });
    app.session = Some(session);
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "repo".into(),
        repository.to_path_buf(),
        vec![primary.clone(), linked.clone()],
        Vec::new(),
    ));
    (app, directory, project)
}

#[test]
fn shared_project_removal_wait_leaves_the_confirmation_intact() {
    let repository = PathBuf::from("/repo/.git");
    let primary = SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None);
    let linked = SidebarWorktree::from_durable(WorktreeId::new(), "/repo/linked".into(), None);
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    drop(app.ask_project_removal(project, BTreeSet::new()));
    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));

    assert_eq!(app.handle_project_action(Action::ConfirmRemove).units(), 0);
    assert!(app.project_ui.remove_dialog.is_some());
    assert!(app.project_ui.removing.is_empty());
    assert!(app.sidebar_model.project(project).is_some());
}

#[test]
fn worktree_deletion_transport_failure_stays_visible_and_retryable() {
    use crate::app::tests::{DAEMON_OUTAGE, DAEMON_OUTAGE_ERROR};

    let primary = SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None);
    let linked = SidebarWorktree::from_durable(WorktreeId::new(), "/repo/linked".into(), None);
    let (mut app, _directory, project) = deletable_app(Path::new("/repo/.git"), &linked, &primary);
    let target = app.project_target(project, Some(linked.id)).unwrap();
    let capture = app.capture_worktree_removal(&target);
    app.project_ui.deletions.insert(
        linked.id,
        Deletion {
            target: target.clone(),
            started_at: Instant::now(),
            failure: None,
        },
    );
    drop(app.handle_project_action(Action::Deleted {
        target,
        capture: Box::new(capture),
        result: Err(DAEMON_OUTAGE_ERROR.into()),
    }));

    let notice = app.status.take().unwrap();
    assert!(notice.message.starts_with("Could not delete "));
    assert!(!notice.replaced_by(&DAEMON_OUTAGE));
    assert_eq!(
        app.project_ui.deletions[&linked.id].failure,
        Some(DeletionFailure::retry(DAEMON_OUTAGE_ERROR))
    );
}

#[test]
fn a_worktree_delete_waiting_on_sessions_releases_only_its_original_attempt() {
    for replaced in [false, true] {
        let repository = PathBuf::from("/repo/.git");
        let primary = SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None);
        let linked = SidebarWorktree::from_durable(WorktreeId::new(), "/repo/linked".into(), None);
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        let target = app.project_target(project, Some(linked.id)).unwrap();
        let capture = app.capture_worktree_removal(&target);
        let started_at = Instant::now();
        app.project_ui.deletions.insert(
            linked.id,
            Deletion {
                started_at,
                target: target.clone(),
                failure: None,
            },
        );
        app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));

        assert_eq!(
            app.handle_project_action(Action::AwaitSessions(target, Box::new(capture)))
                .units(),
            0
        );
        assert!(
            app.project_ui
                .held_worktree_deletions
                .contains_key(&linked.id)
        );
        if replaced {
            app.project_ui
                .deletions
                .get_mut(&linked.id)
                .unwrap()
                .started_at = started_at + Duration::from_secs(1);
        }

        app.set_workspace_reopening(None);
        assert_eq!(
            app.resume_workspace_worktree_deletions().units() > 0,
            !replaced
        );
        assert_eq!(app.resume_workspace_worktree_deletions().units(), 0);
    }
}

/// A deletion held while the workspace reopened, then refused because
/// the workspace changed, was never confirmed for what is there now: its
/// row asks again rather than running it.
#[test]
fn a_held_worktree_delete_refused_for_a_changed_workspace_asks_again() {
    let repository = PathBuf::from("/repo/.git");
    let primary = SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None);
    let linked = SidebarWorktree::from_durable(WorktreeId::new(), "/repo/linked".into(), None);
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    let target = app.project_target(project, Some(linked.id)).unwrap();
    let capture = app.capture_worktree_removal(&target);
    app.project_ui.deletions.insert(
        linked.id,
        Deletion {
            started_at: Instant::now(),
            target: target.clone(),
            failure: None,
        },
    );
    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
    drop(app.handle_project_action(Action::AwaitSessions(target, Box::new(capture))));
    app.workspace_model.identity = uuid::Uuid::new_v4();
    app.set_workspace_reopening(None);

    assert_eq!(app.resume_workspace_worktree_deletions().units(), 0);
    let failure = app.project_ui.deletions[&linked.id]
        .failure
        .clone()
        .unwrap();
    assert!(failure.reconfirm, "{failure:?}");
    assert!(
        failure
            .described()
            .ends_with("Retry delete asks you to confirm again.")
    );

    drop(app.handle_project_action(Action::RetryDelete(linked.id)));
    assert!(!app.project_ui.is_deleting(linked.id));
    assert_eq!(
        app.project_ui.dialog.as_ref().unwrap().failure.as_deref(),
        Some(failure.confirming().as_str())
    );
}

#[test]
fn a_new_pane_requires_confirmation_even_if_a_held_deletion_was_also_blocked() {
    let repository = PathBuf::from("/repo/.git");
    let primary = SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None);
    let linked = SidebarWorktree::from_durable(WorktreeId::new(), "/repo/linked".into(), None);
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
    let target = app.project_target(project, Some(linked.id)).unwrap();
    drop(app.start_worktree_deletion(target));

    let pane = CardId::new();
    let url = "https://example.test".parse::<url::Url>().unwrap();
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(CardState {
        id: pane,
        generation: durable.generation,
        title: "Browser".into(),
        width_fraction: 1.0,
        existence: Existence::Open,
        kind: CardKind::Browser(crate::model::BrowserSession {
            id: crate::model::BrowserId::new(),
            current_url: url.clone(),
            history: vec![url],
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
        }),
    });
    durable.card_scopes.insert(pane, linked.path.clone());
    app.sidebar_model.projects[0].worktrees[1].locked = true;
    app.set_workspace_reopening(None);

    assert_eq!(app.resume_workspace_worktree_deletions().units(), 0);
    assert!(
        app.project_ui.deletions[&linked.id]
            .failure
            .as_ref()
            .unwrap()
            .reconfirm
    );
    app.sidebar_model.projects[0].worktrees[1].locked = false;
    drop(app.handle_project_action(Action::RetryDelete(linked.id)));
    assert!(app.project_ui.dialog.is_some());
    assert!(!app.project_ui.is_deleting(linked.id));
}

fn checked_notice(ignored: Vec<String>) -> MergedWorktreeInspection {
    MergedWorktreeInspection::Checked {
        contents: MergedWorktreeContents {
            uncommitted: false,
            ignored,
        },
        fingerprint: "a".repeat(64),
    }
}

pub(in crate::app) fn pending_merged_notice(app: &Cagents, id: WorktreeId) -> Option<Action> {
    let attempt = app.project_ui.automatic_attempts.get(&id)?;
    (!attempt.retained).then_some(Action::MergedWorktreeKept {
        target: app.project_target(attempt.project, Some(id))?,
        generation: attempt.generation,
        request: Box::new(attempt.request.clone()),
        inspection: Box::new(checked_notice(Vec::new())),
    })
}

fn row(app: &Cagents, id: WorktreeId) -> Option<&SidebarWorktree> {
    app.sidebar_model
        .projects
        .iter()
        .flat_map(|project| &project.worktrees)
        .find(|worktree| worktree.id == id)
}

#[test]
fn automatic_retention_keeps_the_row_catalog_and_confirmation_boundary() {
    let repository = PathBuf::from("/repo");
    let mut linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join("worktrees/feature"),
        Some("feature".into()),
    );
    let source = crate::github::GitHubRepoKey::new("github.com", None, "fixture", "repo").unwrap();
    linked.head_repository = Some(source.clone());
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), Some("main".into()));
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    app.settings.notify_merged_worktrees = true;
    app.repository_load
        .review_repositories
        .insert(project, source);
    let mut record = WorktreeRecord {
        id: linked.id,
        path: linked.path.clone(),
        created_at_unix_ms: None,
        head_oid: Some("a".repeat(40)),
        branch: Some("refs/heads/feature".into()),
        detached: false,
        bare: false,
        lock: Default::default(),
        prunable_reason: None,
    };
    let mut pr: crate::github::PullRequest = serde_json::from_value(serde_json::json!({
        "number": 1, "title": "Fixture", "state": "MERGED",
        "headRepository": {"name": "repo"}, "headRepositoryOwner": {"login": "fixture"},
        "headRefName": "feature", "headRefOid": "a".repeat(40), "baseRefName": "main",
        "updatedAt": "2026-10-28T00:00:00Z", "url": "https://github.com/fixture/repo/pull/1"
    }))
    .unwrap();
    app.session
        .as_ref()
        .unwrap()
        .save_worktrees([WorktreeState {
            id: linked.id,
            project_id: project,
            generation: 0,
            path: linked.path.clone(),
            branch: Some("feature".into()),
            existence: Existence::Open,
        }]);
    // Exercise the real eligibility path and its synchronous pending
    // state, without polling the future or contacting gh/the daemon. The
    // worktree being the active workspace must not suppress a notice that
    // removes nothing.
    app.active_workspace = Some(linked.path.clone());
    drop(app.cleanup_merged_worktree_task(project, Some(&[(record.clone(), None)]), [&pr], &[]));
    assert!(app.project_ui.automatic_attempts.contains_key(&linked.id));
    assert!(app.project_ui.deletions.is_empty());
    assert_eq!(row(&app, linked.id).unwrap().deletion, None);
    assert!(!app.project_ui.is_deleting(linked.id));
    assert!(!app.project_ui.deletion_running());
    assert!(!app.project_ui.deleting_directory(&linked.path));
    let target = app.project_target(project, Some(linked.id)).unwrap();
    let request = app.project_ui.automatic_attempts[&linked.id]
        .request
        .clone();
    let generation = app.project_ui.automatic_attempts[&linked.id].generation;
    // A row replacement invalidates the queued notice even before a new
    // eligibility pass has had a chance to replace its attempt identity.
    let notice_before = app.status.as_ref().map(|notice| notice.message.clone());
    app.sidebar_model.projects[0]
        .worktrees
        .iter_mut()
        .find(|row| row.id == linked.id)
        .unwrap()
        .branch = Some("replacement".into());
    drop(app.handle_project_action(Action::MergedWorktreeKept {
        target: target.clone(),
        generation,
        request: Box::new(request.clone()),
        inspection: Box::new(checked_notice(Vec::new())),
    }));
    assert!(!app.project_ui.automatic_attempts[&linked.id].retained);
    assert_eq!(
        app.status.as_ref().map(|notice| notice.message.clone()),
        notice_before
    );
    app.sidebar_model.projects[0]
        .worktrees
        .iter_mut()
        .find(|row| row.id == linked.id)
        .unwrap()
        .branch = Some("feature".into());
    drop(app.handle_project_action(Action::MergedWorktreeKept {
        target: target.clone(),
        generation,
        request: Box::new(request.clone()),
        inspection: Box::new(checked_notice(vec![".env".into(), "data.db".into()])),
    }));
    assert_eq!(row(&app, linked.id).unwrap().path, linked.path);
    assert_eq!(row(&app, linked.id).unwrap().deletion, None);
    assert!(app.project_ui.deletions.is_empty());
    let notice = app.status.as_ref().unwrap();
    assert!(notice.message.contains("is merged"));
    assert!(notice.message.contains("ignored files (.env, data.db)"));
    assert_eq!(notice.details, None);
    let session = app.session.as_ref().unwrap();
    session.flush(Duration::from_secs(5)).unwrap();
    let retained = session
        .operation_store()
        .load_worktree(linked.id)
        .unwrap()
        .unwrap();
    assert!(retained.existence.is_open());
    assert_eq!(retained.path, linked.path);
    assert_eq!(retained.branch.as_deref(), Some("feature"));

    // Retention is tied to the exact binding, not a thirty-second backoff.
    // Repeated eligible refreshes must not start work or churn the notice.
    app.project_ui
        .automatic_attempts
        .get_mut(&linked.id)
        .unwrap()
        .at = Instant::now() - Duration::from_secs(60);
    let attempted_at = app.project_ui.automatic_attempts[&linked.id].at;
    let notice = app.status.as_ref().unwrap().message.clone();
    for _ in 0..2 {
        drop(app.cleanup_merged_worktree_task(
            project,
            Some(&[(record.clone(), None)]),
            [&pr],
            &[],
        ));
        assert!(app.project_ui.deletions.is_empty());
        assert_eq!(
            app.project_ui.automatic_attempts[&linked.id].at,
            attempted_at
        );
        assert_eq!(app.status.as_ref().unwrap().message, notice);
    }

    // A fresh window can inspect the same checkout. The saved exact
    // acknowledgment suppresses the newly completed inspection there.
    let fingerprint = app
        .status
        .take()
        .unwrap()
        .merged_worktree_fingerprint
        .unwrap();
    assert!(
        app.project_ui
            .acknowledged_merged_worktree_notices
            .is_empty()
    );
    app.project_ui
        .acknowledged_merged_worktree_notices
        .insert(linked.id, fingerprint);
    app.project_ui
        .automatic_attempts
        .get_mut(&linked.id)
        .unwrap()
        .retained = false;
    drop(app.handle_project_action(Action::MergedWorktreeKept {
        target: target.clone(),
        generation,
        request: Box::new(request.clone()),
        inspection: Box::new(checked_notice(vec![".env".into(), "data.db".into()])),
    }));
    assert!(app.status.is_none());
    assert!(app.project_ui.automatic_attempts[&linked.id].retained);

    // A retained candidate must not prevent a different unseen worktree
    // from reaching the same real scheduling path.
    let mut other = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join("worktrees/other"),
        Some("other".into()),
    );
    other.head_repository = linked.head_repository.clone();
    app.sidebar_model.projects[0].worktrees.push(other.clone());
    let mut other_record = record.clone();
    other_record.id = other.id;
    other_record.path = other.path.clone();
    other_record.branch = Some("refs/heads/other".into());
    let mut other_pr = pr.clone();
    other_pr.number = 2;
    other_pr.head_ref_name = "other".into();
    drop(app.cleanup_merged_worktree_task(
        project,
        Some(&[(record.clone(), None), (other_record, None)]),
        [&pr, &other_pr],
        &[],
    ));
    assert!(!app.project_ui.deletions.contains_key(&linked.id));
    assert!(app.project_ui.deletions.is_empty());
    assert_eq!(row(&app, other.id).unwrap().deletion, None);
    let other_target = app.project_target(project, Some(other.id)).unwrap();
    let other_request = app.project_ui.automatic_attempts[&other.id].request.clone();
    let other_generation = app.project_ui.automatic_attempts[&other.id].generation;
    drop(app.handle_project_action(Action::MergedWorktreeKept {
        target: other_target,
        generation: other_generation,
        request: Box::new(other_request),
        inspection: Box::new(checked_notice(vec![".env".into(), "data.db".into()])),
    }));
    assert!(app.project_ui.deletions.is_empty());

    // A stale RetryDelete message must not turn an automatic refusal into
    // an unconfirmed force removal. The ordinary row action still opens
    // its existing confirmation with no already-confirmed failure state.
    drop(app.handle_project_action(Action::RetryDelete(linked.id)));
    assert!(app.project_ui.deletions.is_empty());
    drop(app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(linked.id),
        command: ProjectCommand::Delete,
    }));
    let dialog = app.project_ui.dialog.as_ref().unwrap();
    assert!(dialog.blocker.is_none());
    assert!(dialog.failure.is_none());
    assert!(app.project_ui.deletions.is_empty());
    drop(app.handle_project_action(Action::Dismiss));

    // A new exact merged head is a different binding and can be checked
    // immediately, without waiting on the old candidate's backoff.
    app.project_ui
        .automatic_attempts
        .get_mut(&linked.id)
        .unwrap()
        .at = Instant::now();
    record.head_oid = Some("b".repeat(40));
    pr.head_ref_oid = "b".repeat(40);
    drop(app.cleanup_merged_worktree_task(project, Some(&[(record.clone(), None)]), [&pr], &[]));
    assert!(app.project_ui.deletions.is_empty());
    assert_eq!(row(&app, linked.id).unwrap().deletion, None);
    let fresh = &app.project_ui.automatic_attempts[&linked.id];
    assert!(!fresh.retained);
    assert_eq!(fresh.request.head_oid, "b".repeat(40));
    let fresh_generation = fresh.generation;
    let fresh_request = fresh.request.clone();
    let pending_at = fresh.at;
    let notice = app.status.as_ref().unwrap().message.clone();
    // A late notice from the previous binding must leave the newer
    // operation and row untouched.
    {
        drop(app.handle_project_action(Action::MergedWorktreeKept {
            target: target.clone(),
            generation,
            request: Box::new(request.clone()),
            inspection: Box::new(checked_notice(Vec::new())),
        }));
        assert!(app.project_ui.deletions.is_empty());
        assert_eq!(app.project_ui.automatic_attempts[&linked.id].at, pending_at);
        assert_eq!(
            app.project_ui.automatic_attempts[&linked.id].generation,
            fresh_generation
        );
        assert_eq!(app.status.as_ref().unwrap().message, notice);
        assert!(row(&app, linked.id).is_some());
    }
    drop(app.handle_project_action(Action::MergedWorktreeKept {
        target: target.clone(),
        generation: fresh_generation,
        request: Box::new(fresh_request),
        inspection: Box::new(checked_notice(vec![".env".into(), "data.db".into()])),
    }));
    assert!(app.project_ui.deletions.is_empty());

    // Open the manual confirmation first, then let a new automatic
    // notification queue before the user confirms. Explicit confirmation
    // invalidates that queued operation before starting manual deletion.
    drop(app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(linked.id),
        command: ProjectCommand::Delete,
    }));
    record.head_oid = Some("c".repeat(40));
    pr.head_ref_oid = "c".repeat(40);
    drop(app.cleanup_merged_worktree_task(project, Some(&[(record, None)]), [&pr], &[]));
    let queued = app.project_ui.automatic_attempts[&linked.id].clone();
    drop(app.handle_project_action(Action::ConfirmDelete));
    assert!(!app.project_ui.automatic_attempts.contains_key(&linked.id));
    assert!(app.project_ui.dialog.is_none());
    let manual_at = app.project_ui.deletions[&linked.id].started_at;
    let notice = app.status.as_ref().unwrap().message.clone();
    drop(app.handle_project_action(Action::MergedWorktreeKept {
        target,
        generation: queued.generation,
        request: Box::new(queued.request),
        inspection: Box::new(checked_notice(Vec::new())),
    }));
    assert_eq!(app.project_ui.deletions[&linked.id].started_at, manual_at);
    assert!(app.project_ui.deletions[&linked.id].failure.is_none());
    assert!(app.project_ui.is_deleting(linked.id));
    assert_eq!(app.status.as_ref().unwrap().message, notice);
    assert!(row(&app, linked.id).is_some());
}

/// The warning, what else closes and why the last delete failed can run
/// long; they scroll, and Cancel and Retry stay in reach at the scaled
/// minimum window.
#[test]
fn worktree_deletion_answers_stay_in_reach_beside_a_long_failure() {
    use super::super::dialog_ui::tests::{assert_actions_stay_in_reach, long_message};
    let repository = PathBuf::from("/repo");
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), Some("main".into()));
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join("worktrees/topic"),
        Some("topic".into()),
    );
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    drop(app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(linked.id),
        command: ProjectCommand::Delete,
    }));
    app.project_ui.dialog.as_mut().unwrap().failure = Some(long_message());
    assert_actions_stay_in_reach(
        || super::super::dialog_ui::overlay(app.project_dialog_view().unwrap(), None, 1.0),
        &["dialog.project.close", "dialog.project.confirm"].map(widget::Id::new),
    );
}

#[test]
fn project_and_worktree_deletion_start_on_cancel_and_enter_keeps_them() {
    for remove in [false, true] {
        let repository = PathBuf::from("/repo");
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        );
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.join("worktrees/topic"),
            Some("topic".into()),
        );
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        let opening = app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: (!remove).then_some(linked.id),
            command: if remove {
                ProjectCommand::Remove
            } else {
                ProjectCommand::Delete
            },
        });
        let cancel = widget::Id::new(if remove {
            "dialog.project.remove.cancel"
        } else {
            "dialog.project.close"
        });
        assert_eq!(
            super::super::tests::focused_element(app.project_dialog_view().unwrap(), opening),
            Some(cancel.clone())
        );
        let message = super::super::dialog_ui::tests::enter_control(
            app.project_dialog_view().unwrap(),
            cancel,
        );
        assert!(matches!(message, Message::ProjectUi(Action::Dismiss)));
        drop(app.update(message));
        assert!(!app.project_ui.modal_open());
        assert!(app.sidebar_model.project(project).is_some());
        assert!(row(&app, linked.id).is_some());
        assert!(app.project_ui.removing.is_empty());
        assert!(app.project_ui.deletions.is_empty());
    }
}

#[test]
fn worktree_row_thread_opens_in_the_worktrees_channel_and_refuses_before_draft() {
    for blocked in [true, false] {
        let repository = tempfile::tempdir().unwrap();
        let linked_directory = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.path().into(),
            Some("main".into()),
        );
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            linked_directory.path().into(),
            Some("feature/login".into()),
        );
        let (mut app, _state, project) = deletable_app(repository.path(), &linked, &primary);
        app.worktree_protections
            .use_fixture_runtime(runtime.path().into());
        drop(app.select_worktree(repository.path().into(), false));
        let old_scope = app.active_workspace.clone();
        let old_order = app.workspace.order().collect::<Vec<_>>();
        let old_cards = app.durable.cards.clone();
        let old_scopes = app.durable.card_scopes.clone();
        let _exclusive = blocked.then(|| {
            crate::worktree_cleanup::fixture_protection(
                runtime.path(),
                linked_directory.path(),
                true,
            )
            .unwrap()
        });
        let action = || Action::Command {
            project_id: project,
            worktree_id: Some(linked.id),
            command: ProjectCommand::NewChannel,
        };
        drop(app.handle_project_action(action()));
        if blocked {
            assert_eq!(app.active_workspace, old_scope);
            assert_eq!(app.workspace.order().collect::<Vec<_>>(), old_order);
            assert_eq!(
                app.durable.cards, old_cards,
                "refused physical protection cannot expose a draft"
            );
            assert_eq!(app.durable.card_scopes, old_scopes);
            assert!(app.durable.channels.is_empty());
            assert!(
                app.status
                    .as_ref()
                    .unwrap()
                    .message
                    .contains("This worktree is being removed")
            );
        } else {
            assert_eq!(
                app.active_workspace.as_deref(),
                Some(linked_directory.path())
            );
            let [channel] = &app.durable.channels[..] else {
                panic!("the worktree's own channel holds the thread");
            };
            assert_eq!(app.durable.active_channel, Some(channel.id));
            assert_eq!(channel.checkout.as_deref(), Some(linked_directory.path()));
            assert_eq!(channel.title, "feature/login");
            let added = app
                .durable
                .cards
                .iter()
                .filter(|card| !old_cards.iter().any(|old| old.id == card.id))
                .collect::<Vec<_>>();
            assert_eq!(added.len(), 1);
            assert!(
                matches!(&added[0].kind, CardKind::Chat(session) if session.launch.recipe.working_directory == linked_directory.path())
            );
            assert_eq!(
                crate::worktree_cleanup::fixture_protection(
                    runtime.path(),
                    linked_directory.path(),
                    true
                )
                .unwrap_err()
                .kind(),
                std::io::ErrorKind::WouldBlock
            );
            // A successful same-scope no-op still authorizes another thread.
            let count = app.durable.cards.len();
            drop(app.handle_project_action(action()));
            assert_eq!(app.durable.cards.len(), count + 1);
            let CardKind::Chat(session) = &app.durable.cards.last().unwrap().kind else {
                panic!("native thread")
            };
            assert_eq!(
                session.launch.recipe.working_directory,
                linked_directory.path()
            );
        }
    }
}

#[test]
fn project_row_channel_uses_primary_scope_and_branch_label_without_saving_a_fake_name() {
    let repository = tempfile::tempdir().unwrap();
    let linked_directory = tempfile::tempdir().unwrap();
    let primary = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.path().into(),
        Some("main".into()),
    );
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        linked_directory.path().into(),
        Some("feature/login".into()),
    );
    let (mut app, _state, project) = deletable_app(repository.path(), &linked, &primary);
    app.settings.default_channel_pane = settings::DefaultPane::NativeChat;
    drop(app.select_worktree(linked_directory.path().into(), false));
    let task = app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: None,
        command: ProjectCommand::NewChannel,
    });
    let message = super::super::tests::task_app_message(task);
    assert!(
        matches!(&message, Message::Sidebar(SidebarAction::NewChannel {project_id}) if *project_id == project)
    );
    drop(app.update(message));
    assert_eq!(app.active_workspace.as_deref(), Some(repository.path()));
    let channel = app.durable.channels.last().unwrap();
    assert!(
        channel.title.is_empty(),
        "the first actual conversation remains free to name it"
    );
    assert_eq!(
        channel_ui::channel_display_title(channel, app.sidebar_model.project(project)),
        "New channel · main"
    );
    assert_eq!(
        app.sidebar_model.project(project).unwrap().channels[0].title,
        "New channel · main"
    );
    assert!(channel.cards.iter().any(|id| matches!(&app.card_state(*id).unwrap().kind, CardKind::Chat(session) if session.launch.recipe.working_directory == repository.path())));
}

#[test]
fn shared_project_close_removes_local_row_and_records_tombstones() {
    let repository = PathBuf::from("/repo");
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), Some("main".into()));
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join("worktrees/feature"),
        Some("feature".into()),
    );
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    drop(app.close_shared_project(&repository, &[]));
    let generation = app.project_ui.close_generation[&project];
    drop(app.handle_project_action(Action::ProjectSessionsClosed(
        project,
        generation,
        Ok(ProjectSessionClosure::for_roots(vec![repository.clone()])),
    )));
    assert!(app.sidebar_model.project(project).is_none());
    assert!(app.project_ui.closed.contains(&repository));

    let session = app.session.as_ref().unwrap();
    session.flush(Duration::from_secs(5)).unwrap();
    let store = session.operation_store();
    assert!(
        !store
            .load_project(project)
            .unwrap()
            .unwrap()
            .existence
            .is_open()
    );
    for worktree in [primary, linked] {
        assert!(
            !store
                .load_worktree(worktree.id)
                .unwrap()
                .unwrap()
                .existence
                .is_open()
        );
    }
}

/// A project closed in another window keeps its row for an unsaved
/// editor. Discarding those edits and closing the editor finishes the
/// close; nothing else is left to wake it.
#[test]
fn discarding_the_last_unsaved_editor_resumes_a_peer_close() {
    let repository = PathBuf::from("/repo");
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let project = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "repo".into(),
        repository.clone(),
        vec![SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        )],
        Vec::new(),
    ));
    Arc::make_mut(&mut app.durable)
        .card_scopes
        .insert(card, repository.clone());
    app.cards.insert(
        card,
        CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(card))),
    );
    drop(app.close_shared_project(&repository, &[]));
    assert!(app.project_ui.closing.contains_key(&project));
    assert!(
        !app.project_ui.close_in_flight.contains(&project),
        "the unsaved editor holds the close"
    );

    drop(app.update(Message::CloseCard(card)));
    drop(app.update(Message::DiscardAndCloseRepository(card)));
    drop(app.update(Message::CommitClose(card)));

    assert!(!app.cards.contains_key(&card));
    assert!(
        app.project_ui.close_in_flight.contains(&project),
        "closing the discarded editor resumes the project's close"
    );
}

#[test]
fn pending_pr_checkout_survives_local_and_inflight_shared_project_removal() {
    for scoped in [false, true] {
        let repository = PathBuf::from("/repo");
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        );
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.join("linked"),
            Some("feature".into()),
        );
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        app.active_workspace = Some(if scoped {
            linked.path.clone()
        } else {
            repository.clone()
        });
        let (card, task) = app.add_pull_requests_card(if scoped {
            linked.path.clone()
        } else {
            repository.clone()
        });
        drop(task);
        // Session closure may already have started before checkout acceptance.
        drop(app.close_shared_project(&repository, &[]));
        let generation = app.project_ui.close_generation[&project];
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
            panic!("review");
        };
        let ticket = pane.review.fixture_existing_checkout_pending();
        let review_generation = pane.review.selection_generation();
        app.project_ui.remove_dialog = Some(ProjectRemoval {
            project: Some(project),
            repository: repository.clone(),
            kind: Default::default(),
            name: "repo".into(),
            channels: BTreeSet::new(),
            local_channels: BTreeSet::new(),
            registry: app.workspace_model.identity,
        });
        drop(app.handle_project_action(Action::ConfirmRemove));
        assert!(!app.project_ui.removing.contains_key(&repository));
        assert!(app.cards.contains_key(&card));
        drop(app.handle_project_action(Action::ProjectSessionsClosed(
            project,
            generation,
            Ok(ProjectSessionClosure::for_roots(vec![repository.clone()])),
        )));
        assert!(app.sidebar_model.project(project).is_some());
        assert!(app.project_ui.closing.contains_key(&project));
        assert!(app.cards.contains_key(&card));
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(app.window_update_blocker().is_some());
        drop(app.update(Message::PullRequestReview {
            card,
            action: pull_request_review::Action::ExistingCheckout(
                pull_request_review::checkout_ui::Action::Finished {
                    generation: review_generation,
                    ticket,
                    result: Err("refused; no effect".into()),
                },
            ),
        }));
        assert!(
            app.project_ui.close_in_flight.contains(&project),
            "settlement resumes the committed project close"
        );
        drop(app.handle_project_action(Action::ProjectSessionsClosed(
            project,
            generation,
            Ok(ProjectSessionClosure::for_roots(vec![repository.clone()])),
        )));
        assert!(app.sidebar_model.project(project).is_none());
        assert!(!app.cards.contains_key(&card));
    }
}

/// A device window asks the device whether it would remove a worktree
/// when its deletion dialog opens. Confirming waits for the answer, and
/// a refusal becomes the dialog's blocker, before any session closes.
#[test]
fn a_device_refusal_blocks_the_deletion_dialog() {
    let repository = PathBuf::from("/repo");
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), Some("main".into()));
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join(".worktrees/feature"),
        Some("feature".into()),
    );
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    let target = Target {
        project,
        worktree: Some(linked.id),
        repository,
        path: linked.path.clone(),
        label: "feature".into(),
    };
    let open = |app: &mut Cagents, check: u64| {
        app.project_ui.dialog = Some(Dialog {
            target: target.clone(),
            blocker: None,
            failure: None,
            checking: Some(check),
            device_refusal: false,
            unchecked: None,
        });
    };
    let refused = || DeviceRemoval::Refused("it has uncommitted or untracked changes.".into());
    open(&mut app, 2);
    drop(app.handle_project_action(Action::ConfirmDelete));
    assert!(
        app.project_ui.dialog.is_some(),
        "confirming waits for the device"
    );
    assert!(!app.project_ui.is_deleting(linked.id));

    // The answer to an earlier dialog's check, even about this same
    // worktree, is not this one's.
    drop(app.handle_project_action(Action::DeviceRemovalChecked {
        check: 1,
        answer: refused(),
    }));
    let dialog = app.project_ui.dialog.as_ref().unwrap();
    assert_eq!(dialog.checking, Some(2));
    assert!(dialog.blocker.is_none());

    drop(app.handle_project_action(Action::DeviceRemovalChecked {
        check: 2,
        answer: refused(),
    }));
    let dialog = app.project_ui.dialog.as_ref().unwrap();
    assert!(dialog.checking.is_none());
    assert_eq!(
        dialog.blocker.as_deref(),
        Some("the device won't delete this worktree. It has uncommitted or untracked changes.")
    );
    drop(app.handle_project_action(Action::ConfirmDelete));
    assert!(!app.project_ui.is_deleting(linked.id));
    assert!(app.project_ui.dialog.is_some());

    // A device that could not be asked is not a refusal: the deletion
    // asks again before anything closes, so confirming stays open.
    open(&mut app, 3);
    drop(app.handle_project_action(Action::DeviceRemovalChecked {
        check: 3,
        answer: DeviceRemoval::Unasked("the connection closed".into()),
    }));
    let dialog = app.project_ui.dialog.as_ref().unwrap();
    assert!(dialog.checking.is_none() && dialog.blocker.is_none());
    assert!(!dialog.device_refusal);
    assert!(
        dialog.unchecked.as_deref().is_some_and(|text| text
            .starts_with("Couldn't check the worktree on the device: the connection closed.")),
        "{:?}",
        dialog.unchecked
    );

    // A clear answer leaves confirming to the user.
    open(&mut app, 4);
    drop(app.handle_project_action(Action::DeviceRemovalChecked {
        check: 4,
        answer: DeviceRemoval::Removable,
    }));
    let dialog = app.project_ui.dialog.as_ref().unwrap();
    assert!(dialog.checking.is_none() && dialog.blocker.is_none());
    assert!(dialog.unchecked.is_none());
    assert!(runs_in_device_window(&Action::DeviceRemovalChecked {
        check: 0,
        answer: DeviceRemoval::Removable,
    }));
}

#[test]
fn stalled_worktree_deletion_becomes_retryable() {
    let repository = PathBuf::from("/repo");
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), Some("main".into()));
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join("worktrees/feature"),
        Some("feature".into()),
    );
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    let target = Target {
        project,
        worktree: Some(linked.id),
        repository,
        path: linked.path,
        label: "feature".into(),
    };
    app.project_ui.deletions.insert(
        linked.id,
        Deletion {
            target: target.clone(),
            started_at: Instant::now() - Duration::from_secs(46),
            failure: None,
        },
    );
    drop(app.handle_project_action(Action::AwaitSessions(
        target.clone(),
        Box::new(app.capture_worktree_removal(&target)),
    )));
    assert!(app.project_ui.deletions[&linked.id].failure.is_some());
    assert!(!app.project_ui.is_deleting(linked.id));
}

/// A worktree deleted before the catalog ever stored it is still recorded
/// as deleted, and the tombstone lands after a save of it as open that was
/// still queued (#245).
#[test]
fn deletion_records_its_tombstone_without_waiting_for_the_catalog() {
    let repository = PathBuf::from("/repo");
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join("worktrees/feature"),
        Some("feature".into()),
    );
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), Some("main".into()));
    let id = linked.id;
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);

    let _ = app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(id),
        command: ProjectCommand::Delete,
    });
    let target = app.project_ui.dialog.as_ref().unwrap().target.clone();
    let _ = app.handle_project_action(Action::ConfirmDelete);
    assert!(app.project_ui.dialog.is_none());
    // A repository refresh that listed the worktree before Git removed it.
    app.session
        .as_ref()
        .unwrap()
        .save_worktrees([WorktreeState {
            id,
            project_id: project,
            generation: 0,
            path: linked.path.clone(),
            branch: Some("feature".into()),
            existence: Existence::Open,
        }]);
    let _ = app.handle_project_action(Action::Deleted {
        capture: Box::new(app.capture_worktree_removal(&target)),
        target,
        result: Ok(()),
    });
    assert!(app.project_ui.deletions.is_empty());
    assert!(
        !app.sidebar_model.projects[0]
            .worktrees
            .iter()
            .any(|worktree| worktree.id == id)
    );

    let session = app.session.as_ref().unwrap();
    let store = session.operation_store();
    session.flush(Duration::from_secs(5)).unwrap();
    let deleted = store.load_worktree(id).unwrap().unwrap();
    assert!(!deleted.existence.is_open());
    assert_eq!(deleted.project_id, project);
    assert_eq!(deleted.path, linked.path);
    assert_eq!(deleted.branch.as_deref(), Some("feature"));
}

/// A card filed under the worktree without running in it, such as a
/// provider sign-in started from its strip, outlives the deletion and
/// moves to the repository instead of under a row that is gone.
#[test]
fn a_card_filed_under_a_deleted_worktree_moves_to_its_repository() {
    let repository = PathBuf::from("/repo");
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join("worktrees/feature"),
        Some("feature".into()),
    );
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), Some("main".into()));
    let id = linked.id;
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    let open = |app: &mut Cagents, directory: &str| {
        let _ = app.add_terminal(PathBuf::from(directory));
        let card = app.durable.cards.last().unwrap().id;
        Arc::make_mut(&mut app.durable)
            .card_scopes
            .insert(card, linked.path.clone());
        card
    };
    let sign_in = open(&mut app, "/home/reader");
    let inside = open(&mut app, "/repo/worktrees/feature/src");

    let _ = app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(id),
        command: ProjectCommand::Delete,
    });
    let target = app.project_ui.dialog.as_ref().unwrap().target.clone();
    let _ = app.handle_project_action(Action::ConfirmDelete);
    let _ = app.handle_project_action(Action::Deleted {
        capture: Box::new(app.capture_worktree_removal(&target)),
        target,
        result: Ok(()),
    });

    assert!(app.card_state(sign_in).unwrap().existence.is_open());
    assert_eq!(app.durable.card_scopes.get(&sign_in), Some(&repository));
    assert!(!app.card_state(inside).unwrap().existence.is_open());
    assert!(!app.durable.card_scopes.contains_key(&inside));
}

/// The confirmation goes the moment it is answered, and the worktree's
/// row carries the deletion from there (#264): nothing starts in the
/// worktree meanwhile, a failure stays on the row through a re-read of
/// the checkout, the row runs it again, and declining it clears the row.
#[test]
fn a_deletion_runs_behind_its_row_and_a_failure_is_retried_from_there() {
    let repository = PathBuf::from("/repo");
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join("worktrees/feature"),
        Some("feature".into()),
    );
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), Some("main".into()));
    let id = linked.id;
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    let delete = Action::Command {
        project_id: project,
        worktree_id: Some(id),
        command: ProjectCommand::Delete,
    };

    let _ = app.handle_project_action(delete.clone());
    let _ = app.handle_project_action(Action::ConfirmDelete);
    assert!(!app.modal_is_open());
    assert_eq!(row(&app, id).unwrap().deletion, Some(RowDeletion::Deleting));

    let cards = app.durable.cards.len();
    let _ = app.add_terminal(linked.path.join("src"));
    assert_eq!(app.durable.cards.len(), cards, "a terminal started in it");
    assert_eq!(
        app.status.as_ref().map(|notice| notice.message.as_str()),
        Some("That worktree is being deleted.")
    );
    assert!(!app.project_ui.deleting_directory(&repository));

    let target = app.project_ui.deletions[&id].target.clone();
    let _ = app.handle_project_action(Action::Deleted {
        capture: Box::new(app.capture_worktree_removal(&target)),
        target: target.clone(),
        result: Err("fatal: cannot remove".into()),
    });
    let failed = Some(RowDeletion::Failed {
        reason: "fatal: cannot remove".into(),
        can_keep: true,
    });
    assert_eq!(row(&app, id).unwrap().deletion, failed);
    assert!(!app.project_ui.deleting_directory(&linked.path));
    assert!(
        app.status
            .as_ref()
            .is_some_and(|notice| notice.message.ends_with("fatal: cannot remove"))
    );

    // A read of the checkout replaces the rows; the failure is the
    // application's, so it is put back on the new one.
    app.sidebar_model.projects[0].worktrees = vec![
        primary.clone(),
        SidebarWorktree::from_durable(id, linked.path.clone(), Some("feature".into())),
    ];
    app.sync_worktree_operation_rows();
    assert_eq!(row(&app, id).unwrap().deletion, failed);

    let _ = app.handle_project_action(Action::RetryDelete(id));
    assert_eq!(row(&app, id).unwrap().deletion, Some(RowDeletion::Deleting));
    let _ = app.handle_project_action(Action::Deleted {
        capture: Box::new(app.capture_worktree_removal(&target)),
        target,
        result: Err("fatal: cannot remove".into()),
    });

    // Reopened from the row, the dialog says why; cancelling declines it.
    let _ = app.handle_project_action(delete);
    assert_eq!(
        app.project_ui.dialog.as_ref().unwrap().failure.as_deref(),
        Some("fatal: cannot remove")
    );
    let _ = app.handle_project_action(Action::Dismiss);
    assert_eq!(row(&app, id).unwrap().deletion, None);
    assert!(app.project_ui.deletions.is_empty());
}

/// A refusal saying the worktree is no longer what was confirmed, in
/// either wording a device daemon sends, says so and that its row's
/// Retry delete asks again, which it then does.
#[test]
fn retry_after_a_worktree_identity_refusal_requires_confirmation() {
    for refusal in [
        WORKTREE_CHANGED,
        "The worktree changed before it could be removed. Try again.",
    ] {
        let repository = PathBuf::from("/repo");
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.join("worktrees/feature"),
            Some("feature".into()),
        );
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        );
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        drop(app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(linked.id),
            command: ProjectCommand::Delete,
        }));
        drop(app.handle_project_action(Action::ConfirmDelete));
        let target = app.project_ui.deletions[&linked.id].target.clone();
        drop(app.handle_project_action(Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(&target)),
            target,
            result: Err(refusal.into()),
        }));

        let described = format!("{WORKTREE_CHANGED} Retry delete asks you to confirm again.");
        assert_eq!(
            row(&app, linked.id).unwrap().deletion,
            Some(RowDeletion::Failed {
                reason: described.as_str().into(),
                can_keep: true,
            }),
            "{refusal}"
        );
        let notice = &app.status.as_ref().unwrap().message;
        assert!(
            notice.starts_with("Could not delete ") && notice.ends_with(&described),
            "{notice}"
        );

        drop(app.handle_project_action(Action::RetryDelete(linked.id)));

        let dialog = app.project_ui.dialog.as_ref().unwrap();
        assert_eq!(dialog.target.path, linked.path);
        assert_eq!(
            dialog.failure.as_deref(),
            Some(format!("{WORKTREE_CHANGED} Confirm again to delete what is there now.").as_str())
        );
        assert!(!app.project_ui.is_deleting(linked.id));
        drop(app.handle_project_action(Action::ConfirmDelete));
        assert!(app.project_ui.is_deleting(linked.id));
    }
}

#[test]
fn a_device_worktree_identity_refusal_is_not_reconciled_as_deleted() {
    use crate::device_service::{GitOperation, Operation};

    let main = Path::new("/repo");
    let target = Target {
        project: ProjectId::new(),
        worktree: Some(WorktreeId::new()),
        repository: main.join(".git"),
        path: main.join(".worktrees/feature"),
        label: "feature".into(),
    };
    let refusal = delete_device_worktree_with(&target, main, |operation| match operation {
        Operation::Git {
            operation: GitOperation::CloseAndRemoveWorktree { .. },
            ..
        } => Err(WORKTREE_CHANGED.into()),
        operation => panic!("an explicit refusal needs no navigation request: {operation:?}"),
    });
    assert_eq!(refusal, Err(WORKTREE_CHANGED.into()));
}

/// A failed deletion the user decides to live with is put away from its
/// row: the worktree stays, and its row stops asking. One still under
/// way is not the row's to dismiss.
#[test]
fn a_failed_worktree_deletion_is_dismissed_from_its_row() {
    let repository = PathBuf::from("/repo");
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join("worktrees/feature"),
        Some("feature".into()),
    );
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), Some("main".into()));
    let id = linked.id;
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    let _ = app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(id),
        command: ProjectCommand::Delete,
    });
    let _ = app.handle_project_action(Action::ConfirmDelete);
    let _ = app.handle_project_action(Action::DismissFailedDelete(id));
    assert_eq!(row(&app, id).unwrap().deletion, Some(RowDeletion::Deleting));

    let target = app.project_ui.deletions[&id].target.clone();
    let _ = app.handle_project_action(Action::Deleted {
        capture: Box::new(app.capture_worktree_removal(&target)),
        target,
        result: Err("fatal: cannot remove".into()),
    });
    assert!(matches!(
        row(&app, id).unwrap().deletion,
        Some(RowDeletion::Failed { .. })
    ));

    let _ = app.handle_project_action(Action::DismissFailedDelete(id));
    assert_eq!(row(&app, id).unwrap().deletion, None);
    assert!(app.project_ui.deletions.is_empty());
    assert!(!app.modal_is_open());
}

/// The window moves off a worktree whose deletion it confirms and cannot
/// be brought back while Git works, by the row or by cycling workspaces,
/// nor restarted underneath it. Wherever the user goes meanwhile, a
/// channel included, is where the window stays when the deletion lands.
#[test]
fn the_window_leaves_a_worktree_being_deleted_and_stays_where_the_user_went() {
    let repository = PathBuf::from("/repo");
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join("worktrees/feature"),
        Some("feature".into()),
    );
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), Some("main".into()));
    let id = linked.id;
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    let _ = app.select_worktree(linked.path.clone(), false);
    assert_eq!(app.active_workspace.as_ref(), Some(&linked.path));

    let _ = app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(id),
        command: ProjectCommand::Delete,
    });
    let _ = app.handle_project_action(Action::ConfirmDelete);
    assert_eq!(app.active_workspace.as_ref(), Some(&repository));
    assert!(
        app.window_update_blocker().is_some(),
        "an update would restart the window halfway through the deletion"
    );

    let open = SidebarAction::OpenWorktree {
        project_id: project,
        worktree_id: id,
        path: linked.path.clone(),
    };
    assert!(
        !crate::sidebar::workspace_cycle(&app.sidebar_model, &app.sidebar_state).contains(&open),
        "cycling workspaces lands on the worktree being deleted"
    );
    let sidebar_view = serde_json::to_value(app.sidebar_state.saved_view()).unwrap();
    let panel_worktree = app.sidebar_state.active_worktree().cloned();
    let warning = TransientNotice::warning("That worktree is being deleted.");
    assert!(!app.notices.recent().any(|entry| entry.notice == warning));
    let _ = app.update(Message::Sidebar(open));
    assert_eq!(app.active_workspace.as_ref(), Some(&repository));
    assert_eq!(
        app.sidebar_state.selected_checkout(),
        Some((project, primary.id)),
        "the refused open still selected the row"
    );
    assert_eq!(app.sidebar_state.active_worktree(), panel_worktree.as_ref());
    // Processing the refusal can populate derived sidebar caches. The
    // saved view also checks the underlying selection behind focus.
    assert_eq!(
        serde_json::to_value(app.sidebar_state.saved_view()).unwrap(),
        sidebar_view,
    );
    assert!(!app.sidebar_state.has_row_selection());
    assert!(app.notices.recent().any(|entry| entry.notice == warning));

    let channel = crate::model::ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(crate::model::ProjectChannel {
            title_source: Default::default(),
            id: channel,
            project_id: project,
            title: "Investigation".into(),
            ordinal: 0,
            shared: false,
            cards: Vec::new(),
            focused: None,
            checkout: None,
        });
    let _ = app.select_channel(channel);
    let target = app.project_ui.deletions[&id].target.clone();
    let _ = app.handle_project_action(Action::Deleted {
        capture: Box::new(app.capture_worktree_removal(&target)),
        target,
        result: Ok(()),
    });
    assert_eq!(app.durable.active_channel, Some(channel));
    assert!(app.window_update_blocker().is_none());
}

/// A load that reached this repository under another project entry, with
/// a listing taken before the deletion, lands after it. A load of the
/// project begun since speaks for the repository instead.
#[test]
fn removing_a_parent_folder_preserves_child_project_cards_channels_and_selection() {
    let directory = tempfile::tempdir().unwrap();
    let parent_path = directory.path().canonicalize().unwrap();
    let child_path = parent_path.join("child");
    std::fs::create_dir(&child_path).unwrap();
    let parent = ProjectId::new();
    let child = ProjectId::new();
    let mut app = super::super::tests::context_inspector_test_app(false);
    for (id, path) in [(parent, parent_path.clone()), (child, child_path.clone())] {
        app.sidebar_model.projects.push(
            SidebarProject::new(
                id,
                RepositoryId::new(),
                "Folder".into(),
                path,
                Vec::new(),
                Vec::new(),
            )
            .with_kind(ProjectKind::Folder),
        );
    }
    drop(app.add_terminal(parent_path.clone()));
    let parent_card = app.durable.cards.last().unwrap().id;
    drop(app.add_terminal(child_path.clone()));
    let child_card = app.durable.cards.last().unwrap().id;
    let channel = crate::model::ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(crate::model::ProjectChannel {
            title_source: Default::default(),
            id: channel,
            project_id: child,
            title: "Child".into(),
            ordinal: 0,
            shared: false,
            cards: vec![child_card],
            focused: Some(child_card),
            checkout: None,
        });
    Arc::make_mut(&mut app.durable).active_channel = Some(channel);
    let CardKind::Terminal(session) = &mut app.card_state_mut(child_card).unwrap().kind else {
        unreachable!()
    };
    session.launch.working_directory = parent_path.clone();
    let child_session = session.id;
    assert!(
        app.project_session_ownership(parent)
            .protected
            .contains(&child_session),
        "explicit channel ownership outranks a launch directory"
    );
    let outside = directory.path().parent().unwrap().to_path_buf();
    let CardKind::Terminal(session) = &mut app.card_state_mut(parent_card).unwrap().kind else {
        unreachable!()
    };
    session.launch.working_directory = outside.clone();
    let parent_session = session.id;
    Arc::make_mut(&mut app.durable)
        .card_scopes
        .insert(parent_card, parent_path.clone());
    let scope = app.project_session_scope(parent);
    let ownership = app.project_session_ownership(parent);
    assert!(
        ownership.contains(parent_session, &outside, &scope),
        "an explicitly owned session outside the roots must close before its card retires"
    );
    assert!(!ownership.contains(child_session, &parent_path, &scope));
    app.active_workspace = Some(child_path.clone());
    app.project_ui.closing.insert(parent, parent_path.clone());
    assert!(!app.refuse_in_deleting_worktree(&child_path));
    assert!(!app.refuse_for_deleting_card(child_card));
    assert!(app.refuse_in_deleting_worktree(&parent_path));
    drop(app.finish_closed_project(parent, ProjectSessionClosure { scope, ownership }));
    assert!(!app.card_state(parent_card).unwrap().existence.is_open());
    assert!(app.card_state(child_card).unwrap().existence.is_open());
    assert!(app.sidebar_model.project(child).is_some());
    assert_eq!(app.durable.active_channel, Some(channel));
    assert_eq!(app.active_workspace, Some(child_path));
    assert!(app.durable.channels.iter().any(|entry| entry.id == channel));
}

#[test]
fn project_retirement_uses_shared_closure_scope_when_child_row_is_not_loaded() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let parent = ProjectId::new();
    let root = PathBuf::from("/parent");
    let child = root.join("child");
    app.sidebar_model.projects.push(
        SidebarProject::new(
            parent,
            RepositoryId::new(),
            "Parent".into(),
            root.clone(),
            Vec::new(),
            Vec::new(),
        )
        .with_kind(ProjectKind::Folder),
    );
    drop(app.add_terminal(child.clone()));
    let card = app.durable.cards.last().unwrap().id;
    app.project_ui.closing.insert(parent, root.clone());
    let closure = ProjectSessionClosure {
        scope: ProjectSessionScope::new(vec![root], vec![child.clone()]),
        ownership: app.project_session_ownership(parent),
    };
    // The shared child was known to the close worker but its asynchronous
    // load has not supplied a local sidebar row, even at completion.
    drop(app.finish_closed_project(parent, closure));
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(app.sidebar_model.project(parent).is_none());
}

#[test]
fn session_ownership_defers_directories_to_shared_roots_and_preserves_foreign_views() {
    use crate::persistence::SavedSessionOwner;
    let parent = PathBuf::from("/projects");
    let child = parent.join("child");
    let scope = ProjectSessionScope::new(vec![parent.clone()], vec![child.clone()]);
    let outside = Path::new("/elsewhere");
    let id = TerminalId::new();
    let mut ownership = ProjectSessionOwnership::default();
    assert!(
        !ownership.contains(id, &child, &scope),
        "cwd must use shared exclusions even before the local sidebar adopts the child"
    );
    ownership.extend_saved(
        vec![(id, SavedSessionOwner::Directory(child.clone()))],
        &parent,
    );
    assert!(
        !ownership.contains(id, &parent, &scope),
        "saved directory scope must also use shared exclusions"
    );
    let owned = TerminalId::new();
    ownership.extend_saved(
        vec![(owned, SavedSessionOwner::Project(parent.clone()))],
        &parent,
    );
    assert!(
        ownership.contains(owned, outside, &scope),
        "explicit project ownership covers sessions launched outside roots"
    );
    ownership.extend_saved(vec![(owned, SavedSessionOwner::Project(child))], &parent);
    assert!(
        !ownership.contains(owned, outside, &scope),
        "a retained window's explicit ownership wins over another view"
    );
}

#[test]
fn shared_removal_scope_preserves_nested_folders_and_linked_git_worktrees() {
    use crate::workspace_model::{ModelProject, WorkspaceModel};
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let folder = root.join("folder");
    let child = folder.join("child");
    std::fs::create_dir_all(&child).unwrap();
    git(&root, &["init", "-b", "main", "outside"]);
    let git_root = root.join("outside");
    git(&git_root, &["commit", "--allow-empty", "-m", "initial"]);
    let linked = folder.join("linked");
    git(
        &git_root,
        &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
    );
    let model = WorkspaceModel {
        projects: vec![
            ModelProject {
                repository: child.clone(),
                name: "Child folder".into(),
                kind: ProjectKind::Folder,
                ordinal: 1,
            },
            ModelProject {
                repository: git_root.join(".git"),
                name: "Other Git".into(),
                kind: ProjectKind::Git,
                ordinal: 2,
            },
        ],
        ..WorkspaceModel::default()
    };
    let scope = shared_project_session_scope(
        std::slice::from_ref(&folder),
        &folder,
        &model.projects,
        list_worktree_paths,
    )
    .unwrap();
    assert!(scope.contains(&folder.join("owned")));
    assert!(!scope.contains(&child.join("work")));
    assert!(!scope.contains(&linked));
    let child_scope = ProjectSessionScope::new(vec![child.clone()], vec![folder.clone()]);
    assert!(
        child_scope.contains(&child.join("work")),
        "removing a child still owns its scope beneath another project's root"
    );
    let mut missing = model;
    missing.projects[1].repository = root.join("missing.git");
    assert!(
        shared_project_session_scope(
            std::slice::from_ref(&folder),
            &folder,
            &missing.projects,
            list_worktree_paths
        )
        .is_err()
    );
}

#[test]
fn closing_a_folder_does_not_discover_git_worktrees_created_after_it_opened() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    git(&root, &["init", "-b", "main", "folder"]);
    let folder = root.join("folder");
    git(&folder, &["commit", "--allow-empty", "-m", "initial"]);
    let linked = root.join("linked");
    git(
        &folder,
        &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
    );
    let saved = vec![folder.clone()];
    assert_eq!(
        project_session_roots(&folder, ProjectKind::Folder, saved.clone()),
        saved
    );
    assert!(project_session_roots(&folder, ProjectKind::Git, saved).contains(&linked));
}

#[test]
fn a_picker_reopens_the_common_project_from_its_checkout_or_linked_subdirectory() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    git(&root, &["init", "-b", "main", "checkout"]);
    let checkout = root.join("checkout");
    git(&checkout, &["commit", "--allow-empty", "-m", "initial"]);
    let linked = root.join("linked");
    git(
        &checkout,
        &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
    );
    let linked_subdir = linked.join("subdir");
    std::fs::create_dir(&linked_subdir).unwrap();
    let repository = checkout.join(".git");

    for (selection, selected_worktree) in [(&checkout, &checkout), (&linked_subdir, &linked)] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (publish, queued) = super::super::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = publish;
        app.project_ui.closed.insert(repository.clone());
        app.workspace_model.identity = uuid::Uuid::new_v4();
        app.workspace_model.closed_projects.push(repository.clone());

        let location = super::super::tests::task_app_message(
            app.update(Message::RepositorySelected(Ok(selection.clone()))),
        );
        let Message::RepositoryLocationResolved { project_id, result } = location else {
            panic!("the picker must resolve its project before loading");
        };
        assert_eq!(result.as_ref().unwrap().repository, repository);
        let load = app.picked_repository_resolved(project_id, result);
        assert_eq!(
            app.project_ui
                .reopening
                .get(&project_id)
                .map(|target| &target.repository),
            Some(&repository)
        );
        assert!(app.project_ui.closed.contains(&repository));

        // A stale refresh that finishes while the picker is loading must
        // still observe the tombstone and cannot publish a reopen.
        let stale =
            super::super::load_repository(&checkout, None, CancellationToken::default()).unwrap();
        let stale_id = stale.project.id;
        app.repository_load.generations.insert(stale_id, 0);
        drop(app.update(Message::RepositoryLoaded {
            open_cards: false,
            project_id: stale_id,
            generation: 0,
            result: Ok(Box::new(stale)),
        }));
        assert!(app.sidebar_model.projects.is_empty());
        assert!(queued.try_recv().is_err());

        drop(app.update(super::super::tests::task_app_message(load)));
        assert!(!app.project_ui.closed.contains(&repository));
        assert_eq!(
            app.sidebar_model.project(project_id).unwrap().repository,
            repository
        );
        assert_eq!(app.active_workspace.as_ref(), Some(selected_worktree));
        assert!(std::iter::from_fn(|| queued.try_recv().ok()).any(|edit| {
            matches!(edit, crate::workspace_model::ModelEdit::ReopenProject { repository: key, .. }
                if key == repository)
        }));
    }
}

#[test]
fn a_picker_cannot_lift_another_projects_tombstone_or_interrupt_a_close() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    for name in ["first", "second"] {
        git(&root, &["init", "-b", "main", name]);
        git(
            &root.join(name),
            &["commit", "--allow-empty", "-m", "initial"],
        );
    }
    let checkout = root.join("first");
    let first = checkout.join(".git");
    let second = root.join("second/.git");
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.project_ui
        .closed
        .extend([first.clone(), second.clone()]);
    let closing_project = ProjectId::new();
    app.project_ui
        .closing
        .insert(closing_project, first.clone());

    let resolve = |app: &mut Cagents| {
        super::super::tests::task_app_message(
            app.update(Message::RepositorySelected(Ok(checkout.clone()))),
        )
    };
    let resolved = resolve(&mut app);
    drop(app.update(resolved));
    assert!(app.repository_load.generations.is_empty());
    assert!(app.project_ui.reopening.is_empty());
    assert!(app.project_ui.closed.contains(&first));
    app.project_ui.closing.remove(&closing_project);

    let resolved = resolve(&mut app);
    let Message::RepositoryLocationResolved { project_id, result } = resolved else {
        panic!("the picker must resolve its project before loading");
    };
    drop(app.picked_repository_resolved(project_id, result));
    let wrong = super::super::load_repository(
        &root.join("second"),
        Some(project_id),
        CancellationToken::default(),
    )
    .unwrap();
    let generation = app.repository_load.generations[&project_id];
    drop(app.update(Message::RepositoryLoaded {
        open_cards: true,
        project_id,
        generation,
        result: Ok(Box::new(wrong)),
    }));
    assert!(app.sidebar_model.projects.is_empty());
    assert!(app.project_ui.reopening.is_empty());
    assert!(app.project_ui.closed.contains(&first));
    assert!(app.project_ui.closed.contains(&second));
}

#[test]
fn a_later_close_wins_over_an_ordinary_picker_read() {
    let directory = tempfile::tempdir().unwrap();
    let checkout = directory.path().canonicalize().unwrap();
    git(&checkout, &["init", "-b", "main"]);
    git(&checkout, &["commit", "--allow-empty", "-m", "initial"]);
    let repository = checkout.join(".git");
    let poll = super::super::tests::task_app_message;

    for close_during_discovery in [true, false] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let loaded =
            super::super::load_repository(&checkout, None, CancellationToken::default()).unwrap();
        let project = loaded.project.id;
        app.repository_load.generations.insert(project, 0);
        drop(app.update(Message::RepositoryLoaded {
            open_cards: false,
            project_id: project,
            generation: 0,
            result: Ok(Box::new(loaded)),
        }));
        let (publish, queued) = super::super::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = publish;
        let resolved = poll(app.update(Message::RepositorySelected(Ok(checkout.clone()))));

        if close_during_discovery {
            drop(app.close_shared_project(&repository, &[]));
            drop(app.update(resolved));
        } else {
            let loaded = poll(app.update(resolved));
            assert!(!app.project_ui.is_reopening(&repository));
            drop(app.close_shared_project(&repository, &[]));
            drop(app.update(loaded));
        }
        assert!(app.project_ui.closed.contains(&repository));
        assert!(app.project_ui.resolved_picks.is_empty());
        assert!(!app.project_ui.is_reopening(&repository));
        assert!(queued.try_recv().is_err());
    }
}

#[test]
fn a_picker_cannot_reopen_a_later_close_after_observing_a_peer_reopen() {
    use super::super::workspace_model_sync::test_server::{connected, observed};
    use crate::workspace_model::delta::EditEffects;
    use crate::workspace_model::{ModelEdit, ModelProject, WorkspaceModel};

    let directory = tempfile::tempdir().unwrap();
    let checkout = directory.path().canonicalize().unwrap();
    git(&checkout, &["init", "-b", "main"]);
    git(&checkout, &["commit", "--allow-empty", "-m", "initial"]);
    let repository = checkout.join(".git");
    let poll = super::super::tests::task_app_message;

    for (during_discovery, snapshot, closes_again) in [
        (true, false, true),
        (true, true, true),
        (false, false, true),
        (false, true, true),
        (false, false, false),
    ] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (publish, queued) = super::super::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = publish;
        let closed = WorkspaceModel {
            identity: uuid::Uuid::new_v4(),
            sequence: 1,
            closed_projects: vec![repository.clone()],
            ..WorkspaceModel::default()
        };
        drop(app.apply_workspace_model_update(connected(closed.clone())));
        assert!(app.project_ui.closed.contains(&repository));
        let resolved = poll(app.update(Message::RepositorySelected(Ok(checkout.clone()))));
        let pending = if during_discovery {
            resolved
        } else {
            let loaded = poll(app.update(resolved));
            assert!(app.project_ui.is_reopening(&repository));
            loaded
        };

        let project = ModelProject {
            repository: repository.clone(),
            name: "checkout".into(),
            kind: ProjectKind::Git,
            ordinal: 1,
        };
        let reopened = if snapshot {
            connected(WorkspaceModel {
                identity: closed.identity,
                sequence: 2,
                projects: vec![project],
                ..WorkspaceModel::default()
            })
        } else {
            observed(
                &closed,
                2,
                ModelEdit::ReopenProject {
                    repository: repository.clone(),
                    name: project.name.clone(),
                    kind: project.kind,
                },
                EditEffects {
                    projects: vec![project],
                    ..EditEffects::default()
                },
            )
        };
        drop(app.apply_workspace_model_update(reopened));
        if closes_again {
            drop(app.apply_workspace_model_update(observed(
                &closed,
                3,
                ModelEdit::CloseProject {
                    repository: repository.clone(),
                },
                EditEffects {
                    removed_projects: vec![repository.clone()],
                    ..EditEffects::default()
                },
            )));
        }
        drop(app.update(pending));
        assert_eq!(app.project_ui.closed.contains(&repository), closes_again);
        assert_eq!(
            app.workspace_model.project(&repository).is_none(),
            closes_again
        );
        assert!(!app.project_ui.is_reopening(&repository));
        assert!(app.project_ui.resolved_picks.is_empty());
        assert!(app.project_ui.resolving_picks.is_empty());
        assert_eq!(
            app.active_workspace.as_deref() == Some(&checkout),
            !closes_again
        );
        assert!(!std::iter::from_fn(|| queued.try_recv().ok()).any(|edit| {
            matches!(edit, ModelEdit::ReopenProject { repository: key, .. } if key == repository)
        }));
    }
}

#[test]
fn focus_regain_does_not_hide_a_new_worktree_opened_through_the_picker() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    git(&root, &["init", "-b", "main", "checkout"]);
    let checkout = root.join("checkout");
    git(&checkout, &["commit", "--allow-empty", "-m", "initial"]);
    let mut app = super::super::tests::context_inspector_test_app(false);
    let first =
        super::super::load_repository(&checkout, None, CancellationToken::default()).unwrap();
    let project = first.project.id;
    app.repository_load.generations.insert(project, 0);
    drop(app.update(Message::RepositoryLoaded {
        open_cards: false,
        project_id: project,
        generation: 0,
        result: Ok(Box::new(first)),
    }));
    drop(app.select_worktree(checkout.clone(), false));
    let linked = root.join("linked");
    git(
        &checkout,
        &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
    );
    let picked = ProjectId::new();
    let picker = app.repository_load_task(linked.clone(), Some(picked), true);
    drop(app.update(super::super::tests::task_app_message(picker)));
    let generation = app.repository_load.generations[&picked];
    let listing =
        super::super::load_repository(&linked, Some(picked), CancellationToken::default()).unwrap();
    app.core.set_main_window_id(Some(window::Id::RESERVED));
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
        window::Id::RESERVED,
        true,
    ))));
    assert_eq!(
        app.repository_load.generations[&project], 0,
        "focus must not start a newer canonical read"
    );
    drop(app.update(Message::RepositoryLoaded {
        open_cards: true,
        project_id: picked,
        generation,
        result: Ok(Box::new(listing)),
    }));
    assert_eq!(app.sidebar_model.projects.len(), 1);
    assert!(
        app.sidebar_model.projects[0]
            .worktrees
            .iter()
            .any(|worktree| worktree.path == linked)
    );
    assert_eq!(app.active_workspace.as_ref(), Some(&linked));
    assert!(!app.refresh_ui.projects.contains_key(&picked));
}

#[test]
fn a_listing_older_than_a_deletion_cannot_bring_the_worktree_back() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let repository = root.join("checkout");
    let linked_path = root.join("linked");
    git(&root, &["init", "-b", "main", "checkout"]);
    git(&repository, &["commit", "--allow-empty", "-m", "initial"]);
    git(
        &repository,
        &[
            "worktree",
            "add",
            "-b",
            "linked",
            linked_path.to_str().unwrap(),
        ],
    );
    let mut app = super::super::tests::context_inspector_test_app(false);
    let (session, _) = SessionRuntime::open(
        directory.path().join("state.sqlite3"),
        crate::model::BootId::new("test"),
    )
    .unwrap();
    app.session = Some(session);
    let load_as = |project| {
        super::super::load_repository(&repository, project, CancellationToken::default()).unwrap()
    };
    let load = || load_as(None);
    let loaded = |app: &mut Cagents, project_id, repository, open_cards| {
        let generation = app.repository_load.generations[&project_id];
        drop(app.update(Message::RepositoryLoaded {
            open_cards,
            project_id,
            generation,
            result: Ok(Box::new(repository)),
        }));
    };

    let first = load();
    let project = first.project.id;
    let _ = app.repository_load_task(repository.clone(), Some(project), false);
    loaded(&mut app, project, first, false);
    let id = app.sidebar_model.projects[0]
        .worktrees
        .iter()
        .find(|worktree| worktree.path == linked_path)
        .unwrap()
        .id;

    // The worktree's own folder is picked to be opened, and that open
    // lands while the worktree is being deleted.
    let picked = ProjectId::new();
    let picker = app.repository_load_task(linked_path.clone(), Some(picked), true);
    drop(app.update(super::super::tests::task_app_message(picker)));
    let picked_listing =
        super::super::load_repository(&linked_path, None, CancellationToken::default()).unwrap();

    // Re-adding the repository starts a load under a new entry, and its
    // listing is taken while the worktree still exists, alongside one
    // created outside the app that the project has not listed yet.
    let second_path = root.join("second");
    git(
        &repository,
        &[
            "worktree",
            "add",
            "-b",
            "second",
            second_path.to_str().unwrap(),
        ],
    );
    let alias = ProjectId::new();
    let _ = app.repository_load_task(repository.clone(), Some(alias), false);
    let stale = load();

    let _ = app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(id),
        command: ProjectCommand::Delete,
    });
    let _ = app.handle_project_action(Action::ConfirmDelete);
    loaded(&mut app, picked, picked_listing, true);
    assert_ne!(app.active_workspace.as_ref(), Some(&linked_path));
    // The update that refused it reported why.
    assert_eq!(
        app.notices
            .recent()
            .next()
            .map(|entry| entry.notice.message.as_str()),
        Some("That worktree is being deleted.")
    );
    git(
        &repository,
        &["worktree", "remove", linked_path.to_str().unwrap()],
    );
    let target = app.project_ui.deletions[&id].target.clone();
    let _ = app.handle_project_action(Action::Deleted {
        capture: Box::new(app.capture_worktree_removal(&target)),
        target,
        result: Ok(()),
    });
    // The deletion's follow-up load of the project has begun, so the
    // older listing lands superseded: it neither brings the worktree
    // back nor settles the row that follow-up is reloading.
    assert!(app.sidebar_model.projects[0].reloading);
    loaded(&mut app, alias, stale, false);
    assert!(
        row(&app, id).is_none(),
        "the stale listing re-added the row"
    );
    assert!(
        app.sidebar_model.projects[0].reloading,
        "the stale listing settled the follow-up load"
    );
    let session = app.session.as_ref().unwrap();
    session.flush(Duration::from_secs(5)).unwrap();
    assert!(
        !session
            .operation_store()
            .load_worktree(id)
            .unwrap()
            .unwrap()
            .existence
            .is_open(),
        "the stale listing reopened the catalog row"
    );
    // What that listing had that was new, the follow-up lists too.
    loaded(&mut app, project, load_as(Some(project)), false);
    assert!(row(&app, id).is_none());
    assert!(
        app.sidebar_model.projects[0]
            .worktrees
            .iter()
            .any(|worktree| worktree.path == second_path)
    );

    // A worktree removed outside the app is caught the same way, and a
    // newer load's failure is not erased by the older success.
    let external = root.join("external");
    git(
        &repository,
        &[
            "worktree",
            "add",
            "-b",
            "external",
            external.to_str().unwrap(),
        ],
    );
    let alias = ProjectId::new();
    let _ = app.repository_load_task(repository.clone(), Some(alias), false);
    let older = load();
    git(
        &repository,
        &["worktree", "remove", external.to_str().unwrap()],
    );
    let _ = app.repository_load_task(repository.clone(), Some(project), false);
    let generation = app.repository_load.generations[&project];
    drop(app.update(Message::RepositoryLoaded {
        open_cards: false,
        project_id: project,
        generation,
        result: Err("fixture: unreadable".into()),
    }));
    loaded(&mut app, alias, older, false);
    let row_state = &app.sidebar_model.projects[0];
    assert!(
        !row_state
            .worktrees
            .iter()
            .any(|worktree| worktree.path == external),
        "an older listing brought back a worktree removed outside the app"
    );
    assert!(
        row_state.unreachable.is_some(),
        "an older success erased a newer failure"
    );

    // A listing no load of the project has overtaken still adds what the
    // project has not listed yet.
    let later = root.join("later");
    git(
        &repository,
        &["worktree", "add", "-b", "later", later.to_str().unwrap()],
    );
    let alias = ProjectId::new();
    let _ = app.repository_load_task(repository.clone(), Some(alias), false);
    loaded(&mut app, alias, load(), false);
    let row_state = &app.sidebar_model.projects[0];
    assert!(
        row_state
            .worktrees
            .iter()
            .any(|worktree| worktree.path == later)
    );
    assert!(row_state.unreachable.is_none());
}

fn git(directory: &Path, arguments: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(directory)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// With the catalog no longer consulted, Git's listing is the only guard
/// before the directory is removed. Each refusal leaves it in place. The
/// removal itself is not exercised: it first closes sessions through the
/// daemon, which a test must not reach.
#[test]
fn deletion_refuses_whatever_git_does_not_confirm_as_removable() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let repository = root.join("checkout");
    let linked = root.join("linked");
    git(&root, &["init", "-b", "main", "checkout"]);
    git(&repository, &["commit", "--allow-empty", "-m", "initial"]);
    git(
        &repository,
        &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
    );
    let records = RepositoryService::system("git")
        .list_worktrees(&repository, &CancellationToken::default())
        .unwrap();
    let id_of = |path: &Path| {
        records
            .iter()
            .find(|record| record.path == path)
            .unwrap()
            .id
    };
    let target = |worktree: Option<WorktreeId>, path: &Path| Target {
        project: ProjectId::new(),
        worktree,
        repository: repository.clone(),
        path: path.to_path_buf(),
        label: "linked".into(),
    };
    let linked_id = id_of(&linked);
    let refusal = |target: Target| delete_worktree(&target).unwrap_err();

    assert_eq!(
        refusal(target(None, &repository)),
        "The primary repository cannot be deleted."
    );
    assert_eq!(
        refusal(target(Some(id_of(&repository)), &repository)),
        "The primary worktree cannot be deleted."
    );
    assert_eq!(
        refusal(target(Some(WorktreeId::new()), &linked)),
        WORKTREE_CHANGED
    );
    assert_eq!(
        refusal(target(Some(linked_id), &root.join("elsewhere"))),
        WORKTREE_CHANGED
    );

    git(&repository, &["worktree", "lock", linked.to_str().unwrap()]);
    assert_eq!(
        refusal(target(Some(linked_id), &linked)),
        "The worktree is locked; unlock it explicitly in Git first."
    );
    assert!(linked.is_dir());

    // A bare repository lists itself first, as the primary it is.
    let bare = root.join("bare.git");
    git(&root, &["init", "--bare", "bare.git"]);
    let bare_id = RepositoryService::system("git")
        .list_worktrees(&bare, &CancellationToken::default())
        .unwrap()
        .into_iter()
        .find(|record| record.bare)
        .unwrap()
        .id;
    assert_eq!(
        delete_worktree(&Target {
            repository: bare.clone(),
            ..target(Some(bare_id), &bare)
        })
        .unwrap_err(),
        "The primary worktree cannot be deleted."
    );
    assert!(bare.is_dir());
}

#[test]
fn local_removal_preserves_a_nested_worktree_before_closing_sessions() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let repository = root.join("checkout");
    let parent = root.join("parent");
    let nested = parent.join(".worktrees/nested");
    git(&root, &["init", "-b", "main", "checkout"]);
    git(&repository, &["commit", "--allow-empty", "-m", "initial"]);
    git(
        &repository,
        &["worktree", "add", "-b", "parent", parent.to_str().unwrap()],
    );
    git(
        &repository,
        &["worktree", "add", "-b", "nested", nested.to_str().unwrap()],
    );
    let draft = nested.join("draft.txt");
    std::fs::write(&draft, "uncommitted work\n").unwrap();
    let service = RepositoryService::system("git");
    let cancellation = CancellationToken::new();
    let record = service
        .list_worktrees(&repository, &cancellation)
        .unwrap()
        .into_iter()
        .find(|record| record.path == parent)
        .unwrap();
    let target = Target {
        project: ProjectId::new(),
        worktree: Some(record.id),
        repository,
        path: parent.clone(),
        label: "parent".into(),
    };

    let assert_preserved = |draft: &Path| {
        let failure = delete_worktree_with(&target, &service, |_| {
            panic!("a nested worktree must be detected before closing sessions")
        })
        .unwrap_err();
        assert!(failure.contains("another registered worktree"), "{failure}");
        assert_eq!(
            std::fs::read_to_string(draft).unwrap(),
            "uncommitted work\n"
        );
    };
    assert_preserved(&draft);

    std::fs::remove_dir_all(&nested).unwrap();
    let records = service
        .list_worktrees(&target.repository, &cancellation)
        .unwrap();
    assert!(
        records
            .iter()
            .any(|record| { record.path == nested && record.prunable_reason.is_some() })
    );

    let alias = root.join("outside");
    let moved = parent.join("moved");
    git(
        &target.repository,
        &["worktree", "add", "-b", "moved", alias.to_str().unwrap()],
    );
    std::fs::rename(&alias, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &alias).unwrap();
    let draft = moved.join("draft.txt");
    std::fs::write(&draft, "uncommitted work\n").unwrap();
    assert!(
        service
            .list_worktrees(&target.repository, &cancellation)
            .unwrap()
            .iter()
            .any(|record| record.path == alias && record.prunable_reason.is_none())
    );
    assert_preserved(&draft);
    std::fs::remove_file(&alias).unwrap();
    std::fs::remove_dir_all(&moved).unwrap();

    delete_worktree_with(&target, &service, |_| Ok(())).unwrap();
    assert!(!parent.exists());
}

#[test]
fn dirty_worktree_confirmation_warns_without_blocking() {
    let repository = PathBuf::from("/repo");
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), Some("main".into()));
    let mut linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join("worktrees/feature"),
        Some("feature".into()),
    );
    linked.dirty = Some(crate::repository::DirtyState {
        unstaged: 1,
        untracked: 1,
        ..Default::default()
    });
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    let editor = CardId::new();
    let mut runtime = RepositoryRuntime::dirty_fixture(editor);
    runtime.descriptor.worktree = linked.path.clone();
    app.cards
        .insert(editor, CardRuntime::Repository(Box::new(runtime)));
    drop(app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(linked.id),
        command: ProjectCommand::Delete,
    }));
    let dialog = app.project_ui.dialog.as_ref().unwrap();
    assert!(dialog.blocker.is_none());
    assert_eq!(
        app.worktree_deletion_warning(&dialog.target).as_deref(),
        Some("Uncommitted changes and unsaved editor changes in this worktree will be discarded.")
    );
    drop(app.handle_project_action(Action::ConfirmDelete));
    assert!(app.project_ui.dialog.is_none());
    assert!(app.project_ui.is_deleting(linked.id));
}

#[test]
fn confirmed_removal_discards_worktree_changes_and_retains_the_branch() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let repository = root.join("checkout");
    let linked = root.join("linked");
    git(&root, &["init", "-b", "main", "checkout"]);
    std::fs::write(repository.join("tracked.txt"), "initial\n").unwrap();
    git(&repository, &["add", "tracked.txt"]);
    git(&repository, &["commit", "-m", "initial"]);
    git(
        &repository,
        &["worktree", "add", "-b", "feature", linked.to_str().unwrap()],
    );
    let service = RepositoryService::system("git");
    let cancellation = CancellationToken::default();
    let record = service
        .list_worktrees(&repository, &cancellation)
        .unwrap()
        .into_iter()
        .find(|record| record.path == linked)
        .unwrap();
    let original_head = record.head_oid.clone();
    std::fs::write(linked.join("tracked.txt"), "staged\n").unwrap();
    git(&linked, &["add", "tracked.txt"]);
    std::fs::write(linked.join("tracked.txt"), "unstaged\n").unwrap();
    std::fs::write(linked.join("untracked.txt"), "untracked\n").unwrap();
    let target = Target {
        project: ProjectId::new(),
        worktree: Some(record.id),
        repository: repository.clone(),
        path: linked.clone(),
        label: "feature".into(),
    };
    // Exercise the actual Git removal command without reaching a user's daemon.
    let command = worktree_removal_command(&target);
    SystemProcessExecutor
        .execute(&command, &cancellation)
        .unwrap()
        .require_success(&command.program)
        .unwrap();
    assert!(!linked.exists());
    assert!(
        !service
            .list_worktrees(&repository, &cancellation)
            .unwrap()
            .iter()
            .any(|record| record.id == target.worktree.unwrap())
    );
    let head = std::process::Command::new("git")
        .arg("-C")
        .arg(&repository)
        .args(["rev-parse", "feature"])
        .output()
        .unwrap();
    assert!(head.status.success());
    assert_eq!(
        String::from_utf8(head.stdout).unwrap().trim(),
        original_head.unwrap()
    );
    assert!(repository.join("tracked.txt").exists());
}

#[test]
fn local_removal_rechecks_directories_before_running_git() {
    use crate::process::{ProcessFailure, ProcessOutput};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Change {
        BranchReplaced,
        DetachedReplaced,
        CheckoutDisappeared,
        MissingCheckoutRecreated,
        AdminReplaced,
    }

    struct ChangeDirectories {
        checkout: PathBuf,
        admin: PathBuf,
        change: Change,
        git_pointer: Vec<u8>,
        sessions_closed: AtomicBool,
    }

    impl ProcessExecutor for ChangeDirectories {
        fn execute(
            &self,
            command: &CommandSpec,
            token: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            assert!(
                !command
                    .arguments
                    .windows(2)
                    .any(|pair| pair[0] == "worktree" && pair[1] == "remove"),
                "Git must not run after {:?}",
                self.change
            );
            let output = SystemProcessExecutor.execute(command, token)?;
            // With a checkout, the last Git read resolves its admin path.
            // For an absent checkout, Git can still retain its detached tip.
            let trigger = if self.change == Change::MissingCheckoutRecreated {
                "update-ref"
            } else {
                "--git-dir"
            };
            if self.sessions_closed.load(Ordering::Relaxed)
                && command.arguments.iter().any(|argument| argument == trigger)
            {
                assert!(output.success);
                if self.change == Change::AdminReplaced {
                    let moved = self.admin.with_file_name("moved-admin");
                    std::fs::rename(&self.admin, &moved).unwrap();
                    std::fs::create_dir(&self.admin).unwrap();
                    for name in ["HEAD", "commondir", "gitdir"] {
                        std::fs::copy(moved.join(name), self.admin.join(name)).unwrap();
                    }
                } else {
                    if self.checkout.is_dir() {
                        std::fs::rename(&self.checkout, self.checkout.with_file_name("moved"))
                            .unwrap();
                    }
                    if self.change != Change::CheckoutDisappeared {
                        std::fs::create_dir(&self.checkout).unwrap();
                        std::fs::write(self.checkout.join(".git"), &self.git_pointer).unwrap();
                        std::fs::write(self.checkout.join("notes.txt"), "replacement work")
                            .unwrap();
                    }
                }
            }
            Ok(output)
        }
    }

    let Some(_git_fixture) = cagents::repository::isolated_git_test(
        "app::project_ui::tests::local_removal_rechecks_directories_before_running_git",
    ) else {
        return;
    };
    for change in [
        Change::BranchReplaced,
        Change::DetachedReplaced,
        Change::CheckoutDisappeared,
        Change::MissingCheckoutRecreated,
        Change::AdminReplaced,
    ] {
        let directory = cagents::repository::retained_managed_fixture_directory();
        let root = directory.path().canonicalize().unwrap();
        let repository = root.join("checkout");
        let checkout = root.join("linked");
        git(&root, &["init", "-b", "main", "checkout"]);
        git(&repository, &["commit", "--allow-empty", "-m", "initial"]);
        if change == Change::BranchReplaced {
            git(
                &repository,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "feature",
                    checkout.to_str().unwrap(),
                ],
            );
        } else {
            git(
                &repository,
                &["worktree", "add", "--detach", checkout.to_str().unwrap()],
            );
        }
        let system = RepositoryService::system("git");
        let cancellation = CancellationToken::new();
        let record = system
            .list_worktrees(&repository, &cancellation)
            .unwrap()
            .into_iter()
            .find(|record| record.path == checkout)
            .unwrap();
        let admin = system.git_dir(&checkout, &cancellation).unwrap();
        let git_pointer = std::fs::read(checkout.join(".git")).unwrap();
        if change == Change::MissingCheckoutRecreated {
            std::fs::remove_dir_all(&checkout).unwrap();
        }
        let executor = Arc::new(ChangeDirectories {
            checkout: checkout.clone(),
            admin: admin.clone(),
            change,
            git_pointer,
            sessions_closed: AtomicBool::new(false),
        });
        let service = RepositoryService::new("git", Arc::clone(&executor));
        let target = Target {
            project: ProjectId::new(),
            worktree: Some(record.id),
            repository,
            path: checkout.clone(),
            label: "linked".into(),
        };

        let failure = delete_worktree_with(&target, &service, |_| {
            executor.sessions_closed.store(true, Ordering::Relaxed);
            Ok(())
        })
        .unwrap_err();

        assert_eq!(failure, WORKTREE_CHANGED, "{change:?}");
        match change {
            Change::AdminReplaced => {
                assert!(admin.with_file_name("moved-admin").join("gitdir").is_file());
                assert!(checkout.join(".git").is_file());
            }
            Change::CheckoutDisappeared => {
                assert!(!checkout.exists());
                assert!(checkout.with_file_name("moved").join(".git").is_file());
            }
            _ => {
                assert_eq!(
                    std::fs::read_to_string(checkout.join("notes.txt")).unwrap(),
                    "replacement work"
                );
            }
        }
        assert!(admin.join("gitdir").is_file());
    }
}

#[test]
fn local_removal_preserves_a_detached_tip_when_its_last_branch_disappears() {
    use crate::process::{ProcessFailure, ProcessOutput};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct DeleteRetainingBranch {
        repository: PathBuf,
        checkout: PathBuf,
        reachability_checks: AtomicUsize,
    }

    impl ProcessExecutor for DeleteRetainingBranch {
        fn execute(
            &self,
            command: &CommandSpec,
            token: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let output = SystemProcessExecutor.execute(command, token)?;
            if command
                .arguments
                .iter()
                .any(|argument| argument == "rev-list")
                && self.reachability_checks.fetch_add(1, Ordering::Relaxed) == 1
            {
                assert_eq!(output.stdout, b"0\n");
                git(&self.repository, &["branch", "-D", "retaining-branch"]);
                let attempted = std::process::Command::new("git")
                    .arg("-C")
                    .arg(&self.checkout)
                    .args([
                        "-c",
                        "user.name=Fixture",
                        "-c",
                        "user.email=fixture@example.invalid",
                        "commit",
                        "--allow-empty",
                        "-m",
                        "concurrent work",
                    ])
                    .output()
                    .unwrap();
                assert!(!attempted.status.success());
                let error = String::from_utf8_lossy(&attempted.stderr);
                assert!(
                    error.contains("HEAD.lock") || error.contains("tables.list.lock"),
                    "{error}"
                );
            }
            Ok(output)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let repository = root.join("checkout");
    let detached = root.join("detached");
    git(&root, &["init", "-b", "main", "checkout"]);
    git(&repository, &["commit", "--allow-empty", "-m", "initial"]);
    git(
        &repository,
        &["worktree", "add", "--detach", detached.to_str().unwrap()],
    );
    git(&detached, &["commit", "--allow-empty", "-m", "detached"]);
    let cancellation = CancellationToken::default();
    let executor = Arc::new(DeleteRetainingBranch {
        repository: repository.clone(),
        checkout: detached.clone(),
        reachability_checks: AtomicUsize::new(0),
    });
    let service = RepositoryService::new("git", Arc::clone(&executor));
    let record = service
        .list_worktrees(&repository, &cancellation)
        .unwrap()
        .into_iter()
        .find(|record| record.path == detached)
        .unwrap();
    let head = record.head_oid.as_deref().unwrap();
    git(&repository, &["branch", "retaining-branch", head]);
    let target = Target {
        project: ProjectId::new(),
        worktree: Some(record.id),
        repository: repository.clone(),
        path: detached.clone(),
        label: "detached".into(),
    };

    delete_worktree_with(&target, &service, |_| Ok(())).unwrap();

    assert!(!detached.exists());
    assert_eq!(executor.reachability_checks.load(Ordering::Relaxed), 2);
    let reference = format!("refs/cagents/removed-worktree-heads/{head}");
    let retained = std::process::Command::new("git")
        .arg("-C")
        .arg(&repository)
        .args(["rev-parse", "--verify", &reference])
        .output()
        .unwrap();
    assert!(retained.status.success());
    assert_eq!(String::from_utf8(retained.stdout).unwrap().trim(), head);
}

/// Removing a detached worktree drops its HEAD. When nothing else holds
/// the commits there, deletion is refused before any session closes;
/// once a branch or tag holds them, or the worktree is on a branch,
/// nothing is refused and Git removes it.
#[test]
fn deletion_keeps_commits_only_a_detached_head_holds() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let repository = root.join("checkout");
    git(&root, &["init", "-b", "main", "checkout"]);
    git(&repository, &["commit", "--allow-empty", "-m", "initial"]);
    let detached = root.join("detached");
    let branched = root.join("branched");
    let reachable = root.join("reachable");
    git(
        &repository,
        &["worktree", "add", "--detach", detached.to_str().unwrap()],
    );
    git(&detached, &["commit", "--allow-empty", "-m", "first"]);
    git(&detached, &["commit", "--allow-empty", "-m", "second"]);
    git(
        &repository,
        &[
            "worktree",
            "add",
            "-b",
            "feature",
            branched.to_str().unwrap(),
        ],
    );
    git(&branched, &["commit", "--allow-empty", "-m", "unpushed"]);
    git(
        &repository,
        &[
            "worktree",
            "add",
            "--detach",
            reachable.to_str().unwrap(),
            "main",
        ],
    );
    let service = RepositoryService::system("git");
    let cancellation = CancellationToken::default();
    let records = service.list_worktrees(&repository, &cancellation).unwrap();
    let record = |path: &Path| records.iter().find(|record| record.path == path).unwrap();
    let target = |path: &Path| Target {
        project: ProjectId::new(),
        worktree: Some(record(path).id),
        repository: repository.clone(),
        path: path.to_path_buf(),
        label: "linked".into(),
    };
    let head = record(&detached).head_oid.clone().unwrap();
    let short = &head[..12];

    // A commit Git cannot read is not counted as kept.
    let unreadable = WorktreeRecord {
        head_oid: Some("0123456789abcdef0123456789abcdef01234567".into()),
        ..record(&detached).clone()
    };
    let failure = service
        .refuse_losing_detached_commits(&repository, &unreadable, &cancellation)
        .unwrap_err();
    assert!(
        failure.starts_with(
            "Could not check whether detached HEAD 0123456789ab has commits on no branch, \
                 tag or remote, so the worktree was kept:"
        ),
        "{failure}"
    );

    let refusal = delete_worktree(&target(&detached)).unwrap_err();
    assert_eq!(
        refusal,
        format!(
            "Detached HEAD {short} has 2 commits on no branch, tag or remote, which deleting \
                 the worktree would lose. Keep them on a branch first, for example with \
                 `git branch NAME {short}`."
        )
    );
    assert!(detached.is_dir());

    // A tag holds them as well as a branch would.
    git(&repository, &["tag", "kept", &head]);
    let refreshed = service.list_worktrees(&repository, &cancellation).unwrap();
    for path in [&detached, &branched, &reachable] {
        let record = refreshed
            .iter()
            .find(|record| &record.path == path)
            .unwrap();
        assert_eq!(
            service.refuse_losing_detached_commits(&repository, record, &cancellation),
            Ok(()),
            "{}",
            path.display()
        );
    }
    for path in [&detached, &branched, &reachable] {
        let command = worktree_removal_command(&target(path));
        SystemProcessExecutor
            .execute(&command, &cancellation)
            .unwrap()
            .require_success(&command.program)
            .unwrap();
        assert!(!path.exists(), "{}", path.display());
    }
}

#[test]
fn deletion_dialog_names_the_kept_branch_and_none_for_a_detached_head() {
    let repository = PathBuf::from("/repo");
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), Some("main".into()));
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join("worktrees/feature"),
        Some("feature".into()),
    );
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    drop(app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(linked.id),
        command: ProjectCommand::Delete,
    }));
    let target = app.project_ui.dialog.as_ref().unwrap().target.clone();
    assert_eq!(
        app.worktree_retained_branch(&target).as_deref(),
        Some("The branch feature is kept.")
    );
    let row = app
        .sidebar_model
        .projects
        .iter_mut()
        .find(|row| row.id == project)
        .unwrap()
        .worktrees
        .iter_mut()
        .find(|row| row.id == linked.id)
        .unwrap();
    row.detached = true;
    assert_eq!(app.worktree_retained_branch(&target), None);
}

#[test]
fn teardown_project_runtime_clears_per_project_caches_and_preserves_other_projects() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let doomed = ProjectId::new();
    let survivor = ProjectId::new();
    let repo = GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap();

    let doomed_refresh = CancellationToken::new();
    let survivor_refresh = CancellationToken::new();
    let doomed_pr = CancellationToken::new();
    let survivor_pr = CancellationToken::new();

    app.refresh_ui
        .projects
        .insert(doomed, doomed_refresh.clone());
    app.refresh_ui
        .projects
        .insert(survivor, survivor_refresh.clone());
    app.refresh_ui.schedule_remote_started(doomed);
    app.repository_load.github_availability.insert(
        doomed,
        GitHubAvailability::Failed {
            detail: "offline".into(),
        },
    );
    app.repository_load.github_availability.insert(
        survivor,
        GitHubAvailability::Failed {
            detail: "offline".into(),
        },
    );
    app.device_ui.disconnected.insert(doomed);
    app.device_ui.probe.reading(doomed, Instant::now());
    app.device_ui.probe.lost(doomed, Instant::now());
    app.repository_load
        .review_repositories
        .insert(doomed, repo.clone());
    app.repository_load
        .review_repositories
        .insert(survivor, repo);
    app.repository_load.generations.insert(doomed, 7);
    app.repository_load.generations.insert(survivor, 9);
    app.repository_load
        .pr_cancellations
        .insert(doomed, doomed_pr.clone());
    app.repository_load
        .pr_cancellations
        .insert(survivor, survivor_pr.clone());
    app.channel_ui
        .retired_worktree_projects
        .insert(PathBuf::from("/tmp/doomed-wt"), doomed);
    app.channel_ui
        .retired_worktree_projects
        .insert(PathBuf::from("/tmp/survivor-wt"), survivor);

    app.teardown_project_runtime(doomed);

    assert!(doomed_refresh.is_cancelled());
    assert!(doomed_pr.is_cancelled());
    assert!(!survivor_refresh.is_cancelled());
    assert!(!survivor_pr.is_cancelled());
    assert!(!app.refresh_ui.projects.contains_key(&doomed));
    assert!(app.refresh_ui.projects.contains_key(&survivor));
    assert!(
        !app.repository_load
            .github_availability
            .contains_key(&doomed)
    );
    assert!(
        app.repository_load
            .github_availability
            .contains_key(&survivor)
    );
    assert!(!app.device_ui.disconnected.contains(&doomed));
    assert!(app.device_ui.probe.due_at().is_none());
    assert!(
        !app.repository_load
            .review_repositories
            .contains_key(&doomed)
    );
    assert!(
        app.repository_load
            .review_repositories
            .contains_key(&survivor)
    );
    assert!(!app.repository_load.generations.contains_key(&doomed));
    assert_eq!(app.repository_load.generations.get(&survivor), Some(&9));
    assert!(!app.repository_load.pr_cancellations.contains_key(&doomed));
    assert!(app.repository_load.pr_cancellations.contains_key(&survivor));
    assert!(
        !app.channel_ui
            .retired_worktree_projects
            .contains_key(Path::new("/tmp/doomed-wt"))
    );
    assert_eq!(
        app.channel_ui
            .retired_worktree_projects
            .get(Path::new("/tmp/survivor-wt")),
        Some(&survivor)
    );
}
