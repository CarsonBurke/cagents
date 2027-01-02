use super::*;
use crate::sidebar::RowDeletion;
use crate::worktree_cleanup::WORKTREE_CHANGED;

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

/// A device's project shows its owner's picture once the device has said whose
/// repository it is, and keeps it when a later read fails.
#[test]
fn a_device_projects_owner_picture_follows_the_devices_github_read() {
    removal_callback_test(|| {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project = add_avatar_project(&mut app, "first");
        let read = |app: &mut Cagents, result| {
            drop(app.read_device_github(project, false));
            drop(app.device_github_read(project, result));
        };
        let ready = || {
            Ok(crate::repository::GitHubRead {
                availability: avatar_availability("octocat", "first"),
                head_repositories: vec![],
            })
        };
        read(
            &mut app,
            Err(crate::device_service::ReaderError::TransportDrop(
                "The device stopped answering".into(),
            )),
        );
        assert!(app.project_ui.avatar_projects.is_empty());

        read(&mut app, ready());
        let owner = app.project_ui.avatar_projects[&project].clone();
        let loaded = Action::AvatarLoaded {
            request: avatar_request(&app, &owner).id,
            owner,
            image: Some(iced::advanced::image::Handle::from_rgba(
                1,
                1,
                vec![0, 0, 0, 255],
            )),
        };
        assert!(runs_in_device_window(&loaded));
        drop(app.handle_project_action(loaded));
        let shown = |app: &Cagents| app.sidebar_model.project(project).unwrap().avatar.is_some();
        assert!(shown(&app));
        read(&mut app, ready());
        assert!(shown(&app));
        read(
            &mut app,
            Err(crate::device_service::ReaderError::TransportDrop(
                "The device stopped answering".into(),
            )),
        );
        assert!(shown(&app));

        // Its folder lost its repository.
        let folder = app
            .sidebar_model
            .project(project)
            .unwrap()
            .repository
            .clone();
        let plain = crate::device_service::Navigation {
            repository: folder.clone(),
            worktrees: vec![crate::device_service::NavigationWorktree {
                path: folder,
                ..Default::default()
            }],
        };
        app.repository_load.generations.insert(project, 1);
        drop(app.device_project_loaded(project, 1, Ok(plain)));
        assert!(!shown(&app));
        // An answer from before that doesn't bring it back.
        drop(app.device_github_read(project, ready()));
        assert!(!shown(&app));
        assert!(!app.sidebar_model.project(project).unwrap().github_ready);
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

/// A load lists the checkouts before GitHub answers, so a missing GitHub CLI
/// is still what the menus say until it does.
#[test]
fn a_github_refusal_stands_until_github_answers_again() {
    removal_callback_test(|| {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let project = ProjectId::new();
        let loaded = load_project(
            directory.path(),
            Some(project),
            CancellationToken::new(),
            true,
            Some(ProjectKind::Folder),
        )
        .unwrap();
        let missing = GitHubAvailability::MissingCli.refusal();
        assert!(missing.is_some());
        for (generation, github, refusal) in [
            (1, GitHubAvailability::MissingCli, missing),
            (2, GitHubAvailability::Loading { confirmed: None }, missing),
            (3, GitHubAvailability::NotAssociated, None),
        ] {
            let mut loaded = loaded.clone();
            loaded.github = github;
            app.repository_load.generations.insert(project, generation);
            drop(app.update(Message::RepositoryLoaded {
                open_cards: false,
                project_id: project,
                generation,
                result: Ok(Box::new(loaded)),
            }));
            assert_eq!(
                app.sidebar_model.project(project).unwrap().github_refusal,
                refusal,
                "load {generation}"
            );
        }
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
            detail: None,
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
        app.project_removal_kept(removal),
        "Couldn’t read this project. No folder found at /mnt/docs. Any project files stay on disk."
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
        app.project_removal_kept(app.project_ui.remove_dialog.as_ref().unwrap()),
        "The folder and its files stay on disk.",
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
                drop(app.ask_project_removal(project, BTreeSet::new(), false));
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
        result: Ok(Box::default()),
    }));
    assert_eq!(
        app.active_workspace, None,
        "the window stays on no worktree"
    );
    assert!(list.is_some() && app.workspace.focused() == list);
}

/// A chat with a draft in each of `directories`, all in one channel of
/// `project`, which the window shows with the first of them in front.
fn channel_of_chats(
    app: &mut Cagents,
    project: ProjectId,
    directories: &[&Path],
) -> (crate::model::ChannelId, CardId) {
    let cards = directories
        .iter()
        .map(|directory| {
            drop(app.new_native_chat(
                crate::agent::Provider::Claude,
                Some(directory.to_path_buf()),
            ));
            let chat = app.workspace.focused().unwrap();
            super::super::chat_ui::tests::write(app, chat, "Draft");
            chat
        })
        .collect::<Vec<_>>();
    let id = crate::model::ChannelId::new();
    let front = cards[0];
    Arc::make_mut(&mut app.durable)
        .channels
        .push(crate::model::ProjectChannel {
            title_source: Default::default(),
            id,
            project_id: project,
            title: "Channel".into(),
            ordinal: 0,
            shared: false,
            cards,
            focused: Some(front),
            checkout: None,
        });
    drop(app.select_channel(id));
    drop(app.workspace.resize_viewport(1600.0));
    assert_eq!(app.durable.active_channel, Some(id));
    assert_eq!(app.workspace.focused(), Some(front));
    (id, front)
}

/// `finished` arrives while someone types in the sidebar's search, and what
/// they type goes on there. Going to `channel` themselves still gives the
/// keyboard to its chat.
fn finishes_beside_the_search(
    app: &mut Cagents,
    (channel, chat): (crate::model::ChannelId, CardId),
    finished: Message,
) {
    let mut window = super::super::tests::Keyboard::new(app);
    window.update(Message::FocusProjectSearch);
    assert_eq!(window.focused(), Some(sidebar::search_focus_id()));
    window.update(finished);
    assert_eq!(window.app.workspace.focused(), Some(chat));
    assert_eq!(window.focused(), Some(sidebar::search_focus_id()));

    let chosen = window.app.select_channel(channel);
    window.run(chosen);
    assert_eq!(
        window.focused(),
        Some(window.app.card_keyboard_focus(chat)),
        "the channel was chosen"
    );
}

/// The channel in front is settled again once a worktree is gone, with the
/// worktree's own panes taken out of it. Neither is a choice of its chat.
#[test]
fn a_finished_deletion_leaves_the_keyboard_where_it_is() {
    for loses_a_pane in [false, true] {
        let (mut app, _root, target) = removal_lsp_app();
        let directories: &[&Path] = if loses_a_pane {
            &[&target.repository, &target.path]
        } else {
            &[&target.repository]
        };
        let shown = channel_of_chats(&mut app, target.project, directories);
        let capture = Box::new(app.capture_worktree_removal(&target));
        std::fs::remove_dir(&target.path).unwrap();
        let finished = Message::ProjectUi(Action::Deleted {
            target,
            capture,
            result: Ok(Box::default()),
        });
        finishes_beside_the_search(&mut app, shown, finished);
        assert_eq!(app.workspace.order().count(), 1);
    }
}

/// A chat in front whose worktree has been deleted, the chat beside it, which
/// takes its place, and what the window hears of the deletion.
fn front_chat_going(app: &mut Cagents, target: Target) -> (CardId, CardId, Message) {
    let (_, gone) = channel_of_chats(app, target.project, &[&target.path, &target.repository]);
    let (next, deleted) = pane_going(app, target, gone);
    (gone, next, deleted)
}

/// The pane beside `gone`, whose worktree has been deleted, and what the window
/// hears of the deletion.
fn pane_going(app: &mut Cagents, target: Target, gone: CardId) -> (CardId, Message) {
    let next = app.workspace.order().find(|card| *card != gone).unwrap();
    let capture = Box::new(app.capture_worktree_removal(&target));
    std::fs::remove_dir(&target.path).unwrap();
    let deleted = Message::ProjectUi(Action::Deleted {
        target,
        capture,
        result: Ok(Box::default()),
    });
    (next, deleted)
}

/// Makes a terminal in `directory` of the chat `card`.
fn become_terminal(app: &mut Cagents, card: CardId, directory: &Path, root: &Path) {
    let session = fresh_terminal_session(LaunchRecipe::shell(directory.to_path_buf()).unwrap());
    let surface = super::super::tests::unconnected_surface(root, session.id);
    app.card_state_mut(card).unwrap().kind = CardKind::Terminal(session);
    app.cards.insert(card, CardRuntime::Terminal(surface));
}

fn type_x(window: &mut super::super::tests::Keyboard<'_>) {
    let (messages, heard) = window.deliver_letter("x");
    for message in messages.into_iter().chain([heard]) {
        window.update(message);
    }
}

/// How often the window said that the pane being typed in is gone.
fn told_of_lost_pane(app: &Cagents) -> usize {
    app.notices
        .recent()
        .filter(|entry| {
            entry
                .notice
                .message
                .as_str()
                .starts_with("The pane you were typing in is gone.")
        })
        .count()
}

/// The chat being typed in goes with its worktree. The next letters and Enter
/// were meant for it, so they do nothing in the pane that takes its place, a
/// chat or a terminal, until they pause. The window says so once.
#[test]
fn typing_ends_with_the_chat_it_was_for() {
    use super::super::keyboard_focus::LandingEvent;
    use super::super::tests::{KeyPress, Keyboard};
    use keyboard::key::Named;

    for terminal in [false, true] {
        let (mut app, root, target) = removal_lsp_app();
        // Or no terminal takes keys.
        app.refresh_ui.focused = true;
        let repository = target.repository.clone();
        let (gone, next, deleted) = front_chat_going(&mut app, target);
        let composer = app.card_keyboard_focus(gone);
        let mut window = Keyboard::new(&mut app);
        window.press(Named::Shift);
        window.focus(&composer);
        window.update(deleted);
        assert_eq!(window.app.workspace.focused(), Some(next));
        if terminal {
            become_terminal(window.app, next, &repository, root.path());
        }

        let tab = window.app.card_header_widget_id(next);
        let draft = (!terminal).then(|| window.app.chat_composer_text(next));
        if terminal {
            window.focus(&tab);
        }
        assert_eq!(window.focused(), Some(tab.clone()));
        assert_eq!(told_of_lost_pane(window.app), 0, "nothing was typed yet");
        // The tab has the first letter.
        let (messages, heard) = window.deliver_letter("x");
        assert!(matches!(heard, Message::KeyEvent { captured: true, .. }));
        assert!(
            messages.iter().any(|message| matches!(
                message,
                Message::Landing(LandingEvent::Typed(card)) if *card == next
            )),
            "terminal: {terminal}"
        );
        for message in messages.into_iter().chain([heard]) {
            window.update(message);
        }
        assert_eq!(told_of_lost_pane(window.app), 1, "said before any Enter");
        // Every key goes on with the typing, the ones that delete and paste
        // and one held down too.
        let control = keyboard::Modifiers::CTRL;
        for key in [
            KeyPress::named(Named::Enter),
            KeyPress::named(Named::ArrowDown),
            KeyPress::named(Named::Backspace),
            KeyPress::named(Named::Backspace).repeat(true),
            KeyPress::named(Named::Delete),
            KeyPress::named(Named::Backspace).modifiers(control),
            KeyPress::character("v").modifiers(control),
            KeyPress::character("c").modifiers(control),
            KeyPress::named(Named::Tab),
            KeyPress::character(" "),
        ] {
            let before = window.app.landing_ends().expect("a wait");
            window.press_key(key);
            assert!(window.app.landing_ends().expect("a wait") > before);
            assert_eq!(window.focused().as_ref(), Some(&tab));
        }
        type_x(&mut window);
        if let Some(draft) = &draft {
            assert_eq!(draft.as_deref(), Some("Draft"));
            assert_eq!(&window.app.chat_composer_text(next), draft);
        }
        assert_eq!(window.focused(), Some(tab));
        assert_eq!(told_of_lost_pane(window.app), 1);
        let told = window
            .app
            .notices
            .recent()
            .find(|entry| entry.notice.message.starts_with("The pane you were typing"))
            .expect("the window said so");
        assert_eq!(
            told.notice.severity,
            crate::app::notices::NoticeSeverity::Warning
        );
        assert_eq!(told.expires_at, None, "it stays until it is dismissed");

        let paused = window.app.pause_typing();
        window.update(paused);
        assert_eq!(
            window.focused(),
            Some(window.app.card_keyboard_focus(next)),
            "after a pause the pane in front has the keyboard, terminal: {terminal}"
        );
        if let Some(draft) = draft {
            type_x(&mut window);
            assert_ne!(window.app.chat_composer_text(next), draft);
        }
    }
}

/// Going to the pane that took the place of a lost one, as from the palette,
/// needs no pause: the pane has the keyboard at once.
#[test]
fn choosing_the_pane_that_replaced_a_lost_one_ends_the_wait() {
    use super::super::tests::Keyboard;
    use keyboard::key::Named;

    let (mut app, _root, target) = removal_lsp_app();
    let (gone, next, deleted) = front_chat_going(&mut app, target);
    let composer = app.card_keyboard_focus(gone);
    let mut window = Keyboard::new(&mut app);
    window.press(Named::Shift);
    window.focus(&composer);
    window.update(deleted);
    type_x(&mut window);
    assert!(window.app.landed_on(next));

    window.update(Message::FocusCard(next));
    assert!(!window.app.landed_on(next));
    assert_eq!(window.focused(), Some(window.app.card_keyboard_focus(next)));
}

/// A key is meant for the lost pane also where nothing has the keyboard, as
/// after its dialog went with it. A chat takes such a key into its draft, and a
/// terminal, which takes keys without native focus, into its shell.
#[test]
fn typing_for_a_lost_pane_goes_nowhere_with_the_keyboard_on_nothing() {
    use super::super::tests::Keyboard;
    use keyboard::key::Named;

    for terminal in [false, true] {
        let (mut app, root, target) = removal_lsp_app();
        // Or no terminal takes keys.
        app.refresh_ui.focused = true;
        let repository = target.repository.clone();
        let (_, next, deleted) = front_chat_going(&mut app, target);
        let mut window = Keyboard::new(&mut app);
        window.press(Named::Shift);
        window.update(deleted);
        if terminal {
            become_terminal(window.app, next, &repository, root.path());
        }
        assert!(window.app.landed_on(next));
        let draft = (!terminal).then(|| window.app.chat_composer_text(next));
        // Focus on a control that isn't there leaves it on none.
        window.run(iced::widget::operation::focus(widget::Id::unique()));
        assert_eq!(window.focused(), None);
        let (messages, heard) = window.deliver_letter("x");
        assert!(
            matches!(
                heard,
                Message::KeyEvent {
                    captured: false,
                    ..
                }
            ),
            "the pane left it alone, terminal: {terminal}"
        );
        for message in messages.into_iter().chain([heard]) {
            window.update(message);
        }
        window.press(Named::Enter);
        if let Some(draft) = draft {
            assert_eq!(window.app.chat_composer_text(next), draft);
        }
        assert!(window.app.landed_on(next));
        assert_eq!(told_of_lost_pane(window.app), 1);
    }
}

/// The terminal being typed in goes. A chord its shell would have had acts on
/// the window over the chat in its place, where Ctrl+W closes a pane and Ctrl+P
/// opens the saved commands for the Enter that follows to run. It was typed
/// for the shell, so it does nothing here, and what follows it neither.
#[test]
fn a_chord_typed_for_a_lost_terminal_does_nothing_to_the_window() {
    use super::super::tests::{KeyPress, Keyboard};
    use keyboard::{Modifiers, key::Named};

    for chord in ["w", "p", "c"] {
        let (mut app, root, target) = removal_lsp_app();
        let (_, gone) = channel_of_chats(
            &mut app,
            target.project,
            &[&target.path, &target.repository],
        );
        become_terminal(&mut app, gone, &target.path, root.path());
        let (next, deleted) = pane_going(&mut app, target, gone);
        let draft = app.chat_composer_text(next);
        let mut window = Keyboard::new(&mut app);
        window.press(Named::Shift);
        window.update(deleted);
        assert!(window.app.landed_on(next));

        window.press_key(KeyPress::character(chord).modifiers(Modifiers::CTRL));
        assert_eq!(told_of_lost_pane(window.app), 1, "Ctrl+{chord} was typing");
        type_x(&mut window);
        window.press(Named::Enter);
        assert!(window.app.landed_on(next), "Ctrl+{chord} ended no wait");
        assert_eq!(window.app.workspace.focused(), Some(next));
        assert!(window.app.workspace.pending_close().is_none());
        assert!(!window.app.palette.is_open());
        assert_eq!(window.app.chat_composer_text(next), draft);
    }
}

/// A dialog that goes with its pane gives the keyboard back. The typing hasn't
/// paused, so it goes to the next pane's tab and not to its draft.
#[test]
fn a_dialog_closing_over_a_lost_pane_leaves_the_keyboard_on_the_next_tab() {
    use super::super::tests::Keyboard;
    use keyboard::key::Named;

    let (mut app, _root, target) = removal_lsp_app();
    let (_, next, deleted) = front_chat_going(&mut app, target);
    let mut window = Keyboard::new(&mut app);
    window.press(Named::Shift);
    window.update(Message::ResetSettings);
    assert!(window.app.modal_is_open());
    window.update(deleted);
    assert_eq!(window.app.workspace.focused(), Some(next));
    assert!(window.app.landed_on(next), "a dialog hides no loss");
    window.press(Named::Escape);
    assert!(!window.app.modal_is_open());
    assert_eq!(
        window.focused(),
        Some(window.app.card_header_widget_id(next))
    );
    let draft = window.app.chat_composer_text(next);
    type_x(&mut window);
    assert_eq!(window.app.chat_composer_text(next), draft);
    assert_eq!(told_of_lost_pane(window.app), 1);
}

/// A command that leads somewhere works at once and ends the wait. One for the
/// pane was for the pane that went, and a modifier alone is no typing.
#[test]
fn a_command_that_leads_elsewhere_ends_the_wait() {
    use super::super::tests::{KeyPress, Keyboard};
    use keyboard::{Modifiers, key::Named};

    let (mut app, _root, target) = removal_lsp_app();
    let (gone, next, deleted) = front_chat_going(&mut app, target);
    let composer = app.card_keyboard_focus(gone);
    let mut window = Keyboard::new(&mut app);
    window.press(Named::Shift);
    window.focus(&composer);
    window.update(deleted);
    let before = window.app.landing_ends().expect("a wait");
    window.press(Named::Control);
    assert_eq!(window.app.landing_ends(), Some(before));
    assert_eq!(told_of_lost_pane(window.app), 0);

    let inspector = window.app.pane_inspectors.is_open(next);
    window.press_key(KeyPress::character("i").modifiers(Modifiers::ALT));
    assert_eq!(window.app.pane_inspectors.is_open(next), inspector);
    assert!(window.app.landed_on(next));
    assert_eq!(told_of_lost_pane(window.app), 1);

    window.press_key(KeyPress::character("w").modifiers(Modifiers::CTRL));
    assert!(
        window.app.landed_on(next),
        "it closes the lost pane or none"
    );
    assert!(window.app.workspace.pending_close().is_none());

    window.press_key(
        KeyPress::character("p")
            .modified("P")
            .modifiers(Modifiers::CTRL | Modifiers::SHIFT),
    );
    assert!(window.app.palette.is_open());
    assert!(!window.app.landed_on(next));

    // The tab only had the keyboard for the wait.
    window.press(Named::Escape);
    assert!(!window.app.palette.is_open());
    let composer = card_control_id(next, "chat-composer");
    assert_eq!(window.focused(), Some(composer));
}

/// A press in the pane that took a lost one's place says that the typing is
/// for it now.
#[test]
fn a_press_in_the_pane_that_replaced_a_lost_one_ends_the_wait() {
    use super::super::tests::Keyboard;
    use keyboard::key::Named;

    let (mut app, _root, target) = removal_lsp_app();
    let (_, next, deleted) = front_chat_going(&mut app, target);
    let mut window = Keyboard::new(&mut app);
    window.press(Named::Shift);
    window.update(deleted);
    assert!(window.app.landed_on(next));
    let composer = card_control_id(next, "chat-composer");
    window.click(&composer);
    assert!(!window.app.landed_on(next));
    assert_eq!(window.focused(), Some(composer));
}

/// So does a press anywhere else. The keyboard goes where the press put it, or
/// else to the pane in front at once.
#[test]
fn a_press_elsewhere_ends_the_wait_for_a_lost_pane() {
    use super::super::keyboard_focus::LandingEvent;
    use super::super::tests::Keyboard;
    use keyboard::key::Named;

    for on_search in [true, false] {
        let (mut app, _root, target) = removal_lsp_app();
        let (gone, next, deleted) = front_chat_going(&mut app, target);
        let composer = app.card_keyboard_focus(gone);
        let mut window = Keyboard::new(&mut app);
        window.update(Message::FocusProjectSearch);
        window.focus(&composer);
        window.press(Named::Shift);
        window.update(deleted);
        assert!(window.app.landed_on(next));
        let expected = if on_search {
            window.click(&sidebar::search_focus_id());
            sidebar::search_focus_id()
        } else {
            window.update(Message::Landing(LandingEvent::Pressed));
            window.app.card_keyboard_focus(next)
        };
        assert!(!window.app.has_landing(), "on the search: {on_search}");
        assert_eq!(window.focused(), Some(expected));
        type_x(&mut window);
        assert_eq!(told_of_lost_pane(window.app), 0);
    }
}

/// Nothing typed in the sidebar was for the pane that went, so there is
/// nothing to wait for.
#[test]
fn a_pane_lost_while_the_sidebar_has_the_keyboard_starts_no_wait() {
    let (mut app, _root, target) = removal_lsp_app();
    let (_, next, deleted) = front_chat_going(&mut app, target);
    let mut window = super::super::tests::Keyboard::new(&mut app);
    window.update(Message::FocusProjectSearch);
    window.update(deleted);
    assert_eq!(window.app.workspace.focused(), Some(next));
    assert_eq!(window.focused(), Some(sidebar::search_focus_id()));
    assert!(!window.app.landed_on(next));
    type_x(&mut window);
    assert_eq!(told_of_lost_pane(window.app), 0);
}

/// Retry sharing goes with its notice once sharing works, and the pane in
/// front has the keyboard then.
#[test]
fn sharing_that_works_again_hands_the_keyboard_to_the_pane() {
    use super::super::shared_views::CheckoutRefusal;
    let (mut app, _root, target) = removal_lsp_app();
    let (id, chat) = channel_of_chats(&mut app, target.project, &[&target.path]);
    for channel in &mut Arc::make_mut(&mut app.durable).channels {
        channel.checkout = (channel.id == id).then(|| target.path.clone());
    }
    let scope = crate::workspace_model::views::Scope::Channel(id);
    app.shared_views.refuse_saved_checkout(
        scope.clone(),
        false,
        CheckoutRefusal::Failed {
            error: "the daemon didn't answer".into(),
            present: true,
        },
    );
    let mut window = super::super::tests::Keyboard::new(&mut app);
    window.focus(&widget::Id::new("missing-checkout.retry-sharing"));
    window
        .app
        .shared_views
        .refused_saved_checkouts
        .remove(&scope);
    assert_eq!(window.app.missing_checkout(id), None);
    assert_eq!(window.focused(), Some(window.app.card_keyboard_focus(chat)));
}

/// Each way another window or the daemon takes away the channel in front.
#[test]
fn a_channel_removed_elsewhere_leaves_the_keyboard_where_it_is() {
    use super::super::channel_ui::Removal;
    type Change = fn(&mut Cagents, crate::model::ChannelId) -> Task<Message>;

    let ways: [(&str, Change); 3] = [
        ("its project was closed", |app, channel| {
            app.delete_project_channels(vec![channel])
        }),
        ("it was empty in another window", |app, channel| {
            app.retire_peer_channel(channel, Vec::new(), Removal::Unused)
        }),
        ("it became internal", |app, id| {
            app.workspace_model
                .channels
                .push(crate::workspace_model::ModelChannel {
                    id,
                    repository: "/repo".into(),
                    title: "Channel".into(),
                    title_source: Default::default(),
                    ordinal: 0,
                    checkout: None,
                    internal: true,
                    agent_title: None,
                });
            app.leave_internal_channel()
        }),
    ];
    for (way, change) in ways {
        let (mut app, _root, target) = removal_lsp_app();
        let directories: &[&Path] = &[&target.repository];
        channel_of_chats(&mut app, target.project, directories);
        let (shown, chat) = channel_of_chats(&mut app, target.project, directories);
        // Started in the first channel, it is only in the second.
        for channel in &mut Arc::make_mut(&mut app.durable).channels {
            channel
                .cards
                .retain(|card| channel.id == shown || *card != chat);
        }
        let mut window = super::super::tests::Keyboard::new(&mut app);
        window.update(Message::FocusProjectSearch);
        let changed = change(window.app, shown);
        window.run_operations(changed);
        assert_ne!(window.app.durable.active_channel, Some(shown), "{way}");
        assert_eq!(window.focused(), Some(sidebar::search_focus_id()), "{way}");
    }
}

/// Nobody asked for the pane in front, and it is out of view. Scrolled to, it
/// takes the keyboard if nothing else has it by then.
#[test]
fn a_pane_out_of_view_takes_only_a_keyboard_that_is_free() {
    for held in [true, false] {
        let (mut app, _root, target) = removal_lsp_app();
        let directories: [&Path; 8] = [&target.repository; 8];
        let (channel, _) = channel_of_chats(&mut app, target.project, &directories);
        let far = app.workspace.order().next().unwrap();
        let last = app.workspace.order().last().unwrap();
        drop(app.focus_workspace_card(last));
        let scrolled = app.workspace.camera().target();
        assert!(scrolled > 0.0);
        let durable = Arc::make_mut(&mut app.durable);
        durable.active_channel = None;
        durable.channels[0].focused = Some(far);
        app.channel_offsets.insert(channel, scrolled);
        let shown = app.unasked(|app| app.select_channel(channel));
        assert_eq!(app.workspace.focused(), Some(far));
        let in_view = |app: &Cagents| {
            app.workspace
                .visibility(far)
                .is_some_and(VisibilityClass::is_mounted)
        };
        assert!(!in_view(&app));

        let mut window = super::super::tests::Keyboard::new(&mut app);
        window.run(shown);
        if held {
            window.update(Message::FocusProjectSearch);
        }
        let place = window.app.workspace.card_geometry(far).unwrap();
        let scrolled = window.app.workspace.native_scroll(place.start, 1600.0);
        let scrolled = window
            .app
            .apply_viewport(scrolled, false, DurableChange::None);
        assert!(in_view(window.app));
        window.run(scrolled);
        let expected = if held {
            sidebar::search_focus_id()
        } else {
            window.app.card_header_widget_id(far)
        };
        assert_eq!(window.focused(), Some(expected), "held: {held}");
    }
}

/// Settling the channel in front again changes nothing on screen, and gives
/// its chat a keyboard that nothing has.
#[test]
fn a_channel_settled_again_takes_a_keyboard_that_is_free() {
    let (mut app, _root, target) = removal_lsp_app();
    let (channel, chat) = channel_of_chats(&mut app, target.project, &[&target.repository]);
    let mut window = super::super::tests::Keyboard::new(&mut app);
    assert_eq!(window.focused(), None);
    let settled = window.app.unasked(|app| app.select_channel(channel));
    window.run(settled);
    assert_eq!(window.focused(), Some(window.app.card_keyboard_focus(chat)));
}

#[test]
fn a_project_read_in_the_background_leaves_the_keyboard_where_it_is() {
    let directory = tempfile::tempdir().unwrap();
    let checkout = directory.path().canonicalize().unwrap();
    git(&checkout, &["init", "-b", "main"]);
    git(&checkout, &["commit", "--allow-empty", "-m", "initial"]);
    let loaded =
        super::super::load_repository(&checkout, None, CancellationToken::default()).unwrap();
    let project = loaded.project.id;
    let mut app = super::super::tests::context_inspector_test_app(false);
    let read = |app: &mut Cagents, generation| {
        app.repository_load.generations.insert(project, generation);
        Message::RepositoryLoaded {
            open_cards: false,
            project_id: project,
            generation,
            result: Ok(Box::new(loaded.clone())),
        }
    };
    let first = read(&mut app, 0);
    drop(app.update(first));
    let shown = channel_of_chats(&mut app, project, &[&checkout]);
    let again = read(&mut app, 1);
    finishes_beside_the_search(&mut app, shown, again);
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
        result: Ok(Box::default()),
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
            result: Ok(Box::default()),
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
            result: Ok(Box::default()),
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
            !app.card_state(original).unwrap().existence.is_open(),
            "unchanged clean captured editor is retired"
        );
        assert!(!app.cards.contains_key(&original));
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
fn worktree_removal_callback_retains_dirty_buffer_but_clears_original_language_state() {
    removal_callback_test(|| {
        let (mut app, _root, target) = removal_lsp_app();
        let (card, doc) = removal_editor(&mut app, &target, true);
        let capture = app.capture_worktree_removal(&target);
        app.lsp_ui.contexts.get_mut(&card).unwrap().failure = Some("old attachment failure".into());
        drop(app.update(Message::ProjectUi(Action::Deleted {
            target,
            capture: Box::new(capture),
            result: Ok(Box::default()),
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

/// The question says what becomes of an editor's unsaved work, and deleting the
/// worktree does that.
#[test]
fn a_worktree_deletion_says_where_unsaved_work_stays() {
    use crate::repository_widget::RepositoryRuntime;

    removal_callback_test(|| {
        for (in_channel, unfinished_save, said) in [
            (
                true,
                false,
                "Unsaved edits stay in their open editors, but their files are deleted.",
            ),
            (
                true,
                true,
                "An editor whose save didn't finish stays open, but its file is deleted.",
            ),
            (
                false,
                false,
                "An editor outside any channel has unsaved work, which may be hard to find afterwards. Save it first.",
            ),
        ] {
            let (mut app, _root, target) = removal_lsp_app();
            let card = removal_pane(&mut app, &target, true, "main.rs");
            if unfinished_save {
                let Some(CardRuntime::Repository(runtime)) = app.cards.get_mut(&card) else {
                    unreachable!("the fixture's editor")
                };
                let descriptor = runtime.descriptor.clone();
                **runtime = RepositoryRuntime::clean_post_persist_warning_fixture(card);
                runtime.descriptor = descriptor;
            }
            let channel = ChannelId::new();
            if in_channel {
                let durable = Arc::make_mut(&mut app.durable);
                durable.card_scopes.remove(&card);
                durable.channels.push(crate::model::ProjectChannel {
                    title_source: Default::default(),
                    id: channel,
                    project_id: target.project,
                    title: "Feature".into(),
                    ordinal: 0,
                    shared: false,
                    cards: vec![card],
                    focused: Some(card),
                    checkout: None,
                });
            }
            let worktree = target.worktree.unwrap();
            app.project_ui
                .answer_deletion_check(worktree, Answer::clean());
            let costs = app
                .worktree_deletion_costs(
                    &[(worktree, target.path.as_path())],
                    worktree_deletion::Telling::Listed,
                )
                .unwrap();
            assert_eq!(costs.lost, [said]);

            let capture = app.capture_worktree_removal(&target);
            drop(app.update(Message::ProjectUi(Action::Deleted {
                target,
                capture: Box::new(capture),
                result: Ok(Box::default()),
            })));
            assert!(app.card_state(card).unwrap().existence.is_open(), "{said}");
            assert!(app.editor_holds_unsaved_work(card), "{said}");
            assert_eq!(
                app.durable
                    .channels
                    .iter()
                    .any(|row| row.id == channel && row.cards.contains(&card)),
                in_channel
            );
        }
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
            result: Err(Failure::retry("removal refused")),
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
            result: Ok(Box::default()),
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
                result: Ok(Box::default()),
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

/// Deleting closes the worktree's language servers first, so an editor whose
/// worktree stayed gets its own back.
#[test]
fn a_failed_deletion_gives_an_open_editor_its_language_server_back() {
    removal_callback_test(|| {
        let (mut app, _root, target) = removal_lsp_app();
        let (card, original_doc) = removal_editor(&mut app, &target, false);
        let capture = app.capture_worktree_removal(&target);
        let closed = app
            .lsp_ui
            .manager
            .remove_captured_worktree(capture.lsp.clone());
        assert_eq!(closed, [original_doc]);
        app.clear_removed_lsp_documents(&closed);
        assert_eq!(app.lsp_document(card), None);
        drop(app.update(Message::ProjectUi(Action::Deleted {
            target,
            capture: Box::new(capture),
            result: Err(Failure::retry("removal refused")),
        })));
        let reopened = app.lsp_document(card).expect("the editor has a document");
        assert_ne!(reopened, original_doc);
        assert_eq!(app.lsp_ui.manager.status(reopened), LspStatus::Starting);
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

/// A chat that has yet to start would otherwise hold its worktree's deletion
/// until its turn came, and then run in the folder being emptied.
#[tokio::test]
async fn deleting_a_worktree_gives_up_a_chat_that_has_yet_to_start_in_it() {
    let _busy = super::super::chat_ui::take_every_slot_for_test();
    let repository = PathBuf::from("/repo/.git");
    let primary = SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None);
    let linked = SidebarWorktree::from_durable(WorktreeId::new(), "/repo/linked".into(), None);
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    let target = app.project_target(project, Some(linked.id)).unwrap();
    let session = crate::chat::fresh_session(
        crate::agent::Provider::Claude,
        TerminalId::new(),
        "/repo/linked".into(),
        &crate::account::Account::system(crate::agent::Provider::Claude),
    )
    .unwrap();
    let mut card = crate::app::tests::terminal_card_state();
    card.kind = CardKind::Chat(session.clone());
    let chat = card.id;
    Arc::make_mut(&mut app.durable).cards.push(card);
    app.cards.insert(chat, CardRuntime::Loading);
    let start = app.start_chat(chat, session, crate::chat::Intent::Restore, None, false);
    assert!(app.chat_start_in_flight(chat));

    let capture = app.capture_worktree_removal(&target);
    app.project_ui.deletions.insert(
        linked.id,
        Deletion {
            row_report: None,
            closed_editors: Vec::new(),
            started_at: Instant::now(),
            target: target.clone(),
            consent: Answer::clean().consent(false).unwrap(),
            cause: Cause::Chosen,
            start: Default::default(),
            failure: None,
        },
    );
    drop(app.handle_project_action(Action::AwaitSessions(target, Box::new(capture))));
    let answer = super::super::chat_ui::answer_for_test(start).await;
    drop(app.update(answer));
    assert!(
        !app.chat_start_in_flight(chat),
        "the deletion no longer waits for it"
    );
}

#[test]
fn shared_project_removal_wait_leaves_the_confirmation_intact() {
    let repository = PathBuf::from("/repo/.git");
    let primary = SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None);
    let linked = SidebarWorktree::from_durable(WorktreeId::new(), "/repo/linked".into(), None);
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    drop(app.ask_project_removal(project, BTreeSet::new(), false));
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
            row_report: None,
            closed_editors: Vec::new(),
            target: target.clone(),
            started_at: Instant::now(),
            consent: Answer::clean().consent(false).unwrap(),
            cause: Cause::Chosen,
            start: Default::default(),
            failure: None,
        },
    );
    drop(app.handle_project_action(Action::Deleted {
        target,
        capture: Box::new(capture),
        result: Err(Failure::retry(DAEMON_OUTAGE_ERROR)),
    }));

    let notice = app.status.take().unwrap();
    assert!(notice.message.starts_with("Could not delete "));
    assert!(!notice.replaced_by(&DAEMON_OUTAGE));
    assert_eq!(
        app.project_ui.deletions[&linked.id].failure,
        Some(Failure::retry(DAEMON_OUTAGE_ERROR))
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
                row_report: None,
                closed_editors: Vec::new(),
                started_at,
                target: target.clone(),
                consent: Answer::clean().consent(false).unwrap(),
                cause: Cause::Chosen,
                start: Default::default(),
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
            row_report: None,
            closed_editors: Vec::new(),
            started_at: Instant::now(),
            target: target.clone(),
            consent: Answer::clean().consent(false).unwrap(),
            cause: Cause::Chosen,
            start: Default::default(),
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

    drop(app.handle_project_action(Action::RetryDelete(linked.id)));
    assert!(!app.project_ui.is_deleting(linked.id));
    assert_eq!(
        app.project_ui.dialog.as_ref().unwrap().failure.as_deref(),
        Some(failure.reason.as_str())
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
    drop(app.start_worktree_deletion(
        target,
        Answer::clean().consent(false).unwrap(),
        Cause::Chosen,
    ));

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
    // Without a session nothing can be saved, which blocks a deletion.
    let session = app.session.take();
    app.set_workspace_reopening(None);

    assert_eq!(app.resume_workspace_worktree_deletions().units(), 0);
    assert!(
        app.project_ui.deletions[&linked.id]
            .failure
            .as_ref()
            .unwrap()
            .reconfirm
    );
    app.session = session;
    drop(app.handle_project_action(Action::RetryDelete(linked.id)));
    assert!(app.project_ui.dialog.is_some());
    assert!(!app.project_ui.is_deleting(linked.id));
}

fn row(app: &Cagents, id: WorktreeId) -> Option<&SidebarWorktree> {
    app.sidebar_model
        .projects
        .iter()
        .flat_map(|project| &project.worktrees)
        .find(|worktree| worktree.id == id)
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
fn project_and_worktree_deletion_start_on_the_deletion_and_cancel_keeps_them() {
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
        let [cancel, confirm] = if remove {
            [
                "dialog.project.remove.cancel",
                "dialog.project.remove.confirm",
            ]
        } else {
            ["dialog.project.close", "dialog.project.confirm"]
        }
        .map(widget::Id::new);
        assert_eq!(
            super::super::tests::focused_element(app.project_dialog_view().unwrap(), opening),
            Some(confirm)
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

/// Enter deletes what nobody would miss, deletes nothing until the review is in,
/// and keeps the worktree once the review shows a loss or refuses.
#[test]
fn enter_keeps_a_worktree_whose_review_shows_a_loss() {
    let refused = || Answer::Refused("The service is restarting.".into());
    for (answer, unsaved_edits, changed, deletes) in [
        (Answer::clean(), false, false, true),
        (losing_a_nested_repository(), false, false, false),
        (refused(), false, false, false),
        (Answer::clean(), true, false, false),
        (Answer::clean(), false, true, false),
    ] {
        let (mut app, _directory, project, [first, _]) = two_worktrees();
        let worktree = first.id;
        if unsaved_edits {
            let target = app.project_target(project, Some(worktree)).unwrap();
            removal_pane(&mut app, &target, true, "main.rs");
        }
        drop(app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(worktree),
            command: ProjectCommand::Delete,
        }));
        assert_eq!(app.project_dialog_focus(), delete_confirm_id());
        app.project_ui.dialog.as_mut().unwrap().changed = changed;

        let check = app.project_ui.deletion_checks.ask(worktree);
        let held = |app: &Cagents, held: widget::Id, task: Task<Message>| {
            enter_lands_on(app.project_dialog_view().unwrap(), held, task)
        };
        let answered = |app: &mut Cagents, check, answer: &Answer| {
            app.handle_project_action(Action::DeletionChecked {
                check,
                worktree,
                answer: answer.clone(),
                candidates: None,
            })
        };
        // Delete holds the keyboard while the check runs.
        assert_eq!(
            held(&app, delete_confirm_id(), Task::none()),
            Some(delete_confirm_id())
        );
        // An answer to an earlier question moves nothing.
        let stale = answered(&mut app, check - 1, &losing_a_nested_repository());
        assert_eq!(app.project_ui.deletion_checks.answer(worktree), None);
        assert_eq!(
            held(&app, delete_confirm_id(), stale),
            Some(delete_confirm_id())
        );

        let task = answered(&mut app, check, &answer);
        assert_eq!(
            held(&app, delete_confirm_id(), task),
            Some(if deletes {
                delete_confirm_id()
            } else {
                delete_cancel_id()
            }),
            "{answer:?}, unsaved edits: {unsaved_edits}, changed: {changed}"
        );
        // An answer never takes the keyboard off Cancel.
        let task = answered(&mut app, check, &answer);
        assert_eq!(
            held(&app, delete_cancel_id(), task),
            Some(delete_cancel_id())
        );
    }
}

/// Asks to delete `worktree` and presses Delete before the check is answered.
/// Returns the check's number.
fn press_delete_early(app: &mut Cagents, project: ProjectId, worktree: WorktreeId) -> u64 {
    drop(app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(worktree),
        command: ProjectCommand::Delete,
    }));
    let check = app.project_ui.deletion_checks.pending(worktree).unwrap();
    app.project_ui.let_deletion_question_be_read();
    drop(app.handle_project_action(Action::ConfirmDelete));
    assert!(
        !app.project_ui.is_deleting(worktree),
        "nothing is deleted before the answer"
    );
    assert!(app.project_ui.dialog.is_some());
    check
}

fn answer_to(app: &mut Cagents, worktree: WorktreeId, check: u64, answer: Answer) -> Task<Message> {
    app.handle_project_action(Action::DeletionChecked {
        check,
        worktree,
        answer,
        candidates: None,
    })
}

/// A clean answer, changed.
fn reviewed(
    change: impl FnOnce(&mut crate::worktree_deletion::Review, &mut crate::worktree_content::Inspection),
) -> Answer {
    use crate::worktree_deletion::Content;
    let Answer::Reviewed(review) = Answer::clean() else {
        unreachable!()
    };
    let mut review = Arc::unwrap_or_clone(review);
    let Content::Inspected(mut inspection) = review.content.clone() else {
        unreachable!()
    };
    change(&mut review, &mut inspection);
    review.content = Content::Inspected(inspection);
    Answer::Reviewed(Arc::new(review))
}

/// Delete pressed while the check runs goes ahead once the check finds
/// nothing, with the branch kept.
#[test]
fn a_delete_pressed_during_the_check_goes_ahead_when_nothing_would_be_lost() {
    let idle_chat = |review: &mut crate::worktree_deletion::Review| {
        review.sessions = vec![crate::worktree_deletion::Session {
            id: crate::model::TerminalId::new(),
            kind: crate::worktree_deletion::SessionKind::Chat,
            working: false,
        }];
    };
    for answer in [
        Answer::clean(),
        // The question would show none of these as a loss either.
        reviewed(|review, _| idle_chat(review)),
        reviewed(|review, _| review.unpushed = Some(2)),
        reviewed(|_, inspection| {
            inspection.ignored = vec![crate::worktree_content::IgnoredEntry {
                path: "node_modules/".into(),
                directory: true,
            }];
            inspection.ignored_total = 1;
        }),
    ] {
        let (mut app, _directory, project, [first, _]) = two_worktrees();
        let check = press_delete_early(&mut app, project, first.id);
        drop(answer_to(&mut app, first.id, check, answer.clone()));
        assert!(app.project_ui.dialog.is_none(), "{answer:?}");
        assert!(app.project_ui.is_deleting(first.id), "{answer:?}");
        assert_eq!(
            Some(&app.project_ui.deletions[&first.id].consent),
            answer.consent(false).as_ref()
        );
    }
}

/// The second half of the double click, or of the two quick Enters, that opened
/// the question deletes nothing, whether the check has been answered or not.
#[test]
fn a_delete_pressed_as_the_question_opens_is_not_taken_for_an_answer() {
    for answered_first in [false, true] {
        let (mut app, _directory, project, [first, _]) = two_worktrees();
        drop(app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(first.id),
            command: ProjectCommand::Delete,
        }));
        // Ahead of the clock, so that however slowly this runs it is new.
        app.project_ui.dialog.as_mut().unwrap().opened = Instant::now() + Duration::from_secs(3600);
        let check = app.project_ui.deletion_checks.pending(first.id).unwrap();
        if answered_first {
            drop(answer_to(&mut app, first.id, check, Answer::clean()));
            drop(app.handle_project_action(Action::ConfirmDelete));
        } else {
            drop(app.handle_project_action(Action::ConfirmDelete));
            drop(answer_to(&mut app, first.id, check, Answer::clean()));
        }
        assert!(!app.project_ui.is_deleting(first.id));

        // Read, it is answered as ever.
        let dialog = app.project_ui.dialog.as_mut().unwrap();
        assert_eq!(dialog.delete_when_answered, None);
        dialog.opened = Instant::now();
        app.project_ui.let_deletion_question_be_read();
        drop(app.handle_project_action(Action::ConfirmDelete));
        assert!(app.project_ui.is_deleting(first.id));
    }
}

/// Whatever the person hasn't been shown stops it: the question then says it,
/// and only another press deletes. The keyboard goes to Cancel for a loss, a
/// refusal or a failed check, and stays on Delete for what is kept.
#[test]
fn a_delete_pressed_during_the_check_stops_at_anything_to_show() {
    use crate::worktree_content::{Blocker, IgnoredEntry, Verdict};
    use crate::worktree_deletion::{Content, Session, SessionKind};
    let unsaved = Verdict::Unsaved {
        uncommitted: true,
        unreachable: false,
        beyond_snapshot: false,
    };
    let session = |kind, working| {
        vec![Session {
            id: crate::model::TerminalId::new(),
            kind,
            working,
        }]
    };
    let Answer::Reviewed(missing) = Answer::clean() else {
        unreachable!()
    };
    let mut missing = Arc::unwrap_or_clone(missing);
    missing.content = Content::Missing {
        branch: Some("feature".into()),
        token: "token".into(),
    };
    for (what, focused, answer) in [
        (
            "changed files",
            delete_confirm_id(),
            reviewed(|_, inspection| {
                inspection.modified = 1;
                inspection.verdict = unsaved.clone();
            }),
        ),
        (
            "changes, whatever the verdict",
            delete_confirm_id(),
            reviewed(|_, inspection| inspection.untracked = 1),
        ),
        (
            "commits on no branch",
            delete_confirm_id(),
            reviewed(|_, inspection| {
                inspection.verdict = Verdict::Unsaved {
                    uncommitted: false,
                    unreachable: true,
                    beyond_snapshot: false,
                };
            }),
        ),
        (
            "a nested repository",
            delete_cancel_id(),
            losing_a_nested_repository(),
        ),
        (
            "ignored files",
            delete_cancel_id(),
            reviewed(|_, inspection| {
                inspection.ignored = vec![IgnoredEntry {
                    path: ".env".into(),
                    directory: false,
                }];
                inspection.ignored_total = 1;
            }),
        ),
        (
            "a branch that could go too",
            delete_confirm_id(),
            reviewed(|_, inspection| inspection.verdict = Verdict::Landed),
        ),
        (
            "a branch that goes by default",
            delete_confirm_id(),
            reviewed(|review, inspection| {
                inspection.verdict = Verdict::Landed;
                review.merged_pull_request = Some(12);
            }),
        ),
        (
            "an agent at work",
            delete_cancel_id(),
            reviewed(|review, _| review.sessions = session(SessionKind::Chat, true)),
        ),
        (
            "a terminal",
            delete_confirm_id(),
            reviewed(|review, _| review.sessions = session(SessionKind::Terminal, false)),
        ),
        (
            "a folder that isn't there",
            delete_cancel_id(),
            Answer::Reviewed(Arc::new(missing)),
        ),
        (
            "a device that doesn't say",
            delete_cancel_id(),
            Answer::DeviceRemovable(None),
        ),
        (
            "a refusal",
            delete_cancel_id(),
            reviewed(|_, inspection| inspection.verdict = Verdict::Blocked(Blocker::Locked)),
        ),
        (
            "a failed check",
            delete_cancel_id(),
            Answer::unknown("connection lost"),
        ),
    ] {
        let (mut app, _directory, project, [first, _]) = two_worktrees();
        list_pull_request_into(
            &mut app,
            "main",
            crate::sidebar::WorktreePullRequestState::Open,
        );
        let check = press_delete_early(&mut app, project, first.id);
        let opened = app.project_ui.dialog.as_ref().unwrap().opened;
        let task = answer_to(&mut app, first.id, check, answer.clone());
        assert!(!app.project_ui.is_deleting(first.id), "{what}");
        assert!(
            app.project_ui.dialog.as_ref().unwrap().opened > opened,
            "{what}: a second press can come before it is read"
        );
        assert_eq!(
            enter_lands_on(
                app.project_dialog_view().unwrap(),
                delete_confirm_id(),
                task
            ),
            Some(focused),
            "{what}"
        );
        // The same press never counts for a later answer either.
        drop(answer_to(&mut app, first.id, check, Answer::clean()));
        assert!(!app.project_ui.is_deleting(first.id), "{what}");
        app.project_ui
            .answer_deletion_check(first.id, answer.clone());
        drop(app.handle_project_action(Action::ConfirmDelete));
        assert_eq!(
            app.project_ui.is_deleting(first.id),
            answer.consent(false).is_some(),
            "{what}: a new press"
        );
    }
}

/// What only this window knows stops it too.
#[test]
fn a_delete_pressed_during_the_check_stops_at_unsaved_edits_and_changes() {
    let (mut app, _directory, project, [first, _]) = two_worktrees();
    let target = app.project_target(project, Some(first.id)).unwrap();
    removal_pane(&mut app, &target, true, "main.rs");
    let check = press_delete_early(&mut app, project, first.id);
    drop(answer_to(&mut app, first.id, check, Answer::clean()));
    assert!(!app.project_ui.is_deleting(first.id));
    assert!(app.project_ui.dialog.is_some());

    // A second look at a worktree that changed isn't answered ahead of time.
    let (mut app, _directory, project, [first, _]) = two_worktrees();
    drop(app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(first.id),
        command: ProjectCommand::Delete,
    }));
    app.project_ui.dialog.as_mut().unwrap().changed = true;
    let check = app.project_ui.deletion_checks.pending(first.id).unwrap();
    app.project_ui.let_deletion_question_be_read();
    drop(app.handle_project_action(Action::ConfirmDelete));
    drop(answer_to(&mut app, first.id, check, Answer::clean()));
    assert!(!app.project_ui.is_deleting(first.id));
    assert!(app.project_ui.dialog.is_some());
}

/// A press belongs to the one check it was made during.
#[test]
fn a_delete_pressed_during_the_check_is_forgotten_with_that_check() {
    // Nothing is deleted without a press.
    let (mut app, _directory, project, [first, second]) = two_worktrees();
    let ask = |app: &mut Cagents, id| {
        drop(app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(id),
            command: ProjectCommand::Delete,
        }));
        app.project_ui.deletion_checks.pending(id).unwrap()
    };
    let check = ask(&mut app, first.id);
    drop(answer_to(&mut app, first.id, check, Answer::clean()));
    assert!(!app.project_ui.is_deleting(first.id));

    // Cancelled, and asked again.
    let cancelled = press_delete_early(&mut app, project, first.id);
    drop(app.handle_project_action(Action::Dismiss));
    drop(answer_to(&mut app, first.id, cancelled, Answer::clean()));
    assert!(!app.project_ui.is_deleting(first.id));
    let check = ask(&mut app, first.id);
    drop(answer_to(&mut app, first.id, cancelled, Answer::clean()));
    drop(answer_to(&mut app, first.id, check, Answer::clean()));
    assert!(!app.project_ui.is_deleting(first.id));

    // Checked again.
    press_delete_early(&mut app, project, first.id);
    drop(app.handle_project_action(Action::CheckDeletionAgain));
    let check = app.project_ui.deletion_checks.pending(first.id).unwrap();
    drop(answer_to(&mut app, first.id, check, Answer::clean()));
    assert!(!app.project_ui.is_deleting(first.id));

    // Another worktree's answer.
    press_delete_early(&mut app, project, first.id);
    let other = app.project_ui.deletion_checks.ask(second.id);
    drop(answer_to(&mut app, second.id, other, Answer::clean()));
    assert!(!app.project_ui.is_deleting(first.id));
    assert!(!app.project_ui.is_deleting(second.id));
}

/// The list above the totals already says what each worktree loses, so they are
/// for a list that scrolls.
#[test]
fn a_question_totals_only_a_list_too_long_to_show_whole() {
    let (mut app, _directory, _, _) = two_worktrees();
    let ids: Vec<_> = (0..=LISTED_WHOLE).map(|_| WorktreeId::new()).collect();
    let mut landed = Answer::clean();
    let Answer::Reviewed(review) = &mut landed else {
        unreachable!()
    };
    let review = Arc::make_mut(review);
    review.unpushed = Some(2);
    if let crate::worktree_deletion::Content::Inspected(inspection) = &mut review.content {
        inspection.branch = Some("feature".into());
        inspection.verdict = crate::worktree_content::Verdict::Unsaved {
            uncommitted: false,
            unreachable: false,
            beyond_snapshot: false,
        };
    }
    for id in &ids {
        app.project_ui.answer_deletion_check(*id, landed.clone());
    }
    let listed: Vec<_> = ids
        .iter()
        .map(|id| (*id, Path::new("/elsewhere")))
        .collect();
    let rows = |listed: &[_]| {
        app.listed_worktree_deletion_rows(listed, listed.len())
            .len()
    };
    assert_eq!(rows(&listed[..LISTED_WHOLE]), 0);
    assert_eq!(rows(&listed), 1);
}

/// A folder taken for one that tools fill again may hold a file somebody made,
/// so each question says, once, that such folders go.
#[test]
fn a_question_says_once_that_ignored_build_folders_go_too() {
    let building = || {
        reviewed(|review, inspection| {
            review.unpushed = Some(0);
            inspection.ignored = vec![crate::worktree_content::IgnoredEntry {
                path: "web/build/".into(),
                directory: true,
            }];
            inspection.ignored_total = 1;
        })
    };
    for (answer, times) in [(building as fn() -> Answer, 1), (pushed, 0)] {
        let told = |surface| {
            super::super::chat_ui::tests::texts(surface, iced::Size::new(1200.0, 800.0))
                .iter()
                .filter(|text| *text == worktree_deletion::TAKES_DISPOSABLE)
                .count()
        };
        let (mut app, _directory, _, worktrees) = two_worktrees();
        drop(app.ask_candidates_deletion(clearable(&worktrees)));
        for worktree in &worktrees {
            app.project_ui.answer_deletion_check(worktree.id, answer());
        }
        assert_eq!(told(app.candidates_selection_dialog().unwrap()), times);

        let alone = (worktrees[0].id, worktrees[0].path.as_path());
        let rows = app.worktree_deletion_rows(alone, false);
        assert_eq!(told(widget::column::with_children(rows).into()), times);
    }
}

/// Closing the window, or switching to another device, would drop what it
/// hasn't asked for yet, so it asks first, and takes an answer.
#[test]
fn leaving_asks_about_worktrees_still_being_deleted() {
    let (mut app, _directory, _, _) = two_worktrees();
    let leaves = [LeavingBy::Close, LeavingBy::SwitchDevice];
    let asks = |app: &Cagents| leaves.map(|leaving| app.unsent_changes_lost_by(leaving).is_some());
    assert_eq!(asks(&app), [false, false]);
    app.project_ui
        .begin_deleting("/repo/.worktrees/first".into());
    assert_eq!(asks(&app), [true, true]);
    assert!(app.has_unsent_changes_at_close());
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    drop(app.update(Message::WindowCloseRequested(window)));
    assert_eq!(app.dialogs.transient_work_close, Some(window));
    let said = |app: &Cagents| {
        let dialog = app.transient_work_close_dialog_view().unwrap();
        super::super::chat_ui::tests::texts(dialog, iced::Size::new(1200.0, 800.0)).join("\n")
    };
    let text = said(&app);
    for expected in [
        "Close before everything is deleted?",
        "Deletions that haven't started won't happen if you close now.",
        "Close anyway",
    ] {
        assert!(text.contains(expected), "{text}");
    }

    // Failed, it leaves nothing to wait for.
    let fail = |app: &mut Cagents, failure: Option<Failure>| {
        for deletion in app.project_ui.deletions.values_mut() {
            deletion.failure.clone_from(&failure);
        }
    };
    fail(&mut app, Some(Failure::retry("Git is busy.")));
    let text = said(&app);
    assert!(text.contains("Close window"), "{text}");
    assert!(
        text.contains("Some deletions failed. Cancel to see why."),
        "{text}"
    );
    assert!(!text.contains("Close anyway"), "{text}");
    // One that had failed before is not what the question waited for.
    app.dialogs
        .awaited_close
        .as_mut()
        .unwrap()
        .failed_deletions
        .worktrees = app.project_ui.failed_deletions().collect();
    let text = said(&app);
    assert!(text.contains("What it waited for has ended."), "{text}");
    fail(&mut app, None);

    let asked = app.dialogs.automation_close_generation;
    drop(app.update(Message::DiscardUnsentChangesAndClose(asked)));
    assert_eq!(app.dialogs.transient_work_close, None);
    assert_eq!(asks(&app), [false, true], "only the close was answered");

    // An editor's unsaved changes are asked about next. Cancelled there, the
    // window stays, and the next close asks about the deletions again.
    let card = CardId::new();
    app.dialogs.dirty_repository_close = Some(DirtyRepositoryClose {
        card,
        remaining: Default::default(),
        intent: DirtyCloseIntent::Application(window),
    });
    drop(app.update(Message::CancelRepositoryClose));
    assert!(app.dialogs.dirty_repository_close.is_none());
    assert_eq!(asks(&app), [true, true]);
}

/// A dismissal's worktrees are deleted only once the daemon has dismissed their
/// candidates. A window left before that deletes none of them, so it asks as it
/// does during the deletions, until every dismissal is answered.
#[test]
fn leaving_asks_about_worktrees_whose_candidates_are_still_being_dismissed() {
    use candidates_selection_ui::Action as Group;
    let leaves = [LeavingBy::Close, LeavingBy::SwitchDevice];
    let asks = |app: &Cagents| leaves.map(|leaving| app.unsent_changes_lost_by(leaving).is_some());
    let dismissing = |delete_worktrees| {
        let (mut app, directory, _, worktrees) = two_worktrees();
        let candidates = candidates_in(&worktrees);
        drop(app.ask_candidates_dismissal(candidates.clone().into()));
        if delete_worktrees {
            drop(app.update_candidates_selection(Group::DeleteWorktrees(true)));
            for worktree in &worktrees {
                app.project_ui
                    .answer_deletion_check(worktree.id, clean_review_of(worktree));
            }
        }
        assert_eq!(asks(&app), [false; 2], "nothing is confirmed");
        drop(app.update_candidates_selection(Group::Confirm));
        assert!(app.candidates_selection_ui.dialog.is_none());
        (app, directory, worktrees, candidates)
    };
    let answer = |app: &mut Cagents, results: crate::candidates_ui::Dismissals| {
        drop(app.update(Message::CandidatesUi(
            crate::candidates_ui::Action::Dismissed {
                delete_worktrees: true,
                results,
            },
        )));
    };
    let holds_updates = |app: &Cagents| {
        (app.window_update_blocker())
            .is_some_and(|reason| reason.starts_with("Finish pending operations"))
    };
    let (app, ..) = dismissing(false);
    assert_eq!(asks(&app), [false; 2], "no worktree goes with them");
    assert!(!holds_updates(&app));

    let (mut app, _directory, worktrees, [first, second]) = dismissing(true);
    assert!(!app.project_ui.deletion_running());
    assert_eq!(asks(&app), [true; 2]);
    assert!(app.has_unsent_changes_at_close());
    assert!(holds_updates(&app));
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    drop(app.update(Message::WindowCloseRequested(window)));
    assert_eq!(app.dialogs.transient_work_close, Some(window));
    let dialog = app.transient_work_close_dialog_view().unwrap();
    let said =
        super::super::chat_ui::tests::texts(dialog, iced::Size::new(1200.0, 800.0)).join("\n");
    assert!(
        said.contains("Close before everything is deleted?"),
        "{said}"
    );

    // Given up while it waited, a deletion never begins, whether the window
    // stays before or after the answer, and the window says what it kept.
    app.give_up_unsent_changes(LeavingBy::Close);
    assert_eq!(asks(&app), [false; 2], "nothing is left to lose");
    let refused = (second.id, Err("It was changed elsewhere.".into()));
    answer(
        &mut app,
        vec![(first.id, Ok(Box::new(first.clone()))), refused],
    );
    let running = worktrees.each_ref();
    let running = running.map(|worktree| app.project_ui.is_deleting(worktree.id));
    assert_eq!(running, [false, false]);
    assert!(app.candidates_selection_ui.confirmed.is_empty());
    assert_eq!(asks(&app), [false; 2]);
    drop(app.keep_unsent_changes(LeavingBy::Close));
    assert_eq!(asks(&app), [false; 2]);
    let said = notices(&app);
    assert!(
        said.contains("Kept 1 worktree. You chose to close the window first."),
        "{said}"
    );

    let (mut app, _directory, worktrees, candidates) = dismissing(true);
    app.give_up_unsent_changes(LeavingBy::Close);
    drop(app.keep_unsent_changes(LeavingBy::Close));
    let results = candidates.map(|candidate| (candidate.id, Ok(Box::new(candidate))));
    answer(&mut app, results.into());
    assert!(!worktrees.iter().any(|it| app.project_ui.is_deleting(it.id)));
    let said = notices(&app);
    assert!(
        said.contains(
            "Dismissed 2 candidates. Kept 2 worktrees. You chose to close the window first."
        ),
        "{said}"
    );

    // Nor when another dismissal is confirmed before the answer: only that one's
    // worktree goes.
    let (mut app, _directory, _, worktrees) = two_worktrees();
    let [first, second] = candidates_in(&worktrees);
    for (candidate, worktree) in [&first, &second].into_iter().zip(&worktrees) {
        drop(app.ask_candidates_dismissal([candidate.clone()].into()));
        drop(app.update_candidates_selection(Group::DeleteWorktrees(true)));
        app.project_ui
            .answer_deletion_check(worktree.id, clean_review_of(worktree));
        drop(app.update_candidates_selection(Group::Confirm));
        assert!(app.candidates_selection_ui.dialog.is_none());
        if candidate.id == first.id {
            app.give_up_unsent_changes(LeavingBy::Close);
            drop(app.keep_unsent_changes(LeavingBy::Close));
        }
    }
    for candidate in [first, second] {
        answer(&mut app, vec![(candidate.id, Ok(Box::new(candidate)))]);
    }
    let running = worktrees.each_ref();
    let running = running.map(|worktree| app.project_ui.is_deleting(worktree.id));
    assert_eq!(running, [false, true]);

    let (mut app, _directory, _, candidates) = dismissing(true);
    let refused = |id| (id, Err("The background service is restarting.".into()));
    let results = candidates.each_ref().map(|candidate| refused(candidate.id));
    answer(&mut app, results.into());
    assert_eq!(asks(&app), [false; 2], "every dismissal was refused");
}

/// A deletion that waits for the workspace to come back can wait forever, so
/// closing asks about it, as it would be lost, but goes on when told to.
#[test]
fn a_held_deletion_does_not_keep_the_window_open() {
    let (mut app, _directory, project, [first, _]) = two_worktrees();
    let target = app.project_target(project, Some(first.id)).unwrap();
    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
    let consent = Answer::clean().consent(false).unwrap();
    drop(app.start_worktree_deletion(target, consent, Cause::Chosen));
    assert!(app.project_ui.is_deleting(first.id));
    assert!((app.project_ui.held_worktree_deletions).contains_key(&first.id));
    assert!(app.unsent_changes_at_close().is_some());
    assert_eq!(app.window_close_transient_blocker(), None);
    app.give_up_unsent_changes(LeavingBy::Close);
    assert_eq!(app.unsent_changes_at_close(), None);

    // A cancelled close settles the deletion even if the workspace never
    // comes back, and doesn't leave anything behind to start on recovery.
    drop(app.update(Message::CancelTransientWorkClose));
    assert!(!app.project_ui.is_deleting(first.id));
    assert!(app.project_ui.held_worktree_deletions.is_empty());
    assert!(!app.project_ui.deletion_running());
    assert!(app.unsent_changes_at_close().is_none());
    app.set_workspace_reopening(None);
    assert_eq!(app.resume_workspace_worktree_deletions().units(), 0);
    let said = notices(&app);
    assert!(
        said.contains("was kept. You chose to close the window first."),
        "{said}"
    );
}

/// A deletion that waits for a chat in the worktree to finish starting hasn't
/// begun either.
#[test]
fn a_deletion_given_up_while_a_session_starts_never_begins() {
    let (mut app, _directory, project, [first, _]) = two_worktrees();
    let target = app.project_target(project, Some(first.id)).unwrap();
    let consent = Answer::clean().consent(false).unwrap();
    let capture = app
        .register_worktree_deletion(&target, consent, Cause::Chosen)
        .unwrap();
    app.give_up_unsent_changes(LeavingBy::SwitchDevice);
    drop(app.update(Message::Device(device_ui::Action::DeviceOpened {
        device: "fixture-device".into(),
        replace: true,
        source_token: None,
        result: Err(device_ui::OpenFailure::Other(
            "Could not reach fixture-device.".into(),
        )),
    })));
    assert!(!app.project_ui.is_deleting(first.id));
    assert!(notices(&app).contains("Could not reach fixture-device."));
    drop(app.handle_project_action(Action::AwaitSessions(target, Box::new(capture))));
    assert!(!app.project_ui.is_deleting(first.id));
    let said = notices(&app);
    assert!(
        said.contains("was kept. You chose to switch devices first."),
        "{said}"
    );
}

/// Only a few deletions run at once. One that still waits for its turn hasn't
/// begun, whatever the window did for it already.
#[tokio::test]
async fn a_deletion_given_up_while_it_waits_for_its_turn_never_begins() {
    use cosmic::iced::futures::StreamExt;
    let turns = worktree_deletion::every_deletion_turn().await;
    for stays_before_its_turn in [false, true] {
        let (mut app, _directory, project, [first, _]) = two_worktrees();
        let target = app.project_target(project, Some(first.id)).unwrap();
        let consent = Answer::clean().consent(false).unwrap();
        let capture = app
            .register_worktree_deletion(&target, consent, Cause::Chosen)
            .unwrap();
        let mut deletion = running(app.run_worktree_deletion(target, capture));
        let waits = tokio::time::timeout(Duration::from_millis(100), deletion.next()).await;
        assert!(waits.is_err(), "it has no turn");

        app.give_up_unsent_changes(LeavingBy::Close);
        if stays_before_its_turn {
            drop(app.keep_unsent_changes(LeavingBy::Close));
        }
        let start = app.project_ui.deletions[&first.id].start.clone();
        assert_eq!(
            start.begin(),
            Err("You chose to close the window first."),
            "stays before its turn: {stays_before_its_turn}"
        );
    }

    // It ends before there is a free turn. A later answer cannot change
    // the row or raise the notice a second time.
    let (mut app, _directory, project, [first, _]) = two_worktrees();
    let target = app.project_target(project, Some(first.id)).unwrap();
    let consent = Answer::clean().consent(false).unwrap();
    let capture = app
        .register_worktree_deletion(&target, consent, Cause::Chosen)
        .unwrap();
    let mut deletion = running(app.run_worktree_deletion(target, capture));
    app.give_up_unsent_changes(LeavingBy::Close);
    drop(app.keep_unsent_changes(LeavingBy::Close));
    assert!(!app.project_ui.is_deleting(first.id));
    let reported = notices(&app);
    assert!(reported.contains("was kept. You chose to close the window first."));
    drop(turns);
    let answer = loop {
        let step = deletion.next().await.expect("the deletion answers");
        if let iced::runtime::Action::Output(cosmic::Action::App(message)) = step {
            break message;
        }
    };
    drop(app.update(answer));
    assert!(!app.project_ui.is_deleting(first.id));
    let said = notices(&app);
    assert_eq!(said, reported);
    assert!(
        said.contains("was kept. You chose to close the window first."),
        "{said}"
    );
}

#[test]
fn a_sidebar_confirmation_does_not_replace_a_dismissals_running_deletion() {
    use candidates_selection_ui::Action as Group;

    let (mut app, _directory, project, worktrees) = two_worktrees();
    let first = &worktrees[0];
    let [candidate, _] = candidates_in(&worktrees);
    drop(app.ask_candidates_dismissal(vec![candidate.clone()]));
    drop(app.update_candidates_selection(Group::DeleteWorktrees(true)));
    app.project_ui
        .answer_deletion_check(first.id, clean_review_of(first));
    drop(app.update_candidates_selection(Group::Confirm));
    assert!(!app.project_ui.is_deleting(first.id));

    let target = app.project_target(project, Some(first.id)).unwrap();
    drop(app.ask_worktree_deletion(target.clone(), Cause::Chosen));
    app.project_ui
        .answer_deletion_check(first.id, clean_review_of(first));
    drop(app.update(Message::CandidatesUi(
        crate::candidates_ui::Action::Dismissed {
            delete_worktrees: true,
            results: vec![(candidate.id, Ok(Box::new(candidate)))],
        },
    )));
    let start = app.project_ui.deletions[&first.id].start.clone();
    start.begin().unwrap();
    let mut capture = app.capture_worktree_removal(&target);
    capture.attempt = Some(start.clone());
    assert!(app.project_ui.dialog.is_some());
    drop(app.handle_project_action(Action::ConfirmDelete));
    assert!(app.project_ui.dialog.is_none());
    assert!(start.same_attempt(&app.project_ui.deletions[&first.id].start));
    drop(app.handle_project_action(Action::Deleted {
        target,
        capture: Box::new(capture),
        result: Ok(Box::default()),
    }));
    assert!(!app.project_ui.deletion_running());
    assert!(app.project_target(project, Some(first.id)).is_none());
}

#[test]
fn a_failed_check_during_close_cannot_reuse_a_given_up_confirmation() {
    for begun in [false, true] {
        let (mut app, _directory, project, [first, _]) = two_worktrees();
        let target = app.project_target(project, Some(first.id)).unwrap();
        let consent = Answer::clean().consent(false).unwrap();
        let capture = app
            .register_worktree_deletion(&target, consent, Cause::Dismissal(Vec::new()))
            .unwrap();
        if begun {
            app.project_ui.deletions[&first.id].start.begin().unwrap();
        }
        app.give_up_unsent_changes(LeavingBy::Close);
        drop(app.handle_project_action(Action::Deleted {
            target,
            capture: Box::new(capture),
            result: Err(Failure::retry("The service is busy.")),
        }));
        drop(app.keep_unsent_changes(LeavingBy::Close));
        let failure = app.project_ui.deletions[&first.id]
            .failure
            .as_ref()
            .unwrap();
        if begun {
            assert_eq!(failure.reason, "The service is busy.");
            assert!(!failure.reconfirm);
        } else {
            assert_eq!(failure.reason, "You chose to close the window first.");
            drop(app.handle_project_action(Action::RetryDelete(first.id)));
            assert!(app.project_ui.dialog.is_some());
            assert!(!app.project_ui.is_deleting(first.id));
        }
    }
}

/// An unstarted deletion can be confirmed again at exactly the same path
/// before its original task wakes up. Neither kind of reply is the retry's.
#[test]
fn replies_to_a_given_up_deletion_do_not_touch_its_retry() {
    let (mut app, _directory, project, [first, _]) = two_worktrees();
    let target = app.project_target(project, Some(first.id)).unwrap();
    let consent = Answer::clean().consent(false).unwrap();
    let old = app
        .register_worktree_deletion(&target, consent.clone(), Cause::Chosen)
        .unwrap();
    app.give_up_unsent_changes(LeavingBy::Close);
    drop(app.keep_unsent_changes(LeavingBy::SwitchDevice));
    assert!(
        app.project_ui.is_deleting(first.id),
        "another decision is still pending"
    );
    drop(app.keep_unsent_changes(LeavingBy::Close));
    assert!(!app.project_ui.is_deleting(first.id));
    let retry = app
        .register_worktree_deletion(&target, consent, Cause::Chosen)
        .unwrap();
    assert_eq!(
        app.handle_project_action(Action::AwaitSessions(target.clone(), Box::new(old.clone())))
            .units(),
        0
    );
    assert_eq!(
        app.handle_project_action(Action::Deleted {
            target: target.clone(),
            capture: Box::new(old),
            result: Err(Failure::reconfirm("That attempt stayed behind.")),
        })
        .units(),
        0
    );
    assert!(app.project_ui.is_deleting(first.id));
    assert!(!notices(&app).contains("That attempt stayed behind."));
    drop(app.handle_project_action(Action::Deleted {
        target,
        capture: Box::new(retry),
        result: Err(Failure::retry("Git is busy.")),
    }));
    assert!(!app.project_ui.is_deleting(first.id));
    assert!(notices(&app).contains("Git is busy."));
}

#[test]
fn cancelling_a_close_settles_only_the_unstarted_part_of_a_batch() {
    use candidates_selection_ui::Action as Group;
    let (mut app, _directory, _, worktrees) = two_worktrees();
    drop(app.ask_candidates_deletion(clearable(&worktrees)));
    for tree in &worktrees {
        app.project_ui.answer_deletion_check(tree.id, pushed());
    }
    drop(app.update_candidates_selection(Group::Confirm));
    let [begun, waiting] = worktrees.map(|tree| tree.id);
    let started = app.project_ui.deletions[&begun].start.clone();
    started.begin().unwrap();
    app.give_up_unsent_changes(LeavingBy::Close);
    drop(app.keep_unsent_changes(LeavingBy::Close));
    assert!(app.project_ui.is_deleting(begun));
    assert!(app.project_ui.deletion_lost_by(LeavingBy::Close));
    assert!(!app.project_ui.is_deleting(waiting));
    assert!(app.project_ui.batch.holds(Some(begun)));
    assert!(!app.project_ui.batch.holds(Some(waiting)));
    assert!(!notices(&app).contains("Kept 1 worktree."));
    let target = app.project_ui.deletions[&begun].target.clone();
    drop(app.handle_project_action(Action::Deleted {
        capture: Box::new(app.capture_worktree_removal(&target)),
        target,
        result: Ok(Box::default()),
    }));
    assert!(!app.project_ui.deletion_running());
    let said = notices(&app);
    assert!(
        said.contains("Deleted 1 worktree. Kept 1 worktree."),
        "{said}"
    );
    assert_eq!(
        said.matches("You chose to close the window first.").count(),
        1
    );
}

/// One that the daemon was asked for goes on, so leaving asks about it again.
#[test]
fn a_begun_deletion_is_given_up_only_for_the_leaving_it_was_asked_for() {
    let start = worktree_deletion::Start::default();
    assert_eq!(start.begin(), Ok(()));
    start.give_up(LeavingBy::Close);
    assert!(start.given_up(LeavingBy::Close));
    assert!(!start.given_up(LeavingBy::SwitchDevice));
    assert_eq!(start.keep(LeavingBy::Close), None);
    assert!(!start.given_up(LeavingBy::Close));
}

/// Stay-open fallbacks during a device switch or window close must settle
/// held worktree deletions instead of leaving them stuck in deleting state.
#[test]
fn stay_open_fallbacks_settle_abandoned_held_deletions() {
    // 1. SwitchDestinationChecked(Err) keeps the window open and must settle
    //    any deletion given up for the switch.
    let (mut app, _directory, project, [first, _]) = two_worktrees();
    let target = app.project_target(project, Some(first.id)).unwrap();
    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
    let consent = Answer::clean().consent(false).unwrap();
    drop(app.start_worktree_deletion(target, consent, Cause::Chosen));
    assert!(app.project_ui.is_deleting(first.id));
    app.give_up_unsent_changes(LeavingBy::SwitchDevice);
    let (opened, slot) = device_ui::OpenedSwitch::fixture("fixture-device");
    app.device_ui.ready_switch = Some(opened);
    drop(app.update(Message::Device(
        device_ui::Action::SwitchDestinationChecked {
            slot,
            result: Err("timed out".into()),
            source_token: None,
        },
    )));
    assert!(!app.project_ui.is_deleting(first.id));
    assert!(
        notices(&app).contains("You chose to switch devices first."),
        "{}",
        notices(&app)
    );

    // 2. window_close_saved bailout (mismatched window) must settle held close
    //    deletions.
    let (mut app, _directory, project, [first, _]) = two_worktrees();
    let target = app.project_target(project, Some(first.id)).unwrap();
    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
    let consent = Answer::clean().consent(false).unwrap();
    drop(app.start_worktree_deletion(target, consent, Cause::Chosen));
    app.give_up_unsent_changes(LeavingBy::Close);
    let stale_window = window::Id::unique();
    let current_window = window::Id::unique();
    app.core.set_main_window_id(Some(current_window));
    app.window_exit.window_close_attempt = 7;
    app.window_exit.window_close_save = Some(WindowCloseSave {
        window: stale_window,
        writer: app.session.as_ref().unwrap().writer_identity(),
        snapshot: app.persistent_workspace(),
        revision: app.replica_capture.generation,
        ready: false,
    });
    drop(app.window_close_saved(7, Ok(())));
    assert!(!app.project_ui.is_deleting(first.id));
    assert!(
        notices(&app).contains("You chose to close the window first."),
        "{}",
        notices(&app)
    );

    // 3. finish_window_close_save with a non-Application dirty close dialog
    //    keeps the window open and must settle held close deletions.
    let (mut app, _directory, project, [first, _]) = two_worktrees();
    let target = app.project_target(project, Some(first.id)).unwrap();
    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
    let consent = Answer::clean().consent(false).unwrap();
    drop(app.start_worktree_deletion(target, consent, Cause::Chosen));
    app.give_up_unsent_changes(LeavingBy::Close);
    let win = window::Id::unique();
    app.core.set_main_window_id(Some(win));
    app.window_exit.window_close_save = Some(WindowCloseSave {
        window: win,
        writer: app.session.as_ref().unwrap().writer_identity(),
        snapshot: app.persistent_workspace(),
        revision: app.replica_capture.generation,
        ready: true,
    });
    app.dialogs.dirty_repository_close = Some(DirtyRepositoryClose {
        card: CardId::new(),
        remaining: Default::default(),
        intent: DirtyCloseIntent::PaneGroup,
    });
    drop(app.finish_window_close_save());
    assert!(!app.project_ui.is_deleting(first.id));
    assert!(
        notices(&app).contains("You chose to close the window first."),
        "{}",
        notices(&app)
    );
}

/// Everything the app has said, the newest first.
fn notices(app: &Cagents) -> String {
    (app.status.iter())
        .chain(app.notices.recent().map(|entry| &entry.notice))
        .map(|notice| notice.message.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A terminal open in `directory`: an agent's, which shows its chat, or one of
/// the person's own.
fn terminal_in(directory: &Path, agent: bool) -> CardState {
    let mut card = super::super::tests::terminal_card_state();
    let CardKind::Terminal(session) = &mut card.kind else {
        unreachable!()
    };
    session.launch.working_directory = directory.into();
    if agent {
        let agent = crate::model::AgentId::new().to_string();
        session.launch.arguments = vec!["agent".into(), "console".into(), agent];
    }
    card
}

/// Each of several worktrees says on its own row that a terminal closes with
/// it, once, in the words of the question about it alone. Those come first,
/// and the keyboard goes to Cancel. A chat that closes loses nothing, also one
/// that this window shows in its agent's terminal.
#[test]
fn a_row_says_that_its_terminal_closes_with_it() {
    use crate::worktree_deletion::SessionKind;
    for (kind, told, focus) in [
        (
            SessionKind::Chat,
            ["Idle", "Running"].as_slice(),
            candidates_selection_ui::focus_id(),
        ),
        (
            SessionKind::Terminal,
            &["Running", "This closes 1 terminal.", "Idle"],
            candidates_selection_ui::close_focus_id(),
        ),
    ] {
        let (mut app, _directory, _, worktrees) = two_worktrees();
        let answer = hosting(kind);
        let mut card = terminal_in(&worktrees[1].path, kind == SessionKind::Chat);
        let CardKind::Terminal(session) = &mut card.kind else {
            unreachable!()
        };
        session.id = answer.review().unwrap().sessions[0].id;
        Arc::make_mut(&mut app.durable).cards.push(card);
        let mut asked = clearable(&worktrees);
        asked[0].title = "Idle".into();
        asked[1].title = "Running".into();
        drop(app.ask_candidates_deletion(asked));
        app.project_ui
            .answer_deletion_check(worktrees[0].id, pushed());
        app.project_ui
            .answer_deletion_check(worktrees[1].id, answer);
        let said = super::super::chat_ui::tests::texts(
            app.candidates_selection_dialog().unwrap(),
            iced::Size::new(1200.0, 800.0),
        );
        let said: Vec<_> = (said.iter().map(String::as_str))
            .filter(|text| told.contains(text) || text.starts_with("This closes"))
            .collect();
        assert_eq!(said, told);
        assert_eq!(app.candidates_dismissal_focus(), Some(focus), "{told:?}");
    }
}

/// A terminal this window shows in one of them is known before any review is
/// in, so the question opens on Cancel. One elsewhere doesn't matter, nor does
/// an agent's.
#[test]
fn deleting_worktrees_together_opens_on_cancel_where_a_terminal_is_open() {
    let second = "/repo/.worktrees/second/src";
    for (directory, agent, focus) in [
        (second, false, candidates_selection_ui::close_focus_id()),
        (second, true, candidates_selection_ui::focus_id()),
        ("/repo", false, candidates_selection_ui::focus_id()),
    ] {
        let (mut app, _directory, _, worktrees) = two_worktrees();
        let card = terminal_in(Path::new(directory), agent);
        Arc::make_mut(&mut app.durable).cards.push(card);
        drop(app.ask_candidates_deletion(clearable(&worktrees)));
        assert_eq!(
            app.candidates_dismissal_focus(),
            Some(focus),
            "{directory}, an agent's: {agent}"
        );
    }
}

/// What the question about deleting `count` worktrees says once the last of
/// them have `answers` and nothing would be lost with the others.
fn deletion_told(count: usize, answers: impl IntoIterator<Item = Answer>) -> Vec<String> {
    let (mut app, _directory, _, _) = two_worktrees();
    let worktrees: Vec<_> = (0..count)
        .map(|at| {
            SidebarWorktree::from_durable(
                WorktreeId::new(),
                format!("/repo/.worktrees/{at}").into(),
                Some(format!("feature-{at}")),
            )
        })
        .collect();
    (app.sidebar_model.projects[0].worktrees).extend(worktrees.iter().cloned());
    drop(app.ask_candidates_deletion(clearable(&worktrees)));
    let answers = answers.into_iter().chain(std::iter::repeat_with(pushed));
    for (worktree, answer) in worktrees.iter().rev().zip(answers) {
        app.project_ui.answer_deletion_check(worktree.id, answer);
    }
    super::super::chat_ui::tests::texts(
        app.candidates_selection_dialog().unwrap(),
        iced::Size::new(1200.0, 800.0),
    )
}

/// The rows that close a terminal come first, so what a few of many close is
/// read there. More than fit in view are totalled, too.
#[test]
fn a_long_list_totals_the_terminals_that_close_once_they_need_scrolling() {
    use crate::worktree_deletion::SessionKind;
    for (closing, total) in [
        (LISTED_WHOLE, None),
        (LISTED_WHOLE + 1, Some("This closes 3 terminals.")),
    ] {
        let said = deletion_told(6, (0..closing).map(|_| hosting(SessionKind::Terminal)));
        let told: Vec<_> = (said.iter())
            .filter(|text| text.starts_with("This closes"))
            .map(String::as_str)
            .collect();
        let rows = std::iter::repeat_n("This closes 1 terminal.", closing);
        assert_eq!(told, rows.chain(total).collect::<Vec<_>>(), "{said:?}");
    }
    let chats = deletion_told(6, (0..=LISTED_WHOLE).map(|_| hosting(SessionKind::Chat)));
    let told = (chats.iter()).any(|text| text.starts_with("This closes"));
    assert!(!told, "chats that close lose nothing: {chats:?}");
}

/// Once more worktrees are being deleted than fit without scrolling, what even
/// one of them loses is summarised beneath the list. Staying worktrees do not
/// trigger that summary, so a single deleted worktree's row warning is never
/// repeated verbatim below the list.
#[test]
fn a_list_that_scrolls_says_beneath_it_what_even_one_worktree_loses() {
    let losing = || {
        reviewed(|review, inspection| {
            review.unpushed = Some(0);
            inspection.ignored = vec![crate::worktree_content::IgnoredEntry {
                path: ".env".into(),
                directory: false,
            }];
            inspection.ignored_total = 1;
        })
    };
    let kept = || Answer::Kept("A candidate is still open in it.".into());
    let row = "Ignored files will be lost: .env.";
    let many = LISTED_WHOLE + 1;
    for (said, told) in [
        (deletion_told(LISTED_WHOLE, [losing()]), vec![row]),
        (
            deletion_told(many, [losing()]),
            vec![
                row,
                "1 of these worktrees has ignored files that will be lost.",
            ],
        ),
        // 3 selected, 2 stay, 1 goes: its row is at the top of the list and
        // must not be repeated verbatim beneath the list.
        (deletion_told(many, [losing(), kept(), kept()]), vec![row]),
        // 4 selected, 2 stay, 2 go: both deleted rows fit without scrolling.
        (
            deletion_told(many + 1, [losing(), losing(), kept(), kept()]),
            vec![row, row],
        ),
    ] {
        let lost: Vec<_> = (said.iter())
            .filter(|text| text.contains("will be lost"))
            .collect();
        assert_eq!(lost, told, "{said:?}");
    }
}

/// Dismissing several candidates when only one of their worktrees is deleted
/// sorts that warning-bearing row to the top of the list (even when it was
/// last in selection order) and shows its loss warning once without repeating
/// it verbatim beneath the list.
#[test]
fn dismissing_candidates_does_not_repeat_single_deleted_worktree_warning() {
    use crate::candidates::{Candidate, CandidateId, State};
    let (mut app, _directory, _, _) = two_worktrees();
    // Place the losing worktree last behind 3 kept worktrees (`[kept, kept, kept, losing]`).
    let worktrees: Vec<_> = (0..=LISTED_WHOLE + 1)
        .map(|at| {
            SidebarWorktree::from_durable(
                WorktreeId::new(),
                format!("/repo/.worktrees/{at}").into(),
                Some(format!("feature-{at}")),
            )
        })
        .collect();
    app.sidebar_model.projects[0]
        .worktrees
        .extend(worktrees.iter().cloned());
    let candidates: Vec<_> = worktrees
        .iter()
        .enumerate()
        .map(|(index, worktree)| Candidate {
            id: CandidateId::new_v4(),
            title: format!("Candidate {index}"),
            description: String::new(),
            project: "/repo/.git".into(),
            worktree: worktree.path.clone(),
            branch: "feature".into(),
            base_branch: "refs/heads/main".into(),
            author: None,
            created_ms: 100,
            updated_ms: 100,
            state: State::Discarded,
            channel: None,
            last_viewed_ms: None,
            worktree_gone: false,
            session_ended: false,
        })
        .collect();
    drop(app.ask_candidates_dismissal(candidates));
    drop(app.update_candidates_selection(candidates_selection_ui::Action::DeleteWorktrees(true)));
    let losing = reviewed(|review, inspection| {
        review.unpushed = Some(0);
        inspection.ignored = vec![crate::worktree_content::IgnoredEntry {
            path: ".env".into(),
            directory: false,
        }];
        inspection.ignored_total = 1;
    });
    let kept = Answer::Kept("Another candidate is still open in it.".into());
    let last = worktrees.len() - 1;
    for worktree in &worktrees[..last] {
        app.project_ui
            .answer_deletion_check(worktree.id, kept.clone());
    }
    app.project_ui
        .answer_deletion_check(worktrees[last].id, losing);
    let said = super::super::chat_ui::tests::texts(
        app.candidates_selection_dialog().unwrap(),
        iced::Size::new(1200.0, 800.0),
    );
    let lost: Vec<_> = said
        .iter()
        .filter(|text| text.contains("will be lost"))
        .collect();
    assert_eq!(lost, ["Ignored files will be lost: .env."], "{said:?}");
    let losing_title = format!("Candidate {last}");
    let losing_pos = said
        .iter()
        .position(|text| text.as_str() == losing_title)
        .expect("losing candidate is shown");
    let first_kept_pos = said
        .iter()
        .position(|text| text == "Candidate 0")
        .expect("kept candidate is shown");
    assert!(
        losing_pos < first_kept_pos,
        "losing row must sort to the top above staying rows: {said:?}"
    );
}

/// A question about several worktrees says of all of them at once that their
/// branches stay, not on every row.
#[test]
fn a_question_about_several_worktrees_says_once_that_their_branches_stay() {
    use crate::sidebar::{SelectionIntent, SelectionRow};
    fn told(dialog: Element<'_, Message>) -> Vec<String> {
        super::super::chat_ui::tests::texts(dialog, iced::Size::new(1200.0, 800.0))
            .into_iter()
            .filter(|text| text.contains("branch"))
            .collect()
    }
    let (mut app, _directory, project, worktrees) = two_worktrees();
    let once = ["Their branches stay."];
    for (second, says) in [
        (pushed(), once),
        (Answer::Kept("It changes.".into()), ["Its branch stays."]),
    ] {
        drop(app.ask_candidates_deletion(clearable(&worktrees)));
        for (worktree, answer) in worktrees.iter().zip([pushed(), second]) {
            app.project_ui.answer_deletion_check(worktree.id, answer);
        }
        assert_eq!(told(app.candidates_selection_dialog().unwrap()), says);
    }
    app.candidates_selection_ui.dialog = None;

    app.sidebar_state
        .set_sidebar_worktrees(crate::settings::SidebarWorktrees::Expanded);
    for worktree in &worktrees {
        app.select_sidebar_rows(
            SelectionRow::Worktree(project, worktree.id),
            SelectionIntent::Toggle,
        );
    }
    drop(app.begin_sidebar_group_delete());
    for worktree in &worktrees {
        app.project_ui.answer_deletion_check(worktree.id, pushed());
    }
    assert_eq!(told(app.sidebar_selection_dialog().unwrap()), once);

    // A device that tells less of a worktree leaves the branch to that line,
    // too, unless it is asked about alone.
    let one = (worktrees[0].id, worktrees[0].path.as_path());
    app.project_ui
        .answer_deletion_check(one.0, Answer::DeviceRemovable(None));
    for (rows, times) in [
        (app.listed_worktree_deletion_rows(&[one], 1), 0),
        (app.worktree_deletion_rows(one, false), 1),
    ] {
        let said = told(widget::column::with_children(rows).into());
        assert_eq!(said.len(), times, "{said:?}");
    }
}

/// What blocked a deletion can end while its dialog is open, which then asks
/// for the review it never had rather than using an earlier one.
#[test]
fn checking_again_lifts_a_blocker_that_ended() {
    let (mut app, _directory, project, [first, _]) = two_worktrees();
    app.project_ui
        .answer_deletion_check(first.id, Answer::clean());
    // Without a session nothing can be saved, which blocks a deletion.
    let session = app.session.take();
    drop(app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(first.id),
        command: ProjectCommand::Delete,
    }));
    let blocker = |app: &Cagents| app.project_ui.dialog.as_ref().unwrap().blocker.clone();
    assert!(blocker(&app).is_some());
    drop(app.handle_project_action(Action::CheckDeletionAgain));
    assert!(blocker(&app).is_some(), "still can't save");
    app.session = session;
    drop(app.handle_project_action(Action::CheckDeletionAgain));
    assert_eq!(blocker(&app), None);
    app.project_ui.let_deletion_question_be_read();
    drop(app.handle_project_action(Action::ConfirmDelete));
    assert!(!app.project_ui.is_deleting(first.id), "not reviewed yet");
    app.project_ui
        .answer_deletion_check(first.id, Answer::clean());
    drop(app.handle_project_action(Action::ConfirmDelete));
    assert!(app.project_ui.is_deleting(first.id));
}

/// A creation that was interrupted leaves its worktree locked, which the
/// check may clear, so a locked row is checked like any other and only the
/// answer refuses it.
#[test]
fn a_locked_worktree_is_checked_and_refused_only_while_its_lock_stays() {
    let (mut app, _directory, project, [first, _]) = two_worktrees();
    let ask = |app: &mut Cagents| {
        app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(first.id),
            command: ProjectCommand::Delete,
        })
        .units()
    };
    let unlocked = ask(&mut app);
    app.sidebar_model.projects[0]
        .worktrees
        .iter_mut()
        .find(|worktree| worktree.id == first.id)
        .unwrap()
        .locked = true;
    assert_eq!(ask(&mut app), unlocked, "the check starts");
    assert_eq!(app.project_ui.dialog.as_ref().unwrap().blocker, None);

    let Answer::Reviewed(review) = Answer::clean() else {
        unreachable!()
    };
    let mut review = Arc::unwrap_or_clone(review);
    if let crate::worktree_deletion::Content::Inspected(inspection) = &mut review.content {
        inspection.verdict =
            crate::worktree_content::Verdict::Blocked(crate::worktree_content::Blocker::Locked);
    }
    app.project_ui
        .answer_deletion_check(first.id, Answer::Reviewed(Arc::new(review)));
    drop(app.handle_project_action(Action::ConfirmDelete));
    assert!(!app.project_ui.is_deleting(first.id), "still locked");

    app.project_ui
        .answer_deletion_check(first.id, Answer::clean());
    drop(app.handle_project_action(Action::ConfirmDelete));
    assert!(app.project_ui.is_deleting(first.id));
}

/// A tick counts once the removal goes ahead, not when it is cancelled.
#[test]
fn dont_ask_again_is_remembered_by_removing_and_forgotten_by_cancelling() {
    for confirm in [false, true] {
        let repository = PathBuf::from("/repo/.git");
        let primary = SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None);
        let linked = SidebarWorktree::from_durable(WorktreeId::new(), "/repo/linked".into(), None);
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        drop(app.remove_project(project, true));
        drop(app.update(Message::DontAskAgain(REMOVAL, true)));
        drop(app.handle_project_action(if confirm {
            Action::ConfirmRemove
        } else {
            Action::Dismiss
        }));
        assert_eq!(app.settings.asks(REMOVAL), !confirm);
        assert!(!app.dialogs.dont_ask_again.contains(&REMOVAL));
    }
}

/// Not being asked about projects removes one at once, but a worktree's files
/// are always asked about.
#[test]
fn a_skipped_project_removal_goes_at_once_and_a_worktree_still_asks() {
    for remove in [true, false] {
        let repository = PathBuf::from("/repo/.git");
        let primary = SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None);
        let linked = SidebarWorktree::from_durable(WorktreeId::new(), "/repo/linked".into(), None);
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        app.settings.set_asks(REMOVAL, false);
        let running = app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: (!remove).then_some(linked.id),
            command: if remove {
                ProjectCommand::Remove
            } else {
                ProjectCommand::Delete
            },
        });
        assert_eq!(app.project_ui.modal_open(), !remove);
        assert_eq!(app.project_ui.removing.contains_key(&repository), remove);
        if remove {
            assert!(running.units() > 0, "the removal itself runs");
        }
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
            changed: false,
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

pub(in crate::app) fn fixture_checkout_identity(
    path: &Path,
    inode: u64,
) -> crate::device_service::worktree_removal::CheckoutIdentity {
    let revision = serde_json::from_value(serde_json::json!({
        "device": 3, "inode": inode + 1, "changed_seconds": 7, "changed_nanoseconds": 9,
    }))
    .unwrap();
    crate::device_service::worktree_removal::CheckoutIdentity {
        checkout_path: path.to_owned(),
        checkout_device: 3,
        checkout_inode: inode,
        gitfile: revision,
        common_dir: PathBuf::from("/repo/.git"),
        common_device: 3,
        common_inode: 100,
        admin_dir: PathBuf::from("/repo/.git/worktrees/feature"),
        admin_device: 3,
        admin_inode: inode + 2,
        admin_gitdir: revision,
    }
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
            row_report: None,
            closed_editors: Vec::new(),
            target: target.clone(),
            started_at: Instant::now() - Duration::from_secs(46),
            consent: Answer::clean().consent(false).unwrap(),
            cause: Cause::Chosen,
            start: Default::default(),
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
    app.project_ui.answer_deletion_check(id, Answer::clean());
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
    let written = |path: &Path| {
        let commit = crate::model::UnsentCommit {
            message: "Fix startup".into(),
            amend: false,
            amends: None,
            prepared: None,
        };
        (path.to_owned(), commit)
    };
    app.sidebar_state
        .restore_unsent_commits([written(&primary.path), written(&linked.path)].into());
    app.device_ui
        .restore_unsent_commits(vec![crate::model::UnsentDeviceCommit {
            device: None,
            directory: linked.path.join("src"),
            message: "Fix startup".into(),
        }]);
    let _ = app.handle_project_action(Action::Deleted {
        capture: Box::new(app.capture_worktree_removal(&target)),
        target,
        result: Ok(Box::default()),
    });
    let unsent = app.unsent_text();
    assert_eq!(unsent.commits, [written(&primary.path)].into());
    assert!(unsent.device_commits.is_empty());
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
    app.project_ui.answer_deletion_check(id, Answer::clean());
    let _ = app.handle_project_action(Action::ConfirmDelete);
    let _ = app.handle_project_action(Action::Deleted {
        capture: Box::new(app.capture_worktree_removal(&target)),
        target,
        result: Ok(Box::default()),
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
    app.project_ui.answer_deletion_check(id, Answer::clean());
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
        result: Err(Failure::retry("fatal: cannot remove")),
    });
    let failed = Some(RowDeletion::Failed {
        reason: "fatal: cannot remove".into(),
        can_keep: true,
        review: false,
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
    ]
    .into();
    app.sync_worktree_operation_rows();
    assert_eq!(row(&app, id).unwrap().deletion, failed);

    let _ = app.handle_project_action(Action::RetryDelete(id));
    assert_eq!(row(&app, id).unwrap().deletion, Some(RowDeletion::Deleting));
    let _ = app.handle_project_action(Action::Deleted {
        capture: Box::new(app.capture_worktree_removal(&target)),
        target,
        result: Err(Failure::retry("fatal: cannot remove")),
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

/// A refusal saying the worktree is no longer what was confirmed says so and
/// that its row offers another look, not that anything failed.
#[test]
fn retry_after_a_worktree_identity_refusal_requires_confirmation() {
    let repository = PathBuf::from("/repo");
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join("worktrees/feature"),
        Some("feature".into()),
    );
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), Some("main".into()));
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    drop(app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(linked.id),
        command: ProjectCommand::Delete,
    }));
    app.project_ui
        .answer_deletion_check(linked.id, Answer::clean());
    drop(app.handle_project_action(Action::ConfirmDelete));
    let target = app.project_ui.deletions[&linked.id].target.clone();
    drop(app.handle_project_action(Action::Deleted {
        capture: Box::new(app.capture_worktree_removal(&target)),
        target,
        result: Err(Failure::reconfirm(WORKTREE_CHANGED)),
    }));

    assert_eq!(
        row(&app, linked.id).unwrap().deletion,
        Some(RowDeletion::Failed {
            reason: WORKTREE_CHANGED.into(),
            can_keep: true,
            review: true,
        })
    );
    let notice = app.status.take().unwrap();
    assert_eq!(
        notice.severity,
        crate::app::notices::NoticeSeverity::Warning
    );
    assert_eq!(
        notice.message,
        format!("feature was kept. {WORKTREE_CHANGED}")
    );
    let key = NoticeKey::WorktreeDelete(linked.id);
    app.notices.record_at(notice, Instant::now());

    // The status bar says it until it is dismissed or tried again.
    assert!(
        app.notices
            .answers()
            .any(|entry| entry.notice.key.as_ref() == Some(&key))
    );

    drop(app.handle_project_action(Action::RetryDelete(linked.id)));

    let dialog = app.project_ui.dialog.as_ref().unwrap();
    assert_eq!(dialog.target.path, linked.path);
    assert_eq!(dialog.failure.as_deref(), Some(WORKTREE_CHANGED));
    assert!(!app.project_ui.is_deleting(linked.id));
    app.project_ui
        .answer_deletion_check(linked.id, Answer::clean());
    let said = |app: &Cagents| {
        app.notices
            .recent()
            .any(|entry| entry.notice.key.as_ref() == Some(&key))
    };
    assert!(said(&app));
    drop(app.handle_project_action(Action::ConfirmDelete));
    assert!(app.project_ui.is_deleting(linked.id));
    assert!(!said(&app), "the refusal outlived the second try");
}

/// The row beside it takes the keyboard from the row of a worktree that goes,
/// and nothing takes it from someone who has left that row.
#[test]
fn a_deleted_worktree_hands_the_keyboard_to_the_row_beside_it() {
    use super::super::tests::Keyboard;
    use crate::sidebar::SelectionRow;
    let repository = PathBuf::from("/repo");
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join("worktrees/feature"),
        None,
    );
    let primary = SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), None);
    for left in [false, true] {
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        app.sidebar_state
            .set_sidebar_worktrees(settings::SidebarWorktrees::Expanded);
        let row = SelectionRow::Worktree(project, linked.id);
        let beside = app.sidebar_row_beside(&[row]).expect("the project stays");
        let target = app.project_target(project, Some(linked.id)).unwrap();
        let mut window = Keyboard::new(&mut app);
        window.press(keyboard::key::Named::Shift);
        window.focus(&sidebar::selection_row_focus_id(row));
        if left {
            window.update(Message::FocusProjectSearch);
        }
        let consent = Answer::clean().consent(false).unwrap();
        let (deletion, next) =
            window
                .app
                .delete_worktree_from_its_row(target, consent, Cause::Chosen);
        drop(deletion);
        window.run(next);
        let expected = if left {
            sidebar::search_focus_id()
        } else {
            sidebar::selection_row_focus_id(beside)
        };
        assert_eq!(window.focused(), Some(expected), "left: {left}");
    }
}

