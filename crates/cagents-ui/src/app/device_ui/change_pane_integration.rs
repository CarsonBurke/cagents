//! A device window's changes open in editor panes on the device's checkout.
use super::*;
use crate::repository::ChangeArea;

fn git(root: &Path, arguments: &[&str]) {
    let status = std::process::Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(root)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(arguments)
        .status()
        .unwrap();
    assert!(status.success(), "git {arguments:?}");
}

#[test]
fn a_device_change_opens_in_a_pane_and_an_unread_device_is_read_again() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_CHANGE_PANE";
    const TEST: &str = "app::device_ui::change_pane_integration::a_device_change_opens_in_a_pane_and_an_unread_device_is_read_again";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let checkout = root.join("checkout");
    let repository = root.join("metadata");
    git(
        &root,
        &[
            "init",
            "-q",
            "--template=",
            "-b",
            "main",
            "--separate-git-dir=metadata",
            "checkout",
        ],
    );
    for name in ["a.txt", "b.txt"] {
        std::fs::write(checkout.join(name), "before\n").unwrap();
    }
    git(&checkout, &["add", "a.txt", "b.txt"]);
    git(&checkout, &["commit", "-qm", "fixture"]);
    for name in ["a.txt", "b.txt"] {
        std::fs::write(checkout.join(name), "after\n").unwrap();
    }
    // Read as the device's daemon would, before this window is one on it.
    let snapshot = crate::repository::RepositoryService::system("git")
        .snapshot_with_options(
            &checkout,
            crate::repository::SnapshotOptions::default(),
            &CancellationToken::default(),
        )
        .unwrap();
    crate::device::save(crate::device::Device {
        name: "change-pane-test".into(),
        host: "build-host".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("change-pane-test")).unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let project_id = ProjectId::new();
    *app.sidebar_model.projects = vec![SidebarProject::new(
        project_id,
        RepositoryId(project_id.as_uuid()),
        "Remote".into(),
        repository.clone(),
        Vec::new(),
        Vec::new(),
    )];
    // The device's navigation reply establishes where the main checkout lives.
    let generation = 1;
    app.repository_load
        .generations
        .insert(project_id, generation);
    drop(app.update(Message::DeviceProjectLoaded {
        project_id,
        generation,
        result: Ok(crate::device_service::Navigation {
            repository,
            worktrees: vec![crate::device_service::NavigationWorktree {
                path: checkout.clone(),
                branch: Some("refs/heads/main".into()),
                ..Default::default()
            }],
        }),
    }));
    let worktree_id = crate::repository::stable_worktree_id(&checkout);
    drop(app.update(Message::Sidebar(SidebarAction::OpenWorktree {
        project_id,
        worktree_id,
        path: checkout.clone(),
    })));
    let key = app
        .sidebar_state
        .active_worktree()
        .expect("the device's main checkout opens")
        .clone();
    app.sidebar_model.source_control =
        Some(sidebar::SourceControlModel::ready(key.clone(), &snapshot));

    // A change in Changes opens in a pane that compares and stages it on
    // the device.
    drop(app.update(Message::Sidebar(SidebarAction::OpenChange {
        key: key.clone(),
        path: crate::repository::RepoPath::parse("a.txt").unwrap(),
        area: ChangeArea::Unstaged,
    })));
    assert!(!app.device_ui.open);
    assert!(
        app.cards.values().any(|runtime| matches!(
            runtime,
            CardRuntime::Repository(runtime)
                if runtime.files_on_device()
                    && runtime.descriptor.worktree == key.canonical_path
        )),
        "the change opens in a pane on the device's checkout"
    );

    // A device that could not be read is read again later, not never.
    {
        use crate::app::context_sections::{Section, WorkspaceView};
        app.context_sections.workspace_view = WorkspaceView::SourceControl;
        app.context_sections.set_open(Section::Workspace, true);
        app.settle_pane_inspectors();
        if app.pane_inspectors.source_control().is_none() {
            let card = app.workspace.focused().expect("a focused card");
            drop(app.update(Message::TogglePaneInspector(card)));
            app.settle_pane_inspectors();
        }
        assert_eq!(
            app.workspace_view_shown(),
            Some(WorkspaceView::SourceControl)
        );
    }

    // The panel's reads tell a pane that its checkout changed, and an
    // unchanged digest says it did not.
    app.workspace.resize_viewport(2400.0);
    let pane = app
        .cards
        .iter()
        .find_map(|(&card, runtime)| matches!(runtime, CardRuntime::Repository(_)).then_some(card))
        .unwrap();
    let moved = |digest| {
        let previous = sidebar::SourceControlModel::ready(key.clone(), &snapshot).built_from(
            Arc::new(snapshot.clone()),
            Some(crate::repository::SnapshotDigest::fixture(1)),
        );
        source_control_ui::checkout_moved(
            Some(&previous),
            &Ok(SourceControlRead::Unchanged {
                digest: Some(crate::repository::SnapshotDigest::fixture(digest)),
            }),
        )
    };
    assert!(!moved(1));
    assert!(moved(2));
    assert!(app.mark_changed_panes(|changed| *changed == key));
    let Some(CardRuntime::Repository(runtime)) = app.cards.get(&pane) else {
        panic!("the pane that showed the change");
    };
    let reading = runtime.file_list_read_outstanding();
    drop(app.refresh_changed_panes());
    assert_eq!(
        app.refresh_ui.changed_panes.contains(&pane),
        reading,
        "read now, or once the read that may have missed it lands"
    );

    app.cancel_source_read();
    app.refresh_ui.source_reload = Default::default();
    let mut failed = || {
        app.refresh_ui.source_reload = Default::default();
        let started = Instant::now();
        let request = app.refresh_ui.source_generation;
        drop(app.source_control_loaded(key.clone(), request, Err("unreachable".into())));
        let due = app.refresh_ui.source_reload.due();
        due.expect("a failed device read is tried again") - started
    };
    assert!(failed() < Duration::from_secs(20), "soon at first");
    assert!(failed() >= Duration::from_secs(20), "then after a while");
    let source = app.sidebar_model.source_control.as_ref().unwrap();
    assert_eq!(source.failure(), Some("unreachable"));
    assert_eq!(
        source.data_state,
        sidebar::SidebarDataState::Ready,
        "over the rows it had"
    );

    // The runtime delivers the opening this asked for; here the test does.
    let (file, basis) = source
        .working_diff_target(
            &crate::repository::RepoPath::parse("a.txt").unwrap(),
            ChangeArea::Unstaged,
        )
        .unwrap();
    drop(
        app.update(Message::Repository(RepositoryAction::OpenWorkingDiff {
            card: pane,
            file,
            basis,
        })),
    );
    let Some(CardRuntime::Repository(runtime)) = app.cards.get(&pane) else {
        panic!("the pane that shows the change");
    };
    assert!(runtime.shows_diff());

    // Coming into view, a diff has its worktree read with the panel closed.
    for card in app.workspace.order().collect::<Vec<_>>() {
        drop(app.set_pane_inspector_open(card, false));
    }
    app.settle_pane_inspectors();
    drop(app.workspace.hide_card(pane));
    app.cancel_source_read();
    drop(app.catch_up_shown_changes());
    drop(app.schedule_device_source_read());
    assert_eq!(app.refresh_ui.source_reload.due(), None);
    drop(app.workspace.show_card(pane));
    assert!(app.catch_up_shown_changes().is_some());
    assert!(app.refresh_ui.source_reload.due().is_some());
}
