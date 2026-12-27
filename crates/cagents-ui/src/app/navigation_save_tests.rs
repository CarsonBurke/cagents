// Changes of where the window is are saved with the navigation burst rather
// than by a full workspace save on the UI thread. Window-view state has its
// own checkpoint so sidebar controls and scrolling need no settings change.

use super::super::terminal_output_tests::persists;
use super::*;

/// Saves whatever the navigation burst holds, as its timer does.
fn finish_burst(app: &mut Cagents) {
    drop(app.update(Message::NavigationSaveDue(app.navigation_save_generation)));
    assert!(app.navigation_save.is_none());
}

/// The burst holds an unsaved navigation change and no save has run since
/// `saved`; its timer then saves the workspace exactly once.
fn assert_saved_with_the_burst(app: &mut Cagents, saved: usize, what: &str) {
    assert_eq!(persists(), saved, "{what} waits for the navigation burst");
    assert_eq!(app.navigation_save, Some(DeferredSave::Views), "{what}");
    finish_burst(app);
    assert_eq!(persists(), saved + 1, "{what} is saved once, by the burst");
}

#[test]
fn toggling_the_projects_sidebar_saves_the_window_view_not_the_workspace() {
    let directory = tempfile::tempdir().unwrap();
    let (session, _) = SessionRuntime::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("projects-sidebar-toggle"),
    )
    .unwrap();
    let store = session.operation_store();
    let window_view = || -> WindowView {
        serde_json::from_str(&store.load_window_view().unwrap().unwrap()).unwrap()
    };
    let mut app = context_inspector_test_app(true);
    app.settings_path = Some(directory.path().join("settings.toml"));
    app.settings_write_blocked = false;
    app.session = Some(session);
    let saved = persists();
    for collapsed in [true, false, true] {
        let task = app.update(Message::ChromeUi(chrome_ui::Action::ToggleProjects));
        assert_eq!(app.chrome_ui.projects_collapsed, collapsed);
        settle_settings_task(&mut app, task);
        assert_eq!(
            window_view().projects_sidebar_collapsed,
            collapsed,
            "the toggle reaches the window's saved view"
        );
    }
    assert_eq!(persists(), saved, "the workspace holds nothing it changed");
    assert!(app.navigation_save.is_none());
}

#[test]
fn revealing_a_pane_saves_the_unfolded_sidebar_with_the_window_view() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(true);
    app.settings_path = Some(directory.path().join("settings.toml"));
    app.settings_write_blocked = false;
    let card = app.workspace.focused().unwrap();
    app.chrome_ui.projects_collapsed = true;
    let saved = persists();
    let generation = app.settings_persistence.save_generation;
    drop(app.update(Message::ChromeUi(chrome_ui::Action::Reveal(card))));
    assert!(!app.chrome_ui.projects_collapsed);
    assert!(
        app.settings_persistence.save_generation > generation,
        "the view is saved"
    );
    assert!(!app.capture_window_view().projects_sidebar_collapsed);
    assert_eq!(persists(), saved, "revealing a row changes no workspace");
}