/// Retry leaves the keyboard on the row beside the one it was pressed on.
#[test]
fn retrying_a_deletion_keeps_the_keyboard_beside_its_row() {
    use super::super::tests::Keyboard;
    use crate::sidebar::SelectionRow;
    let repository = PathBuf::from("/repo");
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join("worktrees/feature"),
        None,
    );
    let primary = SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), None);
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    app.sidebar_state
        .set_sidebar_worktrees(settings::SidebarWorktrees::Expanded);
    app.project_ui
        .fail_deleting(project, linked.id, linked.path.clone());
    app.sync_worktree_operation_rows();
    drop(app.project_workspace(false));
    let beside = app
        .sidebar_row_beside(&[SelectionRow::Worktree(project, linked.id)])
        .expect("the project stays");
    let mut window = Keyboard::new(&mut app);
    window.press(keyboard::key::Named::Shift);
    let (deletion, next) = window.app.retry_deletion_from_its_row(project, linked.id);
    drop(deletion);
    assert!(window.app.project_ui.is_deleting(linked.id));
    // The pressed button has gone, and the keyboard with it.
    assert_eq!(window.focused(), None);
    window.run(next);
    assert_eq!(
        window.focused(),
        Some(sidebar::selection_row_focus_id(beside))
    );
}

/// A removed project's heading is there until its sessions have closed. Then
/// the next project's has the keyboard, or with none left the toolbar.
#[test]
fn a_removed_project_hands_the_keyboard_to_the_next() {
    use super::super::tests::Keyboard;
    let mut app = super::super::tests::context_inspector_test_app(false);
    let [first, second] =
        ["octocat", "hubot"].map(|repository| add_avatar_project(&mut app, repository));
    let heading =
        |project| sidebar::selection_row_focus_id(crate::sidebar::SelectionRow::Project(project));
    let mut window = Keyboard::new(&mut app);
    window.press(keyboard::key::Named::Shift);
    window.focus(&heading(first));
    for (removed, expected) in [
        (first, heading(second)),
        (second, widget::Id::new(TOOLBAR_FOCUS_ID)),
    ] {
        let repository = window
            .app
            .sidebar_model
            .project(removed)
            .unwrap()
            .repository
            .clone();
        window
            .app
            .project_ui
            .closing
            .insert(removed, repository.clone());
        window.app.project_ui.close_requested_here.insert(removed);
        let closure = ProjectSessionClosure::for_roots(vec![repository]);
        let finished = window.app.finish_closed_project(removed, closure);
        window.run(finished);
        assert_eq!(window.focused(), Some(expected));
    }
}

/// The refusal may be all that says where the unsaved work went, which another
/// try doesn't change.
#[test]
fn a_refusal_that_names_saved_work_outlives_the_next_try() {
    let target = Target {
        project: ProjectId::new(),
        worktree: Some(WorktreeId::new()),
        repository: "/repo".into(),
        path: "/repo/.worktrees/feature".into(),
        label: "feature".into(),
    };
    let key = |reason: &str| deletion_notice(&target, &Failure::reconfirm(reason)).key;
    assert!(key(WORKTREE_CHANGED).is_some());
    assert_eq!(
        key("It changed. The unsaved work from before is saved in refs/cagents/snapshots/1-ab."),
        None
    );
}

/// Why a deletion stopped is said once: by the worktree's row where Candidates
/// has it in view, and by a notice where nobody sees that. Where unsaved work
/// went is always a notice.
#[test]
fn a_failed_deletion_is_told_by_its_row_where_that_shows() {
    use crate::candidates_ui::test_support as list;
    let repository = PathBuf::from("/repo");
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        repository.join("worktrees/feature"),
        Some("feature".into()),
    );
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), repository.clone(), Some("main".into()));
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    drop(app.open_candidates(None));
    app.workspace.resize_viewport(1_200.0);
    app.refresh_ui.focused = true;
    assert!(app.work_pane_visible());
    let mut item = list::branch("atlas", "feature", "Keep the zoom", 1);
    item.worktree.as_mut().unwrap().path = linked.path.clone();
    app.candidates_ui = list::viewing(list::board(&["atlas"], vec![item]), Vec::new());

    let target = app.project_target(project, Some(linked.id)).unwrap();
    let id = linked.id;
    app.register_worktree_deletion(
        &target,
        Answer::clean().consent(false).unwrap(),
        Cause::Chosen,
    )
    .unwrap();
    // A screen reader hears the sentence whether or not a notice shows it.
    let told = |app: &mut Cagents, view: f32, focused: bool, reason: &str| {
        list::scrolled(&app.candidates_ui, 0.0, view);
        app.refresh_ui.focused = focused;
        app.status = None;
        app.worktree_deletion_failed(&target, Failure::retry(reason));
        let notice = deletion_notice(&target, &Failure::retry(reason)).message;
        let said = spoken_failures(app).into_iter().next();
        assert_eq!(said, app.status.is_none().then_some(notice));
        app.status.is_some()
    };
    let reason = "fatal: cannot remove";
    assert!(told(&mut app, 0.0, true, reason), "out of view");
    assert!(told(&mut app, 700.0, false, reason), "nobody looks");
    let saved = "It changed. The unsaved work is saved in refs/cagents/snapshots/1-ab.";
    assert!(told(&mut app, 700.0, true, saved));
    assert!(!told(&mut app, 700.0, true, reason));

    // Trying again takes the words back, so the same failure is heard again.
    let deletion = app.project_ui.deletions.get_mut(&id).unwrap();
    let failure = deletion.failure.take();
    assert!(spoken_failures(&app).is_empty());
    app.project_ui.deletions.get_mut(&id).unwrap().failure = failure;
    app.dismiss_failed_worktree_deletion(id);
    assert!(spoken_failures(&app).is_empty());
}