#[tokio::test]
async fn sidebar_navigation_and_camera_checkpoint_without_saving_settings() {
    use iced::futures::StreamExt;

    let directory = tempfile::tempdir().unwrap();
    let (session, _) = SessionRuntime::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("window-view-navigation"),
    )
    .unwrap();
    let store = session.operation_store();
    let mut app = context_inspector_test_app(true);
    app.settings_path = Some(directory.path().join("settings.toml"));
    app.settings_write_blocked = false;
    app.active_workspace = Some(directory.path().to_path_buf());
    let sibling = super::terminal_card_state();
    Arc::make_mut(&mut app.durable).cards.push(sibling);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace.resize_viewport(450.0);
    app.session = Some(session);
    let old_view = app.capture_window_view_save().unwrap();
    let old_sidebar = serde_json::to_value(&old_view.view.sidebar).unwrap();
    let settings_generation = app.settings_persistence.save_generation;
    app.settings_write_blocked = true;

    let project = ProjectId::new();
    for action in [
        SidebarAction::ToggleProject(project),
        SidebarAction::ToggleWorktrees(project),
        SidebarAction::ToggleControls,
        SidebarAction::SearchChanged("old query".into()),
        SidebarAction::SearchChanged("last query".into()),
        SidebarAction::SetFilter(sidebar::SidebarFilter::Attention),
    ] {
        drop(app.update(Message::Sidebar(action)));
        assert!(app.settings_persistence.window_view_save_pending);
        app.settings_persistence.window_view_save_pending = false;
    }
    drop(app.update(Message::Sidebar(SidebarAction::ToggleInProgress)));
    assert!(!app.sidebar_state.in_progress_collapsed());
    assert!(app.settings_persistence.window_view_save_pending);
    app.settings_persistence.window_view_save_pending = false;
    drop(app.update(Message::Sidebar(SidebarAction::ToggleInProgress)));
    drop(app.update(Message::FoldInProgress { refocus: false }));
    assert!(app.sidebar_state.in_progress_collapsed());
    assert!(app.settings_persistence.window_view_save_pending);
    app.settings_persistence.window_view_save_pending = false;
    drop(app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event: WorkspaceViewportEvent::Scrolled(workspace_widget::ViewportSample {
            offset: 95.0,
            width: 450.0,
            user_input: true,
        }),
    }));
    assert!(
        app.settings_persistence.window_view_save_pending,
        "scrolling arms its own checkpoint"
    );
    let expected = app.capture_window_view();
    assert_ne!(
        serde_json::to_value(&expected.sidebar).unwrap(),
        old_sidebar
    );
    assert!(expected.worktree_offsets[directory.path()] > 0.0);
    assert!(store.load_window_view().unwrap().is_none());

    let checkpoint = app.update(Message::WindowViewSaveDue);
    assert!(!app.settings_persistence.window_view_save_pending);
    let mut messages = iced::runtime::task::into_stream(checkpoint).unwrap();
    while let Some(message) = messages.next().await {
        if let iced::runtime::Action::Output(cosmic::Action::App(Message::WindowViewSaved(
            result,
        ))) = message
        {
            result.unwrap();
        }
    }
    assert_eq!(
        app.settings_persistence.save_generation,
        settings_generation
    );
    assert!(!app.settings_path.as_ref().unwrap().exists());
    let saved = store.load_window_view().unwrap().unwrap();
    let restored: WindowView = serde_json::from_str(&saved).unwrap();
    assert_eq!(
        serde_json::to_value(restored.sidebar).unwrap(),
        serde_json::to_value(expected.sidebar).unwrap()
    );
    assert_eq!(restored.worktree_offsets, expected.worktree_offsets);

    // A save captured earlier and written later must not replace the view the
    // checkpoint wrote.
    old_view.write().unwrap();
    assert_eq!(
        store.load_window_view().unwrap().as_deref(),
        Some(saved.as_str())
    );
}

#[tokio::test]
async fn orderly_close_saves_pending_navigation_when_settings_cannot_be_read() {
    let directory = tempfile::tempdir().unwrap();
    let settings_file = directory.path().join("settings.toml");
    let unreadable = b"[unclosed";
    std::fs::write(&settings_file, unreadable).unwrap();
    let database = directory.path().join("window.sqlite3");
    let boot = crate::model::BootId::new("window-view-close");
    let (session, _) = SessionRuntime::open(database.clone(), boot.clone()).unwrap();
    let store = session.operation_store();
    let mut app = context_inspector_test_app(true);
    app.session = Some(session);
    app.settings_path = Some(settings_file.clone());
    app.settings_write_blocked = true;
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));

    let project = ProjectId::new();
    drop(app.update(Message::Sidebar(SidebarAction::ToggleProject(project))));
    drop(app.update(Message::Sidebar(SidebarAction::ToggleControls)));
    drop(app.update(Message::Sidebar(SidebarAction::SearchChanged(
        "query before close".into(),
    ))));
    assert_eq!(
        serde_json::to_value(app.sidebar_state.saved_view()).unwrap()["query"],
        "query before close"
    );
    assert!(app.settings_persistence.window_view_save_pending);
    assert!(store.load_window_view().unwrap().is_none());

    let reply =
        window_close::close_save_reply(app.update(Message::WindowCloseRequested(window))).await;
    assert!(app.window_exit.exit.is_none());
    drop(app.update(reply));
    assert!(app.window_exit.exit.is_some());
    drop(app);

    let (reopened, _) = SessionRuntime::open(database, boot).unwrap();
    let saved = reopened
        .operation_store()
        .load_window_view()
        .unwrap()
        .unwrap();
    let view = serde_json::from_str::<WindowView>(&saved).unwrap();
    let sidebar = serde_json::to_value(view.sidebar).unwrap();
    assert_eq!(sidebar["query"], "query before close");
    assert_eq!(sidebar["collapsed_projects"], serde_json::json!([project]));
    assert_eq!(std::fs::read(settings_file).unwrap(), unreadable);
}