fn spoken_failures(app: &Cagents) -> Vec<String> {
    use iced_accessibility::accesskit::{Live, Role};
    crate::app::tests::accessible_nodes(
        &mut app.project_ui.deletion_announcements(),
        &crate::app::tests::headless_renderer(),
        iced::Size::new(500.0, 200.0),
    )
    .iter()
    .map(|node| node.node())
    .filter(|node| node.role() == Role::Status && node.live() == Some(Live::Polite))
    .filter_map(|node| node.label().map(str::to_owned))
    .collect()
}

/// Keep both operations in view, as when two refusals reach the window
/// between frames. Each row has a separate polite live region.
fn showing_deletions(app: &mut Cagents, items: &[SidebarWorktree]) {
    use crate::candidates_ui::test_support as list;
    drop(app.open_candidates(None));
    app.workspace.resize_viewport(1_200.0);
    app.refresh_ui.focused = true;
    assert!(app.work_pane_visible());
    let rows = items
        .iter()
        .enumerate()
        .map(|(n, worktree)| {
            let mut row = list::branch("atlas", worktree.label(), worktree.label(), n as u64 + 1);
            row.worktree.as_mut().unwrap().path = worktree.path.clone();
            row
        })
        .collect();
    app.candidates_ui = list::viewing(list::board(&["atlas"], rows), Vec::new());
    list::scrolled(&app.candidates_ui, 0.0, 700.0);
}

#[test]
fn retries_refused_at_once_clear_the_old_notice_and_announce_both_rows() {
    let (mut app, _directory, project, worktrees) = two_worktrees();
    let ids = worktrees.each_ref().map(|tree| tree.id);
    for id in ids {
        let target = app.project_target(project, Some(id)).unwrap();
        app.register_worktree_deletion(
            &target,
            Answer::clean().consent(false).unwrap(),
            Cause::Chosen,
        )
        .unwrap();
        app.worktree_deletion_failed(&target, Failure::retry("Git is busy."));
        app.notices.record(app.status.take().unwrap());
    }
    showing_deletions(&mut app, &worktrees);
    app.sidebar_model.projects[0].unreachable = Some("No folder found at /repo".into());
    for id in ids {
        drop(app.handle_project_action(Action::RetryDelete(id)));
    }
    let spoken = |app: &Cagents| {
        let words = spoken_failures(app);
        assert_eq!(words.len(), 2, "{words:?}");
        ids.map(|id| {
            let label = &app.project_ui.deletions[&id].target.label;
            words
                .iter()
                .find(|text| text.contains(label))
                .unwrap()
                .clone()
        })
    };
    let first = spoken(&app);
    for (id, words) in ids.into_iter().zip(&first) {
        assert!(
            words.contains(&app.project_ui.deletions[&id].target.label),
            "{words}"
        );
        assert!(
            !app.notices
                .recent()
                .any(|entry| entry.notice.key == Some(NoticeKey::WorktreeDelete(id)))
        );
    }
    assert_ne!(first[0], first[1]);
    drop(app.handle_project_action(Action::RetryDelete(ids[0])));
    let second = spoken(&app);
    assert_ne!(first[0], second[0]);
    assert!(second[0].ends_with(&first[0]));
    assert_eq!(first[1], second[1]);
}

#[test]
fn a_batch_quotes_the_first_reason_the_person_cannot_see() {
    use candidates_selection_ui::Action as Group;
    for visible in 1..=2 {
        let (mut app, _directory, _, worktrees) = two_worktrees();
        drop(app.ask_candidates_deletion(clearable(&worktrees)));
        for tree in &worktrees {
            app.project_ui.answer_deletion_check(tree.id, pushed());
        }
        drop(app.update_candidates_selection(Group::Confirm));
        showing_deletions(&mut app, &worktrees[..visible]);
        for tree in &worktrees {
            let target = app.project_ui.deletions[&tree.id].target.clone();
            drop(app.handle_project_action(Action::Deleted {
                capture: Box::new(app.capture_worktree_removal(&target)),
                target,
                result: Err(Failure::retry(format!("{} is busy.", tree.label()))),
            }));
        }
        let message = &app.status.as_ref().unwrap().message;
        if visible == 2 {
            assert_eq!(message, "Kept 2 worktrees. Their rows say why.");
        } else {
            assert!(message.contains("second is busy"), "{message}");
            assert!(!message.contains("first is busy"), "{message}");
        }
    }
}

/// An immediate refusal supersedes an older reason while the second
/// deletion is still running. Saved work has a notice of its own.
#[test]
fn a_retry_before_the_end_of_a_batch_retires_the_old_reason() {
    use candidates_selection_ui::Action as Group;
    let (mut app, _directory, _, worktrees) = two_worktrees();
    drop(app.ask_candidates_deletion(clearable(&worktrees)));
    for tree in &worktrees {
        app.project_ui.answer_deletion_check(tree.id, pushed());
    }
    drop(app.update_candidates_selection(Group::Confirm));
    let [first, second] = worktrees
        .each_ref()
        .map(|tree| app.project_ui.deletions[&tree.id].target.clone());
    app.worktree_deletion_failed(&first, Failure::retry("Old refusal."));
    app.sidebar_model.projects[0].unreachable = Some("No folder found at /repo".into());
    drop(app.handle_project_action(Action::RetryDelete(worktrees[0].id)));
    let saved = "The unsaved work is saved in refs/cagents/snapshots/1-ab.";
    app.worktree_deletion_failed(&second, Failure::reconfirm(saved));
    drop(app.settle_worktree_batch());
    let report = app.status.as_ref().unwrap();
    assert!(
        report.message.contains(saved),
        "saved-work notice must stay visible on top: {}",
        report.message
    );
    assert!(report.details.is_none());
    let notices: Vec<_> = app
        .notices
        .recent()
        .map(|entry| entry.notice.message.as_str())
        .collect();
    assert!(!notices.iter().any(|words| words.contains(saved)));
    assert!(!notices.iter().any(|words| words.contains("Old refusal")));
    assert!(
        notices
            .iter()
            .any(|words| words.contains("Could not delete first"))
    );
}

/// Immediate sidebar retries (when Candidates isn't showing the row) vary the
/// status message so screen readers re-announce repeat refusals.
#[test]
fn immediate_sidebar_retries_vary_the_status_notice_each_time() {
    let (mut app, _directory, _, worktrees) = two_worktrees();
    let project = app.sidebar_model.projects[0].id;
    let first = worktrees[0].id;
    drop(app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(first),
        command: ProjectCommand::Delete,
    }));
    app.project_ui.answer_deletion_check(first, Answer::clean());
    drop(app.handle_project_action(Action::ConfirmDelete));
    let target = app.project_ui.deletions[&first].target.clone();
    app.worktree_deletion_failed(&target, Failure::retry("Old refusal."));
    app.sidebar_model.projects[0].unreachable = Some("No folder found at /repo".into());

    drop(app.handle_project_action(Action::RetryDelete(first)));
    let first_msg = app.status.as_ref().unwrap().message.clone();
    assert!(!first_msg.starts_with("Tried again. "), "{first_msg}");

    drop(app.handle_project_action(Action::RetryDelete(first)));
    let second_msg = app.status.as_ref().unwrap().message.clone();
    assert_eq!(second_msg, format!("Tried again. {first_msg}"));

    drop(app.handle_project_action(Action::RetryDelete(first)));
    let third_msg = app.status.as_ref().unwrap().message.clone();
    assert_eq!(third_msg, first_msg);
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
    app.project_ui.answer_deletion_check(id, Answer::clean());
    let _ = app.handle_project_action(Action::ConfirmDelete);
    let _ = app.handle_project_action(Action::DismissFailedDelete(id));
    assert_eq!(row(&app, id).unwrap().deletion, Some(RowDeletion::Deleting));

    let target = app.project_ui.deletions[&id].target.clone();
    let _ = app.handle_project_action(Action::Deleted {
        capture: Box::new(app.capture_worktree_removal(&target)),
        target,
        result: Err(Failure::retry("fatal: cannot remove")),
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
    app.project_ui.answer_deletion_check(id, Answer::clean());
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
    let warning = TransientNotice::warning(Raised::Asked, "That worktree is being deleted.");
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
        result: Ok(Box::default()),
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
        project_worktrees,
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
    let gone = folder.join("gone");
    missing.projects[1].repository = gone.join(".git");
    let scope = shared_project_session_scope(
        std::slice::from_ref(&folder),
        &folder,
        &missing.projects,
        project_worktrees,
    )
    .expect("a project whose folder is gone doesn't stop another's removal");
    assert!(scope.contains(&folder.join("owned")));
    assert!(!scope.contains(&gone.join("work")));
    assert!(!scope.contains(&child.join("work")));

    // Its worktrees elsewhere say which repository they belong to.
    let away = root.join("away");
    std::fs::rename(&git_root, &away).unwrap();
    missing.projects[1].repository = git_root.join(".git");
    let scope = |folder: &Path| {
        shared_project_session_scope(
            &[folder.to_path_buf()],
            folder,
            &missing.projects,
            project_worktrees,
        )
        .unwrap()
    };
    std::fs::create_dir(linked.join("work")).unwrap();
    assert!(!scope(&folder).contains(&linked));
    assert!(!scope(&folder).contains(&linked.join("work")));
    assert!(scope(&folder).contains(&folder.join("owned")));
    let mut told = scope(&folder);
    let silent = std::fs::read(linked.join(".git")).unwrap();
    told.protect_checkouts_of_others([linked.join("work").as_path()]);
    std::fs::remove_file(linked.join(".git")).unwrap();
    assert!(
        !told.contains(&linked.join("work")),
        "a window that can't read the worktree is told of it"
    );
    std::fs::write(linked.join(".git"), silent).unwrap();
    std::fs::rename(&away, &git_root).unwrap();

    // One that is there but can't be read may own any worktree.
    git(&root, &["init", "-b", "main", "unreadable"]);
    let unreadable = root.join("unreadable/.git");
    std::fs::write(unreadable.join("HEAD"), "broken\n").unwrap();
    missing.projects[1].repository = unreadable;
    assert!(
        shared_project_session_scope(
            std::slice::from_ref(&folder),
            &folder,
            &missing.projects,
            project_worktrees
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
            app.update(Message::RepositorySelected(Ok(Some(selection.clone())))),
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
            app.update(Message::RepositorySelected(Ok(Some(checkout.clone())))),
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
        let resolved = poll(app.update(Message::RepositorySelected(Ok(Some(checkout.clone())))));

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
        let resolved = poll(app.update(Message::RepositorySelected(Ok(Some(checkout.clone())))));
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
    app.project_ui.answer_deletion_check(id, Answer::clean());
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
        result: Ok(Box::default()),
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
            "Could not check whether detached HEAD 0123456789ab has commits on no branch \
                 or tag, so the worktree was kept:"
        ),
        "{failure}"
    );

    let refusal = service
        .refuse_losing_detached_commits(&repository, record(&detached), &cancellation)
        .unwrap_err();
    let expected = format!(
        "Detached HEAD {short} has 2 commits on no branch or tag here, which deleting the \
         worktree could lose, pushed or not. Keep them on a branch first, for example with \
         `git branch NAME {short}`."
    );
    assert_eq!(refusal, expected);
    assert!(detached.is_dir());

    // A pruning fetch drops a remote-tracking branch, unless it is the
    // default one.
    let refused = || {
        service
            .refuse_losing_detached_commits(&repository, record(&detached), &cancellation)
            .err()
    };
    let topic = "refs/remotes/origin/topic";
    git(&repository, &["update-ref", topic, &head]);
    assert_eq!(refused(), Some(expected));
    git(
        &repository,
        &["symbolic-ref", "refs/remotes/origin/HEAD", topic],
    );
    assert_eq!(refused(), None);
    git(
        &repository,
        &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"],
    );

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

/// Nothing is confirmed until the daemon has said what would be lost, its
/// refusal keeps the dialog open, and what the dialog showed is what the
/// deletion and its retries run on.
#[test]
fn a_confirmation_waits_for_the_review_and_carries_it() {
    let repository = PathBuf::from("/repo/.git");
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), Some("main".into()));
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        "/repo/.worktrees/feature".into(),
        Some("feature".into()),
    );
    let id = linked.id;
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    drop(app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(id),
        command: ProjectCommand::Delete,
    }));
    app.project_ui.let_deletion_question_be_read();
    drop(app.handle_project_action(Action::ConfirmDelete));
    assert!(!app.project_ui.is_deleting(id), "the review is still due");

    app.project_ui
        .answer_deletion_check(id, Answer::Refused("A merge is in progress here.".into()));
    drop(app.handle_project_action(Action::ConfirmDelete));
    assert!(!app.project_ui.is_deleting(id));
    assert!(app.project_ui.dialog.is_some());
    drop(app.handle_project_action(Action::CheckDeletionAgain));
    assert_eq!(app.project_ui.deletion_checks.answer(id), None);

    let shown = Answer::clean();
    app.project_ui.answer_deletion_check(id, shown.clone());
    // An answer to a question a newer one replaced changes nothing.
    drop(app.handle_project_action(Action::DeletionChecked {
        check: 0,
        worktree: id,
        answer: Answer::Refused("late".into()),
        candidates: None,
    }));
    drop(app.handle_project_action(Action::ConfirmDelete));
    assert!(app.project_ui.is_deleting(id));
    assert_eq!(
        Some(&app.project_ui.deletions[&id].consent),
        shown.consent(false).as_ref()
    );

    // An ordinary failure is retried on the same confirmation.
    let target = app.project_ui.deletions[&id].target.clone();
    drop(app.handle_project_action(Action::Deleted {
        capture: Box::new(app.capture_worktree_removal(&target)),
        target,
        result: Err(Failure::retry("bash (process 99) is using this worktree")),
    }));
    drop(app.handle_project_action(Action::RetryDelete(id)));
    assert!(app.project_ui.is_deleting(id));
    assert_eq!(
        Some(&app.project_ui.deletions[&id].consent),
        shown.consent(false).as_ref()
    );
}

/// The tick follows the review until the person answers, and what they
/// confirmed goes with the deletion.
#[test]
fn a_merged_branch_goes_with_its_worktree_unless_unticked() {
    use crate::sidebar::WorktreePullRequestState as State;
    use crate::worktree_content::Verdict;
    let repository = PathBuf::from("/repo/.git");
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), Some("main".into()));
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        "/repo/.worktrees/feature".into(),
        Some("feature".into()),
    );
    let id = linked.id;
    let Answer::Reviewed(clean) = Answer::clean() else {
        unreachable!()
    };
    let mut merged = (*clean).clone();
    merged.merged_pull_request = Some(12);
    let crate::worktree_deletion::Content::Inspected(inspection) = &mut merged.content else {
        unreachable!()
    };
    inspection.verdict = Verdict::Landed;
    let merged = Answer::Reviewed(Arc::new(merged));
    // Nor is a branch ticked that pull requests merge into, though none is
    // open now, or one nobody can say that of before the list is read.
    for (untick, listed, deletes) in [
        (false, Some(("main", State::Open)), true),
        (true, Some(("main", State::Open)), false),
        (false, Some(("feature", State::Open)), false),
        (false, Some(("feature", State::Merged)), false),
        (false, Some(("feature", State::Closed)), true),
        (false, None, false),
    ] {
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        if let Some((base, state)) = listed {
            list_pull_request_into(&mut app, base, state);
        }
        // As after every reload, until GitHub answers again.
        app.sidebar_model.projects[0].revoke_github();
        drop(app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(id),
            command: ProjectCommand::Delete,
        }));
        app.project_ui.answer_deletion_check(id, merged.clone());
        if untick {
            drop(app.handle_project_action(Action::DeleteBranchToo("feature".into(), false)));
        }
        drop(app.handle_project_action(Action::ConfirmDelete));
        assert_eq!(
            Some(&app.project_ui.deletions[&id].consent),
            merged.consent(deletes).as_ref()
        );

        // What changed meanwhile is asked about again; the branch isn't.
        let target = app.project_ui.deletions[&id].target.clone();
        drop(app.handle_project_action(Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(&target)),
            target,
            result: Err(Failure::reconfirm(WORKTREE_CHANGED)),
        }));
        drop(app.handle_project_action(Action::RetryDelete(id)));
        app.project_ui.answer_deletion_check(id, merged.clone());
        drop(app.handle_project_action(Action::ConfirmDelete));
        assert_eq!(
            Some(&app.project_ui.deletions[&id].consent),
            merged.consent(deletes).as_ref()
        );
    }
}

/// An answer about one branch says nothing of another that the worktree is on
/// by the second look, ticked or not.
#[test]
fn a_branch_choice_is_about_that_branch() {
    let landed = |branch: &str, pull_request: Option<u64>| {
        let Answer::Reviewed(review) = Answer::clean() else {
            unreachable!()
        };
        let mut review = Arc::unwrap_or_clone(review);
        review.merged_pull_request = pull_request;
        if let crate::worktree_deletion::Content::Inspected(inspection) = &mut review.content {
            inspection.branch = Some(branch.into());
            inspection.verdict = crate::worktree_content::Verdict::Landed;
        }
        Answer::Reviewed(Arc::new(review))
    };
    for (merged, other) in [(Some(12), None), (None, Some(12))] {
        let (mut app, _directory, project, [first, _]) = two_worktrees();
        list_pull_request_into(
            &mut app,
            "main",
            crate::sidebar::WorktreePullRequestState::Open,
        );
        drop(app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(first.id),
            command: ProjectCommand::Delete,
        }));
        app.project_ui
            .answer_deletion_check(first.id, landed("feature", merged));
        drop(app.handle_project_action(Action::ConfirmDelete));
        let target = app.project_ui.deletions[&first.id].target.clone();
        drop(app.handle_project_action(Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(&target)),
            target,
            result: Err(Failure::reconfirm(WORKTREE_CHANGED)),
        }));
        drop(app.handle_project_action(Action::RetryDelete(first.id)));
        let now = landed("other", other);
        app.project_ui.answer_deletion_check(first.id, now.clone());
        drop(app.handle_project_action(Action::ConfirmDelete));
        assert_eq!(
            Some(&app.project_ui.deletions[&first.id].consent),
            now.consent(other.is_some()).as_ref()
        );
    }
}

/// Several worktrees finish one after another, and each replaces the last
/// one's notice, so the notice keeps naming every snapshot.
#[test]
fn the_notice_keeps_naming_the_snapshots_of_a_groups_earlier_deletions() {
    let repository = PathBuf::from("/repo/.git");
    let primary = SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None);
    let first = SidebarWorktree::from_durable(
        WorktreeId::new(),
        "/repo/.worktrees/first".into(),
        Some("first".into()),
    );
    let (mut app, _directory, project) = deletable_app(&repository, &first, &primary);
    let second = SidebarWorktree::from_durable(
        WorktreeId::new(),
        "/repo/.worktrees/second".into(),
        Some("second".into()),
    );
    app.sidebar_model.projects[0].worktrees.push(second.clone());
    let consent = || Answer::clean().consent(false).unwrap();
    for id in [first.id, second.id] {
        drop(app.delete_selected_worktree(project, id, consent(), Cause::Chosen));
    }
    let review = |untracked| {
        let Answer::Reviewed(review) = Answer::clean() else {
            unreachable!()
        };
        let mut review = Arc::unwrap_or_clone(review);
        if let crate::worktree_deletion::Content::Inspected(inspection) = &mut review.content {
            inspection.untracked = untracked;
            inspection.verdict = crate::worktree_content::Verdict::Unsaved {
                uncommitted: true,
                unreachable: false,
                beyond_snapshot: false,
            };
        }
        review
    };
    let saved = worktree_deletion::Saved::from_review(
        &review(1),
        Some("refs/cagents/snapshots/first".into()),
    );
    let done = Ok(Box::new(Done {
        saved,
        ..Done::default()
    }));
    // A failure after it keeps saying where the work is, as a success does.
    for (id, result) in [
        (first.id, done),
        (second.id, Err(Failure::retry("refused"))),
        (second.id, Ok(Box::default())),
    ] {
        let target = app.project_ui.deletions[&id].target.clone();
        drop(app.handle_project_action(Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(&target)),
            target,
            result,
        }));
        let details = app.status.as_ref().unwrap().details.clone().unwrap();
        assert!(
            details.contains("first: cagents work restore first"),
            "{details}"
        );
    }
}