#[test]
fn a_window_view_restores_the_file_filter_only_for_its_saved_checkout() {
    let directory = tempfile::tempdir().unwrap();
    let projects = ["first", "second"].map(|name| {
        let checkout = directory.path().join(name);
        std::fs::create_dir(&checkout).unwrap();
        let mut project = SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            name.into(),
            checkout,
            Vec::new(),
            Vec::new(),
        );
        project.kind = crate::model::ProjectKind::Folder;
        project
    });
    let [first, second] = &projects;
    let mut writer = context_inspector_test_app(false);
    writer.sidebar_model.projects = projects.to_vec().into();
    drop(writer.select_worktree(second.repository.clone(), false));
    let key = writer.sidebar_state.active_worktree().unwrap().clone();
    assert_eq!(key.project_id, second.id);

    for action in [
        SidebarAction::ToggleProject(first.id),
        SidebarAction::ToggleControls,
        SidebarAction::SearchChanged("all projects".into()),
        SidebarAction::FilesQueryChanged {
            key,
            query: "only in the second checkout".into(),
        },
    ] {
        writer.sidebar_state.apply(&action);
    }
    let saved = serde_json::to_string(&writer.capture_window_view()).unwrap();

    // The view checkpoint can reach SQLite before the workspace snapshot.
    for (restored, files_query) in [(first, ""), (second, "only in the second checkout")] {
        let mut app = context_inspector_test_app(false);
        app.sidebar_model.projects = projects.to_vec().into();
        Arc::make_mut(&mut app.durable).active_worktree = Some(restored.repository.clone());
        let view = serde_json::from_str(&saved).unwrap();
        drop(app.restore_window_view(Some(view), Some(restored.id)));

        assert_eq!(
            app.sidebar_state.active_worktree().unwrap().project_id,
            restored.id
        );
        assert_eq!(app.sidebar_state.files_query(), files_query);
        let sidebar = serde_json::to_value(app.sidebar_state.saved_view()).unwrap();
        assert_eq!(sidebar["query"], "all projects");
        assert_eq!(sidebar["collapsed_projects"], serde_json::json!([first.id]));
    }
}

#[test]
fn opening_and_moving_settings_saves_with_the_navigation_burst() {
    let (mut app, channel) = alt_tab_test_app();
    drop(app.navigate_to_worktree("/repo".into(), false));
    finish_burst(&mut app);

    let saved = persists();
    drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
    let settings = app
        .utility_card(&CardKind::Settings)
        .expect("settings opened");
    assert_eq!(app.workspace.focused(), Some(settings));
    assert_saved_with_the_burst(&mut app, saved, "opening settings");

    drop(app.navigate_to_channel(channel));
    finish_burst(&mut app);
    assert!(app.workspace.order().all(|card| card != settings));
    let saved = persists();
    drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
    assert_eq!(
        app.workspace.focused(),
        Some(settings),
        "the pane moved here"
    );
    assert!(
        app.durable.channels[0].cards.contains(&settings),
        "the moved pane is part of the channel the next save writes"
    );
    assert_saved_with_the_burst(&mut app, saved, "moving settings");
}