/// Worktrees deleted together are reported by name in one notice, however
/// many finish one after another.
#[test]
fn worktrees_deleted_together_are_named_in_one_notice() {
    let (mut app, _directory, project, [first, second]) = two_worktrees();
    let delete = |app: &mut Cagents, ids: &[WorktreeId]| {
        for id in ids {
            let consent = Answer::clean().consent(false).unwrap();
            drop(app.delete_selected_worktree(project, *id, consent, Cause::Chosen));
        }
        let mut said = Vec::new();
        for id in ids {
            let target = app.project_ui.deletions[id].target.clone();
            let _ = app.update(Message::ProjectUi(Action::Deleted {
                capture: Box::new(app.capture_worktree_removal(&target)),
                target,
                result: Ok(Box::default()),
            }));
            let mut standing = app
                .notices
                .recent()
                .filter(|entry| entry.notice.key == Some(NoticeKey::WorktreesDeleted));
            said.push(standing.next().unwrap().notice.message.clone());
            assert!(
                standing.next().is_none(),
                "one report takes the other's place"
            );
        }
        said
    };
    assert_eq!(
        delete(&mut app, &[first.id, second.id]),
        [
            "Deleted worktree first; branch kept.",
            "Deleted 2 worktrees: first and second; branches kept."
        ]
    );
    // What was reported before is no part of the next one.
    app.sidebar_model.projects[0].worktrees.push(first.clone());
    assert_eq!(
        delete(&mut app, &[first.id]),
        ["Deleted worktree first; branch kept."]
    );
}

/// What pressing Enter would press: the keyboard is on `held` when an answer
/// arrives and `task` runs in `dialog`.
fn enter_lands_on(
    dialog: Element<'_, Message>,
    held: widget::Id,
    task: Task<Message>,
) -> Option<widget::Id> {
    let focus = iced::widget::operation::focus(held).map(cosmic::Action::App);
    super::super::tests::focused_element(dialog, focus.chain(task))
}

fn answer_check(app: &mut Cagents, worktree: WorktreeId, answer: Answer) -> Task<Message> {
    let check = app.project_ui.deletion_checks.ask(worktree);
    app.handle_project_action(Action::DeletionChecked {
        check,
        worktree,
        answer,
        candidates: None,
    })
}

/// A group's Delete waits with the keyboard, keeps it when nobody would miss
/// anything, and yields it to Cancel once one member's review shows a loss or
/// refuses.
fn enter_keeps_a_group_that_loses_something(
    app: &mut Cagents,
    worktrees: &[SidebarWorktree; 2],
    dialog: impl Fn(&Cagents) -> Element<'_, Message>,
    [cancel, confirm]: [widget::Id; 2],
) {
    let [first, second] = worktrees.each_ref().map(|worktree| worktree.id);
    for (answer, lands) in [
        (Answer::clean(), &confirm),
        (losing_a_nested_repository(), &cancel),
        (Answer::Refused("It is locked.".into()), &cancel),
    ] {
        app.project_ui.deletion_checks.ask(second);
        let task = answer_check(app, first, Answer::clean());
        assert_eq!(
            enter_lands_on(dialog(app), confirm.clone(), task).as_ref(),
            Some(&confirm),
            "one review is still on its way"
        );
        let said = format!("{answer:?}");
        let task = answer_check(app, second, answer);
        assert_eq!(
            enter_lands_on(dialog(app), confirm.clone(), task).as_ref(),
            Some(lands),
            "{said}"
        );
    }
}

/// Gives the only project a list read from GitHub, of one pull request.
fn list_pull_request_into(
    app: &mut Cagents,
    base: &str,
    state: crate::sidebar::WorktreePullRequestState,
) {
    let project = &mut app.sidebar_model.projects[0];
    let mut listed = crate::sidebar::SidebarPullRequest::new(
        project.id,
        13,
        "Part two".into(),
        "https://github.com/example/repo/pull/13".parse().unwrap(),
        "feature-part-two".into(),
        None,
        false,
        crate::sidebar::CheckStatus::Unknown,
    );
    listed.base_ref = base.into();
    listed.state = Some(state);
    project.pull_requests = vec![listed];
}

fn two_worktrees() -> (Cagents, tempfile::TempDir, ProjectId, [SidebarWorktree; 2]) {
    let repository = PathBuf::from("/repo/.git");
    let primary = SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None);
    let [first, second] = ["first", "second"].map(|name| {
        SidebarWorktree::from_durable(
            WorktreeId::new(),
            format!("/repo/.worktrees/{name}").into(),
            Some(name.into()),
        )
    });
    let (mut app, directory, project) = deletable_app(&repository, &first, &primary);
    app.sidebar_model.projects[0].worktrees.push(second.clone());
    (app, directory, project, [first, second])
}

pub(in crate::app) fn losing_a_nested_repository() -> Answer {
    let Answer::Reviewed(review) = Answer::clean() else {
        unreachable!()
    };
    let mut review = Arc::unwrap_or_clone(review);
    if let crate::worktree_deletion::Content::Inspected(inspection) = &mut review.content {
        inspection.nested = vec!["vendor/".into()];
        inspection.verdict = crate::worktree_content::Verdict::Unsaved {
            uncommitted: false,
            unreachable: false,
            beyond_snapshot: true,
        };
    }
    Answer::Reviewed(Arc::new(review))
}

/// An answer no other worktree's could be mistaken for: a review, or what a
/// device from before reviews says of the one named `second`.
fn clean_review_of(worktree: &SidebarWorktree) -> Answer {
    if worktree.path.ends_with("second") {
        return Answer::DeviceRemovable(Some(Box::new(fixture_checkout_identity(
            &worktree.path,
            91,
        ))));
    }
    let Answer::Reviewed(review) = Answer::clean() else {
        unreachable!()
    };
    let mut review = Arc::unwrap_or_clone(review);
    if let crate::worktree_deletion::Content::Inspected(inspection) = &mut review.content {
        inspection.token = Some(worktree.path.display().to_string());
    }
    Answer::Reviewed(Arc::new(review))
}

/// Nothing in a group goes until every member's review can be confirmed, and
/// each then goes on its own review, a retry included.
fn a_group_waits_for_every_review(
    app: &mut Cagents,
    worktrees: &[SidebarWorktree; 2],
    confirm: impl Fn(&mut Cagents),
    check_again: impl Fn(&mut Cagents),
) {
    let [first, second] = worktrees.each_ref().map(|worktree| worktree.id);
    let running = |app: &Cagents| [first, second].map(|id| app.project_ui.is_deleting(id));
    confirm(app);
    assert_eq!(running(app), [false; 2], "no review has arrived");

    app.project_ui.answer_deletion_check(first, Answer::clean());
    for held in [
        Answer::Refused("The service is restarting.".into()),
        losing_a_nested_repository(),
    ] {
        app.project_ui.answer_deletion_check(second, held);
        confirm(app);
        assert_eq!(running(app), [false; 2]);
        assert!(
            app.worktree_deletion_refused([first, second].into_iter()),
            "the dialog offers to check again"
        );
    }
    // The list names what holds the group up.
    assert_eq!(app.group_member_consequences(second).lost.len(), 1);
    check_again(app);
    for worktree in worktrees {
        assert_eq!(app.project_ui.deletion_checks.answer(worktree.id), None);
        app.project_ui
            .answer_deletion_check(worktree.id, clean_review_of(worktree));
    }
    assert!(!app.worktree_deletion_refused([first, second].into_iter()));
}

#[test]
fn selected_worktrees_go_only_on_their_reviews() {
    use crate::sidebar::{SelectionIntent, SelectionRow};
    use sidebar_selection_ui::Action as Group;
    let (mut app, _directory, project, worktrees) = two_worktrees();
    app.sidebar_state
        .set_sidebar_worktrees(crate::settings::SidebarWorktrees::Expanded);
    for worktree in &worktrees {
        app.select_sidebar_rows(
            SelectionRow::Worktree(project, worktree.id),
            SelectionIntent::Toggle,
        );
    }
    drop(app.begin_sidebar_group_delete());
    enter_keeps_a_group_that_loses_something(
        &mut app,
        &worktrees,
        |app| app.sidebar_selection_dialog().unwrap(),
        [
            sidebar_selection_ui::close_focus_id(),
            sidebar_selection_ui::focus_id(),
        ],
    );
    drop(app.begin_sidebar_group_delete());
    let confirm = |app: &mut Cagents| drop(app.update_sidebar_selection(Group::Confirm));
    a_group_waits_for_every_review(&mut app, &worktrees, confirm, |app| {
        drop(app.update_sidebar_selection(Group::CheckAgain));
    });
    confirm(&mut app);
    let consented = |app: &Cagents| {
        for worktree in &worktrees {
            assert_eq!(
                Some(&app.project_ui.deletions[&worktree.id].consent),
                clean_review_of(worktree).consent(false).as_ref()
            );
        }
    };
    consented(&app);
    for worktree in &worktrees {
        let target = app.project_ui.deletions[&worktree.id].target.clone();
        drop(app.handle_project_action(Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(&target)),
            target,
            result: Err(Failure::retry("The connection was lost.")),
        }));
        assert!(!app.project_ui.is_deleting(worktree.id));
        drop(app.handle_project_action(Action::RetryDelete(worktree.id)));
        assert!(app.project_ui.is_deleting(worktree.id));
    }
    consented(&app);
}

fn candidates_in(worktrees: &[SidebarWorktree; 2]) -> [crate::candidates::Candidate; 2] {
    use crate::candidates::{Candidate, CandidateId, State};
    worktrees.each_ref().map(|worktree| Candidate {
        id: CandidateId::new_v4(),
        title: "Fix".into(),
        description: String::new(),
        project: "/repo/.git".into(),
        worktree: worktree.path.clone(),
        branch: "feature".into(),
        base_branch: "refs/heads/main".into(),
        author: None,
        created_ms: 100,
        updated_ms: 100,
        state: State::Discarded,
        channel: None,
        last_viewed_ms: None,
        worktree_gone: false,
        session_ended: false,
    })
}

/// A deletion's check, as the runtime runs it.
type RunningCheck =
    iced::futures::stream::BoxStream<'static, iced::runtime::Action<cosmic::Action<Message>>>;

fn running(check: Task<Message>) -> RunningCheck {
    iced::runtime::task::into_stream(check).expect("a check starts")
}

/// Whether `check`, which has no turn, still runs once it has nothing more
/// to say.
async fn still_runs(check: &mut RunningCheck) -> bool {
    use cosmic::iced::futures::StreamExt;
    loop {
        match tokio::time::timeout(Duration::from_millis(100), check.next()).await {
            Ok(Some(iced::runtime::Action::Output(cosmic::Action::App(Message::ProjectUi(
                Action::DeletionChecked { .. },
            ))))) => panic!("a check without a turn answered"),
            Ok(Some(_)) => {}
            Ok(None) => return false,
            Err(_) => return true,
        }
    }
}

/// A check runs for as long as the question that asked is open. Closing the
/// question ends it, also while it still waits for its turn, and so does
/// asking again.
#[tokio::test]
async fn a_check_ends_with_its_question() {
    use candidates_selection_ui::Action as Dismissal;
    // No check gets a turn, so none ends by itself or asks a daemon.
    let _turns = worktree_deletion::every_review_turn().await;
    let (mut app, _directory, project, worktrees) = two_worktrees();
    let mut first = running(app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(worktrees[0].id),
        command: ProjectCommand::Delete,
    }));
    assert!(still_runs(&mut first).await);
    let mut again = running(app.handle_project_action(Action::CheckDeletionAgain));
    assert!(!still_runs(&mut first).await);
    assert!(still_runs(&mut again).await);
    drop(app.handle_project_action(Action::Dismiss));
    assert!(!still_runs(&mut again).await);

    drop(app.ask_candidates_dismissal(candidates_in(&worktrees).into()));
    let mut dismissal = running(app.update_candidates_selection(Dismissal::DeleteWorktrees(true)));
    assert!(still_runs(&mut dismissal).await);
    drop(app.update_candidates_selection(Dismissal::Dismiss));
    assert!(!still_runs(&mut dismissal).await);
}

#[tokio::test]
async fn a_groups_checks_end_with_its_question() {
    let _turns = worktree_deletion::every_review_turn().await;
    let (mut app, _directory) = sidebar_selection_ui::tests::select_worktrees();
    let mut group = running(app.begin_sidebar_group_delete());
    assert!(still_runs(&mut group).await);
    drop(app.update_sidebar_selection(sidebar_selection_ui::Action::Dismiss));
    assert!(!still_runs(&mut group).await);
}

#[test]
fn dismissed_worktrees_go_only_on_their_reviews() {
    use candidates_selection_ui::Action as Group;
    let (mut app, _directory, _, worktrees) = two_worktrees();
    let candidates = candidates_in(&worktrees);
    let ids = candidates.each_ref().map(|candidate| candidate.id);
    // A project that can't be read has no worktree to delete with them, and
    // so nothing that holds up the dismissal.
    let (mut unreadable, _other_directory, ..) = two_worktrees();
    unreadable.sidebar_model.projects[0].unreachable = Some("No folder found at /repo".into());
    drop(unreadable.ask_candidates_dismissal(candidates.clone().into()));
    drop(unreadable.update_candidates_selection(Group::DeleteWorktrees(true)));
    drop(unreadable.update_candidates_selection(Group::Confirm));
    assert!(unreadable.candidates_selection_ui.dialog.is_none());
    assert!(unreadable.candidates_selection_ui.confirmed.is_empty());
    drop(app.ask_candidates_dismissal(candidates.into()));
    drop(app.update_candidates_selection(Group::DeleteWorktrees(true)));
    enter_keeps_a_group_that_loses_something(
        &mut app,
        &worktrees,
        |app| app.candidates_selection_dialog().unwrap(),
        [
            candidates_selection_ui::close_focus_id(),
            candidates_selection_ui::focus_id(),
        ],
    );
    drop(app.update_candidates_selection(Group::CheckAgain));
    let confirm = |app: &mut Cagents| drop(app.update_candidates_selection(Group::Confirm));
    a_group_waits_for_every_review(&mut app, &worktrees, confirm, |app| {
        drop(app.update_candidates_selection(Group::CheckAgain));
    });
    assert!(app.candidates_selection_ui.confirmed.is_empty());
    confirm(&mut app);
    for (id, worktree) in ids.iter().zip(&worktrees) {
        let ((_, confirmed, _), consent) = &app.candidates_selection_ui.confirmed[id];
        assert_eq!(*confirmed, worktree.id);
        assert_eq!(
            Some(consent),
            clean_review_of(worktree).consent(false).as_ref()
        );
    }
}

/// While a project can't be read, no command, confirmation, retry or wait
/// asks for the deletion of a worktree of its, whose folder may be gone.
#[test]
fn an_unreadable_projects_worktree_is_never_deleted() {
    let gone = |app: &mut Cagents, gone: bool| {
        app.sidebar_model.projects[0].unreachable =
            gone.then(|| "No folder found at /repo".to_owned());
    };
    let said = |app: &mut Cagents| app.status.take().unwrap().message;
    let (mut app, _directory, project, [first, _]) = two_worktrees();
    let delete = || Action::Command {
        project_id: project,
        worktree_id: Some(first.id),
        command: ProjectCommand::Delete,
    };
    let consent = || Answer::clean().consent(false).unwrap();

    // The menu, the Delete key and the palette all send this command.
    gone(&mut app, true);
    assert_eq!(app.handle_project_action(delete()).units(), 0);
    assert!(app.project_ui.dialog.is_none());
    assert!(said(&mut app).contains("couldn't be read"));
    assert_eq!(
        app.delete_selected_worktree(project, first.id, consent(), Cause::Chosen)
            .units(),
        0
    );
    assert!(!app.project_ui.is_deleting(first.id));

    // It goes while the question is open.
    gone(&mut app, false);
    drop(app.handle_project_action(delete()));
    app.project_ui
        .answer_deletion_check(first.id, Answer::clean());
    gone(&mut app, true);
    drop(app.handle_project_action(Action::ConfirmDelete));
    let blocker = app.project_ui.dialog.as_ref().unwrap().blocker.clone();
    assert!(blocker.is_some_and(|blocker| blocker.contains("couldn't be read")));
    assert!(!app.project_ui.is_deleting(first.id));
    drop(app.handle_project_action(Action::Dismiss));

    // It goes while the confirmed deletion waits for a session to start.
    gone(&mut app, false);
    drop(app.delete_selected_worktree(project, first.id, consent(), Cause::Chosen));
    assert!(app.project_ui.is_deleting(first.id));
    let target = app.project_ui.deletions[&first.id].target.clone();
    let capture = Box::new(app.capture_worktree_removal(&target));
    gone(&mut app, true);
    let waited = app.handle_project_action(Action::AwaitSessions(target, capture));
    assert_eq!(waited.units(), 0);
    assert!(!app.project_ui.is_deleting(first.id));

    // Neither kind of retry gets further.
    for reconfirm in [false, true] {
        let failure = app
            .project_ui
            .deletions
            .get_mut(&first.id)
            .unwrap()
            .failure
            .as_mut()
            .unwrap();
        failure.reconfirm = reconfirm;
        app.status = None;
        let retried = app.handle_project_action(Action::RetryDelete(first.id));
        assert_eq!(retried.units(), 0);
        assert!(app.project_ui.dialog.is_none());
        assert!(!app.project_ui.is_deleting(first.id));
        assert!(said(&mut app).contains("couldn't be read"));
    }
}

/// A selection that comes down to one worktree asks about it as if it were
/// alone, and says that the others stay.
#[test]
fn the_question_about_one_worktree_says_what_else_was_selected() {
    use crate::sidebar::{SelectionIntent, SelectionRow};
    use sidebar_selection_ui::tests::{select_a_gone_worktree, select_worktrees};
    let (mut app, _directory) = select_worktrees();
    let project = &app.sidebar_model.projects[0];
    let [main, first] =
        [0, 1].map(|index| SelectionRow::Worktree(project.id, project.worktrees[index].id));
    select_a_gone_worktree(&mut app);
    for row in [first, main] {
        app.select_sidebar_rows(row, SelectionIntent::Toggle);
    }
    drop(app.begin_sidebar_group_delete());
    let notes = |app: &Cagents| -> Vec<String> {
        let dialog = app.project_ui.dialog.as_ref().unwrap();
        dialog.left_out.notes().collect()
    };
    assert_eq!(
        notes(&app),
        [
            "Another selected worktree stays, because its project couldn't be read.",
            "The selected main checkout stays, because it can't be deleted.",
        ]
    );
    drop(app.handle_project_action(Action::Dismiss));

    // Asked about by itself, it says nothing of a selection.
    drop(app.delete_sidebar_row(first));
    assert!(notes(&app).is_empty());
}

/// A worktree that a candidate outside the selection also uses stays, without
/// holding up the rest of the group, and the person reads which one it is.
#[test]
fn a_worktree_another_open_candidate_uses_stays_when_its_group_goes() {
    use crate::candidates::{Candidate, CandidateId, State};
    use candidates_selection_ui::Action as Group;
    let (mut app, _directory, _, worktrees) = two_worktrees();
    let [shared, own] = worktrees.each_ref();
    let candidates = [shared, own].map(|worktree| Candidate {
        id: CandidateId::new_v4(),
        title: "Fix".into(),
        description: String::new(),
        project: "/repo/.git".into(),
        worktree: worktree.path.clone(),
        branch: "feature".into(),
        base_branch: "refs/heads/main".into(),
        author: None,
        created_ms: 100,
        updated_ms: 100,
        state: State::Open,
        channel: None,
        last_viewed_ms: None,
        worktree_gone: false,
        session_ended: false,
    });
    let ids = candidates.each_ref().map(|candidate| candidate.id);
    drop(app.ask_candidates_dismissal(candidates.into()));
    drop(app.update_candidates_selection(Group::DeleteWorktrees(true)));
    let kept = Answer::Kept(crate::candidates::keeping(&["Drop the cache".into()]).unwrap());
    app.project_ui.answer_deletion_check(shared.id, kept);
    app.project_ui
        .answer_deletion_check(own.id, Answer::clean());
    let said = super::super::chat_ui::tests::texts(
        app.candidates_selection_dialog().unwrap(),
        iced::Size::new(1200.0, 800.0),
    );
    // The other candidate may be dismissed while this is open.
    assert!(said.iter().any(|text| text == "Check again"), "{said:?}");

    drop(app.update_candidates_selection(Group::Confirm));
    assert!(app.candidates_selection_ui.dialog.is_none());
    let confirmed = &app.candidates_selection_ui.confirmed;
    assert!(!confirmed.contains_key(&ids[0]) && confirmed.contains_key(&ids[1]));

    drop(app.delete_dismissed_worktrees(
        ids.into(),
        "Dismissed 2 candidates".into(),
        None,
        None,
        false,
    ));
    assert!(!app.project_ui.is_deleting(shared.id) && app.project_ui.is_deleting(own.id));
    let said = &app.status.as_ref().unwrap().message;
    assert!(
        said.contains("Kept 1 worktree. The candidate “Drop the cache” is still open"),
        "{said}"
    );
    // Its deletion, and any retry, looks once more for such a candidate.
    let caused = |app: &Cagents| app.project_ui.deletions[&own.id].cause.clone();
    assert_eq!(caused(&app), Cause::Dismissal(Vec::new()));
    let target = app.project_ui.deletions[&own.id].target.clone();
    let reason = crate::candidates::keeping(&["Late".into()]).unwrap();
    drop(app.handle_project_action(Action::Deleted {
        capture: Box::new(app.capture_worktree_removal(&target)),
        target,
        result: Err(Failure::retry(reason)),
    }));
    drop(app.handle_project_action(Action::RetryDelete(own.id)));
    assert!(app.project_ui.is_deleting(own.id));
    assert_eq!(caused(&app), Cause::Dismissal(Vec::new()));
}

/// The page's own dismissal asks as the worktree's row does, but another open
/// candidate keeps the worktree from it, and not from the person's own choice.
#[test]
fn a_candidate_keeps_its_worktree_from_a_dismissal_and_not_from_its_row() {
    let (mut app, _directory, project, [shared, _]) = two_worktrees();
    let open = ["Drop the cache".to_owned()];
    drop(app.ask_dismissed_worktree_deletion(project, shared.id));
    let kept = Answer::Kept(crate::candidates::keeping(&open).unwrap());
    app.project_ui.answer_deletion_check(shared.id, kept);
    app.project_ui.let_deletion_question_be_read();
    drop(app.handle_project_action(Action::ConfirmDelete));
    assert!(!app.project_ui.is_deleting(shared.id));
    drop(app.handle_project_action(Action::CheckDeletionAgain));
    let dialog = app.project_ui.dialog.as_ref().unwrap();
    assert_eq!(dialog.cause, Cause::Dismissal(Vec::new()));
    drop(app.handle_project_action(Action::Dismiss));

    drop(app.handle_project_action(Action::Command {
        project_id: project,
        worktree_id: Some(shared.id),
        command: ProjectCommand::Delete,
    }));
    let told = crate::candidates::losing_checkout(&open);
    let check = app.project_ui.deletion_checks.ask(shared.id);
    drop(app.handle_project_action(Action::DeletionChecked {
        check,
        worktree: shared.id,
        answer: Answer::clean(),
        candidates: told.clone(),
    }));
    let worktree = (shared.id, shared.path.as_path());
    let telling = worktree_deletion::Telling::Alone {
        branch_offered: false,
    };
    let costs = app.worktree_deletion_costs(&[worktree], telling).unwrap();
    assert_eq!(costs.reviewed.lost, Vec::from_iter(told.clone()));
    let listed = app.group_member_consequences(shared.id);
    assert_eq!(listed.lost, Vec::from_iter(told));
    // It is something to read first, so Enter doesn't delete.
    assert_eq!(app.project_dialog_focus(), delete_cancel_id());

    app.project_ui.let_deletion_question_be_read();
    drop(app.handle_project_action(Action::ConfirmDelete));
    assert!(app.project_ui.is_deleting(shared.id));
    assert_eq!(app.project_ui.deletions[&shared.id].cause, Cause::Chosen);
}

/// Clearing out many worktrees at once leaves those with work that is nowhere
/// else, and neither they nor one still being checked is deleted.
#[test]
fn deleting_many_worktrees_leaves_out_those_with_work_only_they_have() {
    use candidates_selection_ui::Action as Group;
    let (mut app, _directory, _, worktrees) = two_worktrees();
    let [first, second] = worktrees.each_ref().map(|worktree| worktree.id);
    let running = |app: &Cagents| [first, second].map(|id| app.project_ui.is_deleting(id));
    let unlisted = PathBuf::from("/elsewhere/third");
    let asked = (worktrees.iter().map(|worktree| worktree.path.clone()))
        .chain([unlisted])
        .map(|worktree| crate::candidates_ui::Clearable {
            title: "Fix".into(),
            detail: "repo · feature".into(),
            worktree,
        })
        .collect();
    drop(app.ask_candidates_deletion(asked));
    let confirm = |app: &mut Cagents| drop(app.update_candidates_selection(Group::Confirm));
    let review = |change: &dyn Fn(&mut crate::worktree_deletion::Review)| {
        let Answer::Reviewed(review) = Answer::clean() else {
            unreachable!()
        };
        let mut review = Arc::unwrap_or_clone(review);
        change(&mut review);
        Answer::Reviewed(Arc::new(review))
    };
    let pushed = review(&|review| review.unpushed = Some(0));

    app.project_ui.answer_deletion_check(first, pushed.clone());
    confirm(&mut app);
    assert_eq!(running(&app), [false; 2], "the second is still checked");
    assert!(app.candidates_selection_dialog().is_some());

    let unpushed = review(&|review| review.unpushed = Some(2));
    app.project_ui.answer_deletion_check(second, unpushed);
    assert!(app.candidates_selection_dialog().is_some());
    confirm(&mut app);
    assert_eq!(running(&app), [true, false]);
    assert!(app.candidates_selection_ui.dialog.is_none());
    let said = |app: &Cagents| app.status.as_ref().unwrap().message.clone();
    assert_eq!(said(&app), "Deleting 1 worktree…");

    // With nothing that can go, there is nothing to confirm.
    let asked = vec![crate::candidates_ui::Clearable {
        title: "Fix".into(),
        detail: "repo · feature".into(),
        worktree: worktrees[1].path.clone(),
    }];
    drop(app.ask_candidates_deletion(asked));
    app.project_ui
        .answer_deletion_check(second, losing_a_nested_repository());
    confirm(&mut app);
    assert_eq!(running(&app), [true, false]);
    assert!(app.candidates_selection_ui.dialog.is_some());
}