/// The sidebar and the palette go to an open pane the same way, so each
/// leaves its save to the navigation burst.
#[test]
fn going_to_an_open_pane_saves_with_the_navigation_burst() {
    let entries: [(&str, fn(CardId) -> Message); 2] = [
        ("the sidebar", |card| {
            Message::Sidebar(SidebarAction::OpenCard { card })
        }),
        ("the palette", |card| {
            Message::Palette(palette_ui::Action::FocusPane(card))
        }),
    ];
    for (entry, open) in entries {
        let (mut app, channel) = alt_tab_test_app();
        drop(app.navigate_to_worktree("/repo".into(), false));
        finish_burst(&mut app);
        let feature = app.durable.cards[1].id;
        let channeled = app.durable.cards[2].id;

        let saved = persists();
        drop(app.update(open(feature)));
        assert_eq!(
            app.active_workspace.as_deref(),
            Some(Path::new("/repo/feature")),
            "{entry}"
        );
        assert_eq!(app.workspace.focused(), Some(feature), "{entry}");
        assert_saved_with_the_burst(
            &mut app,
            saved,
            &format!("a pane in another worktree, from {entry}"),
        );

        let saved = persists();
        drop(app.update(open(channeled)));
        assert_eq!(app.durable.active_channel, Some(channel), "{entry}");
        assert_eq!(app.workspace.focused(), Some(channeled), "{entry}");
        assert_saved_with_the_burst(
            &mut app,
            saved,
            &format!("a pane in a channel, from {entry}"),
        );
    }
}

/// An agent link whose session has not started opens the agent's channel,
/// which changes only where the window is.
#[test]
fn opening_an_agent_that_has_not_started_saves_its_channel_with_the_navigation_burst() {
    use crate::agent_execution::{Agent, Origin, Placement, Spec, Surface, Target};

    let (mut app, channel) = alt_tab_test_app();
    drop(app.navigate_to_worktree("/repo".into(), false));
    finish_burst(&mut app);
    let placement = Placement::Channel(channel);
    let agent = Agent {
        id: crate::model::AgentId::new(),
        name: None,
        origin: Origin::User,
        spec: Spec {
            provider: crate::agent::Provider::Claude,
            account: None,
            target: Target {
                repository: "/repo".into(),
                directory: "/repo".into(),
                placement: Some(placement.clone()),
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement,
        session: None,
        console: None,
        created_ms: 0,
        closed: false,
    };
    let prefix = agent.id.to_string();
    app.workspace_model.agents.push(agent);

    let saved = persists();
    drop(app.update(Message::ChatUi(chat_ui::Action::OpenAgent(prefix))));
    assert_eq!(app.durable.active_channel, Some(channel));
    assert_saved_with_the_burst(&mut app, saved, "an unstarted agent's channel");
}

/// Dragged shut, the projects pane is its rail, and is saved so once the drag
/// ends, with the width its toggle reopens it at.
#[test]
fn dragging_the_projects_sidebar_shut_saves_it_when_the_drag_ends() {
    use crate::sidebar::SidebarAction;

    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(true);
    app.settings_path = Some(directory.path().join("settings.toml"));
    app.settings_write_blocked = false;
    app.settings.sidebar_width = 300.0;
    let generation = app.settings_persistence.save_generation;
    for step in [
        SidebarAction::Resize { width: 180.0 },
        SidebarAction::Resize { width: 300.0 },
        SidebarAction::SetProjectsCollapsed(true),
    ] {
        drop(app.update(Message::Sidebar(step)));
    }
    assert!(app.chrome_ui.projects_collapsed);
    assert_eq!(app.settings.sidebar_width, 300.0);
    assert_eq!(app.settings_persistence.save_generation, generation);
    // Even under a dialog that opened meanwhile.
    app.device_ui.open = true;
    drop(app.update(Message::Sidebar(SidebarAction::ResizeFinished)));
    assert!(app.settings_persistence.save_generation > generation);
    app.device_ui.open = false;
    drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleProjects)));
    assert!(!app.chrome_ui.projects_collapsed);
    assert_eq!(app.settings.sidebar_width, 300.0);
}

/// The settings file and the window's store fail on their own: a store that
/// refuses the layout costs the layout alone.
#[test]
fn a_setting_is_saved_while_the_windows_store_refuses_its_layout() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("window.sqlite3");
    let (session, _) = SessionRuntime::open(
        database.clone(),
        crate::model::BootId::new("setting-without-layout"),
    )
    .unwrap();
    let store = session.operation_store();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.session = Some(session);
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute_batch("CREATE TRIGGER refuse_layout BEFORE INSERT ON metadata WHEN NEW.key = 'window_view_v1' BEGIN SELECT RAISE(ABORT, 'fixture refused the layout'); END;")
        .unwrap();

    let task = app.apply_setting_input(SettingsField::TerminalFontSize, "18".into());
    settle_settings_task(&mut app, task);

    assert!(store.load_window_view().unwrap().is_none());
    assert_eq!(settings::load(&path).unwrap().terminal_font_size, 18.0);
    assert!(app.settings_ui.save_error.is_none());
}

/// What the person has seen is the window's own to remember, whatever has
/// become of settings.toml.
#[tokio::test]
async fn a_seen_notice_is_remembered_while_the_settings_file_cannot_be_read() {
    let directory = tempfile::tempdir().unwrap();
    let (session, _) = SessionRuntime::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("notice-without-settings"),
    )
    .unwrap();
    let store = session.operation_store();
    let mut app = context_inspector_test_app(false);
    writable_settings(&mut app, directory.path());
    app.settings_write_blocked = true;
    app.session = Some(session);
    let reading = device_load_ui::tests::reading;

    drop(app.update(Message::DeviceLoad(reading(10, 20, 95))));
    let entry = app.notices.recent().next().unwrap().id;
    for (message, seen) in [
        (Message::DismissNotice(entry), true),
        // There is room again, so it is news the next time.
        (Message::DeviceLoad(reading(10, 20, 50)), false),
    ] {
        let mut messages =
            iced::runtime::task::into_stream(app.update(message)).expect("the view is saved");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let iced::runtime::Action::Output(cosmic::Action::App(
                    Message::WindowViewSaved(result),
                )) = messages.next().await.expect("the view is saved")
                {
                    return result.unwrap();
                }
            }
        })
        .await
        .unwrap();
        let view: WindowView =
            serde_json::from_str(&store.load_window_view().unwrap().unwrap()).unwrap();
        assert_eq!(view.saw_disk_is_full, seen);
    }
}

/// Asks `app` to get ready for an update, and returns its answer.
pub(in crate::app) async fn prepare_update(app: &mut Cagents) -> String {
    let (response, answer) = std::sync::mpsc::sync_channel(1);
    let task = app.update(Message::UiUpdate(instance::UiUpdateRequest {
        action: instance::UiUpdateAction::Prepare,
        response,
    }));
    let mut messages = iced::runtime::task::into_stream(task).unwrap();
    while let Some(action) = messages.next().await {
        if let iced::runtime::Action::Output(cosmic::Action::App(
            message @ Message::UiUpdateFlushed { .. },
        )) = action
        {
            drop(app.update(message));
            break;
        }
    }
    answer.try_recv().unwrap()
}

/// Settings that can't be written keep neither an update nor a new window
/// from having this window's panes on disk.
#[tokio::test]
async fn an_update_prepares_a_window_whose_settings_file_cannot_be_read() {
    let directory = tempfile::tempdir().unwrap();
    let (session, _) = SessionRuntime::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("update-without-settings"),
    )
    .unwrap();
    let store = session.operation_store();
    let mut app = context_inspector_test_app(true);
    let path = writable_settings(&mut app, directory.path());
    let unreadable = b"[unclosed";
    std::fs::write(&path, unreadable).unwrap();
    app.settings_write_blocked = true;
    app.session = Some(session);

    assert_eq!(prepare_update(&mut app).await, "ok");
    assert!(app.window_exit.update_prepared);
    assert!(
        store
            .load_workspace(app.durable.id, None)
            .unwrap()
            .is_some()
    );
    assert!(store.load_window_view().unwrap().is_some());
    assert_eq!(std::fs::read(&path).unwrap(), unreadable);
}