/// A row's menu does with its one worktree what the sidebar does: it asks about
/// deleting it, with what that would lose for the person to weigh.
#[test]
fn a_rows_menu_does_with_its_worktree_what_the_sidebar_does() {
    use cosmic::iced::futures::{FutureExt, StreamExt};
    let (mut app, _directory, _, worktrees) = two_worktrees();
    let project = app.sidebar_model.projects[0].repository.clone();
    let mut ask = |path: &Path| {
        drop(app.work_effect(crate::work_ui::Effect::OnWorktree {
            project: project.clone(),
            path: path.to_owned(),
            command: crate::sidebar::ProjectCommand::Delete,
        }));
        (app.project_ui.dialog.take()).map(|dialog| (dialog.target.worktree, dialog.cause))
    };
    assert_eq!(
        ask(&worktrees[1].path),
        Some((Some(worktrees[1].id), Cause::Chosen))
    );
    assert_eq!(ask(Path::new("/elsewhere/third")), None);
    let said = &app.status.as_ref().expect("a notice").message;
    assert_eq!(said, "This window doesn't list /elsewhere/third.");
    let path = worktrees[1].path.clone();
    let copying = app.work_effect(crate::work_ui::Effect::OnWorktree {
        project,
        path: path.clone(),
        command: crate::sidebar::ProjectCommand::CopyPath,
    });
    let mut effects = iced::runtime::task::into_stream(copying).expect("something is copied");
    let mut copied = None;
    while copied.is_none()
        && let Some(Some(effect)) = effects.next().now_or_never()
    {
        copied = crate::app::chat_ui::tests::clipboard_text(effect);
    }
    assert_eq!(copied, Some(path.display().to_string()));
}

/// One review that doesn't come keeps only its own worktree, once the person
/// goes on without it.
#[test]
fn a_review_that_does_not_come_keeps_only_its_own_worktree() {
    use candidates_selection_ui::Action as Group;
    let (mut app, _directory, _, worktrees) = two_worktrees();
    let [first, second] = worktrees.each_ref().map(|worktree| worktree.id);
    drop(app.ask_candidates_deletion(clearable(&worktrees)));
    app.project_ui.answer_deletion_check(first, pushed());
    drop(app.update_candidates_selection(Group::Confirm));
    assert!(!app.project_ui.is_deleting(first));
    drop(app.update_candidates_selection(Group::StopChecking));
    assert!(app.candidates_selection_dialog().is_some());
    drop(app.update_candidates_selection(Group::Confirm));
    assert!(app.project_ui.is_deleting(first));
    assert!(!app.project_ui.is_deleting(second));
}

/// What became of many deleted together is told once, when the last is done.
#[test]
fn worktrees_deleted_together_are_reported_once() {
    use candidates_selection_ui::Action as Group;
    let (mut app, _directory, _, worktrees) = two_worktrees();
    let ids = worktrees.each_ref().map(|worktree| worktree.id);
    drop(app.ask_candidates_deletion(clearable(&worktrees)));
    for id in ids {
        app.project_ui.answer_deletion_check(id, pushed());
    }
    drop(app.update_candidates_selection(Group::Confirm));
    let said = |app: &Cagents| app.status.as_ref().unwrap().message.clone();
    assert_eq!(said(&app), "Deleting 2 worktrees…");
    let targets = ids.map(|id| app.project_ui.deletions[&id].target.clone());
    let mut finish = |target: &Target, result| {
        drop(app.handle_project_action(Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(target)),
            target: target.clone(),
            result,
        }));
        said(&app)
    };
    let [first, second] = &targets;
    let failed = Err(Failure::retry("Git is busy."));
    assert_eq!(finish(first, failed), "Deleting 2 worktrees…");
    assert_eq!(
        finish(second, Ok(Box::default())),
        "Deleted 1 worktree. Kept 1 worktree. first: Git is busy."
    );
    assert!(app.project_ui.deletions[&ids[0]].failure.is_some());
}

/// The report keeps every offscreen reason, including those on hidden rows.
#[test]
fn a_report_on_several_kept_worktrees_says_where_the_other_reasons_are() {
    use candidates_selection_ui::Action as Group;
    let (mut app, _directory, _, worktrees) = two_worktrees();
    let ids = worktrees.each_ref().map(|worktree| worktree.id);
    drop(app.ask_candidates_deletion(clearable(&worktrees)));
    for id in ids {
        app.project_ui.answer_deletion_check(id, pushed());
    }
    drop(app.update_candidates_selection(Group::Confirm));
    for target in ids.map(|id| app.project_ui.deletions[&id].target.clone()) {
        drop(app.handle_project_action(Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(&target)),
            target,
            result: Err(Failure::retry("Git is busy")),
        }));
    }
    let said = &app.status.as_ref().unwrap().message;
    assert!(
        said.starts_with("Kept 2 worktrees. first: Git is busy"),
        "{said}"
    );
    assert_eq!(
        app.status.as_ref().unwrap().details.as_deref(),
        Some("second: Git is busy")
    );
    assert!(
        ids.iter()
            .all(|id| app.project_ui.deletions[id].failure.is_some())
    );
}

/// A row can still show why an earlier attempt failed. What kept its worktree
/// this time is then in the report's details.
#[test]
fn a_report_does_not_send_anyone_to_a_row_that_says_something_else() {
    let (mut app, _directory, project, worktrees) = two_worktrees();
    for worktree in &worktrees {
        let target = app.project_target(project, Some(worktree.id)).unwrap();
        let consent = Answer::clean().consent(false).unwrap();
        drop(app.register_worktree_deletion(&target, consent, Cause::Chosen));
        app.project_ui
            .deletions
            .get_mut(&worktree.id)
            .unwrap()
            .failure = Some(Failure::retry("An earlier reason."));
    }
    app.sidebar_model.projects[0].unreachable = Some("No folder found at /repo".into());
    let confirmed = worktrees
        .iter()
        .map(|worktree| {
            (
                (project, worktree.id, worktree.path.clone()),
                Answer::clean().consent(false).unwrap(),
            )
        })
        .collect();
    drop(app.delete_worktrees_together(confirmed));
    let told = app.status.as_ref().unwrap();
    assert!(told.message.starts_with("Kept 2 worktrees. first: "));
    assert!(!told.message.contains("row"), "{}", told.message);
    assert!(told.details.as_ref().unwrap().starts_with("second: "));
}

/// An open candidate keeps the worktree it was filed from when many are
/// deleted, and the daemon is told to look again as it deletes the others.
#[test]
fn an_open_candidate_keeps_its_worktree_from_a_deletion_of_many() {
    use candidates_selection_ui::Action as Group;
    let (mut app, _directory, _, worktrees) = two_worktrees();
    let [first, second] = worktrees.each_ref().map(|worktree| worktree.id);
    drop(app.ask_candidates_deletion(clearable(&worktrees)));
    app.project_ui.answer_deletion_check(first, pushed());
    let kept = crate::candidates::keeping(&["Drop the cache".to_owned()]).unwrap();
    app.project_ui
        .answer_deletion_check(second, Answer::Kept(kept));
    drop(app.update_candidates_selection(Group::Confirm));
    assert!(app.project_ui.is_deleting(first));
    assert!(!app.project_ui.is_deleting(second));
    let cause = &app.project_ui.deletions[&first].cause;
    assert_eq!(*cause, Cause::Dismissal(Vec::new()));
}

/// What only one of many deleted together has to tell is still told beside the
/// report on all of them, also when it is the last.
#[test]
fn a_report_on_many_keeps_what_was_told_of_the_last() {
    use candidates_selection_ui::Action as Group;
    use worktree_deletion::{BranchOutcome, Done};
    let (mut app, _directory, _, worktrees) = two_worktrees();
    let ids = worktrees.each_ref().map(|worktree| worktree.id);
    drop(app.ask_candidates_deletion(clearable(&worktrees)));
    for id in ids {
        app.project_ui.answer_deletion_check(id, pushed());
    }
    drop(app.update_candidates_selection(Group::Confirm));
    // Each update hands what it said to the log.
    app.status = None;
    let targets = ids.map(|id| app.project_ui.deletions[&id].target.clone());
    let outcomes = [
        BranchOutcome::Unstated,
        BranchOutcome::DeletionFailed("it moved".into()),
    ];
    for (target, branch) in targets.into_iter().zip(outcomes) {
        assert!(app.status.is_none(), "{:?}", app.status);
        let done = Done {
            branch,
            ..Done::default()
        };
        drop(app.handle_project_action(Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(&target)),
            target,
            result: Ok(Box::new(done)),
        }));
    }
    assert_eq!(app.status.as_ref().unwrap().message, "Deleted 2 worktrees");
    let logged: Vec<_> = (app.notices.recent())
        .map(|entry| entry.notice.message.as_str())
        .collect();
    assert!(
        logged.iter().any(|told| told.contains("it moved")),
        "{logged:?}"
    );
}

/// A worktree kept while its project closes is not told as deleted, though its
/// row has gone with the project.
#[test]
fn a_worktree_kept_as_its_project_closes_is_not_told_as_deleted() {
    use candidates_selection_ui::Action as Group;
    let (mut app, _directory, _, worktrees) = two_worktrees();
    // Two rows of one checkout are one deletion.
    let twice = [clearable(&worktrees), clearable(&worktrees[..1])].concat();
    drop(app.ask_candidates_deletion(twice));
    let ids = worktrees.each_ref().map(|worktree| worktree.id);
    for id in ids {
        app.project_ui.answer_deletion_check(id, pushed());
    }
    drop(app.update_candidates_selection(Group::Confirm));
    let said = |app: &Cagents| app.status.as_ref().unwrap().message.clone();
    assert_eq!(said(&app), "Deleting 2 worktrees…");
    let targets = ids.map(|id| app.project_ui.deletions[&id].target.clone());
    app.sidebar_model.projects.clear();
    for target in targets {
        drop(app.handle_project_action(Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(&target)),
            target,
            result: Err(Failure::retry("Git is busy.")),
        }));
    }
    let said = said(&app);
    assert!(
        said.starts_with("Kept 2 worktrees. first: Git is busy."),
        "{said}"
    );
    assert!(!said.contains("row"), "{said}");
}

/// Worktrees of a project that can't be read stay, also when it stops being
/// readable while the question is open.
#[test]
fn worktrees_of_an_unreadable_project_stay_when_deleted_together() {
    use candidates_selection_ui::Action as Group;
    let (mut app, _directory, _, worktrees) = two_worktrees();
    drop(app.ask_candidates_deletion(clearable(&worktrees)));
    for worktree in &worktrees {
        app.project_ui.answer_deletion_check(worktree.id, pushed());
    }
    app.sidebar_model.projects[0].unreachable = Some("No folder found at /repo".into());
    let said = super::super::chat_ui::tests::texts(
        app.candidates_selection_dialog().unwrap(),
        iced::Size::new(1200.0, 800.0),
    );
    assert!(
        said.iter().any(|text| text.contains("couldn't be read")),
        "{said:?}"
    );
    drop(app.update_candidates_selection(Group::Confirm));
    assert!(app.project_ui.deletions.is_empty());

    // It can be read again, and they go.
    app.sidebar_model.projects[0].unreachable = None;
    drop(app.update_candidates_selection(Group::Confirm));
    assert!((worktrees.iter()).all(|worktree| app.project_ui.is_deleting(worktree.id)));
}

/// These worktrees, as the person selects them in Candidates.
fn clearable(worktrees: &[SidebarWorktree]) -> Vec<crate::candidates_ui::Clearable> {
    worktrees
        .iter()
        .map(|worktree| crate::candidates_ui::Clearable {
            title: "Fix".into(),
            detail: "repo · feature".into(),
            worktree: worktree.path.clone(),
        })
        .collect()
}

/// The review of a worktree that holds nothing only it has.
fn pushed() -> Answer {
    let Answer::Reviewed(review) = Answer::clean() else {
        unreachable!()
    };
    let mut review = Arc::unwrap_or_clone(review);
    review.unpushed = Some(0);
    Answer::Reviewed(Arc::new(review))
}

/// [`pushed`], with one session of `kind` at rest in it.
pub(in crate::app) fn hosting(kind: crate::worktree_deletion::SessionKind) -> Answer {
    let Answer::Reviewed(review) = pushed() else {
        unreachable!()
    };
    let mut review = Arc::unwrap_or_clone(review);
    review.sessions = vec![crate::worktree_deletion::Session {
        id: crate::model::TerminalId::new(),
        kind,
        working: false,
    }];
    Answer::Reviewed(Arc::new(review))
}

/// The daemon can fail after it saved work and dropped Git's record, when the
/// row's own reason would otherwise be all the person reads.
#[test]
fn a_blocker_never_hides_where_a_failed_deletion_saved_work() {
    let (mut app, _directory, _, [first, _]) = two_worktrees();
    let project = app.sidebar_model.projects[0].id;
    drop(app.delete_selected_worktree(
        project,
        first.id,
        Answer::clean().consent(false).unwrap(),
        Cause::Chosen,
    ));
    let target = app.project_ui.deletions[&first.id].target.clone();
    let capture = Box::new(app.capture_worktree_removal(&target));
    app.sidebar_model.projects[0]
        .worktrees
        .retain(|worktree| worktree.id != first.id);
    drop(app.handle_project_action(Action::Deleted {
        capture,
        target,
        result: Err(Failure::retry(
            "Its unsaved work is saved in refs/cagents/snapshots/first.",
        )),
    }));
    let said = &app.status.as_ref().unwrap().message;
    assert!(
        said.contains("saved in refs/cagents/snapshots/first. The worktree changed."),
        "{said}"
    );
}

/// The Delete key on the main checkout answers at once, rather than with a
/// confirmation that can't be confirmed, and only that checkout is refused.
#[test]
fn only_the_main_checkout_cannot_be_deleted() {
    use crate::sidebar::SelectionRow;
    // A repository whose Git directory is kept apart, inside a linked
    // worktree's folder.
    for (repository, main, linked) in [
        ("/repo/.git", "/repo", "/repo/.worktrees/feature"),
        ("/store/git", "/store/git", "/store"),
    ] {
        let [main, linked] = [main, linked]
            .map(|path| SidebarWorktree::from_durable(WorktreeId::new(), path.into(), None));
        let (mut app, _directory, project) = deletable_app(Path::new(repository), &linked, &main);
        drop(app.delete_sidebar_row(SelectionRow::Worktree(project, main.id)));
        assert!(app.project_ui.dialog.is_none(), "{repository}");
        assert!(app.status.take().is_some(), "{repository}");
        assert!(
            app.selected_worktree_deletion_blocker(project, main.id)
                .is_some()
        );
        drop(app.delete_sidebar_row(SelectionRow::Worktree(project, linked.id)));
        assert_eq!(app.project_ui.dialog.as_ref().unwrap().blocker, None);
    }
}

#[test]
fn a_deletion_says_which_agents_it_stops() {
    use crate::worktree_deletion::{Session, SessionKind};
    let (app, _directory, _, [first, _]) = two_worktrees();
    let Answer::Reviewed(review) = Answer::clean() else {
        unreachable!()
    };
    let mut review = Arc::unwrap_or_clone(review);
    review.sessions = [true, false]
        .map(|working| Session {
            id: crate::model::TerminalId::new(),
            kind: SessionKind::Chat,
            working,
        })
        .into();
    let stopped = Some("1 agent is still working and will be stopped.".to_owned());
    let chats = app.deletion_sessions(&[&first.path], &[&review]);
    assert_eq!((chats.closed, &chats.stopped), (None, &stopped));

    // A terminal's program stops, too.
    review.sessions.push(Session {
        id: crate::model::TerminalId::new(),
        kind: SessionKind::Terminal,
        working: false,
    });
    let sessions = app.deletion_sessions(&[&first.path], &[&review]);
    let closed = Some("This closes 1 terminal and 2 chats.".to_owned());
    assert_eq!((sessions.closed, sessions.stopped), (closed, stopped));
}

#[test]
fn close_project_panes_closes_onstrip_and_offstrip_panes_without_removing_project() {
    use crate::model::{CardState, Existence, RepositoryView};

    let (mut app, _directory, project, [first, second]) = two_worktrees();
    let repository = app.sidebar_model.projects[0].repository.clone();
    app.sidebar_model.projects[0].unreachable = Some("/repo isn't there.".into());

    let mounted = CardId::new();
    let offstrip = CardId::new();
    let make_repo_card = |id: CardId, worktree: PathBuf| CardState {
        id,
        generation: 0,
        title: "Editor".into(),
        width_fraction: 0.5,
        existence: Existence::Open,
        kind: CardKind::Repository(RepositoryView {
            project,
            repository: repository.clone(),
            worktree,
            selected_file: None,
            reveal: None,
        }),
    };
    Arc::make_mut(&mut app.durable)
        .cards
        .push(make_repo_card(mounted, first.path.clone()));
    Arc::make_mut(&mut app.durable)
        .cards
        .push(make_repo_card(offstrip, second.path.clone()));
    let index = app.workspace.order().count();
    let _ = app.workspace.add_card(
        WorkspaceCard::new(mounted, "Editor", CardWidth::Fraction(0.5)).unwrap(),
        index,
        false,
    );
    assert_eq!(app.project_open_panes(project).len(), 2);

    drop(
        app.update(Message::Sidebar(SidebarAction::CloseProjectPanes {
            project_id: project,
        })),
    );
    // The mounted pane reserves a strip handoff before committing; committing
    // it also drains the queued off-strip pane.
    drop(app.update(Message::CommitClose(mounted)));
    assert!(
        app.project_open_panes(project).is_empty(),
        "both mounted and off-strip panes close"
    );
    let reopenable: HashSet<CardId> = app
        .recently_closed
        .iter()
        .map(|(card, _)| card.id)
        .collect();
    assert_eq!(
        reopenable,
        HashSet::from([mounted, offstrip]),
        "Reopen closed pane brings back either"
    );
    assert!(
        app.sidebar_model.project(project).is_some(),
        "Close panes keeps the missing project row in the sidebar"
    );
}

/// A missing project's panes are found by its folder when its checkouts were
/// never listed, and another project's inside that folder are left alone.
#[test]
fn a_missing_projects_panes_are_found_without_its_checkouts() {
    let (mut app, _directory, project, _) = two_worktrees();
    let ours = CardId::new();
    let nested = CardId::new();
    let elsewhere = CardId::new();
    let root = app.sidebar_model.projects[0]
        .primary_worktree()
        .to_path_buf();
    let mut inner = app.sidebar_model.projects[0].clone();
    inner.id = ProjectId::new();
    inner.repository = root.join("vendor/inner");
    inner.kind = ProjectKind::Folder;
    inner.primary = None;
    inner.worktrees.clear();
    inner.panes.clear();
    inner.channels.clear();
    app.sidebar_model.projects[0].worktrees.clear();
    app.sidebar_model.projects.push(inner.clone());
    for (card, directory) in [
        (ours, root.join("src")),
        (nested, inner.repository.join("src")),
        (elsewhere, PathBuf::from("/elsewhere/repo")),
    ] {
        let mut state = crate::app::tests::terminal_card_state();
        state.id = card;
        let CardKind::Terminal(session) = &mut state.kind else {
            unreachable!("a terminal's card")
        };
        session.launch.working_directory = directory;
        Arc::make_mut(&mut app.durable).cards.push(state);
    }
    assert_eq!(app.project_open_panes(project), [ours]);
    assert_eq!(app.project_open_panes(inner.id), [nested]);
}

#[test]
fn close_project_panes_prompts_for_dirty_editors_and_leaves_panes_open_on_cancel() {
    use crate::model::{CardState, Existence, RepositoryView};
    use crate::repository_widget::RepositoryRuntime;

    let (mut app, _directory, project, [first, _]) = two_worktrees();
    let repository = app.sidebar_model.projects[0].repository.clone();
    app.sidebar_model.projects[0].unreachable = Some("/repo isn't there.".into());

    let dirty_card = CardId::new();
    Arc::make_mut(&mut app.durable).cards.push(CardState {
        id: dirty_card,
        generation: 0,
        title: "notes.txt".into(),
        width_fraction: 0.5,
        existence: Existence::Open,
        kind: CardKind::Repository(RepositoryView {
            project,
            repository,
            worktree: first.path,
            selected_file: None,
            reveal: None,
        }),
    });
    app.cards.insert(
        dirty_card,
        CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(dirty_card))),
    );
    let index = app.workspace.order().count();
    let _ = app.workspace.add_card(
        WorkspaceCard::new(dirty_card, "notes.txt", CardWidth::Fraction(0.5)).unwrap(),
        index,
        false,
    );

    drop(
        app.update(Message::Sidebar(SidebarAction::CloseProjectPanes {
            project_id: project,
        })),
    );
    let prompt = app
        .dialogs
        .dirty_repository_close
        .as_ref()
        .expect("dirty editor asks before closing project panes");
    assert_eq!(prompt.card, dirty_card);
    assert_eq!(prompt.intent, DirtyCloseIntent::ProjectPanes(project));
    assert_eq!(app.project_open_panes(project), vec![dirty_card]);

    drop(app.update(Message::CancelRepositoryClose));
    assert!(app.dialogs.dirty_repository_close.is_none());
    assert_eq!(app.project_open_panes(project), vec![dirty_card]);
    assert!(app.sidebar_model.project(project).is_some());
}

#[test]
fn deleting_a_worktree_retires_clean_diff_and_file_panes_but_keeps_unsaved_editors() {
    use crate::workspace_model::{
        ChannelIncarnation, ModelChannel, ModelEdit, WorkspaceModel,
        views::{Scope, View},
    };
    removal_callback_test(|| {
        let (mut app, _root, target) = removal_lsp_app();
        let (publish, queued) = super::super::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = publish;

        let diff_card = CardId::new();
        let mut diff_runtime = repository_widget::RepositoryRuntime::shown_diff_fixture(diff_card);
        let diff_selected = diff_runtime.selected_path().unwrap().to_owned();
        let diff_view = RepositoryView {
            project: target.project,
            repository: target.repository.clone(),
            worktree: target.path.clone(),
            selected_file: Some(diff_selected),
            reveal: None,
        };
        diff_runtime.descriptor = diff_view.clone();
        assert!(diff_runtime.shows_diff() && !diff_runtime.blocks_navigation());
        app.cards
            .insert(diff_card, CardRuntime::Repository(Box::new(diff_runtime)));
        let generation = app.durable.generation;
        Arc::make_mut(&mut app.durable).cards.push(CardState {
            id: diff_card,
            generation,
            title: "Diff".into(),
            width_fraction: 0.7,
            existence: Existence::Open,
            kind: CardKind::Repository(diff_view),
        });

        let (clean_file, clean_doc) = removal_editor(&mut app, &target, false);
        let dirty_card = removal_pane(&mut app, &target, true, "dirty.rs");
        let clean_channel = ChannelId::new();
        let dirty_channel = ChannelId::new();
        let registry = uuid::Uuid::new_v4();
        {
            let durable = Arc::make_mut(&mut app.durable);
            durable.card_scopes.remove(&clean_file);
            durable.card_scopes.remove(&dirty_card);
            durable.channels.push(crate::model::ProjectChannel {
                title_source: crate::model::ChannelTitleSource::Manual,
                id: clean_channel,
                project_id: target.project,
                title: "feature".into(),
                ordinal: 1,
                shared: true,
                cards: vec![diff_card, clean_file],
                focused: Some(diff_card),
                checkout: Some(target.path.clone()),
            });
            durable.channels.push(crate::model::ProjectChannel {
                title_source: crate::model::ChannelTitleSource::Manual,
                id: dirty_channel,
                project_id: target.project,
                title: "feature-dirty".into(),
                ordinal: 2,
                shared: true,
                cards: vec![dirty_card],
                focused: Some(dirty_card),
                checkout: Some(target.path.clone()),
            });
        }
        app.workspace_model = WorkspaceModel {
            identity: registry,
            channels: vec![
                ModelChannel {
                    id: clean_channel,
                    repository: target.repository.clone(),
                    title: "feature".into(),
                    title_source: crate::model::ChannelTitleSource::Manual,
                    ordinal: 1,
                    checkout: Some(target.path.clone()),
                    internal: false,
                    agent_title: None,
                },
                ModelChannel {
                    id: dirty_channel,
                    repository: target.repository.clone(),
                    title: "feature-dirty".into(),
                    title_source: crate::model::ChannelTitleSource::Manual,
                    ordinal: 2,
                    checkout: Some(target.path.clone()),
                    internal: false,
                    agent_title: None,
                },
            ],
            views: vec![
                View::empty(Scope::Channel(clean_channel)),
                View::empty(Scope::Channel(dirty_channel)),
            ],
            ..Default::default()
        }
        .into();

        let capture = app.capture_worktree_removal(&target);
        // Mirror `run_worktree_deletion`, which closes the worktree's language
        // servers before Git removes the directory.
        let closed = app
            .lsp_ui
            .manager
            .remove_captured_worktree(capture.lsp.clone());
        app.clear_removed_lsp_documents(&closed);
        assert_eq!(app.lsp_ui.manager.status(clean_doc), LspStatus::Disabled);
        assert_eq!(app.lsp_document(clean_file), None);

        drop(app.handle_project_action(Action::Deleted {
            target,
            capture: Box::new(capture),
            result: Ok(Box::default()),
        }));
        assert!(
            !app.card_state(diff_card).unwrap().existence.is_open(),
            "clean diff pane must be retired on worktree deletion"
        );
        assert!(!app.cards.contains_key(&diff_card));
        assert!(
            !app.card_state(clean_file).unwrap().existence.is_open(),
            "clean file pane must be retired even after pre-closing its LSP document"
        );
        assert!(!app.cards.contains_key(&clean_file));
        assert!(
            app.card_state(dirty_card).unwrap().existence.is_open(),
            "dirty editor must remain open for recovery"
        );
        assert!(app.cards.contains_key(&dirty_card));

        app.retire_settled_empty_channels();
        let retired: Vec<_> = std::iter::from_fn(|| queued.try_recv().ok())
            .filter_map(|edit| match edit {
                ModelEdit::RetireEmptyChannel { home, .. } => Some(home),
                _ => None,
            })
            .collect();
        assert_eq!(
            retired,
            vec![ChannelIncarnation {
                registry,
                channel: clean_channel,
                creation_ordinal: 1,
            }]
        );
    });
}