/// Unsaved text goes through an update in its copy. Where none can be written,
/// the window stays as it is.
#[tokio::test]
async fn an_update_leaves_a_window_whose_unsaved_text_cannot_be_kept() {
    let directory = tempfile::tempdir().unwrap();
    let (session, _) = SessionRuntime::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("update-with-unsaved-text"),
    )
    .unwrap();
    let (mut app, card) = dirty_repository_app();
    writable_settings(&mut app, directory.path());
    app.session = Some(session);
    // Copies have no place in this process.
    assert_eq!(app.window_update_blocker(), None);
    let answer = prepare_update(&mut app).await;
    assert!(answer.starts_with("error: "), "{answer}");
    let waiting = app
        .notices
        .recent()
        .find(|entry| entry.notice.key == Some(NoticeKey::UpdateWaiting))
        .expect("the window says what the update waits for");
    let cause = waiting.notice.details.as_deref().unwrap();
    assert!(cause.contains("unsaved text"), "{cause}");
    assert!(!app.window_exit.update_prepared);
    assert!(app.dialogs.dirty_repository_close.is_none());
    assert_eq!(
        repository_runtime_mut(&mut app, card)
            .unsaved_text()
            .as_deref(),
        Some("unsaved\n")
    );
}

/// An automatic save that falls due once an update has the window would hold
/// it up. It comes after the update, where that leaves the window as it is.
#[test]
fn an_automatic_save_waits_for_an_update() {
    use iced::futures::StreamExt;

    /// The automatic save `task` announces, without the wait for it.
    fn due(task: Task<Message>) -> Message {
        let mut stream = iced::runtime::task::into_stream(task).expect("a save falls due");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(async {
                loop {
                    if let iced::runtime::Action::Output(cosmic::Action::App(
                        message @ Message::Repository(RepositoryAction::AutoSaveDue { .. }),
                    )) = stream.next().await.expect("a save falls due")
                    {
                        return message;
                    }
                }
            })
    }

    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let _checkout = CloseSaveFixture::install(&mut app, card);
    CloseSaveFixture::edit(&mut app, card, "B\n");
    let runtime = repository_runtime_mut(&mut app, card);
    runtime.set_auto_save(true);
    let save = due(repository_task(runtime.auto_save_now(card)));

    app.window_exit.update_prepared = true;
    let later = app.update(save);
    assert!(!repository_runtime_mut(&mut app, card).is_saving());
    app.window_exit.cancel_update_prepare();
    drop(app.update(due(later)));
    assert!(repository_runtime_mut(&mut app, card).is_saving());
}

/// The update starts the window again from settings.toml, so it waits for a
/// setting changed here that isn't in there.
#[tokio::test]
async fn an_update_waits_for_a_changed_setting_that_could_not_be_saved() {
    let directory = tempfile::tempdir().unwrap();
    let (session, _) = SessionRuntime::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("update-with-unsaved-setting"),
    )
    .unwrap();
    let mut app = context_inspector_test_app(true);
    let path = writable_settings(&mut app, directory.path());
    app.session = Some(session);
    // Nothing can be written where a directory is.
    std::fs::create_dir(&path).unwrap();
    // What the person did not set holds nothing up.
    app.settings.palette_recents = vec!["command:open_settings".into()];
    app.settings.sidebar_width += 20.0;
    assert_eq!(prepare_update(&mut app).await, "ok");
    app.window_exit.cancel_update_prepare();

    drop(app.apply_setting_input(SettingsField::TerminalFontSize, "18".into()));
    let answer = prepare_update(&mut app).await;
    assert!(
        answer.starts_with("error: ") && answer.contains("setting you changed"),
        "{answer}"
    );
    assert!(!app.window_exit.update_prepared);
    // The update asks again for a while, then goes back to its review, which
    // leaves the cause to this window.
    assert!(app.notice_stands(NoticeKey::UpdateWaiting));
    assert!(!app.notice_stands(NoticeKey::UpdatePreparation));
    let (response, _answer) = std::sync::mpsc::sync_channel(1);
    drop(app.update(Message::UiUpdate(instance::UiUpdateRequest {
        action: instance::UiUpdateAction::Cancel,
        response,
    })));
    assert!(!app.notice_stands(NoticeKey::UpdateWaiting));
    assert!(app.notice_stands(NoticeKey::UpdatePreparation));

    std::fs::remove_dir(&path).unwrap();
    assert_eq!(prepare_update(&mut app).await, "ok");
    assert_eq!(settings::load(&path).unwrap().terminal_font_size, 18.0);
}

/// Somebody can keep settings.toml read-only, so an update waits only for
/// what is changed in Settings. A choice made anywhere else isn't worth
/// going without updates.
#[tokio::test]
async fn an_update_does_not_wait_for_a_choice_made_outside_settings() {
    let directory = tempfile::tempdir().unwrap();
    let (session, _) = SessionRuntime::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("update-with-unsaved-choices"),
    )
    .unwrap();
    let mut app = context_inspector_test_app(true);
    let path = writable_settings(&mut app, directory.path());
    app.session = Some(session);
    // Nothing can be written where a directory is.
    std::fs::create_dir(&path).unwrap();

    drop(app.update(Message::AccountUi(account_ui::Action::History(
        crate::agent::Provider::Claude,
    ))));
    assert_ne!(
        app.settings.usage_history,
        app.settings_persistence.base.usage_history
    );
    app.settings.usage_history_days = 7;
    app.settings.expand_description_sections = !app.settings.expand_description_sections;
    app.settings.candidates_pull_request_filter = settings::PullRequestFilter::Without;
    app.settings.work_pull_request_filter = settings::PullRequestFilter::With;
    assert_eq!(prepare_update(&mut app).await, "ok");
    app.window_exit.cancel_update_prepare();

    let wraps = app.settings.editor_wrap_lines;
    drop(app.apply_setting_input(SettingsField::EditorWrapLines, (!wraps).to_string()));
    let answer = prepare_update(&mut app).await;
    assert!(
        answer.starts_with("error: ") && answer.contains("setting you changed"),
        "{answer}"
    );

    drop(app.apply_setting_input(SettingsField::EditorWrapLines, wraps.to_string()));
    assert_eq!(prepare_update(&mut app).await, "ok");
}

/// A default for new chats that can't be saved holds an update until it is
/// removed again, though the choice it was made of stays the one last used.
#[tokio::test]
async fn an_update_waits_for_an_unsaved_default_until_it_is_removed() {
    use chat_ui::{Action, DefaultPart, tests::draft_chat_for_provider};

    let directory = tempfile::tempdir().unwrap();
    let (session, _) = SessionRuntime::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("update-with-unsaved-default"),
    )
    .unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.session = Some(session);
    // Nothing can be written where a directory is.
    std::fs::create_dir(&path).unwrap();
    let provider = crate::agent::Provider::Claude;
    let card = draft_chat_for_provider(&mut app, provider);
    let target = chat_ui::tests::chat_runtime_mut(&mut app, card).target;
    drop(app.update(Message::ChatUi(Action::DraftModel(
        target,
        provider,
        Some("default-model".into()),
    ))));

    drop(app.update(Message::ChatUi(Action::MakeDefault(
        target,
        DefaultPart::Model,
    ))));
    assert!(app.new_chat_defaults().sets_start());
    let answer = prepare_update(&mut app).await;
    assert!(
        answer.starts_with("error: ") && answer.contains("setting you changed"),
        "{answer}"
    );

    drop(app.update(Message::ChatUi(Action::RemoveDefault(
        target,
        DefaultPart::Model,
    ))));
    assert!(!app.new_chat_defaults().are_set());
    assert_eq!(prepare_update(&mut app).await, "ok");
}