/// The daemon closes what ran in a deleted worktree, but leaves the panes in
/// the shared views. Unless this window takes them out, every other window
/// keeps them, and their channel never retires.
#[test]
fn deleting_a_worktree_takes_its_panes_out_of_the_other_windows() {
    use super::super::{
        terminal_launch::fresh_terminal_session,
        terminal_release::ReleaseOutcome,
        workspace_model_sync::{TestModelRequests, test_model_channel},
    };
    use crate::workspace_model::{
        ModelChannel, ModelEdit, ModelProject, WorkspaceModel,
        views::{Change, Pane, Scope, TerminalRemovalBasis, View},
    };
    fn removals(queued: &TestModelRequests) -> Vec<(Scope, CardId, Option<TerminalRemovalBasis>)> {
        std::iter::from_fn(|| queued.try_recv().ok())
            .filter_map(|edit| match edit {
                ModelEdit::ChangeView {
                    scope,
                    change:
                        Change::RemoveSource {
                            before, terminal, ..
                        },
                    ..
                } => Some((scope, before.id, terminal)),
                _ => None,
            })
            .collect()
    }
    removal_callback_test(|| {
        let (mut app, _root, target) = removal_lsp_app();
        let (publish, queued) = test_model_channel();
        app.workspace_model_tx = publish;
        let file = removal_pane(&mut app, &target, false, "main.rs");
        let shell = CardId::new();
        let session = fresh_terminal_session(LaunchRecipe::shell(target.path.clone()).unwrap());
        let terminal = session.id;
        let channel = ChannelId::new();
        {
            let durable = Arc::make_mut(&mut app.durable);
            durable.cards.push(CardState {
                id: shell,
                generation: durable.generation,
                title: "Shell".into(),
                width_fraction: 0.7,
                existence: Existence::Open,
                kind: CardKind::Terminal(session),
            });
            durable.card_scopes.insert(shell, target.path.clone());
            durable.channels.push(crate::model::ProjectChannel {
                title_source: crate::model::ChannelTitleSource::Manual,
                id: channel,
                project_id: target.project,
                title: "feature".into(),
                ordinal: 1,
                shared: true,
                cards: vec![file, shell],
                focused: Some(file),
                checkout: Some(target.path.clone()),
            });
        }
        let scope = Scope::Channel(channel);
        let panes: Vec<_> = [file, shell]
            .into_iter()
            .map(|card| {
                Pane::from_card(app.card_state(card).unwrap(), Some(target.path.clone())).unwrap()
            })
            .collect();
        app.workspace_model = WorkspaceModel {
            identity: uuid::Uuid::new_v4(),
            projects: vec![ModelProject {
                repository: target.repository.clone(),
                name: "repo".into(),
                kind: Default::default(),
                ordinal: 1,
            }],
            channels: vec![ModelChannel {
                id: channel,
                repository: target.repository.clone(),
                title: "feature".into(),
                title_source: crate::model::ChannelTitleSource::Manual,
                ordinal: 1,
                checkout: Some(target.path.clone()),
                internal: false,
                agent_title: None,
            }],
            views: vec![View {
                panes: panes.clone(),
                ..View::empty(scope.clone())
            }],
            ..Default::default()
        }
        .into();
        app.shared_views.initialize(scope.clone(), panes);

        let capture = app.capture_worktree_removal(&target);
        drop(app.handle_project_action(Action::Deleted {
            target,
            capture: Box::new(capture),
            result: Ok(Box::default()),
        }));
        for card in [file, shell] {
            assert!(!app.card_state(card).unwrap().existence.is_open());
        }
        // The terminal's pane waits for the daemon's word that it is gone.
        assert_eq!(removals(&queued), vec![(scope.clone(), file, None)]);
        let receipt = app
            .durable
            .releasing_terminals
            .iter()
            .find(|release| release.card == shell)
            .expect("its receipt is asked for")
            .authority
            .as_ref()
            .unwrap()
            .receipt(TerminalRemovalBasis::Absent {
                owner: crate::model::HostSessionProof {
                    host_session_id: "fixture-host".into(),
                    boot_id: "fixture-boot".into(),
                    host_incarnation: "fixture-incarnation".into(),
                },
                latest_worker: None,
                history_epoch: 0,
            });
        drop(app.terminal_released(
            shell,
            terminal,
            ReleaseOutcome::Released(Some(receipt.clone())),
        ));
        assert_eq!(removals(&queued), vec![(scope, shell, Some(receipt.basis))]);

        // With both gone from its view, the channel goes too.
        app.workspace_model.views[0].panes.clear();
        app.retire_settled_empty_channels();
        assert!(
            std::iter::from_fn(|| queued.try_recv().ok()).any(|edit| matches!(
                edit,
                ModelEdit::RetireEmptyChannel { home, .. } if home.channel == channel
            ))
        );
    });
}

/// The window that deleted the worktree can't know of edits in this one, and
/// retires the channel once its view is empty. The editor goes where it can
/// still be found: the deleted worktree has no row to show it from.
#[test]
fn unsaved_edits_stay_in_reach_once_a_deleted_worktrees_channel_goes_too() {
    use super::super::channel_ui::Removal;
    removal_callback_test(|| {
        for shown in [true, false] {
            let (mut app, _root, target) = removal_lsp_app();
            let editor = removal_pane(&mut app, &target, true, "main.rs");
            let channel = ChannelId::new();
            let durable = Arc::make_mut(&mut app.durable);
            durable.channels.push(crate::model::ProjectChannel {
                title_source: crate::model::ChannelTitleSource::Manual,
                id: channel,
                project_id: target.project,
                title: "feature".into(),
                ordinal: 1,
                shared: true,
                cards: vec![editor],
                focused: Some(editor),
                checkout: Some(target.path.clone()),
            });
            durable.active_channel = shown.then_some(channel);
            // As its view's removal of the pane left it.
            app.retain_local_pane(editor);
            std::fs::remove_dir(&target.path).unwrap();

            drop(app.retire_registry_removed_channel(channel, Removal::Unused));
            assert!(app.durable.channels.iter().all(|row| row.id != channel));
            assert!(app.editor_holds_unsaved_work(editor), "shown: {shown}");
            assert_eq!(
                app.durable.card_scopes.get(&editor),
                Some(&target.repository),
                "shown: {shown}"
            );
            assert!(app.legacy_strip_holds_panes(&target.repository));
            if shown {
                assert!(app.workspace.order().any(|id| id == editor));
            }
        }
    });
}

#[test]
fn deleting_a_worktree_retires_empty_and_unused_default_chat_worktree_channels() {
    use crate::workspace_model::{
        ChannelIncarnation, ModelChannel, ModelEdit, WorkspaceModel,
        views::{Scope, View},
    };

    let repository = PathBuf::from("/repo/.git");
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), Some("main".into()));
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        "/repo/.worktrees/feature".into(),
        Some("feature".into()),
    );
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    app.settings.default_channel_pane = settings::DefaultPane::NativeChat;
    let (publish, queued) = super::super::workspace_model_sync::test_model_channel();
    app.workspace_model_tx = publish;

    let main_channel = ChannelId::new();
    let unused_chat_channel = ChannelId::new();
    let empty_worktree_channel = ChannelId::new();
    let registry = uuid::Uuid::new_v4();
    {
        let durable = Arc::make_mut(&mut app.durable);
        durable.channels.extend([
            crate::model::ProjectChannel {
                title_source: crate::model::ChannelTitleSource::Manual,
                id: main_channel,
                project_id: project,
                title: "Main".into(),
                ordinal: 1,
                shared: true,
                cards: Vec::new(),
                focused: None,
                checkout: None,
            },
            crate::model::ProjectChannel {
                title_source: crate::model::ChannelTitleSource::Manual,
                id: unused_chat_channel,
                project_id: project,
                title: "feature".into(),
                ordinal: 2,
                shared: true,
                cards: Vec::new(),
                focused: None,
                checkout: Some(linked.path.clone()),
            },
            crate::model::ProjectChannel {
                title_source: crate::model::ChannelTitleSource::Manual,
                id: empty_worktree_channel,
                project_id: project,
                title: "feature-empty".into(),
                ordinal: 3,
                shared: true,
                cards: Vec::new(),
                focused: None,
                checkout: Some(linked.path.clone()),
            },
        ]);
    }
    app.workspace_model = WorkspaceModel {
        identity: registry,
        channels: vec![
            ModelChannel {
                id: main_channel,
                repository: repository.clone(),
                title: "Main".into(),
                title_source: crate::model::ChannelTitleSource::Manual,
                ordinal: 1,
                checkout: None,
                internal: false,
                agent_title: None,
            },
            ModelChannel {
                id: unused_chat_channel,
                repository: repository.clone(),
                title: "feature".into(),
                title_source: crate::model::ChannelTitleSource::Manual,
                ordinal: 2,
                checkout: Some(linked.path.clone()),
                internal: false,
                agent_title: None,
            },
            ModelChannel {
                id: empty_worktree_channel,
                repository: repository.clone(),
                title: "feature-empty".into(),
                title_source: crate::model::ChannelTitleSource::Manual,
                ordinal: 3,
                checkout: Some(linked.path.clone()),
                internal: false,
                agent_title: None,
            },
        ],
        views: vec![
            View::empty(Scope::Channel(main_channel)),
            View::empty(Scope::Channel(unused_chat_channel)),
            View::empty(Scope::Channel(empty_worktree_channel)),
        ],
        ..Default::default()
    }
    .into();

    drop(app.select_channel(unused_chat_channel));
    drop(app.ensure_new_channel_default_pane(TerminalStartIntent::Background));
    let default_chat = app.workspace.focused().expect("unused default chat");
    assert!(app.chat_is_unused_default(default_chat));

    let target = app.project_target(project, Some(linked.id)).unwrap();
    let capture = app.capture_worktree_removal(&target);
    drop(app.start_worktree_deletion(
        target.clone(),
        Answer::clean().consent(false).unwrap(),
        Cause::Chosen,
    ));
    assert_eq!(app.durable.active_channel, Some(main_channel));
    assert_eq!(
        app.active_workspace.as_deref(),
        Some(primary.path.as_path())
    );
    assert!(!app.durable.cards.iter().any(|card| card.id == default_chat));
    // Leaving a named worktree channel before deletion completes keeps it alive.
    assert!(
        std::iter::from_fn(|| queued.try_recv().ok()).all(|edit| !matches!(
            edit,
            ModelEdit::RetireEmptyChannel { .. } | ModelEdit::RetireUnnamedChannel { .. }
        ))
    );

    drop(app.handle_project_action(Action::Deleted {
        target,
        capture: Box::new(capture),
        result: Ok(Box::default()),
    }));
    app.retire_settled_empty_channels();
    let mut retired: Vec<_> = std::iter::from_fn(|| queued.try_recv().ok())
        .filter_map(|edit| match edit {
            ModelEdit::RetireEmptyChannel { home, .. } => Some(home),
            _ => None,
        })
        .collect();
    retired.sort_by_key(|home| home.creation_ordinal);
    assert_eq!(
        retired,
        vec![
            ChannelIncarnation {
                registry,
                channel: unused_chat_channel,
                creation_ordinal: 2,
            },
            ChannelIncarnation {
                registry,
                channel: empty_worktree_channel,
                creation_ordinal: 3,
            },
        ]
    );
}

#[test]
fn deleting_active_worktree_lands_in_main_checkout_channel_not_unchanneled_strip() {
    // Ordinary `.git` repository with no existing main-checkout channel creates
    // a main-checkout channel instead of dropping into an unchanneled `.git` strip.
    {
        let repository = PathBuf::from("/repo/.git");
        let primary =
            SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), Some("main".into()));
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            "/repo/.worktrees/feature".into(),
            Some("feature".into()),
        );
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        let feature_channel = ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(crate::model::ProjectChannel {
                title_source: crate::model::ChannelTitleSource::Manual,
                id: feature_channel,
                project_id: project,
                title: "feature".into(),
                ordinal: 1,
                shared: true,
                cards: Vec::new(),
                focused: None,
                checkout: Some(linked.path.clone()),
            });
        drop(app.select_channel(feature_channel));
        assert_eq!(app.durable.active_channel, Some(feature_channel));
        assert_eq!(app.active_workspace.as_deref(), Some(linked.path.as_path()));

        let target = app.project_target(project, Some(linked.id)).unwrap();
        drop(app.start_worktree_deletion(
            target.clone(),
            Answer::clean().consent(false).unwrap(),
            Cause::Chosen,
        ));
        let landed = app
            .durable
            .active_channel
            .expect("must stay in a channel on the main checkout");
        assert_ne!(landed, feature_channel);
        assert_eq!(
            app.durable
                .channels
                .iter()
                .find(|channel| channel.id == landed)
                .and_then(|channel| channel.checkout.as_deref()),
            None
        );
        assert_eq!(
            app.active_workspace.as_deref(),
            Some(primary.path.as_path())
        );

        let capture = app.capture_worktree_removal(&target);
        drop(app.handle_project_action(Action::Deleted {
            target,
            capture: Box::new(capture),
            result: Ok(Box::default()),
        }));
        assert_eq!(app.durable.active_channel, Some(landed));
        assert_eq!(
            app.active_workspace.as_deref(),
            Some(primary.path.as_path())
        );
    }

    // Relocated gitdir repository with an existing main-checkout channel lands
    // in that channel on the main checkout, both on start and on completion.
    {
        let repository = PathBuf::from("/store/git");
        let primary =
            SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), Some("main".into()));
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            "/repo/.worktrees/feature".into(),
            Some("feature".into()),
        );
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        let main_channel = ChannelId::new();
        let feature_channel = ChannelId::new();
        Arc::make_mut(&mut app.durable).channels.extend([
            crate::model::ProjectChannel {
                title_source: crate::model::ChannelTitleSource::Manual,
                id: main_channel,
                project_id: project,
                title: "Main".into(),
                ordinal: 1,
                shared: true,
                cards: Vec::new(),
                focused: None,
                checkout: None,
            },
            crate::model::ProjectChannel {
                title_source: crate::model::ChannelTitleSource::Manual,
                id: feature_channel,
                project_id: project,
                title: "feature".into(),
                ordinal: 2,
                shared: true,
                cards: Vec::new(),
                focused: None,
                checkout: Some(linked.path.clone()),
            },
        ]);
        drop(app.select_channel(feature_channel));

        let target = app.project_target(project, Some(linked.id)).unwrap();
        drop(app.start_worktree_deletion(
            target.clone(),
            Answer::clean().consent(false).unwrap(),
            Cause::Chosen,
        ));
        assert_eq!(app.durable.active_channel, Some(main_channel));
        assert_eq!(
            app.active_workspace.as_deref(),
            Some(primary.path.as_path())
        );

        // Even if the window was somehow still on the deleted worktree's strip
        // when `Action::Deleted` arrives, it lands in `main_channel` on `/repo`.
        drop(app.select_worktree(linked.path.clone(), false));
        assert_eq!(app.durable.active_channel, None);
        assert_eq!(app.active_workspace.as_deref(), Some(linked.path.as_path()));
        let capture = app.capture_worktree_removal(&target);
        drop(app.handle_project_action(Action::Deleted {
            target,
            capture: Box::new(capture),
            result: Ok(Box::default()),
        }));
        assert_eq!(app.durable.active_channel, Some(main_channel));
        assert_eq!(
            app.active_workspace.as_deref(),
            Some(primary.path.as_path())
        );
    }

    // Relocated gitdir repository with no existing main-checkout channel
    // creates an unnamed main-checkout channel (`checkout: None`) on `/repo`.
    {
        let repository = PathBuf::from("/store/git");
        let primary =
            SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), Some("main".into()));
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            "/repo/.worktrees/feature".into(),
            Some("feature".into()),
        );
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        let feature_channel = ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(crate::model::ProjectChannel {
                title_source: crate::model::ChannelTitleSource::Manual,
                id: feature_channel,
                project_id: project,
                title: "feature".into(),
                ordinal: 1,
                shared: true,
                cards: Vec::new(),
                focused: None,
                checkout: Some(linked.path.clone()),
            });
        drop(app.select_channel(feature_channel));

        let target = app.project_target(project, Some(linked.id)).unwrap();
        drop(app.start_worktree_deletion(
            target.clone(),
            Answer::clean().consent(false).unwrap(),
            Cause::Chosen,
        ));
        let landed = app
            .durable
            .active_channel
            .expect("must create a channel on the main checkout");
        assert_ne!(landed, feature_channel);
        let created = app
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == landed)
            .unwrap();
        assert_eq!(created.checkout, None);
        assert!(created.title.is_empty());
        assert_eq!(
            created.title_source,
            crate::model::ChannelTitleSource::Manual
        );
        assert_eq!(
            app.active_workspace.as_deref(),
            Some(primary.path.as_path())
        );

        let capture = app.capture_worktree_removal(&target);
        drop(app.handle_project_action(Action::Deleted {
            target,
            capture: Box::new(capture),
            result: Ok(Box::default()),
        }));
        assert_eq!(app.durable.active_channel, Some(landed));
        assert_eq!(
            app.active_workspace.as_deref(),
            Some(primary.path.as_path())
        );
    }
}

#[test]
fn deleting_a_worktree_keeps_channel_with_live_shared_view_pane() {
    use crate::workspace_model::{
        ChannelIncarnation, ModelChannel, ModelEdit, WorkspaceModel,
        views::{Pane, Scope, View},
    };

    let repository = PathBuf::from("/repo/.git");
    let primary =
        SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), Some("main".into()));
    let linked = SidebarWorktree::from_durable(
        WorktreeId::new(),
        "/repo/.worktrees/feature".into(),
        Some("feature".into()),
    );
    let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
    let (publish, queued) = super::super::workspace_model_sync::test_model_channel();
    app.workspace_model_tx = publish;

    let peer_channel = ChannelId::new();
    let registry = uuid::Uuid::new_v4();
    let peer_card = super::super::tests::terminal_card_state();
    let peer_pane = Pane::from_card(&peer_card, None).unwrap();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(crate::model::ProjectChannel {
            title_source: crate::model::ChannelTitleSource::Manual,
            id: peer_channel,
            project_id: project,
            title: "feature".into(),
            ordinal: 1,
            shared: true,
            cards: Vec::new(),
            focused: None,
            checkout: Some(linked.path.clone()),
        });
    app.workspace_model = WorkspaceModel {
        identity: registry,
        channels: vec![ModelChannel {
            id: peer_channel,
            repository: repository.clone(),
            title: "feature".into(),
            title_source: crate::model::ChannelTitleSource::Manual,
            ordinal: 1,
            checkout: Some(linked.path.clone()),
            internal: false,
            agent_title: None,
        }],
        views: vec![View {
            scope: Scope::Channel(peer_channel),
            revision: 3,
            panes: vec![peer_pane],
            retired: Vec::new(),
            chat_pane_successions: Vec::new(),
        }],
        ..Default::default()
    }
    .into();

    let target = app.project_target(project, Some(linked.id)).unwrap();
    let capture = app.capture_worktree_removal(&target);
    drop(app.handle_project_action(Action::Deleted {
        target,
        capture: Box::new(capture),
        result: Ok(Box::default()),
    }));

    let home = ChannelIncarnation {
        registry,
        channel: peer_channel,
        creation_ordinal: 1,
    };
    assert!(
        !app.channel_ui.retire_candidates.contains_key(&home),
        "channel holding a live shared pane in another window must not be armed for retirement"
    );
    app.retire_settled_empty_channels();
    assert!(
        std::iter::from_fn(|| queued.try_recv().ok()).all(|edit| !matches!(
            edit,
            ModelEdit::RetireEmptyChannel { .. } | ModelEdit::RetireUnnamedChannel { .. }
        ))
    );
}

#[test]
fn project_close_dialog_lists_agents_working_in_it_from_other_projects_channels() {
    use crate::workspace_model::{ModelChannel, ModelProject, WorkspaceModel};

    let mut app = super::super::tests::context_inspector_test_app(false);
    let repo_x = PathBuf::from("/code/project-x/.git");
    let repo_y = PathBuf::from("/code/project-y/.git");
    let proj_x = ProjectId::new();
    let proj_y = ProjectId::new();
    let chan_x = ChannelId::new();
    let chan_y = ChannelId::new();
    let registry = uuid::Uuid::new_v4();

    *app.sidebar_model.projects = vec![
        SidebarProject::new(
            proj_x,
            RepositoryId::new(),
            "project-x".into(),
            repo_x.clone(),
            vec![SidebarWorktree::new(
                crate::model::WorktreeId::new(),
                "/code/project-x".into(),
                Some("main".into()),
                false,
                false,
                None,
                None,
                None,
            )],
            Vec::new(),
        ),
        SidebarProject::new(
            proj_y,
            RepositoryId::new(),
            "project-y".into(),
            repo_y.clone(),
            vec![SidebarWorktree::new(
                crate::model::WorktreeId::new(),
                "/code/project-y".into(),
                Some("main".into()),
                false,
                false,
                None,
                None,
                None,
            )],
            Vec::new(),
        ),
    ];

    let make_agent = |name: &str, channel: ChannelId, closed: bool| crate::agent_execution::Agent {
        name: Some(name.into()),
        id: crate::model::AgentId::new(),
        origin: crate::agent_execution::Origin::User,
        spec: crate::agent_execution::Spec {
            provider: crate::agent::Provider::Claude,
            account: None,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
            surface: crate::agent_execution::Surface::Chat,
            target: crate::agent_execution::Target {
                repository: repo_x.clone(),
                directory: PathBuf::from("/code/project-x"),
                placement: None,
            },
        },
        placement: crate::agent_execution::Placement::Channel(channel),
        session: None,
        console: None,
        created_ms: 0,
        closed,
    };

    app.workspace_model = WorkspaceModel {
        identity: registry,
        projects: vec![
            ModelProject {
                repository: repo_x.clone(),
                name: "project-x".into(),
                kind: ProjectKind::Git,
                ordinal: 1,
            },
            ModelProject {
                repository: repo_y.clone(),
                name: "project-y".into(),
                kind: ProjectKind::Git,
                ordinal: 2,
            },
        ],
        channels: vec![
            ModelChannel {
                id: chan_x,
                repository: repo_x.clone(),
                title: "X Main".into(),
                title_source: crate::model::ChannelTitleSource::Manual,
                ordinal: 1,
                checkout: None,
                internal: false,
                agent_title: None,
            },
            ModelChannel {
                id: chan_y,
                repository: repo_y.clone(),
                title: "Integration".into(),
                title_source: crate::model::ChannelTitleSource::Manual,
                ordinal: 1,
                checkout: None,
                internal: false,
                agent_title: None,
            },
        ],
        agents: vec![
            // Shown in project-y: MUST be listed.
            make_agent("reviewer", chan_y, false),
            // Shown in project-x itself: MUST NOT be listed.
            make_agent("local-worker", chan_x, false),
            // Closed agent in project-y: MUST NOT be listed.
            make_agent("old-worker", chan_y, true),
        ],
        ..Default::default()
    }
    .into();

    // Closing only project-x lists `reviewer` in `project-y · Integration`.
    let kept = app.agents_kept_in_other_projects(&[repo_x.as_path()]);
    assert_eq!(
        kept,
        vec![KeptElsewhereAgent {
            agent: "reviewer".into(),
            project: "project-y".into(),
            channel: "Integration".into(),
        }]
    );

    // Closing both project-x and project-y together omits `reviewer` since
    // project-y is also being closed.
    assert!(
        app.agents_kept_in_other_projects(&[repo_x.as_path(), repo_y.as_path()])
            .is_empty()
    );

    // Open the single-project removal dialog and check the rendered text.
    app.project_ui.remove_dialog = Some(ProjectRemoval {
        project: Some(proj_x),
        repository: repo_x,
        kind: ProjectKind::Git,
        name: "project-x".into(),
        channels: BTreeSet::from([chan_x]),
        local_channels: BTreeSet::new(),
        registry,
        changed: false,
    });
    let mut dialog = app.project_dialog_view().expect("remove project dialog");
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = iced::advanced::widget::Tree::new(dialog.as_widget());
    let node = dialog.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &iced::advanced::layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 900.0)),
    );
    #[derive(Default)]
    struct CollectText(Vec<String>);
    impl iced::advanced::widget::Operation for CollectText {
        fn container(&mut self, _: Option<&widget::Id>, _: iced::Rectangle) {}
        fn traverse(
            &mut self,
            operate: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation),
        ) {
            operate(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
            self.0.push(text.to_owned());
        }
    }
    let mut texts = CollectText::default();
    dialog.as_widget_mut().operate(
        &mut tree,
        iced::advanced::Layout::new(&node),
        &renderer,
        &mut texts,
    );
    assert!(
        texts
            .0
            .iter()
            .any(|line| line.contains("1 agent works in project-x")
                && line.contains("will keep running there")),
        "{:?}",
        texts.0
    );
    assert!(
        texts
            .0
            .iter()
            .any(|line| line.contains("reviewer") && line.contains("project-y · Integration")),
        "{:?}",
        texts.0
    );
}