#[tokio::test]
async fn folder_editor_navigation_survives_saved_file_and_sqlite_restart() {
    use crate::model::{CardId, CardKind, CardState, ProjectId, RepositoryView, WorkspaceState};
    use crate::persistence::{SnapshotBase, StateStore};
    use crate::repository_widget::{
        self, RepositoryAction, RepositoryRuntime, editor_focus_id, text_editor,
    };

    if repository_widget::test_support::isolated_test(
        "app::tests::navigation_saves::folder_editor_navigation_survives_saved_file_and_sqlite_restart",
    ) {
        return;
    }
    let parent = tempfile::tempdir().unwrap();
    let checkout = parent.path().join("checkout");
    std::fs::create_dir(&checkout).unwrap();
    let root = checkout.canonicalize().unwrap();
    std::fs::write(root.join("notes.txt"), "first\nsecond\nthird\n").unwrap();
    let card = CardId::new();
    let view = RepositoryView {
        project: ProjectId::new(),
        repository: root.clone(),
        worktree: root.clone(),
        selected_file: None,
        reveal: None,
    };
    let mut runtime = RepositoryRuntime::new_directory(view.clone());
    let task = runtime.update(RepositoryAction::OpenFile {
        card,
        path: "notes.txt".into(),
    });
    drop(repository_widget::test_support::finish(&mut runtime, task).await);
    let task = runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    });
    drop(task);
    assert!(runtime.configure_save_recovery(Default::default(), vec![root.clone()]));
    let task = runtime.request_save(card, false);
    drop(repository_widget::test_support::finish(&mut runtime, task).await);
    assert!(!runtime.is_dirty());
    repository_widget::test_support::set_editor_cursor_and_scroll(
        &mut runtime,
        text_editor::Cursor {
            position: text_editor::Position { line: 2, column: 3 },
            selection: Some(text_editor::Position { line: 1, column: 2 }),
        },
        text_editor::ScrollPosition {
            line: 1,
            vertical: 2.5,
            horizontal: 7.0,
        },
    );
    let navigation = runtime.navigation().unwrap();
    assert!(
        runtime.descriptor.selected_file.is_none(),
        "folder mode remains a browser"
    );
    let mut workspace = WorkspaceState::default();
    workspace.cards.push(CardState {
        id: card,
        generation: 0,
        title: "Folder".into(),
        width_fraction: 1.0,
        existence: crate::model::Existence::Open,
        kind: CardKind::Repository(view.clone()),
    });
    workspace
        .repository_navigation
        .insert(card, navigation.clone());
    let store = StateStore::open(
        root.join("navigation.sqlite3"),
        crate::model::BootId::new("editor-navigation-test"),
    )
    .unwrap();
    store
        .save_workspace(
            &workspace,
            SnapshotBase {
                workspace: 0,
                cards: &std::collections::BTreeMap::new(),
            },
        )
        .unwrap();
    let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
    assert_eq!(restored.repository_navigation[&card], navigation);
    let mut reopened = RepositoryRuntime::new_directory(view);
    reopened.restore_navigation(&restored.repository_navigation[&card]);
    let task = reopened.initial_load(card);
    assert_eq!(
        reopened.navigation(),
        Some(navigation.clone()),
        "a snapshot during hydration retains the pending caret"
    );
    drop(repository_widget::test_support::finish(&mut reopened, task).await);
    assert_eq!(
        reopened.selected_path(),
        Some(std::path::Path::new("notes.txt"))
    );
    assert_eq!(reopened.navigation(), Some(navigation));
    assert_eq!(
        reopened.editor_text().as_deref(),
        Some(
            std::fs::read_to_string(root.join("notes.txt"))
                .unwrap()
                .as_str()
        )
    );
    assert!(!reopened.is_dirty());
    assert_eq!(
        reopened.take_restored_editor_focus(card),
        Some(editor_focus_id(card))
    );
    assert!(reopened.take_restored_editor_focus(card).is_none());
}
