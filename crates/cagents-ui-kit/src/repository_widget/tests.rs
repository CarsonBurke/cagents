use super::retained_save_tests::Checkout;
use crate::diff_view::DiffSyntax;
/// Only Save-owning tests use this physical read fixture. The returned
/// Checkout owns the original checkout and its recovery parent throughout every lazy Task lifetime.
fn save_fixture(
    card: CardId,
    name: &str,
    text: &str,
) -> (Checkout, RepositoryRuntime, AsyncIdentity) {
    save_fixture_with_source(card, name, name, text)
}

fn save_fixture_with_source(
    card: CardId,
    name: &str,
    source: &str,
    text: &str,
) -> (Checkout, RepositoryRuntime, AsyncIdentity) {
    let directory = Checkout::new();
    std::fs::write(directory.path().join(source), text).unwrap();
    if name != source {
        std::os::unix::fs::symlink(source, directory.path().join(name)).unwrap();
    }
    let mut runtime = RepositoryRuntime::new(RepositoryView {
        project: ProjectId::new(),
        repository: directory.path().to_owned(),
        worktree: directory.path().to_owned(),
        selected_file: None,
        reveal: None,
    });
    runtime.files = FileListState::Ready(vec![RepositoryFile {
        path: name.into(),
        unstaged: true,
        status: Some(" M".into()),
        ..RepositoryFile::default()
    }]);
    drop(runtime.open_file(card, name.into()));
    let identity = runtime.current_identity(card, name.into());
    let read = crate::editor::read_file_at(
        directory.path(),
        Path::new(name),
        crate::editor::PdfTone::Original,
        None,
    )
    .unwrap();
    drop(runtime.update(RepositoryAction::FileLoadedAt {
        identity: identity.clone(),
        result: Ok(Box::new(read)),
    }));
    assert_eq!(runtime.editor_text().as_deref(), Some(text));
    assert!(runtime.configure_save_recovery(Default::default(), vec![directory.path().to_owned()]));
    (directory, runtime, identity)
}

fn save_warning_fixture(card: CardId) -> (Checkout, RepositoryRuntime) {
    let (directory, mut runtime, identity) = save_fixture(card, "notes.txt", "A\n");
    let DocumentState::Editable(document) = &mut runtime.document else {
        unreachable!()
    };
    document.revision = 2;
    document.active_save = Some(SaveTicket {
        id: 1,
        identity: identity.clone(),
        revision: 1,
        history_revision: u64::MAX,
        basis: None,
        snapshot_source: text_editor::Content::<cosmic::Renderer>::with_text("B\n").text_snapshot(),
        snapshot: "B\n".into(),
    });
    drop(runtime.update(RepositoryAction::SaveFinished {
        identity,
        ticket: 1,
        revision: 1,
        saved_text: "B\n".into(),
        result: Ok(SaveOutcome::Saved {
            content_hash: blake3::hash(b"B\n"),
            durability: SaveDurability::Unconfirmed {
                error: "injected parent sync failure".into(),
            },
        }),
    }));
    (directory, runtime)
}

async fn finish_navigation_task(runtime: &mut RepositoryRuntime, task: Task<RepositoryAction>) {
    drop(super::test_support::finish(runtime, task).await);
}

#[tokio::test]
async fn folder_editor_navigation_survives_saved_file_and_sqlite_restart() {
    if super::test_support::isolated_test(
        "repository_widget::tests::folder_editor_navigation_survives_saved_file_and_sqlite_restart",
    ) {
        return;
    }
    use crate::model::{CardKind, CardState, WorkspaceState};
    use crate::persistence::{SnapshotBase, StateStore};
    let directory = Checkout::new();
    let root = directory.path().canonicalize().unwrap();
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
    finish_navigation_task(&mut runtime, task).await;
    let task = runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    });
    drop(task);
    assert!(runtime.configure_save_recovery(Default::default(), vec![root.clone()]));
    let task = runtime.request_save(card, false);
    finish_navigation_task(&mut runtime, task).await;
    assert!(!runtime.is_dirty());
    let DocumentState::Editable(document) = &mut runtime.document else {
        panic!("editable file");
    };
    document.content.set_cursor(text_editor::Cursor {
        position: text_editor::Position { line: 2, column: 3 },
        selection: Some(text_editor::Position { line: 1, column: 2 }),
    });
    document
        .content
        .restore_scroll_position(text_editor::ScrollPosition {
            line: 1,
            vertical: 2.5,
            horizontal: 7.0,
        });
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
    finish_navigation_task(&mut reopened, task).await;
    assert_eq!(reopened.selected_path(), Some(Path::new("notes.txt")));
    assert_eq!(reopened.navigation(), Some(navigation));
    let DocumentState::Editable(document) = &reopened.document else {
        panic!("restored editor");
    };
    assert_eq!(
        document.content.text(),
        std::fs::read_to_string(root.join("notes.txt")).unwrap()
    );
    assert!(!reopened.is_dirty());
    assert_eq!(
        reopened.take_restored_editor_focus(card),
        Some(editor_focus_id(card))
    );
    assert!(reopened.take_restored_editor_focus(card).is_none());
}

#[tokio::test]
async fn restored_repository_navigation_installs_initial_git_status_without_losing_caret() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    run_git(root, ["init", "-q"]);
    std::fs::write(root.join("notes.txt"), "before\n").unwrap();
    run_git(root, ["add", "notes.txt"]);
    run_git(
        root,
        [
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ],
    );
    std::fs::write(root.join("notes.txt"), "after\n").unwrap();
    let view = RepositoryView {
        project: ProjectId::new(),
        repository: root.join(".git"),
        worktree: root.into(),
        selected_file: None,
        reveal: None,
    };
    let navigation = crate::model::RepositoryNavigation {
        project: view.project,
        worktree: view.worktree.clone(),
        selected_file: Some("notes.txt".into()),
        editor: Some(crate::model::EditorNavigation {
            caret: crate::model::EditorPosition { line: 0, column: 3 },
            selection: None,
            scroll_line: 0,
            scroll_vertical: 0.0,
            scroll_horizontal: 0.0,
        }),
    };
    let mut runtime = RepositoryRuntime::new(view);
    runtime.restore_navigation(&navigation);
    let task = runtime.initial_load(CardId::new());
    finish_navigation_task(&mut runtime, task).await;
    assert!(runtime.selected.as_ref().unwrap().unstaged);
    assert_eq!(runtime.diff_basis, DiffBasis::IndexToWorktree);
    assert_eq!(
        runtime.navigation().unwrap().editor.unwrap().caret,
        navigation.editor.unwrap().caret
    );
}

/// A restored pane comes back in Edit, where no comparison is on screen,
/// yet the editor marks the lines the working tree added to the index. The
/// baseline it marks them against is read as the pane appears, not when the
/// reader first visits Diff.
#[tokio::test]
async fn restored_editor_marks_uncommitted_lines_without_visiting_the_diff() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    run_git(root, ["init", "-q"]);
    std::fs::write(root.join("notes.txt"), "one\ntwo\nthree\n").unwrap();
    run_git(root, ["add", "notes.txt"]);
    run_git(
        root,
        [
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ],
    );
    std::fs::write(root.join("notes.txt"), "one\nchanged\nthree\nadded\n").unwrap();
    let view = RepositoryView {
        project: ProjectId::new(),
        repository: root.join(".git"),
        worktree: root.into(),
        selected_file: None,
        reveal: None,
    };
    let navigation = crate::model::RepositoryNavigation {
        project: view.project,
        worktree: view.worktree.clone(),
        selected_file: Some("notes.txt".into()),
        editor: None,
    };
    use cosmic::iced::futures::StreamExt;
    // Every follow-up runs, as in the application: the comparison is one.
    async fn settle(runtime: &mut RepositoryRuntime, task: Task<RepositoryAction>) {
        let mut tasks = vec![task];
        while let Some(task) = tasks.pop() {
            if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                while let Some(action) = stream.next().await {
                    if let iced::runtime::Action::Output(action) = action {
                        tasks.push(runtime.update(action));
                    }
                }
            }
        }
    }
    let card = CardId::new();
    let mut runtime = RepositoryRuntime::new(view);
    runtime.restore_navigation(&navigation);
    let task = runtime.initial_load(card);
    settle(&mut runtime, task).await;
    assert_eq!(runtime.source_surface, SourceSurface::Editor);
    assert!(matches!(runtime.document, DocumentState::Editable(_)));
    assert_eq!(
        runtime.diff_model().map(|model| &*model.before),
        Some("one\ntwo\nthree\n"),
        "the index baseline is read for the restored editor"
    );
    // The application drives the live-buffer comparison after every action.
    // Git has just compared this very text.
    drop(runtime.working_diff_task(card));
    assert_eq!(runtime.working_diff.timer, None);
    assert!(runtime.working_annotations_current());
    assert_eq!(runtime.working_diff.additions, vec![1, 3]);
}

/// The request a file's working-tree comparison is loading under.
fn loading_working_request(runtime: &RepositoryRuntime) -> Option<u64> {
    match runtime.diff_state(&DiffBasis::IndexToWorktree) {
        Some(DiffState::Loading { request, .. }) => Some(*request),
        _ => None,
    }
}

/// Edit reads the working-tree comparison only for its markers, so one that
/// lands there leaves the reader's scroll where it is. Diff renders the
/// comparison, so one landing there still places its rows.
#[test]
fn a_comparison_landing_in_edit_keeps_the_editor_scroll() {
    let text = (0..200)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();
    for surface in [SourceSurface::Editor, SourceSurface::Diff] {
        let card = CardId::new();
        let (mut runtime, identity) = RepositoryRuntime::open_fixture(card, "notes.txt", &text);
        let request = loading_working_request(&runtime).expect("the editor reads its baseline");
        runtime.source_surface = surface;
        // The reader scrolled after the surface last recorded its viewport.
        let scrolled = text_editor::ScrollPosition {
            line: 120,
            vertical: 3.0,
            horizontal: 12.0,
        };
        let DocumentState::Editable(document) = &mut runtime.document else {
            panic!("native buffer")
        };
        document.content.restore_scroll_position(scrolled);
        assert_ne!(runtime.viewports.editor, scrolled);
        let task = runtime.update(RepositoryAction::DiffLoaded {
            identity,
            basis: DiffBasis::IndexToWorktree,
            request,
            content: Box::new(staged_text_diff(crate::diff_view::build_diff("", &text))),
        });
        assert!(runtime.diff_model().is_some(), "{surface:?}");
        let DocumentState::Editable(document) = &runtime.document else {
            panic!("native buffer")
        };
        assert_eq!(document.content.scroll_position(), scrolled, "{surface:?}");
        assert_eq!(
            task.units() > 0,
            surface == SourceSurface::Diff,
            "only Diff scrolls to the rows that arrived"
        );
    }
}

/// Preview mounts no editor, but the markers are wanted again on the way
/// back to Edit, so the working-tree comparison keeps loading. A comparison
/// against another basis is Diff's alone and is cancelled.
#[test]
fn preview_keeps_the_editor_baseline_loading_and_cancels_other_comparisons() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.md", "# Notes\n");
    let request = loading_working_request(&runtime).expect("the editor reads its baseline");
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert_eq!(loading_working_request(&runtime), Some(request));
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: false,
    }));
    assert_eq!(loading_working_request(&runtime), Some(request));

    runtime.diff_basis = DiffBasis::HeadToIndex;
    runtime.set_diff_state(
        DiffBasis::HeadToIndex,
        DiffState::Loading {
            request: request + 1,
            cancellation: CancellationToken::new(),
        },
    );
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert!(runtime.diff_state(&DiffBasis::HeadToIndex).is_none());
    assert!(loading_working_request(&runtime).is_none());
}

#[tokio::test]
async fn dedicated_file_navigation_restore_finishes_loading_without_a_file_list() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("notes.txt"), "saved").unwrap();
    let view = RepositoryView {
        project: ProjectId::new(),
        repository: directory.path().into(),
        worktree: directory.path().into(),
        selected_file: Some("notes.txt".into()),
        reveal: None,
    };
    let navigation = crate::model::RepositoryNavigation {
        project: view.project,
        worktree: view.worktree.clone(),
        selected_file: view.selected_file.clone(),
        editor: None,
    };
    let mut runtime = RepositoryRuntime::new(view);
    runtime.restore_navigation(&navigation);
    let task = runtime.initial_load(CardId::new());
    finish_navigation_task(&mut runtime, task).await;
    assert!(matches!(runtime.files, FileListState::Ready(_)));
    assert!(matches!(runtime.document, DocumentState::Editable(_)));
    assert_eq!(runtime.selected_path(), Some(Path::new("notes.txt")));
}

#[test]
fn restored_editor_navigation_rejects_other_recipes_and_escaping_paths() {
    let card = CardId::new();
    let (runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "saved");
    let navigation = runtime.navigation().unwrap();
    for variant in 0..4 {
        let mut changed = navigation.clone();
        match variant {
            0 => changed.project = ProjectId::new(),
            1 => changed.worktree = "/other".into(),
            2 => changed.selected_file = Some("../outside".into()),
            _ => changed.selected_file = Some("/outside".into()),
        }
        let mut reopened = RepositoryRuntime::new(runtime.descriptor.clone());
        reopened.restore_navigation(&changed);
        assert!(reopened.restored_navigation.is_none());
    }
    let mut dedicated = runtime.descriptor.clone();
    dedicated.selected_file = Some("other.txt".into());
    let mut reopened = RepositoryRuntime::new(dedicated);
    reopened.restore_navigation(&navigation);
    assert!(reopened.restored_navigation.is_none());
}

#[tokio::test]
async fn restored_editor_caret_clamps_to_changed_file_and_never_applies_to_replacement() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    std::fs::write(root.join("notes.txt"), "é").unwrap();
    let card = CardId::new();
    let view = RepositoryView {
        project: ProjectId::new(),
        repository: root.clone(),
        worktree: root.clone(),
        selected_file: None,
        reveal: None,
    };
    let navigation = crate::model::RepositoryNavigation {
        project: view.project,
        worktree: root,
        selected_file: Some("notes.txt".into()),
        editor: Some(crate::model::EditorNavigation {
            caret: crate::model::EditorPosition {
                line: 99,
                column: 99,
            },
            selection: None,
            scroll_line: 0,
            scroll_vertical: 0.0,
            scroll_horizontal: 0.0,
        }),
    };
    let mut runtime = RepositoryRuntime::new_directory(view.clone());
    runtime.restore_navigation(&navigation);
    let task = runtime.initial_load(card);
    finish_navigation_task(&mut runtime, task).await;
    assert_eq!(
        runtime.navigation().unwrap().editor.unwrap().caret,
        crate::model::EditorPosition { line: 0, column: 2 }
    );
    let mut runtime = RepositoryRuntime::new_directory(view);
    runtime.restore_navigation(&navigation);
    let stale = runtime.initial_load(card);
    let replacement = runtime.open_file_entry(
        card,
        RepositoryFile {
            path: "missing.txt".into(),
            ..RepositoryFile::default()
        },
    );
    finish_navigation_task(&mut runtime, stale).await;
    finish_navigation_task(&mut runtime, replacement).await;
    assert_eq!(runtime.selected_path(), Some(Path::new("missing.txt")));
    assert!(runtime.pending_editor_navigation.is_none());
}

#[test]
fn shell_toolbar_actions_stay_in_the_header_when_find_is_open() {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};

    #[derive(Clone)]
    enum ShellMessage {
        Preview,
        Repository,
    }
    let card = CardId::new();
    let mut runtime = RepositoryRuntime::dirty_fixture(card);
    runtime.find_open = true;
    let renderer = headless_renderer();
    let mut toolbar = selected_file_toolbar_mapped_with(
        card,
        &runtime,
        Some(
            icon_button(Icon::Browser, "Shell preview")
                .on_press(ShellMessage::Preview)
                .into(),
        ),
        &crate::shortcut_hints::EditorChords::default(),
        TabFocus::default(),
        [false; 2],
        |_| ShellMessage::Repository,
    )
    .unwrap();
    let mut tree = Tree::new(toolbar.as_widget());
    let node = toolbar.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(600.0, 160.0)),
    );
    let nodes =
        toolbar
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let preview = nodes
        .root()
        .iter()
        .chain(nodes.children())
        .find(|node| node.node().label() == Some("Shell preview"))
        .expect("shell actions retain their accessible name");
    let bounds = preview.node().bounds().unwrap();
    assert!(bounds.y1 <= f64::from(crate::design::HEADER_CONTENT_HEIGHT));
    assert!(node.children()[1].bounds().y >= crate::design::HEADER_CONTENT_HEIGHT);
}

#[test]
fn retargeted_file_panes_reject_old_reads_even_after_returning_to_the_same_path() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("a.txt"), "old contents").unwrap();
    let card = crate::model::CardId::new();
    let view = RepositoryView {
        project: crate::model::ProjectId::new(),
        repository: directory.path().to_path_buf(),
        worktree: directory.path().to_path_buf(),
        selected_file: Some("a.txt".into()),
        reveal: None,
    };
    let mut runtime = RepositoryRuntime::new(view.clone());
    drop(runtime.initial_load(card));
    let old = RepositoryAction::FileLoaded {
        identity: runtime.current_identity(card, "a.txt".into()),
        result: crate::editor::load_file(
            directory.path(),
            Path::new("a.txt"),
            crate::editor::PdfTone::Original,
        ),
    };
    let mut other = view.clone();
    other.selected_file = Some("b.txt".into());
    drop(runtime.retarget_file(card, other));
    std::fs::write(directory.path().join("a.txt"), "new contents").unwrap();
    drop(runtime.retarget_file(card, view));
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity: runtime.current_identity(card, "a.txt".into()),
        result: crate::editor::load_file(
            directory.path(),
            Path::new("a.txt"),
            crate::editor::PdfTone::Original,
        ),
    }));
    assert_eq!(runtime.editor_text().as_deref(), Some("new contents"));
    drop(runtime.update(old));
    assert_eq!(runtime.editor_text().as_deref(), Some("new contents"));
    assert!(!runtime.inspector_context().can_back);
}

#[tokio::test]
async fn unavailable_explicit_file_protection_replaces_pixels_and_fences_old_reads() {
    if super::test_support::isolated_test(
        "repository_widget::tests::unavailable_explicit_file_protection_replaces_pixels_and_fences_old_reads",
    ) {
        return;
    }
    // Exercise production protection, which otherwise deliberately does
    // nothing in an uninitialized UI unit-test process.
    crate::worktree_cleanup::prepare_standalone_editor_protection();
    assert!(crate::device::selected().is_none());
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    image::RgbaImage::from_pixel(2, 2, image::Rgba([217, 0, 217, 255]))
        .save(root.join("old.png"))
        .unwrap();
    let card = CardId::new();
    let view = RepositoryView {
        project: ProjectId::new(),
        repository: root.clone(),
        worktree: root.clone(),
        selected_file: Some("old.png".into()),
        reveal: None,
    };
    let mut runtime = RepositoryRuntime::new_directory(view.clone());
    let task = runtime.initial_load(card);
    finish_navigation_task(&mut runtime, task).await;
    assert!(matches!(runtime.document, DocumentState::Image { .. }));
    assert!(runtime.original_read_attested);
    assert_eq!(
        runtime.worktree_protection.as_ref().unwrap().directory(),
        root
    );
    let old_watch = runtime.document_watch.as_ref().unwrap().id();
    let old_identity = runtime.current_identity(card, "old.png".into());
    let old_read = crate::editor::read_file_at(
        &root,
        Path::new("old.png"),
        crate::editor::PdfTone::Original,
        None,
    )
    .unwrap();
    let old_listing = AsyncIdentity {
        card,
        worktree: root.clone(),
        path: ".".into(),
        generation: runtime.file_list_generation,
    };
    assert!(runtime.accepts_selected(&old_identity));
    assert!(runtime.accepts_file_list(&old_listing));
    let missing = root.join("retired-history");
    assert_eq!(
        crate::worktree_cleanup::protect(&missing)
            .expect_err("the real guard must fail")
            .kind(),
        std::io::ErrorKind::NotFound
    );
    let target = RepositoryView {
        repository: missing.clone(),
        worktree: missing.clone(),
        selected_file: Some("image.png".into()),
        ..view.clone()
    };
    let task = runtime.retarget_file(card, target.clone());
    assert!(iced::runtime::task::into_stream(task).is_none());
    assert!(runtime.document_watch.is_none());
    let departed_wake = runtime.update(RepositoryAction::DocumentChanged {
        card,
        watch: old_watch,
    });
    // An empty batched Task can still expose an empty stream. Judge the
    // preserved document/read state rather than that container detail.
    assert!(!runtime.document_reading);
    assert!(!runtime.document_reload_pending);
    finish_navigation_task(&mut runtime, departed_wake).await;
    assert_eq!(runtime.descriptor, target);
    assert_eq!(runtime.selected_path(), Some(Path::new("image.png")));
    let DocumentState::Failed { path, message } = &runtime.document else {
        panic!("a refused file must replace the old image preview")
    };
    assert_eq!(*path, missing.join("image.png"));
    assert!(message.contains(&path.display().to_string()));
    assert!(message.contains("on this device"));
    assert!(
        message.contains(&std::io::Error::from(std::io::ErrorKind::NotFound).to_string())
            || message.contains("os error 2")
    );
    let failure = message.clone();
    // Failure retains the previous directory lease until the pane can
    // acquire a replacement; it does not pretend the new lease succeeded.
    assert_eq!(
        runtime.worktree_protection.as_ref().unwrap().directory(),
        root
    );
    assert!(!runtime.original_read_attested);
    assert!(runtime.original_editor_root.is_none());
    assert!(!runtime.accepts_selected(&old_identity));
    assert!(!runtime.accepts_file_list(&old_listing));
    drop(runtime.update(RepositoryAction::FileLoadedAt {
        identity: old_identity,
        result: Ok(Box::new(old_read)),
    }));
    assert_eq!(runtime.inspector_context().document_error, Some(failure));
    assert!(matches!(runtime.document, DocumentState::Failed { .. }));

    // Both a newly opened explicit pane and the folder-browser route
    // present the same concrete failure before scheduling a payload read.
    let mut fresh = RepositoryRuntime::new_directory(target.clone());
    assert!(iced::runtime::task::into_stream(fresh.initial_load(card)).is_none());
    assert!(matches!(&fresh.document, DocumentState::Failed { path, .. }
        if *path == missing.join("image.png")));
    let mut folder = RepositoryRuntime::new_directory(RepositoryView {
        selected_file: None,
        ..target.clone()
    });
    assert!(iced::runtime::task::into_stream(folder.open_file(card, "image.png".into())).is_none());
    assert!(
        matches!(&folder.document, DocumentState::Failed { path, .. }
        if *path == missing.join("image.png"))
    );

    // A normal retry acquires the actual new directory and reads its own
    // image, rather than resurrecting the previous preview or root.
    std::fs::create_dir(&missing).unwrap();
    image::RgbaImage::from_pixel(3, 1, image::Rgba([0, 90, 0, 255]))
        .save(missing.join("image.png"))
        .unwrap();
    let task = runtime.initial_load(card);
    finish_navigation_task(&mut runtime, task).await;
    assert!(matches!(
        runtime.document,
        DocumentState::Image {
            ref image,
            ..
        } if image.width == 3 && image.height == 1
    ));
    assert_eq!(
        runtime.worktree_protection.as_ref().unwrap().directory(),
        missing
    );
    assert!(runtime.original_read_attested);

    // The same error context applies when the directory lease succeeds
    // but the requested file itself is absent.
    let absent = RepositoryView {
        selected_file: Some("absent.png".into()),
        ..target
    };
    let task = runtime.retarget_file(card, absent);
    finish_navigation_task(&mut runtime, task).await;
    assert!(
        matches!(&runtime.document, DocumentState::Failed { path, message }
        if *path == missing.join("absent.png") && message.contains("on this device")
            && message.contains("os error 2"))
    );

    // A failed new target cannot relax the existing unsaved-buffer fence.
    std::fs::write(root.join("notes.txt"), "unsaved baseline").unwrap();
    let text_view = RepositoryView {
        selected_file: Some("notes.txt".into()),
        ..view
    };
    let task = runtime.retarget_file(card, text_view.clone());
    finish_navigation_task(&mut runtime, task).await;
    assert!(matches!(runtime.document, DocumentState::Editable(_)));
    assert_eq!(runtime.selected_path(), Some(Path::new("notes.txt")));
    assert_eq!(runtime.editor_text().as_deref(), Some("unsaved baseline"));
    assert!(runtime.editable_surface_visible());
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    }));
    assert!(runtime.is_dirty());
    let text = runtime.editor_text();
    let task = runtime.retarget_file(
        card,
        RepositoryView {
            worktree: root.join("another-missing-root"),
            selected_file: Some("image.png".into()),
            ..text_view.clone()
        },
    );
    assert!(iced::runtime::task::into_stream(task).is_none());
    assert_eq!(runtime.descriptor, text_view);
    assert_eq!(runtime.editor_text(), text);
    assert!(runtime.is_dirty());
}
use std::collections::BTreeSet;

use crate::lsp::{LspCompletionEdit, LspRange, LspSnippet, LspSnippetStop};
use crate::model::ProjectId;

/// A runtime whose working-tree comparison describes the live buffer.
///
/// The file is open for editing and the index baseline is known, which is
/// what keeps that comparison in step with unsaved edits and what lets the
/// editor tint the lines the author added.
pub(super) fn working_diff_runtime(
    card: CardId,
    before: &str,
    after: &str,
) -> (RepositoryRuntime, AsyncIdentity) {
    let (mut runtime, identity) = RepositoryRuntime::lsp_open_fixture(card, after);
    runtime.source_surface = SourceSurface::Diff;
    let model = crate::diff_view::build_diff(before, after);
    runtime.working_diff.additions = added_source_lines(&model);
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(model)),
    );
    runtime.working_diff.applied = runtime.wanted_working_diff();
    runtime.working_diff.desired = runtime.wanted_working_diff();
    (runtime, identity)
}

/// #5824: a file with nothing uncommitted has no comparison from Git, yet the
/// text read from disk is what the index holds, so its typed lines are marked
/// as they are typed and stay marked until Git compares the saved file.
#[test]
fn lines_typed_into_a_clean_file_are_marked_before_it_is_saved() {
    let card = CardId::new();
    for listed in [true, false] {
        let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "one\ntwo\n");
        let clean = RepositoryFile {
            path: "notes.txt".into(),
            ..RepositoryFile::default()
        };
        runtime.selected = Some(clean.clone());
        runtime.files = FileListState::Ready(if listed { vec![clean] } else { Vec::new() });
        runtime.diff_basis = DiffBasis::HeadToIndex;
        runtime.source_surface = SourceSurface::Editor;
        drop(runtime.working_diff_task(card));
        assert_eq!(runtime.wanted_working_diff(), None, "nothing is typed yet");

        let edit = |runtime: &mut RepositoryRuntime, edit| {
            drop(runtime.update(RepositoryAction::EditorAction {
                card,
                action: text_editor::Action::Edit(edit),
            }));
            drop(runtime.working_diff_task(card));
        };
        edit(&mut runtime, text_editor::Edit::Insert('x'));
        let wanted = runtime.wanted_working_diff();
        assert_eq!(wanted.is_some(), listed, "an ignored file is not marked");
        let Some((_, _, baseline)) = wanted else {
            continue;
        };
        assert_eq!(&*baseline, "one\ntwo\n");

        runtime.working_diff.deadline = Some(Instant::now());
        let ticket = runtime.working_diff.timer.expect("the marks are due");
        let task = runtime.start_working_diff(card, ticket);
        let completion = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                use cosmic::iced::futures::StreamExt;
                let mut stream = iced::runtime::task::into_stream(task).unwrap();
                loop {
                    if let Some(iced::runtime::Action::Output(action)) = stream.next().await {
                        break action;
                    }
                }
            });
        drop(runtime.update(completion));
        assert!(runtime.working_annotations_current());
        assert_eq!(runtime.working_diff.additions, vec![0]);

        // A save marks the file changed before Git has compared it again.
        if let DocumentState::Editable(document) = &mut runtime.document {
            document.saved_text = document.content.text();
            document.dirty = false;
        }
        runtime.selected.as_mut().unwrap().unstaged = true;
        runtime.diff_basis = DiffBasis::IndexToWorktree;
        drop(runtime.working_diff_task(card));
        assert!(
            runtime.working_annotations_current(),
            "the marks stay while Git reads"
        );
        runtime.set_diff_state(
            DiffBasis::IndexToWorktree,
            DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
                "one\ntwo\n",
                "xone\ntwo\n",
            ))),
        );
        drop(runtime.working_diff_task(card));
        assert!(runtime.working_diff.clean_baseline.is_none());
        assert!(runtime.working_annotations_current());
        assert_eq!(runtime.working_diff.additions, vec![0]);
    }
}

/// The added-line tint only tells the truth while the comparison it came
/// from still describes the buffer, so an edit has to retire it until the
/// next working diff lands.
#[test]
fn editing_the_working_source_retires_the_added_line_tint() {
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "removed\nkept\n", "added\nkept\n");
    // The tint belongs to the buffer the author is typing into, which is
    // the Edit surface. Diff renders the comparison instead.
    runtime.source_surface = SourceSurface::Editor;
    assert_eq!(runtime.working_diff.additions, vec![0]);
    assert!(runtime.working_annotations_current());
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Move(text_editor::Motion::DocumentStart),
    }));
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Select(text_editor::Motion::End),
    }));
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("native buffer")
    };
    assert_eq!(document.content.selection().as_deref(), Some("added"));
    // IME commits and clipboard paste both take this exact action path.
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new("café".into()))),
    }));
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("native buffer")
    };
    assert_eq!(document.content.text(), "café\nkept\n");
    assert_eq!(document.saved_text, "added\nkept\n");
    assert!(document.dirty);
    assert_eq!(&*runtime.diff_model().unwrap().before, "removed\nkept\n");
    assert!(
        !runtime.working_annotations_current(),
        "a tint drawn from a superseded comparison must go out with it"
    );
}

/// The comparison surface mounts no buffer, so an editor action arriving
/// while it is up is a stale message from a surface that is gone.
#[test]
fn the_comparison_surface_takes_no_editor_actions() {
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "old\n", "working\n");
    for basis in [
        DiffBasis::IndexToWorktree,
        DiffBasis::HeadToIndex,
        DiffBasis::CommitToParent {
            oid: fixture_oid(1),
            parent: Some(fixture_oid(2)),
        },
    ] {
        runtime.diff_basis = basis.clone();
        runtime.set_diff_state(
            basis,
            DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
                "old\n",
                "historic\n",
            ))),
        );
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
        }));
        let DocumentState::Editable(document) = &runtime.document else {
            panic!("native buffer")
        };
        assert_eq!(document.content.text(), "working\n");
        assert!(!document.dirty);
        assert!(runtime.editor_focus_target(card).is_none());
    }
}

#[test]
fn working_diff_worker_matches_the_native_source_and_leaves_the_editor_alone() {
    use cosmic::iced::futures::StreamExt;

    for cancelled in [false, true] {
        let card = CardId::new();
        let baseline = "xlet café = \"😀\";\nsecond\r\n\rthird\rfourth";
        let saved = "let café = \"😀\";\r\nsecond\n\rthird\rfourth\n";
        let after = "xlet café = \"😀\";\r\nsecond\n\rthird\rfourth\n";
        let (mut runtime, _) = working_diff_runtime(card, baseline, saved);
        runtime.set_lsp_document(None);
        runtime.source_surface = SourceSurface::Editor;
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
        }));
        runtime.source_surface = SourceSurface::Diff;
        runtime.working_diff.applied = None;
        runtime.working_diff.gutter_applied = None;
        drop(runtime.working_diff_task(card));
        let ticket = runtime.working_diff.timer.unwrap();
        runtime.working_diff.deadline = Some(Instant::now());
        let editor_state = |runtime: &RepositoryRuntime| {
            let DocumentState::Editable(document) = &runtime.document else {
                panic!("native buffer")
            };
            (
                document.saved_text.clone(),
                document.saved_history_revision,
                document.dirty,
                document.revision,
                document.history.revision(),
                document.content.cursor(),
            )
        };
        let original_state = editor_state(&runtime);
        assert!(runtime.is_dirty());

        let task = runtime.start_working_diff(card, ticket);
        assert_eq!(editor_state(&runtime), original_state);
        if cancelled {
            runtime
                .working_diff
                .active
                .as_ref()
                .unwrap()
                .cancellation
                .cancel();
        }

        let executor = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let completion = executor.block_on(async {
            let mut stream = iced::runtime::task::into_stream(task).unwrap();
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(action) = action {
                    return action;
                }
            }
            panic!("the diff worker must return its completion")
        });
        let RepositoryAction::WorkingDiffLoaded { result, .. } = &completion else {
            panic!("working diff completion")
        };
        if cancelled {
            assert!(matches!(result, Ok(None)));
        } else {
            let Ok(Some(WorkingDiffOutcome::Full(model))) = result else {
                panic!("expected full working diff outcome in Diff surface, got {result:?}");
            };
            let expected = crate::diff_view::build_diff(baseline, after);
            for marker in ["[LF]", "[CRLF]", "[no newline]"] {
                assert!(
                    expected
                        .inline_rows
                        .iter()
                        .any(|row| expected.inline_text(row).ends_with(marker))
                );
            }
            assert_eq!(model.line_counts, expected.line_counts);
            assert_eq!(model.inline_rows, expected.inline_rows);
            assert_eq!(model.split_rows, expected.split_rows);
        }
        drop(runtime.update(completion));
        if !cancelled {
            assert!(runtime.working_annotations_current());
        }
        assert_eq!(editor_state(&runtime), original_state);
    }
}

#[test]
fn working_diff_coalesces_edits_and_rejects_cancelled_revision_results() {
    let card = CardId::new();
    let (mut runtime, identity) = working_diff_runtime(card, "old\n", "first\n");
    // Edits arrive from the Edit surface; the comparison surface mounts no
    // buffer to type into.
    runtime.source_surface = SourceSurface::Editor;
    runtime.working_diff.applied = None;
    drop(runtime.working_diff_task(card));
    let timer = runtime.working_diff.timer.unwrap();
    for _ in 0..20 {
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
        }));
        drop(runtime.working_diff_task(card));
        assert_eq!(runtime.working_diff.timer, Some(timer));
        assert!(runtime.working_diff.active.is_none());
    }
    runtime.working_diff.deadline = Some(Instant::now());
    drop(runtime.start_working_diff(card, timer));
    let active = runtime.working_diff.active.as_ref().unwrap();
    let revision = active.revision;
    let before = Arc::clone(&active.before);
    let cancellation = active.cancellation.clone();
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('y')),
    }));
    drop(runtime.working_diff_task(card));
    assert!(cancellation.is_cancelled());
    assert!(
        runtime.working_diff.timer.is_none(),
        "a cancelled CPU slot stays occupied until completion"
    );
    drop(runtime.finish_working_diff(
        identity.clone(),
        revision,
        timer,
        before.clone(),
        Ok(Some(WorkingDiffOutcome::Gutter(vec![0]))),
    ));
    assert!(runtime.working_diff.applied.is_none());
    assert!(runtime.working_diff.gutter_applied.is_none());
    let next = runtime.working_diff.timer.unwrap();
    runtime.working_diff.deadline = Some(Instant::now());
    drop(runtime.start_working_diff(card, next));
    let active = runtime.working_diff.active.as_ref().unwrap();
    let revision = active.revision;
    let before = Arc::clone(&active.before);
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("native buffer")
    };
    let text = document.content.text();
    let additions = diff_added_source_lines(&before, &text, &CancellationToken::new()).unwrap();
    drop(runtime.finish_working_diff(
        identity,
        revision,
        next,
        before,
        Ok(Some(WorkingDiffOutcome::Gutter(additions))),
    ));
    assert!(runtime.working_annotations_current());
    assert!(runtime.working_diff.timer.is_none());
    assert!(runtime.working_diff.active.is_none());
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("native buffer")
    };
    assert_eq!(document.content.text(), text);
}

#[test]
fn equal_baseline_bytes_from_a_new_basis_request_cannot_accept_an_old_worker() {
    let card = CardId::new();
    let (mut runtime, identity) = working_diff_runtime(card, "old\n", "new\n");
    runtime.working_diff.applied = None;
    drop(runtime.working_diff_task(card));
    let ticket = runtime.working_diff.timer.unwrap();
    runtime.working_diff.deadline = Some(Instant::now());
    drop(runtime.start_working_diff(card, ticket));
    let before = Arc::clone(&runtime.working_diff.active.as_ref().unwrap().before);
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
            "old\n", "new\n",
        ))),
    );
    drop(runtime.finish_working_diff(
        identity,
        0,
        ticket,
        before,
        Ok(Some(WorkingDiffOutcome::Full(Box::new(
            crate::diff_view::build_diff("old\n", "obsolete\n"),
        )))),
    ));
    let current = runtime.diff_model().unwrap();
    let (_, _, applied) = runtime.working_diff.applied.as_ref().unwrap();
    assert!(Arc::ptr_eq(applied, &current.before));
    assert_eq!(
        current.inline_text(current.inline_rows.last().unwrap()),
        "new"
    );
}

#[test]
fn unrelated_status_changes_do_not_invalidate_the_selected_diff() {
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "old\n", "new\n");
    let baseline = Arc::clone(&runtime.diff_model().unwrap().before);
    let FileListState::Ready(files) = &runtime.files else {
        panic!("file list")
    };
    let mut files = files.clone();
    let other = files
        .iter_mut()
        .find(|file| file.path == Path::new("other.txt"))
        .unwrap();
    other.staged = true;
    other.status = Some("MM".into());
    runtime.file_list_loading = true;
    runtime.background_file_refresh = true;
    let identity = AsyncIdentity {
        card,
        path: ".".into(),
        worktree: runtime.descriptor.worktree.clone(),
        generation: runtime.file_list_generation,
    };
    drop(runtime.update(RepositoryAction::FilesLoaded {
        identity,
        result: Ok(files),
    }));
    assert!(Arc::ptr_eq(
        &baseline,
        &runtime.diff_model().unwrap().before
    ));
    assert!(runtime.file(Path::new("other.txt")).unwrap().staged);
    assert!(runtime.working_annotations_current());
}

#[test]
fn status_refresh_after_our_save_keeps_the_visible_working_diff() {
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "old\n", "new\n");
    // SaveFinished updates the selected file before the next status read,
    // while the list can still contain its pre-save clean status.
    let selected = runtime.selected.clone().unwrap();
    let FileListState::Ready(files) = &mut runtime.files else {
        panic!("file list")
    };
    let previous = files
        .iter_mut()
        .find(|file| file.path == selected.path)
        .unwrap();
    previous.unstaged = false;
    previous.status = None;
    let mut refreshed = files.clone();
    let refreshed_file = refreshed
        .iter_mut()
        .find(|file| file.path == selected.path)
        .unwrap();
    *refreshed_file = selected;
    drop(runtime.refresh_visible(card));
    let identity = AsyncIdentity {
        card,
        path: ".".into(),
        worktree: runtime.descriptor.worktree.clone(),
        generation: runtime.file_list_generation,
    };
    drop(runtime.update(RepositoryAction::FilesLoaded {
        identity,
        result: Ok(refreshed),
    }));
    assert_eq!(runtime.source_surface, SourceSurface::Diff);
    assert!(runtime.working_annotations_current());
    assert!(
        matches!(
            runtime.diff_state(&DiffBasis::IndexToWorktree),
            Some(DiffState::Ready(_, _))
        ),
        "our own save must not replace the working diff with a loading screen"
    );
}

#[test]
fn branch_only_paths_open_read_only_and_keep_rename_identity_for_retry() {
    let card = CardId::new();
    let (mut runtime, identity) = working_diff_runtime(card, "old\n", "working\n");
    let basis = DiffBasis::MergeBaseToHead {
        base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        head: fixture_oid(1),
        merge_base: fixture_oid(2),
    };
    drop(runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: RepoPath::parse("deleted-or-renamed.txt").unwrap(),
        old_path: Some(RepoPath::parse("old-name.txt").unwrap()),
        basis: basis.clone(),
    }));
    assert!(!runtime.accepts_selected(&identity));
    assert!(matches!(runtime.document, DocumentState::None));
    assert!(!runtime.can_save());
    assert!(runtime.file(Path::new("deleted-or-renamed.txt")).is_none());
    assert_eq!(
        runtime.comparison_old_path(),
        Some(PathBuf::from("old-name.txt"))
    );
    assert_eq!(runtime.diff_basis, basis);
    assert_eq!(runtime.source_surface, SourceSurface::Diff);
    runtime.set_diff_state(
        basis.clone(),
        DiffState::ready(RenderedDiff::Error("retry".into())),
    );
    drop(runtime.update(RepositoryAction::RetryDiff { card }));
    assert!(matches!(
        runtime.diff_state(&basis),
        Some(DiffState::Loading { .. })
    ));
    assert_eq!(
        runtime.comparison_old_path(),
        Some(PathBuf::from("old-name.txt"))
    );
}

#[test]
fn commit_only_paths_open_read_only_and_keep_rename_identity_for_retry() {
    let card = CardId::new();
    let (mut runtime, identity) = working_diff_runtime(card, "old\n", "working\n");
    let basis = DiffBasis::CommitToParent {
        oid: fixture_oid(1),
        parent: Some(fixture_oid(2)),
    };
    drop(runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: RepoPath::parse("deleted-or-renamed.txt").unwrap(),
        old_path: Some(RepoPath::parse("old-name.txt").unwrap()),
        basis: basis.clone(),
    }));
    assert!(!runtime.accepts_selected(&identity));
    assert!(matches!(runtime.document, DocumentState::None));
    assert!(!runtime.can_save());
    assert!(runtime.file(Path::new("deleted-or-renamed.txt")).is_none());
    assert_eq!(
        runtime.comparison_old_path(),
        Some(PathBuf::from("old-name.txt"))
    );
    assert_eq!(runtime.diff_basis, basis);
    assert_eq!(runtime.source_surface, SourceSurface::Diff);
    runtime.set_diff_state(
        basis.clone(),
        DiffState::ready(RenderedDiff::Error("retry".into())),
    );
    drop(runtime.update(RepositoryAction::RetryDiff { card }));
    assert!(matches!(
        runtime.diff_state(&basis),
        Some(DiffState::Loading { .. })
    ));
    assert_eq!(
        runtime.comparison_old_path(),
        Some(PathBuf::from("old-name.txt"))
    );
}

/// Opens `path` as a push or a click does, and answers with what Git read.
fn read_committed(
    runtime: &mut RepositoryRuntime,
    card: CardId,
    path: &str,
    basis: &DiffBasis,
    (before, after): (&str, &str),
) {
    drop(runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: RepoPath::parse(path).unwrap(),
        old_path: None,
        basis: basis.clone(),
    }));
    let model = crate::diff_view::build_diff(before, after);
    runtime.set_diff_state(basis.clone(), DiffState::ready(staged_text_diff(model)));
}

pub(super) fn numbered(lines: std::ops::RangeInclusive<u32>) -> String {
    lines.map(|line| format!("line {line}\n")).collect()
}

/// The text of the first row on screen.
pub(super) fn top_text(runtime: &RepositoryRuntime) -> String {
    let Some(diff_layout::Anchor::Row { row, .. }) = runtime.current_diff_viewport().row else {
        panic!("a row is at the top");
    };
    let row = &runtime.diff_model().unwrap().inline_rows[row];
    let line = row.new_line.expect("a line of the new side") as usize;
    runtime
        .diff_model()
        .unwrap()
        .after
        .lines()
        .nth(line - 1)
        .unwrap()
        .to_owned()
}

/// A push to a pull request opens the file being read against another head.
/// The reader stays on their line, whose number the push may have changed.
#[test]
fn another_head_of_the_file_on_screen_keeps_the_line() {
    let card = CardId::new();
    let head = |head, merge_base| DiffBasis::PullRequest {
        number: 12,
        base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        head: fixture_oid(head),
        merge_base: fixture_oid(merge_base),
    };
    let new = numbered(1..=200);
    let pushed = format!("pushed 1\npushed 2\n{new}");
    let old = new.replace("line 90\n", "was 90\n");
    let base = old.replace("line 10\n", "was 10\n");
    // A new file, whose rows all are additions, a changed one, and ones whose
    // base moved as well.
    for (before, then) in [
        ("", ""),
        (&*old, &*old),
        (&*old, &*base),
        (&*old, "other\n"),
    ] {
        let (mut runtime, _) = diff_runtime(card);
        read_committed(&mut runtime, card, "read.txt", &head(1, 9), (before, &new));
        super::test_support::read_line(&mut runtime, card, 120);
        assert_eq!(top_text(&runtime), "line 120");

        drop(runtime.update(RepositoryAction::OpenCommittedFile {
            card,
            path: RepoPath::parse("read.txt").unwrap(),
            old_path: None,
            basis: head(2, 8),
        }));
        assert_eq!(top_text(&runtime), "line 120", "the rows stay meanwhile");
        assert!(
            !runtime.shows_comparison(),
            "and do not pass for the new ones"
        );
        let model = crate::diff_view::build_diff(then, &pushed);
        runtime.set_diff_state(head(2, 8), DiffState::ready(staged_text_diff(model)));
        assert_eq!(top_text(&runtime), "line 120");
        assert_eq!(
            runtime.diff_model().unwrap().after.lines().next(),
            Some("pushed 1")
        );
    }
}

#[test]
fn another_file_of_a_comparison_opens_on_its_own_place() {
    let card = CardId::new();
    let basis = |head| DiffBasis::MergeBaseToHead {
        base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        head: fixture_oid(head),
        merge_base: fixture_oid(9),
    };
    let new = numbered(1..=200);
    let old = [90, 120, 160].iter().fold(new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });
    let (mut runtime, _) = diff_runtime(card);
    read_committed(&mut runtime, card, "one.txt", &basis(1), (&old, &new));
    let first = runtime.diff_viewport.offset;
    super::test_support::read_line(&mut runtime, card, 120);
    let read = runtime.diff_viewport.offset;
    assert_ne!(first, read);

    read_committed(&mut runtime, card, "two.txt", &basis(2), (&old, &new));
    assert_eq!(
        runtime.diff_viewport.offset, first,
        "a file not read before opens at its first change"
    );
    read_committed(&mut runtime, card, "one.txt", &basis(2), (&old, &new));
    assert_eq!(
        top_text(&runtime),
        "line 120",
        "one read before where it was"
    );
}

/// What was on screen is found again by its text: agents edit a file in several
/// places while the reader is elsewhere, so no line keeps its number.
#[test]
fn a_file_that_changed_meanwhile_opens_on_the_line_it_was_left_at() {
    let card = CardId::new();
    let basis = |head| DiffBasis::MergeBaseToHead {
        base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        head: fixture_oid(head),
        merge_base: fixture_oid(9),
    };
    let new = numbered(1..=200);
    let old = [90, 120, 160].iter().fold(new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });
    let edited = format!("added\nadded\n{new}")
        .replace("line 100\n", "line 100\nadded\n")
        .replace("line 122\n", "")
        .replace("line 180\n", "line 180\nadded\n");

    let (mut runtime, _) = diff_runtime(card);
    read_committed(&mut runtime, card, "one.txt", &basis(1), (&old, &new));
    super::test_support::read_line(&mut runtime, card, 121);
    read_committed(&mut runtime, card, "two.txt", &basis(1), (&old, &new));
    read_committed(&mut runtime, card, "one.txt", &basis(2), (&old, &edited));
    assert_eq!(top_text(&runtime), "line 121");
    assert_eq!(runtime.diff_change, 3, "the change it is in");

    // A file never scrolled opens at its first change, wherever that is now.
    let first = runtime.first_change_offset().unwrap();
    read_committed(&mut runtime, card, "two.txt", &basis(2), (&old, &edited));
    assert_eq!(runtime.diff_viewport.offset, first);
}

/// Opening the same path in a different pull request must not apply the
/// previous pull request's retained diff anchor onto the new diff model.
#[test]
fn opening_same_path_in_another_pull_request_starts_at_first_change() {
    let card = CardId::new();
    let base_ref = ValidatedRefName::parse("refs/heads/main").unwrap();
    let pr1 = DiffBasis::PullRequest {
        number: 1,
        base_ref: base_ref.clone(),
        head: fixture_oid(1),
        merge_base: fixture_oid(9),
    };
    let pr2 = DiffBasis::PullRequest {
        number: 2,
        base_ref,
        head: fixture_oid(2),
        merge_base: fixture_oid(9),
    };
    let pr1_new = numbered(1..=450);
    let pr1_old = [100, 400].iter().fold(pr1_new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });
    let pr2_new = numbered(1..=60);
    let pr2_old = [5, 30].iter().fold(pr2_new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });

    let (mut runtime, _) = diff_runtime(card);
    read_committed(&mut runtime, card, "src/lib.rs", &pr1, (&pr1_old, &pr1_new));
    super::test_support::read_line(&mut runtime, card, 400);
    assert_eq!(top_text(&runtime), "line 400");
    assert!(runtime.diff_viewport.offset > 0.0);

    drop(runtime.update(RepositoryAction::BackToFiles { card }));

    read_committed(&mut runtime, card, "src/lib.rs", &pr2, (&pr2_old, &pr2_new));
    assert_eq!(
        runtime.diff_viewport.offset,
        runtime.first_change_offset().unwrap(),
        "PR #2 must start at its first change instead of PR #1's stale offset"
    );
    assert_eq!(runtime.diff_change, 0);
    assert_eq!(runtime.change_target(true), Some(1));
    assert!(!runtime.ends_changes(true));
    assert!(runtime.ends_changes(false));
    drop(runtime.update(RepositoryAction::NextChange { card }));
    assert_eq!(runtime.diff_change, 1);
}

/// Switching a pull request file between its full diff and changes-since-viewed
/// across navigation must not leak one basis's diff viewport onto the other.
#[test]
fn switching_pull_request_basis_between_full_and_since_viewed_does_not_leak_viewport() {
    let card = CardId::new();
    let full = DiffBasis::PullRequest {
        number: 7,
        base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        head: fixture_oid(2),
        merge_base: fixture_oid(9),
    };
    let since = DiffBasis::PullRequestSince {
        number: 7,
        head: fixture_oid(2),
        viewed: fixture_oid(1),
    };
    let new = numbered(1..=200);
    let full_old = [20, 160].iter().fold(new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });
    let since_old = [5, 30].iter().fold(new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });

    let (mut runtime, _) = diff_runtime(card);
    read_committed(&mut runtime, card, "src/lib.rs", &full, (&full_old, &new));
    super::test_support::read_line(&mut runtime, card, 160);
    assert_eq!(top_text(&runtime), "line 160");

    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    read_committed(&mut runtime, card, "src/lib.rs", &since, (&since_old, &new));
    assert_eq!(
        runtime.diff_viewport.offset,
        runtime.first_change_offset().unwrap()
    );
    assert_eq!(runtime.diff_change, 0);
    assert_eq!(runtime.change_target(true), Some(1));
    assert!(!runtime.ends_changes(true));

    // And back in the other direction: since-viewed's offset must not leak into
    // the full pull request diff.
    super::test_support::read_line(&mut runtime, card, 150);
    assert_eq!(top_text(&runtime), "line 150");
    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    read_committed(&mut runtime, card, "src/lib.rs", &full, (&full_old, &new));
    assert_eq!(
        runtime.diff_viewport.offset,
        runtime.first_change_offset().unwrap()
    );
    assert_eq!(runtime.diff_change, 0);
    assert_eq!(runtime.change_target(true), Some(1));
    assert!(!runtime.ends_changes(true));
}

/// Reopening a pull request's file returns to the place it was left at: to the
/// very row on the same head, and to the line's new row after a push. One
/// pointed at another base branch starts at the first change.
#[test]
fn reopening_same_pull_request_and_basis_retains_viewport() {
    let card = CardId::new();
    let main_ref = ValidatedRefName::parse("refs/heads/main").unwrap();
    let release_ref = ValidatedRefName::parse("refs/heads/release").unwrap();
    let pr_head1 = DiffBasis::PullRequest {
        number: 7,
        base_ref: main_ref.clone(),
        head: fixture_oid(1),
        merge_base: fixture_oid(9),
    };
    let pr_head2 = DiffBasis::PullRequest {
        number: 7,
        base_ref: main_ref,
        head: fixture_oid(2),
        merge_base: fixture_oid(8),
    };
    let pr_retargeted = DiffBasis::PullRequest {
        number: 7,
        base_ref: release_ref,
        head: fixture_oid(2),
        merge_base: fixture_oid(7),
    };
    let new = numbered(1..=200);
    let old = [20, 120, 160].iter().fold(new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });

    let (mut runtime, _) = diff_runtime(card);
    read_committed(&mut runtime, card, "src/lib.rs", &pr_head1, (&old, &new));
    let first = runtime.diff_viewport.offset;
    super::test_support::read_line(&mut runtime, card, 120);
    let saved_offset = runtime.diff_viewport.offset;
    let saved_change = runtime.diff_change;
    assert_eq!(top_text(&runtime), "line 120");
    assert_ne!(saved_offset, first);

    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    read_committed(&mut runtime, card, "src/lib.rs", &pr_head1, (&old, &new));
    assert_eq!(top_text(&runtime), "line 120");
    assert_eq!(runtime.diff_viewport.offset, saved_offset);
    assert_eq!(runtime.diff_change, saved_change);

    // Head 1's row shows another line of head 2.
    let pushed = format!("added\nadded\n{new}");
    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    read_committed(&mut runtime, card, "src/lib.rs", &pr_head2, (&old, &pushed));
    assert_eq!(top_text(&runtime), "line 120");
    assert_eq!(runtime.diff_change, 2);

    // Retargeting the pull request to another base branch starts fresh.
    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    read_committed(
        &mut runtime,
        card,
        "src/lib.rs",
        &pr_retargeted,
        (&old, &new),
    );
    assert_eq!(runtime.diff_viewport.offset, first);
    assert_eq!(runtime.diff_change, 0);
}

/// After a push to a pull request, other files of that pull request keep their
/// saved places when returned to; if the push shrank a file past its saved
/// anchor row, reopening it starts cleanly at its first change.
#[test]
fn pull_request_other_file_retains_place_after_push_and_resets_if_shrunk() {
    let card = CardId::new();
    let pr = |head, merge_base| DiffBasis::PullRequest {
        number: 12,
        base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        head: fixture_oid(head),
        merge_base: fixture_oid(merge_base),
    };
    let long_new = numbered(1..=450);
    let long_old = [100, 350, 420].iter().fold(long_new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });
    let short_new = numbered(1..=60);
    let short_old = [5, 30].iter().fold(short_new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });

    let (mut runtime, _) = diff_runtime(card);
    read_committed(
        &mut runtime,
        card,
        "src/first.rs",
        &pr(1, 9),
        (&long_old, &long_new),
    );
    let first_offset = runtime.diff_viewport.offset;
    super::test_support::read_line(&mut runtime, card, 350);
    let saved_offset = runtime.diff_viewport.offset;
    let saved_change = runtime.diff_change;
    assert_eq!(top_text(&runtime), "line 350");
    assert_ne!(saved_offset, first_offset);
    assert_eq!(saved_change, 1);

    // Move to another file in the same pull request, then receive a push while
    // reading it.
    read_committed(
        &mut runtime,
        card,
        "src/second.rs",
        &pr(1, 9),
        (&long_old, &long_new),
    );
    super::test_support::read_line(&mut runtime, card, 100);
    read_committed(
        &mut runtime,
        card,
        "src/second.rs",
        &pr(2, 8),
        (&long_old, &long_new),
    );
    assert_eq!(top_text(&runtime), "line 100");

    // Returning to the first file on the pushed head keeps its place.
    read_committed(
        &mut runtime,
        card,
        "src/first.rs",
        &pr(2, 8),
        (&long_old, &long_new),
    );
    assert_eq!(top_text(&runtime), "line 350");
    assert_eq!(runtime.diff_viewport.offset, saved_offset);
    assert_eq!(runtime.diff_change, saved_change);

    // If a later push shrinks that file past its retained row, reopening it
    // falls back cleanly to its first change instead of stranding diff_change.
    read_committed(
        &mut runtime,
        card,
        "src/second.rs",
        &pr(2, 8),
        (&long_old, &long_new),
    );
    read_committed(
        &mut runtime,
        card,
        "src/first.rs",
        &pr(3, 8),
        (&short_old, &short_new),
    );
    assert_eq!(
        runtime.diff_viewport.offset,
        runtime.first_change_offset().unwrap()
    );
    assert_eq!(runtime.diff_change, 0);
    assert_eq!(runtime.change_target(true), Some(1));
    assert!(!runtime.ends_changes(true));
    assert!(runtime.ends_changes(false));
}

/// Changes-since-viewed retains a file's place when another commit is pushed
/// against the same viewed checkpoint, and starts fresh once the viewed
/// checkpoint itself advances.
#[test]
fn pull_request_since_viewed_retains_place_across_push_until_viewed_moves() {
    let card = CardId::new();
    let since = |head, viewed| DiffBasis::PullRequestSince {
        number: 7,
        head: fixture_oid(head),
        viewed: fixture_oid(viewed),
    };
    let new = numbered(1..=200);
    let old = [20, 120, 160].iter().fold(new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });

    let (mut runtime, _) = diff_runtime(card);
    read_committed(&mut runtime, card, "src/lib.rs", &since(2, 1), (&old, &new));
    let first = runtime.diff_viewport.offset;
    super::test_support::read_line(&mut runtime, card, 120);
    let saved_offset = runtime.diff_viewport.offset;
    let saved_change = runtime.diff_change;
    assert_eq!(top_text(&runtime), "line 120");
    assert_ne!(saved_offset, first);

    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    read_committed(&mut runtime, card, "src/lib.rs", &since(3, 1), (&old, &new));
    assert_eq!(top_text(&runtime), "line 120");
    assert_eq!(runtime.diff_viewport.offset, saved_offset);
    assert_eq!(runtime.diff_change, saved_change);

    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    read_committed(&mut runtime, card, "src/lib.rs", &since(4, 3), (&old, &new));
    assert_eq!(runtime.diff_viewport.offset, first);
    assert_eq!(runtime.diff_change, 0);
}

/// Retained diff anchors must not leak across a branch base-ref change or a
/// different commit parent, while reopening the same commit and parent keeps
/// its place.
#[test]
fn retained_viewport_does_not_leak_across_branch_base_or_commit_parent() {
    let card = CardId::new();
    let main_branch = DiffBasis::MergeBaseToHead {
        base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        head: fixture_oid(1),
        merge_base: fixture_oid(9),
    };
    let release_branch = DiffBasis::MergeBaseToHead {
        base_ref: ValidatedRefName::parse("refs/heads/release").unwrap(),
        head: fixture_oid(1),
        merge_base: fixture_oid(8),
    };
    let commit_p1 = DiffBasis::CommitToParent {
        oid: fixture_oid(5),
        parent: Some(fixture_oid(1)),
    };
    let commit_p2 = DiffBasis::CommitToParent {
        oid: fixture_oid(5),
        parent: Some(fixture_oid(2)),
    };
    let new = numbered(1..=200);
    let old = [20, 120, 160].iter().fold(new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });

    let (mut runtime, _) = diff_runtime(card);
    read_committed(&mut runtime, card, "src/lib.rs", &main_branch, (&old, &new));
    let first = runtime.diff_viewport.offset;
    super::test_support::read_line(&mut runtime, card, 120);
    assert_eq!(top_text(&runtime), "line 120");

    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    read_committed(
        &mut runtime,
        card,
        "src/lib.rs",
        &release_branch,
        (&old, &new),
    );
    assert_eq!(runtime.diff_viewport.offset, first);
    assert_eq!(runtime.diff_change, 0);

    // Same commit and parent retains its place; another parent of the same
    // merge commit starts at its first change.
    read_committed(&mut runtime, card, "src/lib.rs", &commit_p1, (&old, &new));
    super::test_support::read_line(&mut runtime, card, 120);
    let saved_offset = runtime.diff_viewport.offset;
    let saved_change = runtime.diff_change;
    assert_eq!(top_text(&runtime), "line 120");

    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    read_committed(&mut runtime, card, "src/lib.rs", &commit_p1, (&old, &new));
    assert_eq!(top_text(&runtime), "line 120");
    assert_eq!(runtime.diff_viewport.offset, saved_offset);
    assert_eq!(runtime.diff_change, saved_change);

    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    read_committed(&mut runtime, card, "src/lib.rs", &commit_p2, (&old, &new));
    assert_eq!(runtime.diff_viewport.offset, first);
    assert_eq!(runtime.diff_change, 0);
}

/// Retained diff anchors must not leak between a working-tree comparison and a
/// pull request comparison of the same path in either direction.
#[test]
fn retained_viewport_does_not_leak_between_working_tree_and_pull_request() {
    let card = CardId::new();
    let pr = DiffBasis::PullRequest {
        number: 7,
        base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        head: fixture_oid(1),
        merge_base: fixture_oid(9),
    };
    let long_new = numbered(1..=250);
    let long_old = [20, 180].iter().fold(long_new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });
    let short_new = numbered(1..=60);
    let short_old = [5, 30].iter().fold(short_new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });

    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", &long_new);
    let file = RepositoryFile {
        path: "notes.txt".into(),
        staged: true,
        unstaged: true,
        status: Some("MM".into()),
        ..RepositoryFile::default()
    };
    runtime.files = FileListState::Ready(vec![
        file.clone(),
        RepositoryFile {
            path: "other.txt".into(),
            staged: true,
            unstaged: true,
            status: Some("MM".into()),
            ..RepositoryFile::default()
        },
    ]);
    runtime.selected = Some(file.clone());

    read_committed(&mut runtime, card, "notes.txt", &pr, (&long_old, &long_new));
    super::test_support::read_line(&mut runtime, card, 180);
    assert_eq!(top_text(&runtime), "line 180");

    drop(runtime.update(RepositoryAction::OpenFile {
        card,
        path: "other.txt".into(),
    }));
    drop(runtime.update(RepositoryAction::OpenWorkingDiff {
        card,
        file,
        basis: DiffBasis::IndexToWorktree,
    }));
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
            &short_old, &short_new,
        ))),
    );
    assert_eq!(
        runtime.diff_viewport.offset,
        runtime.first_change_offset().unwrap()
    );
    assert_eq!(runtime.diff_change, 0);
    assert_eq!(runtime.change_target(true), Some(1));
    assert!(!runtime.ends_changes(true));

    // And in the other direction: IndexToWorktree must not leak into the PR.
    super::test_support::read_line(&mut runtime, card, 30);
    assert_eq!(top_text(&runtime), "line 30");
    drop(runtime.update(RepositoryAction::OpenFile {
        card,
        path: "other.txt".into(),
    }));
    read_committed(&mut runtime, card, "notes.txt", &pr, (&long_old, &long_new));
    assert_eq!(
        runtime.diff_viewport.offset,
        runtime.first_change_offset().unwrap()
    );
    assert_eq!(runtime.diff_change, 0);
    assert_eq!(runtime.change_target(true), Some(1));
    assert!(!runtime.ends_changes(true));
}

/// Switching directly from one pull request to another on the same path without
/// `BackToFiles` must not follow rows across pull requests or leak viewport.
#[test]
fn direct_transition_between_different_pull_requests_does_not_follow_or_leak_viewport() {
    let card = CardId::new();
    let base_ref = ValidatedRefName::parse("refs/heads/main").unwrap();
    let pr1 = DiffBasis::PullRequest {
        number: 1,
        base_ref: base_ref.clone(),
        head: fixture_oid(1),
        merge_base: fixture_oid(9),
    };
    let pr2 = DiffBasis::PullRequest {
        number: 2,
        base_ref,
        head: fixture_oid(2),
        merge_base: fixture_oid(9),
    };
    let pr1_new = numbered(1..=450);
    let pr1_old = [100, 400].iter().fold(pr1_new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });
    let pr2_new = numbered(1..=60);
    let pr2_old = [5, 30].iter().fold(pr2_new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });

    let (mut runtime, _) = diff_runtime(card);
    read_committed(&mut runtime, card, "src/lib.rs", &pr1, (&pr1_old, &pr1_new));
    super::test_support::read_line(&mut runtime, card, 400);
    assert_eq!(top_text(&runtime), "line 400");

    drop(runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: RepoPath::parse("src/lib.rs").unwrap(),
        old_path: None,
        basis: pr2.clone(),
    }));
    assert!(
        !runtime.shows_earlier_rows(),
        "PR #1's rows must not stand in for PR #2"
    );
    let model = crate::diff_view::build_diff(&pr2_old, &pr2_new);
    runtime.set_diff_state(pr2, DiffState::ready(staged_text_diff(model)));
    assert_eq!(
        runtime.diff_viewport.offset,
        runtime.first_change_offset().unwrap()
    );
    assert_eq!(runtime.diff_change, 0);
    assert_eq!(runtime.change_target(true), Some(1));
    assert!(!runtime.ends_changes(true));
}

/// Direct transitions across unrelated committed subjects on the same path
/// (e.g. Commit <-> PR, Branch <-> PR, Commit A -> Commit B, Commit -> Branch)
/// must not hand over rows or carry scroll offsets.
#[test]
fn direct_transition_across_unrelated_committed_subjects_starts_at_first_change() {
    let card = CardId::new();
    let base_ref = ValidatedRefName::parse("refs/heads/main").unwrap();
    let pr = DiffBasis::PullRequest {
        number: 5,
        base_ref: base_ref.clone(),
        head: fixture_oid(1),
        merge_base: fixture_oid(9),
    };
    let branch = DiffBasis::MergeBaseToHead {
        base_ref,
        head: fixture_oid(2),
        merge_base: fixture_oid(9),
    };
    let commit_a = DiffBasis::CommitToParent {
        oid: fixture_oid(3),
        parent: Some(fixture_oid(9)),
    };
    let commit_b = DiffBasis::CommitToParent {
        oid: fixture_oid(4),
        parent: Some(fixture_oid(3)),
    };
    let long_new = numbered(1..=450);
    let long_old = [100, 400].iter().fold(long_new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });
    let short_new = numbered(1..=60);
    let short_old = [5, 30].iter().fold(short_new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });

    for (from, to) in [
        (&pr, &commit_a),
        (&commit_a, &pr),
        (&pr, &branch),
        (&branch, &pr),
        (&commit_a, &commit_b),
        (&commit_a, &branch),
    ] {
        let (mut runtime, _) = diff_runtime(card);
        read_committed(
            &mut runtime,
            card,
            "src/lib.rs",
            from,
            (&long_old, &long_new),
        );
        super::test_support::read_line(&mut runtime, card, 400);
        assert_eq!(top_text(&runtime), "line 400");

        drop(runtime.update(RepositoryAction::OpenCommittedFile {
            card,
            path: RepoPath::parse("src/lib.rs").unwrap(),
            old_path: None,
            basis: to.clone(),
        }));
        assert!(
            !runtime.shows_earlier_rows(),
            "unrelated bases must not hand over rows: {from:?} -> {to:?}"
        );
        let model = crate::diff_view::build_diff(&short_old, &short_new);
        runtime.set_diff_state(to.clone(), DiffState::ready(staged_text_diff(model)));
        assert_eq!(
            runtime.diff_viewport.offset,
            runtime.first_change_offset().unwrap(),
            "{from:?} -> {to:?}"
        );
        assert_eq!(runtime.diff_change, 0, "{from:?} -> {to:?}");
        assert_eq!(runtime.change_target(true), Some(1), "{from:?} -> {to:?}");
        assert!(!runtime.ends_changes(true), "{from:?} -> {to:?}");
    }
}

/// Switching a working-tree file between unstaged (`IndexToWorktree`) and
/// staged (`HeadToIndex`) resets the diff viewport to the new basis's first
/// change while preserving the live editor's scroll position.
#[test]
fn switching_working_diff_basis_resets_diff_viewport_while_preserving_editor_scroll() {
    let card = CardId::new();
    let long_new = numbered(1..=250);
    let unstaged_old = [20, 180].iter().fold(long_new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });
    let staged_new = numbered(1..=60);
    let staged_old = [5, 30].iter().fold(staged_new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });

    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", &long_new);
    let file = RepositoryFile {
        path: "notes.txt".into(),
        staged: true,
        unstaged: true,
        status: Some("MM".into()),
        ..RepositoryFile::default()
    };
    runtime.files = FileListState::Ready(vec![
        file.clone(),
        RepositoryFile {
            path: "other.txt".into(),
            staged: true,
            unstaged: true,
            status: Some("MM".into()),
            ..RepositoryFile::default()
        },
    ]);
    runtime.selected = Some(file.clone());

    let editor_position = text_editor::ScrollPosition {
        line: 42,
        vertical: 6.0,
        horizontal: 18.0,
    };
    runtime.viewports.editor = editor_position;
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.content.restore_scroll_position(editor_position);
    }

    drop(runtime.update(RepositoryAction::OpenWorkingDiff {
        card,
        file: file.clone(),
        basis: DiffBasis::IndexToWorktree,
    }));
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
            &unstaged_old,
            &long_new,
        ))),
    );
    super::test_support::read_line(&mut runtime, card, 180);
    assert_eq!(top_text(&runtime), "line 180");
    assert_eq!(runtime.viewports.editor, editor_position);

    // Direct IndexToWorktree -> HeadToIndex on the same open file.
    drop(runtime.update(RepositoryAction::OpenWorkingDiff {
        card,
        file: file.clone(),
        basis: DiffBasis::HeadToIndex,
    }));
    runtime.set_diff_state(
        DiffBasis::HeadToIndex,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
            &staged_old,
            &staged_new,
        ))),
    );
    assert_eq!(
        runtime.diff_viewport.offset,
        runtime.first_change_offset().unwrap()
    );
    assert_eq!(runtime.diff_change, 0);
    assert_eq!(runtime.change_target(true), Some(1));
    assert!(!runtime.ends_changes(true));
    assert_eq!(runtime.viewports.editor, editor_position);

    // Across another file via retained_viewports: HeadToIndex -> other.txt -> IndexToWorktree.
    super::test_support::read_line(&mut runtime, card, 30);
    assert_eq!(top_text(&runtime), "line 30");
    drop(runtime.update(RepositoryAction::OpenFile {
        card,
        path: "other.txt".into(),
    }));
    drop(runtime.update(RepositoryAction::OpenWorkingDiff {
        card,
        file,
        basis: DiffBasis::IndexToWorktree,
    }));
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
            &unstaged_old,
            &long_new,
        ))),
    );
    assert_eq!(
        runtime.diff_viewport.offset,
        runtime.first_change_offset().unwrap()
    );
    assert_eq!(runtime.diff_change, 0);
    assert_eq!(runtime.change_target(true), Some(1));
    assert!(!runtime.ends_changes(true));
    assert_eq!(runtime.viewports.editor, editor_position);
}

/// Following a committed basis to a newer head while the previous comparison is
/// still loading must discard any pending non-first-change anchor from the old
/// basis so the new comparison opens at its first change.
#[test]
fn follow_committed_while_loading_resets_stale_pending_diff_anchor() {
    let card = CardId::new();
    let base_ref = ValidatedRefName::parse("refs/heads/main").unwrap();
    let shown = DiffBasis::MergeBaseToHead {
        base_ref: base_ref.clone(),
        head: fixture_oid(1),
        merge_base: fixture_oid(9),
    };
    let next = DiffBasis::MergeBaseToHead {
        base_ref,
        head: fixture_oid(2),
        merge_base: fixture_oid(9),
    };
    let old_new = numbered(1..=450);
    let old_before = [100, 400].iter().fold(old_new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });
    let next_new = numbered(1..=60);
    let next_before = [5, 30].iter().fold(next_new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });

    let (mut runtime, _) = diff_runtime(card);
    read_committed(
        &mut runtime,
        card,
        "src/lib.rs",
        &shown,
        (&old_before, &old_new),
    );
    super::test_support::read_line(&mut runtime, card, 400);
    assert_eq!(top_text(&runtime), "line 400");

    // Retain `shown`'s line-400 anchor and reopen `shown` without delivering its
    // diff yet so `shown` is still loading with a non-first-change pending anchor.
    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    drop(runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: RepoPath::parse("src/lib.rs").unwrap(),
        old_path: None,
        basis: shown.clone(),
    }));
    assert!(
        runtime
            .pending_diff_anchor
            .is_some_and(|anchor| !anchor.first_change)
    );

    let task = runtime.follow_committed(card, &shown, next.clone(), None);
    assert!(task.is_some());
    assert!(
        runtime
            .pending_diff_anchor
            .is_some_and(|anchor| anchor.first_change)
    );
    assert!(runtime.viewports.diff.iter().all(Option::is_none));

    let model = crate::diff_view::build_diff(&next_before, &next_new);
    runtime.set_diff_state(next, DiffState::ready(staged_text_diff(model)));
    assert_eq!(
        runtime.diff_viewport.offset,
        runtime.first_change_offset().unwrap()
    );
    assert_eq!(runtime.diff_change, 0);
    assert_eq!(runtime.change_target(true), Some(1));
    assert!(!runtime.ends_changes(true));
}

/// Where a comparison that was refused would have started is forgotten.
#[test]
fn a_refused_comparison_leaves_the_next_one_at_its_first_change() {
    let card = CardId::new();
    let basis = DiffBasis::CommitToParent {
        oid: fixture_oid(1),
        parent: None,
    };
    let new = numbered(1..=200);
    let old = new
        .replace("line 90\n", "was 90\n")
        .replace("line 160\n", "was 160\n");
    let (mut runtime, _) = diff_runtime(card);
    runtime.open_at("one.txt".into(), DiffStart::LastChange);
    drop(runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: RepoPath::parse("one.txt").unwrap(),
        old_path: None,
        basis: DiffBasis::IndexToWorktree,
    }));
    assert_ne!(runtime.selected_path(), Some(Path::new("one.txt")));
    read_committed(&mut runtime, card, "one.txt", &basis, (&old, &new));
    assert_eq!((runtime.change_count(), runtime.diff_change), (2, 0));
}

/// A comparison starts where it was asked to, whatever place the file was left
/// at, and a step from there goes to the change after or before it.
#[test]
fn a_comparison_opens_at_the_change_or_line_asked_for() {
    let card = CardId::new();
    let basis = DiffBasis::CommitToParent {
        oid: fixture_oid(1),
        parent: None,
    };
    let new = numbered(1..=200);
    let old = [90, 120, 160].iter().fold(new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });
    let (mut runtime, _) = diff_runtime(card);
    let mut open = |start: Option<DiffStart>, read: bool| {
        if let Some(start) = start {
            runtime.open_at("one.txt".into(), start);
        }
        if read {
            read_committed(&mut runtime, card, "one.txt", &basis, (&old, &new));
        } else {
            drop(runtime.update(RepositoryAction::OpenCommittedFile {
                card,
                path: RepoPath::parse("one.txt").unwrap(),
                old_path: None,
                basis: basis.clone(),
            }));
        }
        let ends = [false, true].map(|forward| runtime.ends_changes(forward));
        let steps = [false, true].map(|forward| runtime.change_target(forward));
        (runtime.diff_change, ends, steps)
    };
    let first = (0, [true, false], [None, Some(1)]);
    assert_eq!(open(None, true), first);
    let last = (2, [false, true], [Some(1), None]);
    assert_eq!(open(Some(DiffStart::LastChange), true), last);
    assert_eq!(open(Some(DiffStart::FirstChange), true), first);
    assert_eq!(open(Some(DiffStart::Line(120)), true).0, 1);
    assert_eq!(
        open(Some(DiffStart::FirstChange), false).1,
        [false; 2],
        "one still loading may have more changes"
    );
}

/// Threads measured, and lines wrapped, once a comparison is on screen move its
/// rows, not the change it opened at.
#[test]
fn rows_that_move_leave_a_comparison_at_the_change_it_opened_at() {
    let card = CardId::new();
    let basis = DiffBasis::CommitToParent {
        oid: fixture_oid(1),
        parent: None,
    };
    let long = "word ".repeat(200);
    let new = numbered(1..=200).replace("line 88\n", &format!("{long}\n"));
    let old = [90, 120, 160].iter().fold(new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });
    let (mut runtime, _) = diff_runtime(card);
    runtime.open_at("one.rs".into(), DiffStart::LastChange);
    read_committed(&mut runtime, card, "one.rs", &basis, (&old, &new));
    let at_last = |runtime: &RepositoryRuntime| {
        assert_eq!(runtime.diff_change, 2);
        assert_eq!(
            [false, true].map(|forward| runtime.change_target(forward)),
            [Some(1), None]
        );
    };
    at_last(&runtime);
    let opened = runtime.diff_viewport.offset;
    drop(runtime.set_diff_annotation_heights(DiffMode::Inline, 60.0, &[(1, 90.0)]));
    assert_ne!(runtime.diff_viewport.offset, opened);
    at_last(&runtime);
    drop(runtime.update(RepositoryAction::ToggleDiffWrap { card }));
    wrap_diff_at(&mut runtime, card, 300.0);
    at_last(&runtime);
    drop(runtime.update(RepositoryAction::ToggleDiffWrap { card }));
    at_last(&runtime);

    // The reader's own scrolling goes by what is on screen again.
    runtime.diff_viewport.offset = 0.0;
    assert_eq!(runtime.change_target(true), Some(0));
}

/// A push while the file is still being read opens it again, where it was
/// asked to start. Another file opens where it always does.
#[test]
fn a_push_before_the_first_rows_keeps_where_a_comparison_starts() {
    let card = CardId::new();
    let [before, after] = [1, 2].map(|head| DiffBasis::CommitToParent {
        oid: fixture_oid(head),
        parent: None,
    });
    let new = numbered(1..=200);
    let old = [90, 160].iter().fold(new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });
    for (path, change) in [("one.txt", 1), ("two.txt", 0)] {
        let (mut runtime, _) = diff_runtime(card);
        runtime.open_at("one.txt".into(), DiffStart::LastChange);
        drop(runtime.update(RepositoryAction::OpenCommittedFile {
            card,
            path: RepoPath::parse("one.txt").unwrap(),
            old_path: None,
            basis: before.clone(),
        }));
        read_committed(&mut runtime, card, path, &after, (&old, &new));
        assert_eq!(runtime.diff_change, change, "{path}");
    }
}

/// Only the new side of what changed since a file was viewed is the pull
/// request's, so only its lines take a comment, and Git is asked for it as a
/// comparison every device's cagents knows.
#[test]
fn a_comparison_since_viewed_takes_comments_on_new_lines_only() {
    use crate::pull_request_review::{Action, test_support as review_support};
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let (mut review, _) = review_support::state();
    drop(review.update(Action::Open(review_support::target(1))));
    let loaded = review_support::loaded(
        vec![review_support::entry("a.rs", ChangeKind::Modified)],
        vec![],
    );
    let range = loaded.range.clone();
    review_support::finish_load(&mut review, loaded);
    let since = |head: &Oid| DiffBasis::PullRequestSince {
        number: range.number,
        head: head.clone(),
        viewed: fixture_oid(2),
    };
    let model = crate::diff_view::build_diff("old\n", "new\n");
    let offers = |runtime: &mut RepositoryRuntime, basis: DiffBasis| {
        drop(runtime.update(RepositoryAction::OpenCommittedFile {
            card,
            path: RepoPath::parse("a.rs").unwrap(),
            old_path: None,
            basis,
        }));
        assert!(runtime.reviews_pull_request());
        let context = DiffReviewContext::new(card, runtime, &review, "a.rs", &model);
        [(Some(1), None), (None, Some(1))].map(|(old, new)| context.line_action(old, new).is_some())
    };
    assert_eq!(offers(&mut runtime, since(&range.head)), [false, true]);
    assert_eq!(offers(&mut runtime, range.basis()), [true, true]);
    assert_eq!(
        offers(&mut runtime, since(&fixture_oid(3))),
        [false, false],
        "an earlier version's lines aren't the pull request's any more"
    );
    let since_viewed = since(&range.head);
    let text = ("old\n", "new\n");
    read_committed(&mut runtime, card, "a.rs", &since_viewed, text);
    assert_eq!(
        offers(&mut runtime, range.basis()),
        [false, false],
        "the rows are still those of the comparison before"
    );
    read_committed(&mut runtime, card, "a.rs", &range.basis(), text);
    assert_eq!(offers(&mut runtime, range.basis()), [true, true]);

    // So a comment being written on one stands above an earlier version.
    drop(review.update(Action::SelectFile(RepoPath::parse("a.rs").unwrap())));
    let begin = review.review_action(crate::pull_request_review::discussion_ui::Action::Begin(
        crate::pull_request_review::discussion::Anchor {
            path: "a.rs".into(),
            side: crate::github::ReviewDiffSide::Right,
            start_line: 1,
            line: 1,
        },
    ));
    drop(review.update(begin));
    for (basis, above) in [(range.basis(), false), (since(&fixture_oid(3)), true)] {
        drop(runtime.update(RepositoryAction::OpenCommittedFile {
            card,
            path: RepoPath::parse("a.rs").unwrap(),
            old_path: None,
            basis,
        }));
        let context = DiffReviewContext::new(card, &runtime, &review, "a.rs", &model);
        assert_eq!(context.has_annotation(None, Some(1)), !above);
        assert_eq!(context.has_leading_annotation(), above);
    }

    let request = crate::diff_view::diff_request(
        Path::new("/repo"),
        Path::new("a.rs"),
        &since(&range.head),
        None,
    )
    .unwrap();
    assert_eq!(
        request.basis,
        DiffBasis::CommitToParent {
            oid: range.head.clone(),
            parent: Some(fixture_oid(2)),
        }
    );
}

/// A review surface installs a pull request comparison over a working
/// file list that knows nothing about it. The comparison is read-only,
/// keeps its rename identity, survives the status refresh a background
/// change triggers, and can be retried — exactly like the other immutable
/// bases, which is what the review surface will depend on.
#[test]
fn a_pull_request_basis_survives_status_refresh_and_retries() {
    let card = CardId::new();
    let (mut runtime, identity) = working_diff_runtime(card, "old\n", "working\n");
    let basis = DiffBasis::PullRequest {
        number: 12,
        base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        head: fixture_oid(1),
        merge_base: fixture_oid(2),
    };
    drop(runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: RepoPath::parse("renamed.txt").unwrap(),
        old_path: Some(RepoPath::parse("old-name.txt").unwrap()),
        basis: basis.clone(),
    }));
    assert!(!runtime.accepts_selected(&identity));
    assert!(matches!(runtime.document, DocumentState::None));
    assert!(!runtime.can_save());
    assert_eq!(runtime.diff_basis, basis);
    assert_eq!(runtime.source_surface, SourceSurface::Diff);
    assert!(runtime.can_show_diff());
    assert_eq!(basis_label(&basis), "#12 vs main");
    assert_eq!(basis_choice_label(&basis), "Pull request");
    assert_eq!(basis_choice(&basis), None);

    // The refresh a background working-tree change triggers must not
    // replace the review with a working comparison.
    drop(runtime.refresh_selected_status(card));
    assert_eq!(runtime.diff_basis, basis);
    assert_eq!(runtime.source_surface, SourceSurface::Diff);
    assert_eq!(
        runtime.comparison_old_path(),
        Some(PathBuf::from("old-name.txt"))
    );

    runtime.set_diff_state(
        basis.clone(),
        DiffState::ready(RenderedDiff::Error("retry".into())),
    );
    assert!(runtime.can_retry_diff());
    drop(runtime.update(RepositoryAction::RetryDiff { card }));
    assert!(matches!(
        runtime.diff_state(&basis),
        Some(DiffState::Loading { .. })
    ));
    assert_eq!(
        runtime.comparison_old_path(),
        Some(PathBuf::from("old-name.txt"))
    );
}

#[test]
fn branch_navigation_cannot_discard_an_unsaved_or_saving_native_buffer() {
    if super::test_support::isolated_test(
        "repository_widget::tests::branch_navigation_cannot_discard_an_unsaved_or_saving_native_buffer",
    ) {
        return;
    }
    let card = CardId::new();
    let (_directory, mut runtime, _) = save_fixture(card, "notes.txt", "working\n");
    // The buffer is dirtied through the Edit surface, which is the only
    // surface that mounts it.
    runtime.source_surface = SourceSurface::Editor;
    let open = RepositoryAction::OpenCommittedFile {
        card,
        path: RepoPath::parse("deleted.txt").unwrap(),
        old_path: None,
        basis: DiffBasis::MergeBaseToHead {
            base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
            head: fixture_oid(1),
            merge_base: fixture_oid(2),
        },
    };
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
    }));
    drop(runtime.update(open.clone()));
    assert_eq!(
        runtime.selected.as_ref().unwrap().path,
        Path::new("notes.txt")
    );
    assert!(runtime.is_dirty());
    drop(runtime.request_save(card, false));
    drop(runtime.update(open));
    assert_eq!(
        runtime.selected.as_ref().unwrap().path,
        Path::new("notes.txt")
    );
    assert!(runtime.is_saving());
    assert_eq!(runtime.source_surface, SourceSurface::Editor);
}

#[test]
fn mode_switches_keep_the_dirty_editor_and_diff_follows_its_line() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.md", "# Notes\n");
    let editor_position = text_editor::ScrollPosition {
        line: 12,
        vertical: 7.0,
        horizontal: 95.5,
    };
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.markdown = true;
        document.dirty = true;
        document.content.restore_scroll_position(editor_position);
    }
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
            "",
            &"line\n".repeat(100),
        ))),
    );
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
    drop(runtime.update(RepositoryAction::DiffViewport {
        user_initiated: true,
        card,
        offset: 900.0,
        height: 300.0,
        horizontal: 40.0,
    }));
    drop(runtime.update(RepositoryAction::ApplyDiffMode { card, split: true }));
    assert_eq!(runtime.diff_viewport.offset, 900.0);
    drop(runtime.update(RepositoryAction::DiffViewport {
        user_initiated: true,
        card,
        offset: 1500.0,
        height: 300.0,
        horizontal: 80.0,
    }));
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    runtime.preview_scroll_seen.set(Some(700.0));
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: false,
    }));
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("mode changes must not replace the buffer");
    };
    assert!(document.dirty);
    assert_eq!(document.content.text(), "# Notes\n");
    assert_eq!(document.content.scroll_position(), editor_position);
    // Returning from the editor follows the line the reader was on.
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
    let row = runtime.diff_typography().line_height;
    assert_eq!(
        (runtime.diff_viewport.offset, runtime.diff_horizontal),
        (
            12.0 * row + editor_position.vertical,
            editor_position.horizontal
        )
    );
    // The other layout's older place does not take the line away.
    drop(runtime.update(RepositoryAction::ApplyDiffMode { card, split: false }));
    assert_eq!(
        (runtime.diff_viewport.offset, runtime.diff_horizontal),
        (
            12.0 * row + editor_position.vertical,
            editor_position.horizontal
        )
    );
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert_eq!(runtime.viewports.preview, 700.0);
    // Navigation still refuses to discard this unsaved buffer.
    drop(runtime.update(RepositoryAction::OpenFile {
        card,
        path: "other.txt".into(),
    }));
    assert_eq!(
        runtime.selected.as_ref().unwrap().path,
        Path::new("notes.md")
    );
}

#[test]
fn reopening_files_restores_viewports_without_accepting_stale_loads() {
    let card = CardId::new();
    let text = format!("# Notes {}\n", "long source line ".repeat(30)).repeat(100);
    let (mut runtime, stale) = RepositoryRuntime::open_fixture(card, "notes.md", &text);
    let editor_position = text_editor::ScrollPosition {
        line: 25,
        vertical: 0.0,
        horizontal: 140.5,
    };
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.markdown = true;
        document.content.restore_scroll_position(editor_position);
    }
    let renderer = headless_renderer();
    let mut tree = Tree::new(editor_surface(card, &runtime, TabFocus::default()).as_widget());
    let cursor = runtime.cursor_position();
    {
        let mut element = editor_surface(card, &runtime, TabFocus::default());
        element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(260.0, 200.0)),
        );
    }
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
            "",
            &"line\n".repeat(100),
        ))),
    );
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
    drop(runtime.update(RepositoryAction::DiffViewport {
        user_initiated: true,
        card,
        offset: 1200.0,
        height: 300.0,
        horizontal: 35.0,
    }));
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    runtime.preview_scroll_seen.set(Some(800.0));
    let FileListState::Ready(files) = &runtime.files else {
        panic!("the fixture has a loaded file list");
    };
    let files = files.clone();
    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    let identity = AsyncIdentity {
        card,
        worktree: runtime.descriptor.worktree.clone(),
        path: ".".into(),
        generation: runtime.file_list_generation,
    };
    drop(runtime.update(RepositoryAction::FilesLoaded {
        identity,
        result: Ok(files),
    }));
    drop(runtime.update(RepositoryAction::OpenFile {
        card,
        path: "other.txt".into(),
    }));
    drop(runtime.update(RepositoryAction::OpenFile {
        card,
        path: "notes.md".into(),
    }));
    let loaded = || {
        Ok(LoadedFile {
            source: "notes.md".into(),
            content: FileContent::Editable {
                text: text.clone(),
                content_hash: blake3::hash(text.as_bytes()),
                markdown: true,
            },
        })
    };
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity: stale,
        result: loaded(),
    }));
    assert!(matches!(runtime.document, DocumentState::Loading { .. }));
    let identity = runtime.current_identity(card, "notes.md".into());
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity,
        result: loaded(),
    }));
    {
        let mut element = editor_surface(card, &runtime, TabFocus::default());
        tree.diff(element.as_widget_mut());
        element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(260.0, 200.0)),
        );
    }
    assert_eq!(runtime.cursor_position(), cursor);
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("the current file should finish loading");
    };
    assert_eq!(document.content.scroll_position(), editor_position);
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert_eq!(runtime.viewports.preview, 800.0);
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
    assert_eq!(
        (runtime.diff_viewport.offset, runtime.diff_horizontal),
        (1200.0, 35.0)
    );
    let request = runtime.next_diff_request;
    let identity = runtime.current_identity(card, "notes.md".into());
    drop(runtime.update(RepositoryAction::DiffLoaded {
        identity,
        basis: DiffBasis::IndexToWorktree,
        request,
        content: Box::new(staged_text_diff(crate::diff_view::build_diff(
            "",
            &"line\n".repeat(100),
        ))),
    }));
    assert_eq!(runtime.diff_viewport.offset, 1200.0);
    let visible = visible_rows(1000, runtime.diff_viewport, DIFF_ROW_HEIGHT);
    let restored = (1200.0 / DIFF_ROW_HEIGHT) as usize;
    assert!(visible.start <= restored && visible.end > restored);
}

#[test]
fn viewport_retention_evicts_old_paths_but_refreshes_revisited_paths() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::selection_fixture(card, "old.txt");
    runtime.set_standalone(true);
    drop(runtime.update(RepositoryAction::DiffViewport {
        user_initiated: true,
        card,
        offset: 600.0,
        height: 300.0,
        horizontal: 0.0,
    }));
    for index in 0..MAX_RETAINED_FILE_VIEWPORTS {
        drop(runtime.update(RepositoryAction::OpenFile {
            card,
            path: format!("file-{index}.txt").into(),
        }));
    }
    drop(runtime.update(RepositoryAction::OpenFile {
        card,
        path: "old.txt".into(),
    }));
    assert_eq!(runtime.diff_viewport.offset, 600.0);
    drop(runtime.update(RepositoryAction::OpenFile {
        card,
        path: "extra.txt".into(),
    }));
    assert!(runtime.retained_viewports.len() <= MAX_RETAINED_FILE_VIEWPORTS);
    assert!(
        !runtime
            .retained_viewports
            .iter()
            .any(|(path, _)| path == Path::new("file-0.txt"))
    );
    drop(runtime.update(RepositoryAction::OpenFile {
        card,
        path: "old.txt".into(),
    }));
    assert_eq!(runtime.diff_viewport.offset, 600.0);
}

/// #4339: a buffer whose lines a plain-text split would pair differently has
/// to be rebuilt, and that is still one step Undo takes back, after the steps
/// before it.
#[test]
fn a_rebuilt_buffer_is_one_undo_step() {
    let saved = "ab\n";
    let mut document = EditorDocument::unlinked(
        "live.txt".into(),
        saved.into(),
        blake3::hash(saved.as_bytes()),
        false,
    );
    // An LF and a CR typed apart stay two line endings.
    for (at, text) in [((0, 1), "\n"), ((1, 0), "\r")] {
        document.content.set_cursor(text_editor::Cursor {
            position: text_editor::Position {
                line: at.0,
                column: at.1,
            },
            selection: None,
        });
        document.apply(text_editor::Action::Edit(text_editor::Edit::Paste(
            Arc::new(text.into()),
        )));
    }
    let mine = document.content.text();
    let layout = document.history_line_layout();
    let before = document.whole_text();
    document.rebuild("theirs\n", before);
    assert_eq!(document.content.text(), "theirs\n");

    assert!(document.step_history(false).is_some());
    assert_eq!(document.content.text(), mine);
    assert_eq!(document.history_line_layout(), layout);
    assert!(document.step_history(true).is_some());
    assert_eq!(document.content.text(), "theirs\n");
    while document.step_history(false).is_some() {}
    assert_eq!(document.content.text(), saved);
    assert!(document.history.can_redo());
}

#[test]
fn text_preview_preserves_literal_extensionless_content_and_retains_its_viewport() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::selection_fixture(card, "LICENSE");
    let text = "# Literal text\n\tIndented\n<tag>& symbol\n";
    runtime.document = DocumentState::Editable(EditorDocument::unlinked(
        "LICENSE".into(),
        text.into(),
        blake3::hash(text.as_bytes()),
        false,
    ));
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    let DocumentState::Editable(document) = &runtime.document else {
        panic!()
    };
    assert_eq!(document.preview_text, text);
    assert!(document.markdown_items.is_empty());
    assert!(!runtime.editable_surface_visible());
    runtime.preview_scroll_seen.set(Some(420.0));
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: false,
    }));
    assert!(runtime.editable_surface_visible());
    assert_eq!(runtime.viewports.preview, 420.0);
}

#[test]
fn diagram_theme_change_cancels_work_and_fences_old_tone_completions() {
    let card = CardId::new();
    let (mut runtime, identity) = RepositoryRuntime::selection_fixture(card, "chart.mmd");
    runtime.document = DocumentState::Editable(EditorDocument::unlinked(
        "chart.mmd".into(),
        "flowchart LR; A-->B".into(),
        blake3::hash(b"fixture"),
        false,
    ));
    runtime.markdown_mode = MarkdownMode::Preview;
    drop(runtime.diagram_task(card));
    let DocumentState::Editable(document) = &runtime.document else {
        panic!()
    };
    let old_cancel = document.diagram_cancel.as_ref().unwrap().0.clone();
    let other = if document.diagram_dark {
        cosmic::Theme::light()
    } else {
        cosmic::Theme::dark()
    };
    drop(runtime.retone_document(card, &other));
    assert!(old_cancel.is_cancelled());
    let key = blake3::hash(b"flowchart LR; A-->B");
    drop(runtime.update(RepositoryAction::DiagramsRendered {
        identity: identity.clone(),
        revision: 0,
        tone_generation: 0,
        result: vec![(key, preview::Diagram::Error("old tone".into()))],
    }));
    let DocumentState::Editable(document) = &runtime.document else {
        panic!()
    };
    assert!(document.diagrams.is_empty());
    assert_eq!(document.diagram_pending, Some(0));
    assert_eq!(document.diagram_tone_generation, 1);
    drop(runtime.update(RepositoryAction::DiagramsRendered {
        identity,
        revision: 0,
        tone_generation: 1,
        result: vec![(key, preview::Diagram::Error("new tone".into()))],
    }));
    let DocumentState::Editable(document) = &runtime.document else {
        panic!()
    };
    assert!(document.diagrams.contains_key(&key));
    assert_eq!(document.diagram_pending, None);
    drop(runtime.retone_document(card, &other));
    let DocumentState::Editable(document) = &runtime.document else {
        panic!()
    };
    assert_eq!(document.diagram_pending, None);
    assert_eq!(document.diagram_tone_generation, 1);
}

#[test]
fn diagram_completion_is_fenced_by_document_identity_and_buffer_revision() {
    let card = CardId::new();
    let (mut runtime, identity) = RepositoryRuntime::selection_fixture(card, "chart.mmd");
    runtime.document = DocumentState::Editable(EditorDocument::unlinked(
        "chart.mmd".into(),
        "flowchart LR; A-->B".into(),
        blake3::hash(b"fixture"),
        false,
    ));
    runtime.markdown_mode = MarkdownMode::Preview;
    drop(runtime.diagram_task(card));
    let DocumentState::Editable(document) = &mut runtime.document else {
        panic!()
    };
    assert_eq!(document.diagram_pending, Some(0));
    document.revision = 1;
    document.content = text_editor::Content::with_text("flowchart LR; A-->C");
    document.markdown_stale = true;
    drop(runtime.diagram_task(card)); // Coalesces onto the one outstanding worker.
    let key = blake3::hash(b"flowchart LR; A-->B");
    drop(runtime.update(RepositoryAction::DiagramsRendered {
        identity: identity.clone(),
        revision: 0,
        tone_generation: 0,
        result: vec![(key, preview::Diagram::Error("stale".into()))],
    }));
    let DocumentState::Editable(document) = &runtime.document else {
        panic!()
    };
    assert!(!document.diagrams.contains_key(&key));
    assert_eq!(document.diagram_pending, None);
    let ticket = runtime.markdown_debounce.timer.unwrap();
    runtime.markdown_debounce.deadline = None;
    drop(runtime.finish_markdown(card, ticket));
    let mut stale = identity.clone();
    stale.generation += 1;
    drop(runtime.update(RepositoryAction::DiagramsRendered {
        identity: stale,
        revision: 1,
        tone_generation: 0,
        result: vec![],
    }));
    let DocumentState::Editable(document) = &runtime.document else {
        panic!()
    };
    assert_eq!(document.diagram_pending, Some(1));
    let key = blake3::hash(b"flowchart LR; A-->C");
    drop(runtime.update(RepositoryAction::DiagramsRendered {
        identity,
        revision: 1,
        tone_generation: 0,
        result: vec![(key, preview::Diagram::Error("invalid".into()))],
    }));
    let DocumentState::Editable(document) = &runtime.document else {
        panic!()
    };
    assert!(document.diagrams.contains_key(&key));
    assert_eq!(document.diagram_pending, None);
}

#[test]
fn preview_actions_require_a_preview_renderer_and_preserve_the_current_surface() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    runtime.document = DocumentState::Editable(EditorDocument::unlinked(
        PathBuf::from("plain.rs"),
        "fn main() {}\n".into(),
        blake3::hash(b"fn main() {}\n"),
        false,
    ));
    assert!(runtime.can_apply_markdown_mode(true));
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert_eq!(runtime.source_surface, SourceSurface::Editor);
    assert_eq!(runtime.markdown_mode, MarkdownMode::Preview);
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: false,
    }));
    assert_eq!(runtime.source_surface, SourceSurface::Editor);

    runtime.document = DocumentState::Editable(EditorDocument::unlinked(
        PathBuf::from("README.md"),
        "# Heading\n".into(),
        blake3::hash(b"# Heading\n"),
        true,
    ));
    assert!(runtime.can_apply_markdown_mode(true));
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert_eq!(runtime.markdown_mode, MarkdownMode::Preview);
    assert!(runtime.editor_focus_target(card).is_none());
}

/// A save in flight is the reason given before any other: once it ends there
/// may be nothing left to refuse.
#[test]
fn a_refused_comparison_says_whether_the_file_is_saving_first() {
    let card = CardId::new();
    let committed = DiffBasis::CommitToParent {
        oid: fixture_oid(1),
        parent: Some(fixture_oid(2)),
    };
    let (mut saving, _) = RepositoryRuntime::post_persist_failure_fixture(card);
    let mut edited = RepositoryRuntime::dirty_fixture(card);
    for folder in [false, true] {
        saving.directory_only = folder;
        edited.directory_only = folder;
        assert_eq!(
            saving.diff_basis_refusal(&committed),
            Some(DiffBasisRefusal::Saving)
        );
        assert_eq!(
            saving.renamed_comparison_refusal(),
            DiffBasisRefusal::Saving
        );
        assert_eq!(
            edited.diff_basis_refusal(&committed),
            folder.then_some(DiffBasisRefusal::NoComparisons)
        );
        assert_eq!(
            edited.renamed_comparison_refusal(),
            DiffBasisRefusal::Renamed
        );
    }
}

#[test]
fn diff_actions_share_capabilities_without_blocking_committed_comparisons_or_retry() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    runtime.source_surface = SourceSurface::Editor;
    let file = runtime.selected.as_mut().unwrap();
    file.staged = false;
    file.unstaged = false;
    assert!(!runtime.can_show_diff());
    assert_eq!(
        runtime.diff_basis_refusal(&DiffBasis::HeadToIndex),
        Some(DiffBasisRefusal::NotListed)
    );
    runtime.mutation_refresh_pending = true;
    assert_eq!(
        runtime.diff_basis_refusal(&DiffBasis::HeadToIndex),
        Some(DiffBasisRefusal::Refreshing)
    );
    runtime.mutation_refresh_pending = false;
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
    drop(runtime.update(RepositoryAction::ApplyDiffBasis {
        card,
        basis: DiffBasis::HeadToIndex,
    }));
    assert_eq!(runtime.source_surface, SourceSurface::Editor);
    assert_eq!(runtime.diff_basis, DiffBasis::IndexToWorktree);

    let basis = DiffBasis::CommitToParent {
        oid: fixture_oid(1),
        parent: Some(fixture_oid(2)),
    };
    assert!(runtime.can_select_diff_basis(&basis));
    drop(runtime.update(RepositoryAction::ApplyDiffBasis {
        card,
        basis: basis.clone(),
    }));
    assert!(runtime.can_show_diff());
    assert!(!runtime.can_change_diff_layout());
    drop(runtime.update(RepositoryAction::ApplyDiffMode { card, split: true }));
    assert_eq!(runtime.diff_mode, DiffMode::Inline);
    runtime.set_diff_state(
        basis.clone(),
        DiffState::ready(RenderedDiff::Error("read failed".into())),
    );
    assert!(runtime.can_retry_diff());
    drop(runtime.update(RepositoryAction::RetryDiff { card }));
    assert!(!runtime.can_retry_diff());
    assert!(matches!(
        runtime.diff_state(&basis),
        Some(DiffState::Loading { .. })
    ));
    runtime.set_diff_state(basis, DiffState::ready(staged_text_diff(model_with(1))));
    assert!(runtime.can_change_diff_layout());
    drop(runtime.update(RepositoryAction::ApplyDiffMode { card, split: true }));
    assert_eq!(runtime.diff_mode, DiffMode::Split);
}

#[test]
fn editor_navigation_only_schedules_visible_diffs_and_cancels_hidden_workers() {
    let card = CardId::new();
    let (mut runtime, identity) = diff_runtime(card);
    drop(runtime.open_file(card, identity.path));
    assert!(
        runtime.diffs.is_empty(),
        "opening text must not compute either hidden diff"
    );
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
    let (request, cancelled_on_hide) = match runtime.diff_state(&DiffBasis::IndexToWorktree) {
        Some(DiffState::Loading {
            request,
            cancellation,
        }) => (*request, cancellation.clone()),
        _ => panic!("the visible comparison must start loading"),
    };
    assert!(runtime.diff_state(&DiffBasis::HeadToIndex).is_none());
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
    assert!(
        matches!(
            runtime.diff_state(&DiffBasis::IndexToWorktree),
            Some(DiffState::Loading { request: current, .. }) if *current == request
        ),
        "redrawing or reselecting the same surface must not restart its worker"
    );
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: false }));
    assert!(cancelled_on_hide.is_cancelled());
    assert!(runtime.diff_state(&DiffBasis::IndexToWorktree).is_none());

    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
    let cancelled_on_close = match runtime.diff_state(&DiffBasis::IndexToWorktree) {
        Some(DiffState::Loading { cancellation, .. }) => cancellation.clone(),
        _ => panic!("returning to an unfinished comparison must restart it"),
    };
    drop(runtime);
    assert!(cancelled_on_close.is_cancelled());
}
use crate::repository::Oid;
use tempfile::tempdir;

use super::*;

#[test]
fn diff_scroll_range_matches_shaped_content_and_real_split_half_layout() {
    let renderer = headless_renderer();
    for source in [
        "short".to_owned(),
        "a very long ASCII line ".repeat(24),
        "\tCafe\u{301} 界 👩‍💻\tffi ".repeat(18),
        "__global__ void kernel() { const char* name = \"CUDA\"; }\t".repeat(12),
    ] {
        let RenderedDiff::Text { model, .. } = RenderedDiff::from_content(
            DiffContent::Comparison {
                old: DiffSide::Absent,
                new: DiffSide::Text {
                    text: format!("{source}\n"),
                    bytes: source.len() as u64 + 1,
                    executable: false,
                },
                old_label: "old".into(),
                new_label: "new".into(),
            },
            Path::new("kernel.cu"),
            crate::settings::SyntaxTheme::Auto,
            Font::MONOSPACE,
            &CancellationToken::new(),
        ) else {
            panic!("text comparison must produce rows");
        };
        let dark = cosmic::theme::is_dark();
        let mut widest = 0.0_f32;
        for row in &model.inline_rows {
            let mut text: Element<'_, RepositoryAction> =
                iced::widget::rich_text(crate::diff_view::line_spans::<()>(
                    model.inline_text(row),
                    &row.changed,
                    model
                        .syntax
                        .line(row.new_line.is_none(), row.new_line.or(row.old_line), dark),
                    iced::Color::TRANSPARENT,
                ))
                .size(DIFF_FONT_SIZE)
                .font(Font::MONOSPACE)
                .line_height(iced::widget::text::LineHeight::Absolute(iced::Pixels(
                    DIFF_LINE_HEIGHT,
                )))
                .wrapping(iced::widget::text::Wrapping::None)
                .into();
            let mut tree = Tree::new(text.as_widget());
            let node = text.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(
                    iced::Size::ZERO,
                    iced::Size::new(f32::INFINITY, f32::INFINITY),
                ),
            );
            widest = widest.max(node.size().width);
        }
        let code_width = model.max_line_width[usize::from(dark)] as f32;
        assert!(code_width >= widest && code_width - widest < 1.0);
        // Reuse the model through narrow/wide/narrow viewports and both
        // modes: no stale range may survive a resize or mode transition.
        for width in [320.0, 1200.0, 480.0] {
            for mode in [DiffMode::Split, DiffMode::Inline, DiffMode::Split] {
                let geometry = DiffScrollGeometry::new(width, 44.0, mode);
                if mode == DiffMode::Inline {
                    let two_gutter_code = geometry.viewport_width - 2.0 * 44.0 - DIFF_MARKER_WIDTH;
                    assert!((geometry.code_viewport - two_gutter_code).abs() < 0.01);
                }
                let offset = geometry.overflow(code_width);
                if widest + 2.0 * DIFF_ROW_PADDING <= geometry.code_viewport {
                    assert_eq!(offset, 0.0, "short lines must not scroll");
                } else {
                    assert!(
                        (widest + 2.0 * DIFF_ROW_PADDING - offset - geometry.code_viewport).abs()
                            < 1.0,
                        "the last shaped pixel, not an estimated column, ends the range"
                    );
                }
                let mut row = match mode {
                    DiffMode::Inline => inline_diff_row(
                        &model,
                        model.inline_rows.last().unwrap(),
                        44.0,
                        code_width,
                        offset,
                    ),
                    DiffMode::Split => split_diff_row(
                        &model,
                        model.split_rows.last().unwrap(),
                        44.0,
                        code_width,
                        offset,
                    ),
                };
                let mut tree = Tree::new(row.as_widget());
                let node = row.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(
                        iced::Size::ZERO,
                        iced::Size::new(geometry.viewport_width, DIFF_ROW_HEIGHT),
                    ),
                );
                let root = Layout::new(&node);
                let halves = match mode {
                    DiffMode::Inline => vec![root],
                    DiffMode::Split => root.children().step_by(2).collect(),
                };
                for half in halves {
                    let content = half.children().next().unwrap();
                    let code = content.children().last().unwrap();
                    assert!((code.bounds().width - geometry.code_viewport).abs() < 0.01);
                    let padded = code.children().next().unwrap();
                    assert!((padded.bounds().x - code.bounds().x + offset).abs() < 0.01);
                    assert!(
                        (padded.bounds().width - code_width - 2.0 * DIFF_ROW_PADDING).abs() < 0.01
                    );
                    let shaped = padded.children().next().unwrap();
                    assert!(
                        (shaped.bounds().x - code.bounds().x + offset - DIFF_ROW_PADDING).abs()
                            < 0.01
                    );
                    // The text is as wide as itself; its box holds the widest line.
                    assert!(shaped.bounds().width <= code_width + 0.01);
                }
            }
        }
    }
}

/// Every scroll viewport in a laid-out surface, outermost first, paired
/// with the content node that scrolls inside it.
///
/// A scroll viewport is the one place a child is laid out larger than the
/// parent clipping it, so finding them by that shape keeps the assertions
/// below independent of how the surrounding view nests them.
fn scroll_viewports(root: &layout::Node) -> Vec<(&layout::Node, &layout::Node)> {
    let mut found = Vec::new();
    let mut pending = std::collections::VecDeque::from([root]);
    while let Some(node) = pending.pop_front() {
        if let [content] = node.children() {
            let outer = node.size();
            let inner = content.size();
            if inner.width > outer.width + 0.5 || inner.height > outer.height + 0.5 {
                found.push((node, content));
            }
        }
        pending.extend(node.children());
    }
    found
}

/// The rectangle a node's drawable children occupy, in that node's own
/// coordinates. Zero-area children are the virtualization and rail
/// spacers, which are the reservation rather than content inside it.
fn occupied(parent: &layout::Node) -> iced::Rectangle {
    parent
        .children()
        .iter()
        .map(layout::Node::bounds)
        .filter(|bounds| bounds.width > 0.0 && bounds.height > 0.0)
        .reduce(|union, bounds| union.union(&bounds))
        .expect("the surface lays out drawable content")
}

fn laid_out(
    mut element: Element<'_, RepositoryAction>,
    renderer: &cosmic::Renderer,
    size: iced::Size,
) -> layout::Node {
    let mut tree = Tree::new(element.as_widget());
    element.as_widget_mut().layout(
        &mut tree,
        renderer,
        &layout::Limits::new(iced::Size::ZERO, size),
    )
}

/// The scroll rail is a layout promise, so it is read back off laid-out
/// surfaces rather than off the constants it is built from: a two-axis
/// scrollable has to leave the corner where its two thumbs meet empty, a
/// vertical-only one has to stop its content short of the right edge, and
/// a horizontal-only one must reserve the bottom rail without also
/// reserving a right rail it has no thumb to hide under.
#[test]
fn scroll_rails_keep_content_clear_of_every_thumb_and_their_junction() {
    let renderer = headless_renderer();
    let rail = crate::design::SCROLLBAR_GUTTER;
    let card = CardId::new();
    let line = "let value = compute(argument, another_argument, third_argument);";
    let before = format!("{}kept\n", format!("{line}\n").repeat(24));
    let (runtime, _) = working_diff_runtime(card, &before, "kept\n");
    let model = runtime.diff_model().expect("a text comparison");

    // Two axes: the diff canvas, whose rails are the ones editor content
    // coordinates are derived from.
    let surface = iced::Size::new(420.0, 240.0);
    let diff = laid_out(
        diff_model_view(card, &runtime, model, "HEAD", "Worktree", None),
        &renderer,
        surface,
    );
    let (viewport, canvas) = *scroll_viewports(&diff)
        .first()
        .expect("the diff mounts a scrollable");
    assert!(
        canvas.size().width > viewport.size().width
            && canvas.size().height > viewport.size().height,
        "the fixture has to overflow both axes for either thumb to exist"
    );
    // The canvas holds one column, translated in X as the code pans.
    let column = canvas
        .children()
        .first()
        .expect("the canvas carries the row column");
    let right = viewport.size().width - (column.bounds().x + column.bounds().width);
    assert!(
        (right - rail).abs() < 0.5,
        "diff rows reach {right} from the viewport's right edge, not {rail}"
    );
    let rows = occupied(column);
    let bottom = column.bounds().height - (rows.y + rows.height);
    assert!(
        (bottom - rail).abs() < 0.5,
        "the lowest diff row leaves {bottom} below it, not {rail}"
    );

    // All toolbar targets share the full header's center, including when
    // the action lane overflows. A bottom-only rail used to lift these
    // targets above the filename and the shell's trailing Find button.
    fn check_targets(node: &layout::Node, parent_y: f32, count: &mut usize) {
        let bounds = node.bounds();
        let y = parent_y + bounds.y;
        let target = crate::design::PRIMARY_CONTROL_SIZE;
        if (bounds.width - target).abs() < 0.1 && (bounds.height - target).abs() < 0.1 {
            assert!(
                (y + bounds.height / 2.0 - crate::design::HEADER_CONTENT_HEIGHT / 2.0).abs() < 0.1,
                "toolbar target must share the header baseline"
            );
            *count += 1;
        }
        for child in node.children() {
            check_targets(child, y, count);
        }
    }
    for width in [240.0, 1200.0] {
        let toolbar = laid_out(
            selected_file_toolbar(card, &runtime).unwrap(),
            &renderer,
            iced::Size::new(width, crate::design::HEADER_HEIGHT),
        );
        let mut targets = 0;
        check_targets(&toolbar, 0.0, &mut targets);
        assert!(targets > 0);
    }

    // The compact toolbar keeps its primary actions visible and moves
    // secondary actions into a menu instead of a horizontal scroll lane.
    let toolbar = laid_out(
        selected_file_toolbar(card, &runtime).expect("a selected file has a toolbar"),
        &renderer,
        iced::Size::new(240.0, crate::design::HEADER_HEIGHT),
    );
    assert!(scroll_viewports(&toolbar).is_empty());

    // Vertical only: the Markdown preview, whose inset is `space::XL`.
    // That is wider than the rail today, and this is what notices if the
    // inset ever becomes narrower.
    let (mut preview, identity) = RepositoryRuntime::selection_fixture(card, "notes.md");
    let text = "# Notes\n\nA paragraph long enough to wrap inside the preview.\n".repeat(24);
    drop(preview.update(RepositoryAction::FileLoaded {
        identity,
        result: Ok(LoadedFile {
            source: "notes.md".into(),
            content: crate::editor::FileContent::Editable {
                content_hash: blake3::hash(text.as_bytes()),
                text,
                markdown: true,
            },
        }),
    }));
    drop(preview.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    let DocumentState::Editable(document) = &preview.document else {
        panic!("the fixture loads an editable Markdown buffer");
    };
    let rendered = laid_out(
        editable_document_view(card, &preview, document, TabFocus::default()),
        &renderer,
        surface,
    );
    let (viewport, content) = *scroll_viewports(&rendered)
        .first()
        .expect("the preview scrolls");
    assert!(
        content.size().height > viewport.size().height,
        "the fixture has to overflow for a thumb to exist"
    );
    let prose = occupied(content);
    let right = content.size().width - (prose.x + prose.width);
    assert!(
        right >= rail - 0.5,
        "preview prose ends {right} from the right edge, inside the {rail} rail"
    );
}

#[test]
fn diff_accessibility_retains_source_and_line_context_through_scrolling() {
    use iced_accessibility::accesskit::Role;

    let before = "\tlet café = old_value(); // preserve all source text";
    let after = "\tlet café = new_value(); // preserve all source text";
    let model = crate::diff_view::build_diff(
        &format!("{before}\nunchanged\n"),
        &format!("{after}\nunchanged\n"),
    );
    let renderer = headless_renderer();
    for mode in [DiffMode::Inline, DiffMode::Split] {
        let mut gutter_bounds = None;
        for horizontal in [0.0, 120.0] {
            let mut rows = vec![iced::widget::Space::new().height(30).into()];
            match mode {
                DiffMode::Inline => rows.extend(
                    model
                        .inline_rows
                        .iter()
                        .map(|row| inline_diff_row(&model, row, 44.0, 1024.0, horizontal)),
                ),
                DiffMode::Split => rows.extend(
                    model
                        .split_rows
                        .iter()
                        .map(|row| split_diff_row(&model, row, 44.0, 1024.0, horizontal)),
                ),
            }
            let mut element = Element::new(DiffHorizontalContent {
                content: widget::column::with_children(rows).width(480).into(),
                width: Length::Fixed(1504.0),
                content_width: 480.0,
                offset: -horizontal,
                accessible_text: None,
                viewport: Some(iced::Size::new(480.0, 90.0)),
            });
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1504.0, 300.0)),
            );
            let accessible = element.as_widget().a11y_nodes(
                Layout::new(&node).with_virtual_offset(iced::Vector::new(horizontal, 30.0)),
                &tree,
                iced::mouse::Cursor::Unavailable,
            );
            let nodes = accessible
                .root()
                .iter()
                .chain(accessible.children())
                .map(|node| node.node())
                .filter(|node| !node.is_hidden())
                .collect::<Vec<_>>();
            for (source, line) in [(before, "Old line 1"), (after, "New line 1")] {
                let code = nodes
                    .iter()
                    .find(|node| node.label() == Some(source))
                    .expect("screen readers can read the exact old/new source");
                assert_eq!(code.role(), Role::Paragraph);
                assert_eq!(code.description(), Some(line));
                let bounds = code.bounds().expect("visible code bounds");
                assert!(bounds.x0 >= 0.0 && bounds.x1 <= 480.0);
                assert!(bounds.y0 >= 0.0 && bounds.y1 <= 90.0);
            }
            let gutters = nodes
                .iter()
                .filter(|node| node.label() == Some("1"))
                .map(|node| node.bounds().expect("visible line number bounds"))
                .collect::<Vec<_>>();
            assert_eq!(gutters.len(), 2, "both native line-number gutters survive");
            if let Some(previous) = &gutter_bounds {
                assert_eq!(
                    &gutters, previous,
                    "horizontal scrolling keeps gutters fixed"
                );
            } else {
                gutter_bounds = Some(gutters);
            }
            let context = nodes
                .iter()
                .filter(|node| node.label() == Some("unchanged"))
                .map(|node| node.description().expect("context line numbers"))
                .collect::<Vec<_>>();
            assert_eq!(
                context,
                match mode {
                    DiffMode::Inline => vec!["Old line 2, new line 2"],
                    DiffMode::Split => vec!["Old line 2", "New line 2"],
                }
            );
        }
    }
}

/// The working-tree comparison is a comparison, so its deleted lines are
/// rows in it like any other basis's.
///
/// It used to mount the live editable buffer instead. A buffer cannot show
/// a line the file no longer contains, so deletions were marked with a
/// rule and relegated to a second pane holding only the selected hunk's,
/// which is why a deletion was almost never on screen. The comparison
/// surface therefore has to lay out exactly what the diff renderer lays
/// out for the same model, on both layouts.
#[test]
fn the_working_comparison_lays_out_its_deleted_lines_as_rows() {
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "gone\nkept\nalso gone\n", "kept\n");
    let renderer = headless_renderer();
    let size = iced::Size::new(720.0, 600.0);
    fn diff_rows(layout: Layout<'_>) -> usize {
        let mut rows = usize::from((layout.bounds().height - DIFF_ROW_HEIGHT).abs() < 0.01);
        for child in layout.children() {
            rows += diff_rows(child);
        }
        rows
    }
    for mode in [DiffMode::Inline, DiffMode::Split] {
        runtime.diff_mode = mode;
        let model = runtime.diff_model().expect("the fixture computed a diff");
        assert_eq!(
            model
                .inline_rows
                .iter()
                .filter(|row| row.kind == DiffRowKind::Deletion)
                .count(),
            2,
            "the fixture has to delete lines for this to mean anything"
        );
        let rendered = laid_out(
            diff_model_view(card, &runtime, model, "Index", "Working buffer", None),
            &renderer,
            size,
        );
        let mounted = laid_out(diff_surface(card, &runtime, None), &renderer, size);
        let rendered = diff_rows(Layout::new(&rendered));
        assert!(
            rendered >= model.row_count(mode),
            "{mode:?} carries one row per model row, got {rendered}"
        );
        assert_eq!(
            diff_rows(Layout::new(&mounted)),
            rendered,
            "{mode:?} must mount the comparison, not the buffer"
        );
    }
}

/// The card's rows for one `git ls-files -tco -z` listing and the records of
/// one `git status --porcelain=v2 -z` read.
fn listed_files(files: &[u8], records: &[u8]) -> Vec<RepositoryFile> {
    let mut status = b"# branch.oid (initial)\0# branch.head main\0".to_vec();
    status.extend_from_slice(records);
    repository_files(
        &crate::repository::parse_working_files(files).unwrap(),
        &crate::repository::parse_status(&status).unwrap(),
    )
}

/// The rows a real Git checkout lists, read as the card reads them.
fn load_repository_files(worktree: &Path) -> Vec<RepositoryFile> {
    match read_repository_files(worktree, None, &CancellationToken::new()).unwrap() {
        FileListRead::Listed(_, files) => files,
        FileListRead::Unchanged => panic!("a read with nothing to compare against always lists"),
    }
}

#[test]
fn status_rows_keep_rename_boundaries_and_porcelain_codes() {
    let files = listed_files(
        b"H src/main.rs\0H renamed.md\0? new.txt\0",
        b"1 .M N... 100644 100644 100644 a b src/main.rs\0\
          2 R. N... 100644 100644 100644 a b R100 renamed.md\0old.md\0\
          ? new.txt\0",
    );
    let status = |path: &str| {
        files
            .iter()
            .find(|file| file.path == Path::new(path))
            .and_then(|file| file.status.clone())
    };
    assert_eq!(status("src/main.rs").as_deref(), Some(" M"));
    assert_eq!(status("renamed.md").as_deref(), Some("R "));
    assert_eq!(status("new.txt").as_deref(), Some("??"));
    let renamed = files
        .iter()
        .find(|file| file.path == Path::new("renamed.md"))
        .unwrap();
    assert_eq!(
        renamed.staged_old_path,
        Some(OldPath::Renamed("old.md".into()))
    );
    assert!(!files.iter().any(|file| file.path == Path::new("old.md")));
}

#[test]
fn conflicts_show_both_halves_of_their_code() {
    let files = listed_files(
        b"M both\0M both\0M both\0M theirs\0M theirs\0",
        b"u UU N... 100644 100644 100644 100644 a b c both\0\
          u UD N... 100644 100644 000000 100644 a b c theirs\0",
    );
    assert_eq!(
        files
            .iter()
            .map(|file| (
                file.path.to_str().unwrap(),
                file.staged,
                file.unstaged,
                file.status.as_deref()
            ))
            .collect::<Vec<_>>(),
        vec![
            ("both", true, true, Some("UU")),
            ("theirs", true, true, Some("UD"))
        ]
    );
    assert!(files.iter().all(|file| file.conflicted
        && file.has_basis(&DiffBasis::IndexToWorktree)
        && !file.has_basis(&DiffBasis::HeadToIndex)));
}

#[test]
fn rows_follow_path_component_order() {
    let files = listed_files(b"H a.b\0H a/b\0H a-b\0", b"");
    assert_eq!(
        files
            .iter()
            .map(|file| file.path.to_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["a/b", "a-b", "a.b"]
    );
}

#[test]
fn merges_staged_deletion_and_untracked_replacement_for_one_path() {
    let files = listed_files(
        b"? replacement.txt\0",
        b"1 D. N... 100644 000000 000000 a b replacement.txt\0? replacement.txt\0",
    );
    assert_eq!(files.len(), 1);
    assert_eq!(
        (
            files[0].staged,
            files[0].unstaged,
            files[0].status.as_deref()
        ),
        (true, true, Some("D?"))
    );

    let root = tempdir().unwrap();
    run_git(root.path(), ["init", "-q"]);
    run_git(root.path(), ["config", "user.name", "Fixture"]);
    run_git(
        root.path(),
        ["config", "user.email", "fixture@example.invalid"],
    );
    std::fs::write(root.path().join("replacement.txt"), "same path\n").unwrap();
    run_git(root.path(), ["add", "replacement.txt"]);
    run_git(root.path(), ["commit", "-qm", "initial"]);
    run_git(root.path(), ["rm", "--cached", "-q", "replacement.txt"]);
    let files = load_repository_files(root.path());
    let replacements = files
        .iter()
        .filter(|file| file.path == Path::new("replacement.txt"))
        .collect::<Vec<_>>();
    assert_eq!(replacements.len(), 1);
    assert!(replacements[0].staged);
    assert!(replacements[0].unstaged);
    assert_eq!(replacements[0].status.as_deref(), Some("D?"));
}

#[test]
fn worktree_rename_uses_the_old_baseline_and_suppresses_the_source_row() {
    let files = listed_files(
        b"H old-name.md\0H renamed.md\0",
        b"2 .R N... 100644 100644 100644 a b R100 renamed.md\0old-name.md\0",
    );
    assert_eq!(
        files,
        vec![RepositoryFile {
            path: PathBuf::from("renamed.md"),
            staged_old_path: None,
            unstaged_old_path: Some(OldPath::Renamed("old-name.md".into())),
            staged: false,
            unstaged: true,
            status: Some(" R".into()),
            directory: false,
            index_oid: None,
            conflicted: false,
        }]
    );
}

#[test]
fn real_git_fixture_lists_tracked_and_changed_files() {
    let root = tempdir().unwrap();
    run_git(root.path(), ["init", "-q"]);
    run_git(root.path(), ["config", "user.name", "Fixture"]);
    run_git(
        root.path(),
        ["config", "user.email", "fixture@example.invalid"],
    );
    std::fs::write(root.path().join("tracked.md"), "# Before\n").unwrap();
    std::fs::write(root.path().join("old-name.md"), "unchanged\n").unwrap();
    run_git(root.path(), ["add", "tracked.md", "old-name.md"]);
    run_git(root.path(), ["commit", "-qm", "initial"]);
    run_git(root.path(), ["mv", "old-name.md", "renamed.md"]);
    std::fs::write(root.path().join("tracked.md"), "# After\n").unwrap();
    std::fs::write(root.path().join("new.txt"), "new\n").unwrap();

    let files = load_repository_files(root.path());
    assert_eq!(
        files,
        vec![
            RepositoryFile {
                path: PathBuf::from("new.txt"),
                staged_old_path: None,
                unstaged_old_path: None,
                staged: false,
                unstaged: true,
                status: Some("??".into()),
                directory: false,
                index_oid: None,
                conflicted: false,
            },
            RepositoryFile {
                path: PathBuf::from("renamed.md"),
                staged_old_path: Some(OldPath::Renamed("old-name.md".into())),
                unstaged_old_path: None,
                staged: true,
                unstaged: false,
                status: Some("R ".into()),
                directory: false,
                // The object Git stores for the staged contents.
                index_oid: Some("4eea88a852fde1261c409090a7aae3f0d957e349".into()),
                conflicted: false,
            },
            RepositoryFile {
                path: PathBuf::from("tracked.md"),
                staged_old_path: None,
                unstaged_old_path: None,
                staged: false,
                unstaged: true,
                status: Some(" M".into()),
                directory: false,
                index_oid: Some("9b0bc14618e153a36acf33348cda02d0082f4470".into()),
                conflicted: false,
            },
        ]
    );
}

#[test]
fn real_git_fixture_keeps_status_only_and_staged_plus_unstaged_deletions() {
    let root = tempdir().unwrap();
    run_git(root.path(), ["init", "-q"]);
    run_git(root.path(), ["config", "user.name", "Fixture"]);
    run_git(
        root.path(),
        ["config", "user.email", "fixture@example.invalid"],
    );
    for path in ["staged-delete", "unstaged-delete", "both-delete"] {
        std::fs::write(root.path().join(path), "head\n").unwrap();
    }
    run_git(root.path(), ["add", "."]);
    run_git(root.path(), ["commit", "-qm", "initial"]);
    run_git(root.path(), ["rm", "-q", "staged-delete"]);
    std::fs::remove_file(root.path().join("unstaged-delete")).unwrap();
    std::fs::write(root.path().join("both-delete"), "indexed\n").unwrap();
    run_git(root.path(), ["add", "both-delete"]);
    std::fs::remove_file(root.path().join("both-delete")).unwrap();

    let files = load_repository_files(root.path());
    let staged = files
        .iter()
        .find(|file| file.path == Path::new("staged-delete"))
        .expect("a staged deletion absent from the index must remain listed");
    assert_eq!((staged.staged, staged.unstaged), (true, false));
    assert_eq!(staged.status.as_deref(), Some("D "));
    let unstaged = files
        .iter()
        .find(|file| file.path == Path::new("unstaged-delete"))
        .unwrap();
    assert_eq!((unstaged.staged, unstaged.unstaged), (false, true));
    assert_eq!(unstaged.status.as_deref(), Some(" D"));
    let both = files
        .iter()
        .find(|file| file.path == Path::new("both-delete"))
        .unwrap();
    assert_eq!((both.staged, both.unstaged), (true, true));
    assert_eq!(both.status.as_deref(), Some("MD"));
}

#[test]
fn editor_dirty_state_and_markdown_preview_follow_edits() {
    let mut document = EditorDocument::unlinked(
        PathBuf::from("README.md"),
        "# Title\n".into(),
        blake3::hash(b"# Title\n"),
        true,
    );
    assert!(document.markdown_items.is_empty());
    assert!(document.preview_text.is_empty());
    assert!(document.markdown_stale);
    document.apply(text_editor::Action::Edit(text_editor::Edit::Paste(
        std::sync::Arc::new("More".into()),
    )));
    assert!(document.dirty);
    assert!(document.markdown_items.is_empty());
    document.sync_markdown(crate::settings::SyntaxTheme::Auto);
    assert!(!document.markdown_items.is_empty());
    assert_eq!(document.preview_text, document.content.text());
    assert!(!document.markdown_stale);
    document.discard_edits();
    assert!(!document.dirty);
    assert!(document.active_save.is_none());
    assert_eq!(document.content.text(), "# Title\n");
    assert!(document.markdown_stale);
    document.sync_markdown(crate::settings::SyntaxTheme::Auto);
    assert_eq!(document.preview_text, "# Title\n");
    assert_eq!(document.markdown_items.len(), 1);
}

#[test]
fn save_completion_keeps_edits_made_while_the_write_was_in_flight_dirty() {
    let view = RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repo/.git"),
        worktree: PathBuf::from("/repo"),
        reveal: None,
    };
    let mut runtime = RepositoryRuntime::new(view);
    let card = CardId::new();
    let path = PathBuf::from("notes.txt");
    runtime.generation = 1;
    runtime.selected = Some(RepositoryFile {
        path: path.clone(),
        staged_old_path: None,
        unstaged_old_path: None,
        staged: false,
        unstaged: true,
        status: Some(" M".into()),
        directory: false,
        index_oid: None,
        conflicted: false,
    });
    let mut document = EditorDocument::unlinked(
        path.clone(),
        "before\n".into(),
        blake3::hash(b"before\n"),
        false,
    );
    document.content = text_editor::Content::with_text("typed later\n");
    document.dirty = true;
    document.revision = 2;
    let identity = AsyncIdentity {
        card,
        worktree: PathBuf::from("/repo"),
        path: path.clone(),
        generation: 1,
    };
    document.active_save = Some(SaveTicket {
        id: 7,
        identity: identity.clone(),
        revision: 1,
        history_revision: if content_matches(&document.content, "submitted\n") {
            document.history.revision()
        } else {
            u64::MAX
        },
        basis: None,
        snapshot_source: text_editor::Content::<cosmic::Renderer>::with_text("submitted\n")
            .text_snapshot(),
        snapshot: "submitted\n".into(),
    });
    runtime.document = DocumentState::Editable(document);

    let _ = runtime.update(RepositoryAction::SaveFinished {
        identity,
        ticket: 7,
        revision: 1,
        saved_text: "submitted\n".into(),
        result: Ok(SaveOutcome::Saved {
            content_hash: blake3::hash(b"submitted\n"),
            durability: SaveDurability::Durable,
        }),
    });

    let DocumentState::Editable(document) = &runtime.document else {
        panic!("document should remain editable");
    };
    assert_eq!(document.saved_text, "submitted\n");
    assert_eq!(document.content.text(), "typed later\n");
    assert!(document.dirty);
    assert!(document.active_save.is_none());
}

#[test]
fn post_persist_failure_uses_submitted_snapshot_as_baseline_and_fences_edit_back() {
    let card = CardId::new();
    let runtime = RepositoryRuntime::post_persist_warning_fixture(card);

    let DocumentState::Editable(document) = &runtime.document else {
        panic!("document should remain editable");
    };
    assert_eq!(document.saved_text, "B\n");
    assert_eq!(document.disk_hash, blake3::hash(b"B\n"));
    assert_eq!(document.content.text(), "A\n");
    assert_eq!(document.revision, 2);
    assert!(document.dirty);
    assert!(document.active_save.is_none());
    assert!(
        document
            .durability_warning
            .as_deref()
            .is_some_and(|cause| !cause.is_empty())
    );
    assert_eq!(runtime.save_error(), Some(UNCONFIRMED_SAVE));
    assert!(runtime.blocks_navigation());
    assert!(runtime.can_save());
    assert!(runtime.inspector_context().can_reload);
}

#[test]
fn pre_persist_failure_keeps_original_baseline_and_unsaved_buffer_dirty() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::post_persist_failure_fixture(card);
    let DocumentState::Editable(document) = &mut runtime.document else {
        panic!("document should remain editable");
    };
    document.content = text_editor::Content::with_text("B\n");
    document.dirty = true;
    document.revision = 1;
    let ticket = document.active_save.clone().expect("save is in flight");

    let _ = runtime.update(RepositoryAction::SaveFinished {
        identity: ticket.identity,
        ticket: ticket.id,
        revision: ticket.revision,
        saved_text: ticket.snapshot,
        result: Err(FileIoError::Io("injected failure before persist".into())),
    });

    let DocumentState::Editable(document) = &runtime.document else {
        panic!("document should remain editable");
    };
    assert_eq!(document.saved_text, "A\n");
    assert_eq!(document.disk_hash, blake3::hash(b"A\n"));
    assert_eq!(document.content.text(), "B\n");
    assert!(document.dirty);
    assert!(document.durability_warning().is_none());
    assert!(
        document
            .error
            .as_deref()
            .is_some_and(|error| error.contains("failure before persist"))
    );
    assert!(runtime.blocks_navigation());
}

#[test]
fn failed_retry_keeps_post_persist_warning_visible_and_navigation_fenced() {
    if super::test_support::isolated_test(
        "repository_widget::tests::failed_retry_keeps_post_persist_warning_visible_and_navigation_fenced",
    ) {
        return;
    }
    let card = CardId::new();
    let (_directory, mut runtime) = save_warning_fixture(card);
    let _retry = runtime.request_save(card, false);
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("document should remain editable");
    };
    let ticket = document.active_save.clone().expect("retry is in flight");

    let _ = runtime.update(RepositoryAction::SaveFinished {
        identity: ticket.identity,
        ticket: ticket.id,
        revision: ticket.revision,
        saved_text: ticket.snapshot,
        result: Err(FileIoError::Io(
            "injected retry failure before persist".into(),
        )),
    });

    let message = runtime.save_error().expect("combined warning is visible");
    assert!(message.contains("retry failure before persist"));
    assert!(message.ends_with(UNCONFIRMED_SAVE));
    assert!(runtime.blocks_navigation());
    assert!(runtime.can_save());
    let context = runtime.inspector_context();
    assert_eq!(context.document, "Save not confirmed");
    assert!(
        context
            .document_error
            .as_deref()
            .is_some_and(|message| message.contains("retry failure before persist")
                && message.ends_with(UNCONFIRMED_SAVE))
    );
    assert!(context.can_reload);
    assert!(context.can_save);
}

/// A real file read without opening any save/recovery authority.
fn reload_read_fixture(card: CardId) -> (tempfile::TempDir, RepositoryRuntime, AsyncIdentity) {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("notes.txt"),
        "original line\nsecond line\n",
    )
    .unwrap();
    let mut runtime = RepositoryRuntime::new_directory(RepositoryView {
        project: ProjectId::new(),
        repository: directory.path().to_owned(),
        worktree: directory.path().to_owned(),
        selected_file: Some("notes.txt".into()),
        reveal: None,
    });
    drop(runtime.initial_load(card));
    let identity = runtime.current_identity(card, "notes.txt".into());
    finish_reload_read(&mut runtime, identity.clone());
    assert!(runtime.original_read_attested);
    drop(runtime.take_lsp_intents());
    (directory, runtime, identity)
}

fn finish_reload_read(runtime: &mut RepositoryRuntime, identity: AsyncIdentity) {
    let result = crate::editor::read_file_at(
        &identity.worktree,
        &identity.path,
        crate::editor::PdfTone::Original,
        runtime.original_editor_root.clone(),
    );
    drop(runtime.update(RepositoryAction::FileLoadedAt {
        identity,
        result: result.map(Box::new),
    }));
}

#[test]
fn failed_or_noneditable_reload_keeps_unsaved_text_selection_and_history() {
    for replacement in ["deleted", "binary", "invalid utf8", "oversize"] {
        let card = CardId::new();
        let (directory, mut runtime, stale) = reload_read_fixture(card);
        move_to_start(&mut runtime, card);
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
        }));
        let edited = runtime.editor_text().unwrap();
        let DocumentState::Editable(document) = &mut runtime.document else {
            panic!()
        };
        // The conflict state exposes the ordinary Reload control.
        let conflict = replacement != "invalid utf8";
        document.conflict = conflict;
        document.content.set_cursor(text_editor::Cursor {
            position: text_editor::Position { line: 0, column: 5 },
            selection: Some(text_editor::Position { line: 0, column: 1 }),
        });
        let cursor = document.content.cursor();
        let revision = document.revision;
        let version = document.lsp_version;
        let saved = document.saved_text.clone();
        let hash = document.disk_hash;
        assert!(document.history.can_undo());
        assert!(!document.history.can_redo());
        drop(runtime.take_lsp_intents());
        let stale_read = crate::editor::read_file_at(
            directory.path(),
            Path::new("notes.txt"),
            crate::editor::PdfTone::Original,
            runtime.original_editor_root.clone(),
        )
        .unwrap();
        let path = directory.path().join("notes.txt");
        match replacement {
            "deleted" => std::fs::remove_file(&path).unwrap(),
            "binary" => std::fs::write(&path, b"whole\0binary").unwrap(),
            "invalid utf8" => std::fs::write(&path, b"valid prefix\xff").unwrap(),
            "oversize" => std::fs::File::create(&path)
                .unwrap()
                .set_len(crate::editor::MAX_EDITABLE_FILE_BYTES + 1)
                .unwrap(),
            _ => unreachable!(),
        }
        drop(runtime.update(RepositoryAction::Reload { card }));
        let pending = runtime.current_identity(card, "notes.txt".into());
        assert_ne!(pending.generation, stale.generation);
        assert!(runtime.is_dirty() && runtime.blocks_navigation());
        assert!(!runtime.can_abandon_unsaved_changes());
        assert!(!runtime.can_save() && !runtime.can_discard_edits());
        assert!(runtime.editor_focus_target(card).is_none());
        assert_eq!(runtime.take_lsp_intents(), vec![LspIntent::Close]);

        // Repeat Reload, navigation, typing and history callbacks may not
        // replace or mutate the predecessor while its read is pending.
        for action in [
            RepositoryAction::Reload { card },
            RepositoryAction::OpenFile {
                card,
                path: "other.txt".into(),
            },
            RepositoryAction::EditorAction {
                card,
                action: text_editor::Action::Edit(text_editor::Edit::Insert('q')),
            },
            RepositoryAction::Undo { card },
            RepositoryAction::DiscardEdits { card },
        ] {
            drop(runtime.update(action));
        }
        assert_eq!(runtime.current_identity(card, "notes.txt".into()), pending);
        let DocumentState::Loading {
            predecessor: Some(document),
        } = &runtime.document
        else {
            panic!("the same unsaved buffer must remain retained")
        };
        assert_eq!(document.content.text(), edited);
        assert_eq!(document.content.cursor(), cursor);
        assert_eq!(document.revision, revision);

        // A late old-document callback cannot steal the retained buffer.
        drop(runtime.update(RepositoryAction::FileLoadedAt {
            identity: stale,
            result: Ok(Box::new(stale_read)),
        }));
        assert!(!runtime.original_read_attested);
        assert!(runtime.is_dirty() && runtime.blocks_navigation());
        drop(runtime.preview_fragment(card, "L2:6"));
        assert!(runtime.pending_fragment.is_some());
        finish_reload_read(&mut runtime, pending.clone());
        assert!(
            !runtime.original_read_attested,
            "rejected disk bytes cannot attest the old text: {replacement}"
        );
        assert_eq!(runtime.current_identity(card, "notes.txt".into()), pending);
        assert_eq!(runtime.selected_path(), Some(Path::new("notes.txt")));
        assert!(runtime.pending_fragment.is_none());
        assert!(runtime.pending_editor_navigation.is_none());
        let DocumentState::Editable(document) = &runtime.document else {
            panic!("failed {replacement} reload must keep the editor")
        };
        assert_eq!(document.content.text(), edited, "{replacement}");
        assert_eq!(document.content.cursor(), cursor, "{replacement}");
        assert_eq!(
            (document.revision, document.lsp_version),
            (revision, version)
        );
        assert_eq!(document.saved_text, saved);
        assert_eq!(document.disk_hash, hash);
        assert!(
            document.conflict,
            "what is on disk is not this text, so saving waits for a decision"
        );
        assert!(document.dirty);
        assert!(document.history.can_undo() && !document.history.can_redo());
        let detail = runtime.save_error().unwrap();
        assert!(detail.contains("Your text is kept here"), "{detail}");
        let problem = document.disk_problem.as_ref().unwrap();
        let expected = match replacement {
            "deleted" => {
                assert_eq!(*problem, DiskProblem::Deleted);
                ""
            }
            "binary" => "binary data",
            "invalid utf8" => "not valid UTF-8",
            "oversize" => "editable files are limited",
            _ => unreachable!(),
        };
        let cause = problem.cause().unwrap_or_default();
        assert!(cause.contains(expected), "{replacement}: {cause}");
        assert!(runtime.is_dirty() && runtime.blocks_navigation());
        assert!(
            matches!(runtime.take_lsp_intents().as_slice(), [LspIntent::Open { text, version: open_version, .. }] if text == &LspChangeText::from(edited.as_str()) && *open_version == version)
        );
        drop(runtime.update(RepositoryAction::Undo { card }));
        assert_eq!(
            runtime.editor_text().as_deref(),
            Some("original line\nsecond line\n")
        );
        drop(runtime.update(RepositoryAction::Redo { card }));
        assert_eq!(runtime.editor_text().as_deref(), Some(edited.as_str()));
    }
}

#[test]
fn rejected_reload_preserves_foreground_focus_until_the_editor_is_visible() {
    use cosmic::iced::advanced::widget::operation;
    use cosmic::iced::futures::StreamExt;

    struct FocusProbe(widget::Id, bool);
    impl Operation for FocusProbe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }

        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if id == Some(&self.0) {
                self.1 = state.is_focused();
            }
        }
    }

    fn apply_widgets<Message: 'static>(
        task: Task<Message>,
        element: &mut Element<'_, ()>,
        tree: &mut Tree,
        node: &layout::Node,
        renderer: &cosmic::Renderer,
    ) {
        let executor = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        executor.block_on(async {
            if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                while let Some(action) = stream.next().await {
                    let iced::runtime::Action::Widget(mut operation) = action else {
                        panic!("restoring local scroll/focus must not dispatch other work");
                    };
                    loop {
                        element.as_widget_mut().operate(
                            tree,
                            Layout::new(node),
                            renderer,
                            operation.as_mut(),
                        );
                        match operation.finish() {
                            operation::Outcome::Chain(next) => operation = next,
                            operation::Outcome::None | operation::Outcome::Some(()) => break,
                        }
                    }
                }
            }
        });
    }

    let card = CardId::new();
    let (directory, mut runtime, _) = reload_read_fixture(card);
    move_to_start(&mut runtime, card);
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
    }));
    let edited = runtime.editor_text().unwrap();
    let cursor = runtime.cursor_position();
    std::fs::remove_file(directory.path().join("notes.txt")).unwrap();
    drop(runtime.update(RepositoryAction::Reload { card }));
    let identity = runtime.current_identity(card, "notes.txt".into());
    let result = crate::editor::read_file_at(
        &identity.worktree,
        &identity.path,
        crate::editor::PdfTone::Original,
        runtime.original_editor_root.clone(),
    );
    assert!(result.as_ref().unwrap().clone().into_parts().1.is_err());

    // The editor is not mounted while a Work form or dialog owns input.
    // Apply the real accepted-read task to that foreground native widget:
    // focusing an absent editor would unfocus this field too.
    let renderer = headless_renderer();
    let foreground = widget::Id::unique();
    let mut element: Element<'_, ()> = iced::widget::text_input("PR URL", "unsent value")
        .id(foreground.clone())
        .on_input(|_| ())
        .into();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(480.0, 120.0)),
    );
    apply_widgets(
        iced::widget::operation::focus::<()>(foreground.clone()),
        &mut element,
        &mut tree,
        &node,
        &renderer,
    );
    let mut before = FocusProbe(foreground.clone(), false);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut before);
    assert!(
        before.1,
        "the foreground field must actually own native focus"
    );

    let completion = runtime.update(RepositoryAction::FileLoadedAt {
        identity,
        result: result.map(Box::new),
    });
    let target = runtime.loaded_focus_target(card).unwrap();
    apply_widgets(
        Task::batch([
            completion,
            crate::workspace_widget::focus_after_loading(editor_focus_id(card), target),
        ]),
        &mut element,
        &mut tree,
        &node,
        &renderer,
    );
    let mut after = FocusProbe(foreground, false);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut after);
    assert!(
        after.1,
        "a hidden failed Reload must preserve foreground focus"
    );
    assert_eq!(runtime.editor_text().as_deref(), Some(edited.as_str()));
    assert_eq!(runtime.cursor_position(), cursor);

    // The shell can deliver the retained request once this editor really
    // owns input again; it is not consumed by the hidden completion task.
    let target = runtime.take_restored_editor_focus(card).unwrap();
    assert!(runtime.take_restored_editor_focus(card).is_none());
    let mut editor: Element<'_, ()> =
        editor_surface(card, &runtime, TabFocus::default()).map(|_| ());
    let mut editor_tree = Tree::new(editor.as_widget());
    let editor_node = editor.as_widget_mut().layout(
        &mut editor_tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(480.0, 240.0)),
    );
    apply_widgets(
        crate::workspace_widget::focus_after_loading::<()>(editor_focus_id(card), target.clone()),
        &mut editor,
        &mut editor_tree,
        &editor_node,
        &renderer,
    );
    let mut visible = FocusProbe(target, false);
    editor.as_widget_mut().operate(
        &mut editor_tree,
        Layout::new(&editor_node),
        &renderer,
        &mut visible,
    );
    assert!(
        visible.1,
        "the visible editor must still accept its focus handoff"
    );
}

/// While a Reload reads the file, the buffer it keeps on screen takes the
/// caret but no typing, which the text about to change would misplace: it
/// reads as read-only until the read lands, and blocks nothing meanwhile.
#[test]
fn a_reload_takes_the_caret_but_no_typing_until_its_read_lands() {
    let card = CardId::new();
    let (directory, mut runtime, _) = reload_read_fixture(card);
    drop(runtime.update(RepositoryAction::Reload { card }));
    std::fs::write(
        directory.path().join("notes.txt"),
        "original line\nsecond line, changed\n",
    )
    .unwrap();
    for action in [
        text_editor::Action::Move(text_editor::Motion::End),
        text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    ] {
        drop(runtime.update(RepositoryAction::EditorAction { card, action }));
    }
    assert!(runtime.retains_reload_buffer());
    assert!(!runtime.blocks_navigation(), "a clean read holds nothing");
    let current = runtime.current_identity(card, "notes.txt".into());
    finish_reload_read(&mut runtime, current);
    assert_eq!(
        runtime.editor_text().as_deref(),
        Some("original line\nsecond line, changed\n")
    );
    assert_eq!(
        runtime.cursor_position(),
        Some(LspPosition::new(0, 13)),
        "the caret moved during the read"
    );
    assert!(!runtime.is_dirty());
}

/// During a Reload's read the kept buffer still copies, but Cut neither
/// copies nor deletes, and the label saying why it takes no typing waits
/// for this read's own delay rather than flashing for a fast one.
#[test]
fn a_reload_copies_but_does_not_cut_and_labels_only_a_slow_read() {
    let card = CardId::new();
    let (_directory, mut runtime, stale) = reload_read_fixture(card);
    drop(runtime.update(RepositoryAction::Reload { card }));
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::SelectAll,
    }));
    let selection = runtime.selected_text();
    assert!(selection.is_some(), "the kept selection is copyable");
    assert!(runtime.clipboard(card, ClipboardOp::Copy).units() > 0);
    assert_eq!(
        runtime.clipboard(card, ClipboardOp::Cut).units(),
        0,
        "Cut would copy text the read leaves in place"
    );
    assert_eq!(runtime.selected_text(), selection);
    assert!(!runtime.reading_shown);
    drop(runtime.update(RepositoryAction::ReadingDue { identity: stale }));
    assert!(
        !runtime.reading_shown,
        "an earlier read's delay labels nothing"
    );
    let current = runtime.current_identity(card, "notes.txt".into());
    drop(runtime.update(RepositoryAction::ReadingDue {
        identity: current.clone(),
    }));
    assert!(runtime.reading_shown);
    finish_reload_read(&mut runtime, current.clone());
    assert!(!runtime.retains_reload_buffer());
    drop(runtime.update(RepositoryAction::Reload { card }));
    assert!(!runtime.reading_shown, "each read waits out its own delay");
}

/// A clean buffer being read again holds nothing the reader could lose, so
/// opening another file meanwhile opens it.
#[test]
fn a_clean_reload_lets_another_file_open_during_the_read() {
    let card = CardId::new();
    let (directory, mut runtime, _) = reload_read_fixture(card);
    std::fs::write(directory.path().join("other.txt"), "other file\n").unwrap();
    drop(runtime.update(RepositoryAction::Reload { card }));
    assert!(runtime.retains_reload_buffer());
    assert!(!runtime.blocks_navigation());
    drop(runtime.update(RepositoryAction::OpenFile {
        card,
        path: "other.txt".into(),
    }));
    let current = runtime.current_identity(card, "other.txt".into());
    finish_reload_read(&mut runtime, current);
    assert_eq!(runtime.editor_text().as_deref(), Some("other file\n"));
}

#[test]
fn successful_reload_still_replaces_clean_and_explicitly_reloaded_dirty_documents() {
    for dirty in [false, true] {
        let card = CardId::new();
        let (directory, mut runtime, stale) = reload_read_fixture(card);
        if dirty {
            move_to_start(&mut runtime, card);
            drop(runtime.update(RepositoryAction::EditorAction {
                card,
                action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
            }));
        }
        std::fs::write(directory.path().join("notes.txt"), "replacement text\n").unwrap();
        drop(runtime.update(RepositoryAction::Reload { card }));
        let current = runtime.current_identity(card, "notes.txt".into());
        assert_ne!(current.generation, stale.generation);
        assert_eq!(runtime.is_dirty(), dirty);
        // A result for another selected path with this generation is refused too.
        let mut foreign = current.clone();
        foreign.path = "other.txt".into();
        drop(runtime.update(RepositoryAction::FileLoaded {
            identity: foreign,
            result: Err(FileIoError::Io("unrelated".into())),
        }));
        assert!(matches!(runtime.document, DocumentState::Loading { .. }));
        finish_reload_read(&mut runtime, current);
        assert_eq!(runtime.editor_text().as_deref(), Some("replacement text\n"));
        assert!(runtime.original_read_attested);
        assert!(!runtime.is_dirty() && !runtime.blocks_navigation());
        let DocumentState::Editable(document) = &runtime.document else {
            panic!()
        };
        // The reloaded buffer, clean or not, took the file as an edit of its
        // own, which Undo takes back without writing over the file.
        assert!(document.history.can_undo());
        drop(runtime.update(RepositoryAction::Undo { card }));
        let restored = runtime.editor_text().unwrap();
        assert_ne!(restored, "replacement text\n");
        assert_eq!(restored.starts_with('x'), dirty, "{restored:?}");
        // The file still holds what the Reload took, so the reader is asked
        // which to keep, and autosave waits for the answer rather than
        // writing the old text over it.
        assert!(runtime.is_dirty() && runtime.has_save_conflict());
        runtime.auto_save = true;
        assert_eq!(runtime.auto_save_revision(), None);
        assert_eq!(
            std::fs::read_to_string(directory.path().join("notes.txt")).unwrap(),
            "replacement text\n"
        );
    }
}

#[test]
fn failed_reload_releases_obsolete_diagram_work_without_forgetting_the_buffer() {
    let card = CardId::new();
    let (directory, mut runtime, stale) = reload_read_fixture(card);
    let DocumentState::Editable(document) = &mut runtime.document else {
        panic!()
    };
    document.markdown = true;
    document.conflict = true;
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::SelectAll,
    }));
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(
            "```mermaid\nflowchart LR; A-->B\n```\n".into(),
        ))),
    }));
    runtime.markdown_mode = MarkdownMode::Preview;
    drop(runtime.diagram_task(card));
    let DocumentState::Editable(document) = &runtime.document else {
        panic!()
    };
    let revision = document.revision;
    let tone_generation = document.diagram_tone_generation;
    let cancel = document.diagram_cancel.as_ref().unwrap().0.clone();
    assert!(document.diagram_pending.is_some());
    std::fs::remove_file(directory.path().join("notes.txt")).unwrap();
    drop(runtime.update(RepositoryAction::Reload { card }));
    assert!(cancel.is_cancelled());
    let current = runtime.current_identity(card, "notes.txt".into());
    finish_reload_read(&mut runtime, current);
    drop(runtime.update(RepositoryAction::DiagramsRendered {
        identity: stale,
        revision,
        tone_generation,
        result: vec![(
            blake3::hash(b"flowchart LR; A-->B"),
            preview::Diagram::Error("obsolete".into()),
        )],
    }));
    let DocumentState::Editable(document) = &runtime.document else {
        panic!()
    };
    assert_eq!(document.diagram_pending, None);
    assert!(document.diagram_cancel.is_none() && document.diagrams.is_empty());
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    let DocumentState::Editable(document) = &runtime.document else {
        panic!()
    };
    assert_eq!(document.diagram_pending, Some(revision));
    assert!(!document.diagram_cancel.as_ref().unwrap().0.is_cancelled());
    assert!(document.content.text().contains("flowchart LR; A-->B"));
    assert!(document.history.can_undo());
}

#[test]
fn reload_and_overwrite_resolve_post_persist_durability_warning_explicitly() {
    if super::test_support::isolated_test(
        "repository_widget::tests::reload_and_overwrite_resolve_post_persist_durability_warning_explicitly",
    ) {
        return;
    }
    let card = CardId::new();
    let (_directory, mut refused) = save_warning_fixture(card);
    let DocumentState::Editable(document) = &mut refused.document else {
        panic!()
    };
    document.dirty = false;
    let text = document.content.text();
    let warning = document.durability_warning().unwrap().to_owned();
    drop(refused.update(RepositoryAction::Reload { card }));
    assert!(matches!(&refused.document,
        DocumentState::Loading { predecessor: Some(document) }
            if document.durability_warning() == Some(warning.as_str())));
    let identity = refused.current_identity(card, "notes.txt".into());
    drop(refused.update(RepositoryAction::FileLoaded {
        identity,
        result: Err(FileIoError::Io("read refused after Reload began".into())),
    }));
    assert_eq!(refused.editor_text().as_deref(), Some(text.as_str()));
    assert!(!refused.is_dirty() && refused.blocks_navigation());
    let DocumentState::Editable(document) = &refused.document else {
        panic!()
    };
    assert_eq!(document.durability_warning(), Some(warning.as_str()));
    assert!(
        document
            .error
            .as_deref()
            .unwrap()
            .contains("Your text is kept here")
    );

    let mut reloaded = RepositoryRuntime::post_persist_warning_fixture(card);
    let _reload = reloaded.update(RepositoryAction::Reload { card });
    let identity = reloaded.current_identity(card, PathBuf::from("notes.txt"));
    let _ = reloaded.update(RepositoryAction::FileLoaded {
        identity,
        result: Ok(LoadedFile {
            source: "notes.txt".into(),
            content: FileContent::Editable {
                text: "B\n".into(),
                content_hash: blake3::hash(b"B\n"),
                markdown: false,
            },
        }),
    });
    assert!(!reloaded.blocks_navigation());
    assert!(reloaded.save_error().is_none());

    let (_directory, mut overwritten) = save_warning_fixture(card);
    let _overwrite = overwritten.request_save(card, true);
    let DocumentState::Editable(document) = &overwritten.document else {
        panic!("document should remain editable");
    };
    let ticket = document.active_save.clone().expect("overwrite started");
    let _ = overwritten.update(RepositoryAction::SaveFinished {
        identity: ticket.identity,
        ticket: ticket.id,
        revision: ticket.revision,
        saved_text: ticket.snapshot,
        result: Ok(SaveOutcome::Saved {
            content_hash: blake3::hash(b"A\n"),
            durability: SaveDurability::Durable,
        }),
    });
    assert!(!overwritten.blocks_navigation());
    assert!(overwritten.save_error().is_none());
}

#[test]
fn obsolete_save_completion_cannot_change_document_or_release_navigation_fence() {
    let view = RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repo/.git"),
        worktree: PathBuf::from("/repo"),
        reveal: None,
    };
    let mut runtime = RepositoryRuntime::new(view);
    let card = CardId::new();
    let path = PathBuf::from("notes.txt");
    runtime.generation = 1;
    runtime.selected = Some(RepositoryFile {
        path: path.clone(),
        staged_old_path: None,
        unstaged_old_path: None,
        staged: false,
        unstaged: true,
        status: Some(" M".into()),
        directory: false,
        index_oid: None,
        conflicted: false,
    });
    let mut document = EditorDocument::unlinked(
        path.clone(),
        "disk\n".into(),
        blake3::hash(b"disk\n"),
        false,
    );
    document.content = text_editor::Content::with_text("newest\n");
    document.dirty = true;
    document.revision = 3;
    let identity = AsyncIdentity {
        card,
        worktree: PathBuf::from("/repo"),
        path: path.clone(),
        generation: 1,
    };
    document.active_save = Some(SaveTicket {
        id: 8,
        identity: identity.clone(),
        revision: 3,
        history_revision: if content_matches(&document.content, "newest\n") {
            document.history.revision()
        } else {
            u64::MAX
        },
        basis: None,
        snapshot_source: text_editor::Content::<cosmic::Renderer>::with_text("newest\n")
            .text_snapshot(),
        snapshot: "newest\n".into(),
    });
    runtime.document = DocumentState::Editable(document);

    let _ = runtime.update(RepositoryAction::SaveFinished {
        identity,
        ticket: 7,
        revision: 2,
        saved_text: "obsolete\n".into(),
        result: Ok(SaveOutcome::Saved {
            content_hash: blake3::hash(b"obsolete\n"),
            durability: SaveDurability::Durable,
        }),
    });

    let DocumentState::Editable(document) = &runtime.document else {
        panic!("document should remain editable");
    };
    assert_eq!(document.saved_text, "disk\n");
    assert_eq!(document.content.text(), "newest\n");
    assert!(document.active_save.is_none());
    assert!(document.conflict);
    assert!(
        document
            .error
            .as_deref()
            .is_some_and(|error| error.contains("can't tell whether this file was saved"))
    );
    assert!(runtime.blocks_navigation());
}

#[test]
fn save_in_flight_blocks_navigation_even_when_text_temporarily_matches_old_disk() {
    let mut document = EditorDocument::unlinked(
        PathBuf::from("notes.txt"),
        "disk\n".into(),
        blake3::hash(b"disk\n"),
        false,
    );
    document.revision = 2;
    document.active_save = Some(SaveTicket {
        id: 1,
        identity: AsyncIdentity {
            card: CardId::new(),
            worktree: PathBuf::from("/repo"),
            path: PathBuf::from("notes.txt"),
            generation: 1,
        },
        revision: 1,
        history_revision: if content_matches(&document.content, "submitted\n") {
            document.history.revision()
        } else {
            u64::MAX
        },
        basis: None,
        snapshot_source: text_editor::Content::<cosmic::Renderer>::with_text("submitted\n")
            .text_snapshot(),
        snapshot: "submitted\n".into(),
    });
    document.dirty = false;
    let view = RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repo/.git"),
        worktree: PathBuf::from("/repo"),
        reveal: None,
    };
    let mut runtime = RepositoryRuntime::new(view);
    runtime.document = DocumentState::Editable(document);
    assert!(!runtime.is_dirty());
    assert!(runtime.blocks_navigation());
}

#[test]
fn active_save_rejects_open_reload_and_discard_transitions() {
    let view = RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repo/.git"),
        worktree: PathBuf::from("/repo"),
        reveal: None,
    };
    let mut runtime = RepositoryRuntime::new(view);
    let card = CardId::new();
    let path = PathBuf::from("notes.txt");
    runtime.generation = 4;
    runtime.selected = Some(RepositoryFile {
        path: path.clone(),
        staged_old_path: None,
        unstaged_old_path: None,
        staged: false,
        unstaged: true,
        status: Some(" M".into()),
        directory: false,
        index_oid: None,
        conflicted: false,
    });
    let identity = AsyncIdentity {
        card,
        worktree: PathBuf::from("/repo"),
        path: path.clone(),
        generation: 4,
    };
    let mut document = EditorDocument::unlinked(
        path.clone(),
        "disk\n".into(),
        blake3::hash(b"disk\n"),
        false,
    );
    document.content = text_editor::Content::with_text("submitted\n");
    document.dirty = true;
    document.revision = 1;
    document.active_save = Some(SaveTicket {
        id: 9,
        identity,
        revision: 1,
        history_revision: if content_matches(&document.content, "submitted\n") {
            document.history.revision()
        } else {
            u64::MAX
        },
        basis: None,
        snapshot_source: text_editor::Content::<cosmic::Renderer>::with_text("submitted\n")
            .text_snapshot(),
        snapshot: "submitted\n".into(),
    });
    runtime.document = DocumentState::Editable(document);

    for action in [
        RepositoryAction::DiscardEdits { card },
        RepositoryAction::Reload { card },
        RepositoryAction::OpenFile {
            card,
            path: PathBuf::from("other.txt"),
        },
        RepositoryAction::ApplySourceSurface { card, diff: true },
        RepositoryAction::ApplyMarkdownMode {
            card,
            preview: true,
        },
    ] {
        let _ = runtime.update(action);
    }

    assert_eq!(runtime.generation, 4);
    assert_eq!(runtime.selected.as_ref().unwrap().path, path);
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("the active save document must remain installed");
    };
    assert_eq!(document.content.text(), "submitted\n");
    assert_eq!(
        document.active_save.as_ref().map(|ticket| ticket.id),
        Some(9)
    );
    assert!(runtime.blocks_navigation());
    assert_eq!(runtime.source_surface, SourceSurface::Editor);
    assert_eq!(runtime.markdown_mode, MarkdownMode::Edit);
}

#[test]
fn mutation_refresh_reconciles_staging_without_obsoleting_document_loads() {
    let card = CardId::new();
    let (mut runtime, identity) = RepositoryRuntime::lsp_selection_fixture(card);
    runtime.source_surface = SourceSurface::Diff;
    let old_request = runtime.next_diff_request;
    let _ = runtime.refresh_after_mutation(card);
    let mut staged = runtime.selected.clone().unwrap();
    staged.staged = true;
    staged.unstaged = false;
    staged.status = Some("M ".into());
    let _ = runtime.update(RepositoryAction::FilesLoaded {
        identity: AsyncIdentity {
            card,
            worktree: identity.worktree.clone(),
            path: PathBuf::from("."),
            generation: runtime.file_list_generation,
        },
        result: Ok(vec![staged]),
    });
    let _ = runtime.update(RepositoryAction::FileLoaded {
        identity: identity.clone(),
        result: Ok(LoadedFile {
            source: identity.path.clone(),
            content: FileContent::Editable {
                text: "loaded\n".into(),
                content_hash: blake3::hash(b"loaded\n"),
                markdown: false,
            },
        }),
    });
    let _ = runtime.update(RepositoryAction::DiffLoaded {
        identity,
        basis: DiffBasis::IndexToWorktree,
        request: old_request,
        content: Box::new(RenderedDiff::Error("obsolete diff".into())),
    });
    let context = runtime.inspector_context();
    assert!(context.has_staged);
    assert!(!context.has_unstaged);
    assert_eq!(runtime.diff_basis, DiffBasis::HeadToIndex);
    assert!(runtime.diff_state(&DiffBasis::IndexToWorktree).is_none());
    assert!(matches!(
        runtime.diff_state(&DiffBasis::HeadToIndex),
        Some(DiffState::Loading { .. })
    ));
    assert!(matches!(
        &runtime.document,
        DocumentState::Editable(document) if document.content.text() == "loaded\n"
    ));
}

#[test]
fn mutation_refresh_keeps_dirty_buffer_save_and_pinned_commit_when_path_disappears() {
    let card = CardId::new();
    let (mut runtime, completion) = RepositoryRuntime::post_persist_failure_fixture(card);
    let DocumentState::Editable(document) = &mut runtime.document else {
        unreachable!();
    };
    document.replace_text("still editing\n");
    let commit = DiffBasis::CommitToParent {
        oid: fixture_oid(1),
        parent: Some(fixture_oid(2)),
    };
    runtime.diff_basis = commit.clone();
    runtime.source_surface = SourceSurface::Diff;
    runtime.set_diff_state(
        commit.clone(),
        DiffState::ready(staged_text_diff(model_with(4))),
    );
    let _ = runtime.refresh_after_mutation(card);
    let _ = runtime.update(RepositoryAction::FilesLoaded {
        identity: AsyncIdentity {
            card,
            worktree: runtime.descriptor.worktree.clone(),
            path: PathBuf::from("."),
            generation: runtime.file_list_generation,
        },
        result: Ok(Vec::new()),
    });
    let context = runtime.inspector_context();
    assert!(!context.has_staged && !context.has_unstaged);
    assert!(context.dirty && context.saving);
    assert_eq!(runtime.diff_basis, commit);
    assert_eq!(runtime.source_surface, SourceSurface::Diff);
    assert_eq!(context.diff_additions, Some(4));
    let _ = runtime.update(completion);
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("mutation refresh must retain the edited buffer");
    };
    assert_eq!(document.content.text(), "still editing\n");
    assert_eq!(document.saved_text, "B\n");
    assert!(document.dirty);
    assert!(document.active_save.is_none());
    assert!(!document.conflict);
}

#[test]
fn save_completion_supersedes_status_read_started_before_it() {
    let card = CardId::new();
    let (mut runtime, completion) = RepositoryRuntime::post_persist_failure_fixture(card);
    let _ = runtime.refresh_after_mutation(card);
    let stale_identity = AsyncIdentity {
        card,
        worktree: runtime.descriptor.worktree.clone(),
        path: PathBuf::from("."),
        generation: runtime.file_list_generation,
    };
    let _ = runtime.update(completion);
    let _ = runtime.update(RepositoryAction::FilesLoaded {
        identity: stale_identity,
        result: Ok(Vec::new()),
    });
    assert!(runtime.mutation_refresh_pending);
    let mut changed = runtime.selected.clone().unwrap();
    changed.unstaged = true;
    changed.status = Some(" M".into());
    let _ = runtime.update(RepositoryAction::FilesLoaded {
        identity: AsyncIdentity {
            card,
            worktree: runtime.descriptor.worktree.clone(),
            path: PathBuf::from("."),
            generation: runtime.file_list_generation,
        },
        result: Ok(vec![changed]),
    });
    assert!(runtime.inspector_context().has_unstaged);
    // Edit marks the saved change against a fresh read of the index.
    assert!(matches!(
        runtime.diff_state(&DiffBasis::IndexToWorktree),
        Some(DiffState::Loading { .. })
    ));
    assert!(!runtime.is_saving());
}

#[test]
fn file_list_refresh_does_not_obsolete_a_pending_document_load() {
    let view = RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repo/.git"),
        worktree: PathBuf::from("/repo"),
        reveal: None,
    };
    let mut runtime = RepositoryRuntime::new(view);
    let card = CardId::new();
    let path = PathBuf::from("notes.md");
    runtime.generation = 4;
    runtime.selected = Some(RepositoryFile {
        path: path.clone(),
        staged_old_path: None,
        unstaged_old_path: None,
        staged: false,
        unstaged: true,
        status: Some(" M".into()),
        directory: false,
        index_oid: None,
        conflicted: false,
    });
    runtime.document = DocumentState::Loading { predecessor: None };

    let _refresh = runtime.update(RepositoryAction::RefreshFiles { card });
    assert_eq!(runtime.generation, 4);
    assert_eq!(runtime.file_list_generation, 1);
    let _ = runtime.update(RepositoryAction::FileLoaded {
        identity: AsyncIdentity {
            card,
            worktree: PathBuf::from("/repo"),
            path: path.clone(),
            generation: 4,
        },
        result: Ok(LoadedFile {
            source: path.clone(),
            content: FileContent::Editable {
                text: "loaded\n".into(),
                content_hash: blake3::hash(b"loaded\n"),
                markdown: true,
            },
        }),
    });
    let _ = runtime.update(RepositoryAction::FilesLoaded {
        identity: AsyncIdentity {
            card,
            worktree: PathBuf::from("/repo"),
            path: PathBuf::from("."),
            generation: 1,
        },
        result: Ok(vec![RepositoryFile {
            path: path.clone(),
            staged_old_path: None,
            unstaged_old_path: None,
            staged: true,
            unstaged: false,
            status: Some("M ".into()),
            directory: false,
            index_oid: None,
            conflicted: false,
        }]),
    });

    assert!(matches!(
        runtime.document,
        DocumentState::Editable(ref document) if document.path == path
    ));
    assert!(
        runtime
            .selected
            .as_ref()
            .is_some_and(|selected| !selected.staged && selected.unstaged)
    );
    assert_eq!(runtime.diff_basis, DiffBasis::IndexToWorktree);
}

#[test]
fn file_list_refresh_does_not_obsolete_an_active_save() {
    let view = RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repo/.git"),
        worktree: PathBuf::from("/repo"),
        reveal: None,
    };
    let mut runtime = RepositoryRuntime::new(view);
    let card = CardId::new();
    let path = PathBuf::from("notes.txt");
    runtime.generation = 7;
    runtime.selected = Some(RepositoryFile {
        path: path.clone(),
        staged_old_path: None,
        unstaged_old_path: None,
        staged: false,
        unstaged: true,
        status: Some(" M".into()),
        directory: false,
        index_oid: None,
        conflicted: false,
    });
    let identity = AsyncIdentity {
        card,
        worktree: PathBuf::from("/repo"),
        path: path.clone(),
        generation: 7,
    };
    let mut document =
        EditorDocument::unlinked(path, "before\n".into(), blake3::hash(b"before\n"), false);
    document.content = text_editor::Content::with_text("after\n");
    document.dirty = true;
    document.revision = 1;
    document.active_save = Some(SaveTicket {
        id: 2,
        identity: identity.clone(),
        revision: 1,
        history_revision: if content_matches(&document.content, "after\n") {
            document.history.revision()
        } else {
            u64::MAX
        },
        basis: None,
        snapshot_source: text_editor::Content::<cosmic::Renderer>::with_text("after\n")
            .text_snapshot(),
        snapshot: "after\n".into(),
    });
    runtime.document = DocumentState::Editable(document);

    let _refresh = runtime.update(RepositoryAction::RefreshFiles { card });
    let _ = runtime.update(RepositoryAction::SaveFinished {
        identity,
        ticket: 2,
        revision: 1,
        saved_text: "after\n".into(),
        result: Ok(SaveOutcome::Saved {
            content_hash: blake3::hash(b"after\n"),
            durability: SaveDurability::Durable,
        }),
    });

    assert_eq!(runtime.generation, 7);
    assert_eq!(runtime.file_list_generation, 1);
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("the saved document must remain installed");
    };
    assert!(!document.dirty);
    assert!(document.active_save.is_none());
    assert!(!document.conflict);
    // Edit marks the saved change against a fresh read of the index.
    assert!(matches!(
        runtime.diff_state(&DiffBasis::IndexToWorktree),
        Some(DiffState::Loading { .. })
    ));
}

#[test]
fn starting_a_save_preserves_the_diff_review_surface() {
    if super::test_support::isolated_test(
        "repository_widget::tests::starting_a_save_preserves_the_diff_review_surface",
    ) {
        return;
    }
    let card = CardId::new();
    let (_directory, mut runtime, _) = save_fixture(card, "notes.md", "disk\n");
    let DocumentState::Editable(document) = &mut runtime.document else {
        unreachable!()
    };
    document.replace_text("changed\n");
    runtime.source_surface = SourceSurface::Diff;
    runtime.markdown_mode = MarkdownMode::Preview;

    let _save = runtime.request_save(card, false);

    assert!(runtime.is_saving());
    assert_eq!(runtime.source_surface, SourceSurface::Diff);
    assert_eq!(runtime.markdown_mode, MarkdownMode::Preview);
}

#[test]
fn autosave_ignores_stale_edits_and_preserves_the_current_surface() {
    if super::test_support::isolated_test(
        "repository_widget::tests::autosave_ignores_stale_edits_and_preserves_the_current_surface",
    ) {
        return;
    }
    let card = CardId::new();
    let (_directory, mut runtime, identity) = save_fixture(card, "notes.txt", "disk\n");
    let DocumentState::Editable(document) = &mut runtime.document else {
        unreachable!();
    };
    document.replace_text("first\n");
    let revision = document.revision;
    drop(runtime.auto_save_task(card));
    let obsolete = RepositoryAction::AutoSaveDue {
        identity: identity.clone(),
        revision,
        ticket: runtime.next_auto_save_ticket,
    };
    let DocumentState::Editable(document) = &mut runtime.document else {
        unreachable!();
    };
    document.replace_text("latest\n");
    let revision = document.revision;
    drop(runtime.auto_save_task(card));
    drop(runtime.update(obsolete));
    assert!(!runtime.is_saving());

    runtime.source_surface = SourceSurface::Diff;
    runtime.markdown_mode = MarkdownMode::Preview;
    drop(runtime.update(RepositoryAction::AutoSaveDue {
        identity,
        revision,
        ticket: runtime.next_auto_save_ticket,
    }));
    assert!(runtime.is_saving());
    assert_eq!(runtime.source_surface, SourceSurface::Diff);
    assert_eq!(runtime.markdown_mode, MarkdownMode::Preview);
    drop(runtime.update(runtime.durable_active_save_completion()));
    let DocumentState::Editable(document) = &runtime.document else {
        unreachable!();
    };
    assert_eq!(document.saved_text, "latest\n");
    assert!(!runtime.is_dirty());
}

#[tokio::test]
async fn autosave_preserves_a_selection_replacement_typing_group_but_explicit_save_seals_it() {
    if super::test_support::isolated_test(
        "repository_widget::tests::autosave_preserves_a_selection_replacement_typing_group_but_explicit_save_seals_it",
    ) {
        return;
    }
    const ORIGINAL: &str =
        "// fixture header\npub fn target() -> i32 { 42 }\n\npub fn caller() -> i32 { target() }\n";
    // Some(true) autosaves mid-run; Some(false) explicitly saves;
    // None covers the native short burst followed only by explicit Save.
    for midway_save in [Some(true), Some(false), None] {
        let directory = Checkout::new();
        let root = directory.path().canonicalize().unwrap();
        let path = root.join("find.rs");
        std::fs::write(&path, ORIGINAL).unwrap();
        let card = CardId::new();
        let view = RepositoryView {
            selected_file: None,
            project: ProjectId::new(),
            repository: root.clone(),
            worktree: root.clone(),
            reveal: None,
        };
        let mut runtime = RepositoryRuntime::new_directory(view);
        let task = runtime.update(RepositoryAction::OpenFile {
            card,
            path: "find.rs".into(),
        });
        finish_navigation_task(&mut runtime, task).await;
        assert!(runtime.configure_save_recovery(Default::default(), vec![root]));
        let now = Instant::now();
        let DocumentState::Editable(document) = &mut runtime.document else {
            panic!("native editable fixture");
        };
        document.content.set_cursor(text_editor::Cursor {
            position: text_editor::Position {
                line: 1,
                column: 13,
            },
            selection: Some(text_editor::Position { line: 1, column: 7 }),
        });
        document.history_time = Some(now);
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert('c')),
        }));
        let first = ORIGINAL.replacen("target", "c", 1);
        assert_eq!(buffer_text(&runtime), first);

        let save = if midway_save == Some(true) {
            // Deliver the accepted 800 ms timer through its real reducer;
            // the following input is still within the 1,000 ms history
            // group. The injected edit clock avoids scheduler-dependent
            // grouping and no test sleeps or background timer runs.
            drop(runtime.auto_save_task(card));
            let selected = runtime.selected.as_ref().unwrap();
            let identity = runtime.current_identity(card, selected.path.clone());
            runtime.update(RepositoryAction::AutoSaveDue {
                identity,
                revision: document_revision(&runtime),
                ticket: runtime.next_auto_save_ticket,
            })
        } else if midway_save == Some(false) {
            runtime.update(RepositoryAction::Save {
                card,
                overwrite: false,
            })
        } else {
            Task::none()
        };
        finish_navigation_task(&mut runtime, save).await;
        if midway_save.is_some() {
            assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
            assert!(!runtime.is_dirty());
        }

        let DocumentState::Editable(document) = &mut runtime.document else {
            unreachable!();
        };
        document.history_time =
            Some(now + Duration::from_millis(if midway_save.is_some() { 900 } else { 28 }));
        for character in "hanged".chars() {
            drop(runtime.update(RepositoryAction::EditorAction {
                card,
                action: text_editor::Action::Edit(text_editor::Edit::Insert(character)),
            }));
        }
        let changed = ORIGINAL.replacen("target", "changed", 1);
        assert_eq!(buffer_text(&runtime), changed);
        assert!(runtime.is_dirty());
        let save = runtime.update(RepositoryAction::Save {
            card,
            overwrite: false,
        });
        finish_navigation_task(&mut runtime, save).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);

        drop(runtime.update(RepositoryAction::Undo { card }));
        let expected = if midway_save == Some(false) {
            &first
        } else {
            ORIGINAL
        };
        assert_eq!(buffer_text(&runtime), expected);
        let save = runtime.update(RepositoryAction::Save {
            card,
            overwrite: false,
        });
        finish_navigation_task(&mut runtime, save).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        assert!(!runtime.is_dirty());
        drop(runtime.update(RepositoryAction::Redo { card }));
        assert_eq!(buffer_text(&runtime), changed);
        assert!(runtime.is_dirty());
    }
}

#[test]
fn explicit_save_seals_typing_when_autosave_is_clean_or_in_flight() {
    if super::test_support::isolated_test(
        "repository_widget::tests::explicit_save_seals_typing_when_autosave_is_clean_or_in_flight",
    ) {
        return;
    }
    use cosmic::iced::futures::{FutureExt, StreamExt};

    for complete_before_explicit_save in [true, false] {
        let card = CardId::new();
        let (_directory, mut runtime, identity) = save_fixture(card, "notes.txt", "target\n");
        let now = Instant::now();
        let DocumentState::Editable(document) = &mut runtime.document else {
            unreachable!();
        };
        document.content.set_cursor(text_editor::Cursor {
            position: text_editor::Position { line: 0, column: 6 },
            selection: Some(text_editor::Position { line: 0, column: 0 }),
        });
        document.history_time = Some(now);
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert('c')),
        }));
        drop(runtime.auto_save_task(card));
        drop(runtime.update(RepositoryAction::AutoSaveDue {
            identity,
            revision: document_revision(&runtime),
            ticket: runtime.next_auto_save_ticket,
        }));
        assert!(runtime.is_saving());
        let completion = runtime.durable_active_save_completion();
        if complete_before_explicit_save {
            drop(runtime.update(completion.clone()));
            assert!(!runtime.is_dirty());
        }
        // The explicit gesture cannot start another write in either
        // state, but must still separate the user's next typing group.
        let next_save_ticket = runtime.next_save_ticket;
        let DocumentState::Editable(document) = &runtime.document else {
            unreachable!();
        };
        let active_save = document.active_save.clone();
        let task = runtime.update(RepositoryAction::Save {
            card,
            overwrite: false,
        });
        assert_eq!(runtime.next_save_ticket, next_save_ticket);
        let DocumentState::Editable(document) = &runtime.document else {
            unreachable!();
        };
        assert_eq!(document.active_save, active_save);
        // update batches its inner task with Find maintenance. Iced can
        // represent no work as Some(empty stream), so check the actual
        // contract instead of requiring a particular Option encoding.
        // The attested fixture retains its private checkout; neither state
        // starts another write.
        assert_eq!(task.units(), 0);
        if let Some(mut stream) = iced::runtime::task::into_stream(task) {
            assert!(matches!(stream.next().now_or_never(), Some(None)));
        }
        if !complete_before_explicit_save {
            drop(runtime.update(completion));
        }
        let DocumentState::Editable(document) = &mut runtime.document else {
            unreachable!();
        };
        document.history_time = Some(now + Duration::from_millis(900));
        for character in "hanged".chars() {
            drop(runtime.update(RepositoryAction::EditorAction {
                card,
                action: text_editor::Action::Edit(text_editor::Edit::Insert(character)),
            }));
        }
        assert_eq!(buffer_text(&runtime), "changed\n");
        assert!(runtime.is_dirty());
        drop(runtime.update(RepositoryAction::Undo { card }));
        assert_eq!(buffer_text(&runtime), "c\n");
        assert!(!runtime.is_dirty());
    }
}

#[test]
fn disabling_autosave_invalidates_an_already_scheduled_save() {
    if super::test_support::isolated_test(
        "repository_widget::tests::disabling_autosave_invalidates_an_already_scheduled_save",
    ) {
        return;
    }
    let card = CardId::new();
    let (_directory, mut runtime, identity) = save_fixture(card, "notes.txt", "disk\n");
    let DocumentState::Editable(document) = &mut runtime.document else {
        unreachable!();
    };
    document.replace_text("unsaved\n");
    let revision = document.revision;
    drop(runtime.auto_save_task(card));
    let due = RepositoryAction::AutoSaveDue {
        identity,
        revision,
        ticket: runtime.next_auto_save_ticket,
    };
    runtime.set_auto_save(false);
    runtime.set_auto_save(true);
    drop(runtime.auto_save_task(card));
    drop(runtime.update(due));
    assert!(!runtime.is_saving());
    assert!(runtime.is_dirty());
}

#[test]
fn editing_after_an_autosave_conflict_keeps_explicit_recovery_required() {
    if super::test_support::isolated_test(
        "repository_widget::tests::editing_after_an_autosave_conflict_keeps_explicit_recovery_required",
    ) {
        return;
    }
    let card = CardId::new();
    let (_directory, mut runtime, identity) = save_fixture(card, "notes.txt", "disk\n");
    let DocumentState::Editable(document) = &mut runtime.document else {
        unreachable!();
    };
    document.replace_text("unsaved\n");
    let revision = document.revision;
    drop(runtime.auto_save_task(card));
    drop(runtime.update(RepositoryAction::AutoSaveDue {
        identity,
        revision,
        ticket: runtime.next_auto_save_ticket,
    }));
    drop(runtime.update(runtime.conflicted_active_save_completion()));
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
    }));
    drop(runtime.auto_save_task(card));
    assert!(runtime.has_save_conflict());
    assert!(!runtime.is_saving());
    assert!(runtime.is_dirty());
}

#[test]
fn inspector_projection_tracks_loading_conflict_and_active_diff_facts() {
    let view = RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repo/.git"),
        worktree: PathBuf::from("/repo"),
        reveal: None,
    };
    let mut runtime = RepositoryRuntime::new(view);
    assert_eq!(runtime.inspector_context().file_list, "Loading");

    let file = RepositoryFile {
        path: PathBuf::from("notes.md"),
        staged_old_path: None,
        unstaged_old_path: None,
        staged: true,
        unstaged: true,
        status: Some("MM".into()),
        directory: false,
        index_oid: None,
        conflicted: false,
    };
    runtime.files = FileListState::Ready(vec![file.clone()]);
    runtime.selected = Some(file);
    let mut document = EditorDocument::unlinked(
        PathBuf::from("notes.md"),
        "before\n".into(),
        blake3::hash(b"before\n"),
        true,
    );
    document.dirty = true;
    document.conflict = true;
    document.error = Some("changed on disk".into());
    runtime.document = DocumentState::Editable(document);
    runtime.source_surface = SourceSurface::Diff;
    runtime.diff_basis = DiffBasis::HeadToIndex;
    runtime.diff_mode = DiffMode::Split;
    runtime.set_diff_state(
        DiffBasis::HeadToIndex,
        DiffState::ready(staged_text_diff(DiffModel {
            line_counts: [0; 2],
            before: Arc::from(""),
            after: Arc::from(""),
            rows_digest: 0,
            hunks: Vec::new(),
            absent: [false; 2],
            executable: [false; 2],
            ignored_whitespace: None,
            inline_rows: Vec::new(),
            split_rows: Vec::new(),
            inline_change_starts: vec![0, 2],
            split_change_starts: vec![0, 2],
            unchanged: Default::default(),
            additions: 3,
            deletions: 2,
            max_line_width: [0; 2],
            syntax: DiffSyntax::default(),
        })),
    );

    let context = runtime.inspector_context();
    assert_eq!(context.file_count, Some(1));
    assert_eq!(context.surface, "Diff");
    assert_eq!(context.document, "Save conflict");
    assert_eq!(context.document_error.as_deref(), Some("changed on disk"));
    assert!(context.conflict);
    assert!(context.has_staged && context.has_unstaged);
    assert_eq!(context.diff_basis, Some("Staged"));
    assert_eq!(context.diff_mode, Some("Split"));
    assert_eq!(context.diff_state, Some("Ready"));
    assert_eq!(context.diff_additions, Some(3));
    assert_eq!(context.diff_deletions, Some(2));
    assert_eq!(context.diff_change, Some((1, 2)));

    runtime.set_diff_state(
        DiffBasis::HeadToIndex,
        DiffState::Loading {
            request: 1,
            cancellation: CancellationToken::new(),
        },
    );
    runtime.set_diff_state(
        DiffBasis::HeadToIndex,
        DiffState::ready(RenderedDiff::Error("diff failed".into())),
    );
    assert_eq!(
        runtime.inspector_context().diff_error.as_deref(),
        Some("diff failed")
    );

    runtime.files = FileListState::Failed("status failed".into());
    let context = runtime.inspector_context();
    assert_eq!(context.file_list, "Unavailable");
    assert_eq!(context.file_error.as_deref(), Some("status failed"));
}

#[test]
fn direct_diff_basis_action_cannot_select_an_absent_basis() {
    let view = RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repo/.git"),
        worktree: PathBuf::from("/repo"),
        reveal: None,
    };
    let mut runtime = RepositoryRuntime::new(view);
    runtime.selected = Some(RepositoryFile {
        path: PathBuf::from("only-unstaged.txt"),
        staged_old_path: None,
        unstaged_old_path: None,
        staged: false,
        unstaged: true,
        status: Some(" M".into()),
        directory: false,
        index_oid: None,
        conflicted: false,
    });
    runtime.diff_basis = DiffBasis::IndexToWorktree;
    let card = CardId::new();
    let _ = runtime.update(RepositoryAction::ApplyDiffBasis {
        card,
        basis: DiffBasis::HeadToIndex,
    });
    assert_eq!(runtime.diff_basis, DiffBasis::IndexToWorktree);
}

#[test]
fn successful_save_reads_fresh_changes_for_the_editor_markers_and_the_diff() {
    for tracked in [true, false] {
        let view = RepositoryView {
            selected_file: None,
            project: ProjectId::new(),
            repository: PathBuf::from("/repo/.git"),
            worktree: PathBuf::from("/repo"),
            reveal: None,
        };
        let mut runtime = RepositoryRuntime::new(view);
        let card = CardId::new();
        let path = PathBuf::from(if tracked { "tracked.txt" } else { "new.txt" });
        runtime.generation = 1;
        runtime.selected = Some(RepositoryFile {
            path: path.clone(),
            staged_old_path: None,
            unstaged_old_path: None,
            staged: false,
            unstaged: !tracked,
            status: (!tracked).then(|| "??".into()),
            directory: false,
            index_oid: None,
            conflicted: false,
        });
        let mut document = EditorDocument::unlinked(
            path.clone(),
            "before\n".into(),
            blake3::hash(b"before\n"),
            false,
        );
        document.content = text_editor::Content::with_text("after\n");
        document.dirty = true;
        document.revision = 1;
        let identity = AsyncIdentity {
            card,
            worktree: PathBuf::from("/repo"),
            path: path.clone(),
            generation: 1,
        };
        document.active_save = Some(SaveTicket {
            id: 1,
            identity: identity.clone(),
            revision: 1,
            history_revision: if content_matches(&document.content, "after\n") {
                document.history.revision()
            } else {
                u64::MAX
            },
            basis: None,
            snapshot_source: text_editor::Content::<cosmic::Renderer>::with_text("after\n")
                .text_snapshot(),
            snapshot: "after\n".into(),
        });
        runtime.document = DocumentState::Editable(document);

        let _ = runtime.update(RepositoryAction::SaveFinished {
            identity,
            ticket: 1,
            revision: 1,
            saved_text: "after\n".into(),
            result: Ok(SaveOutcome::Saved {
                content_hash: blake3::hash(b"after\n"),
                durability: SaveDurability::Durable,
            }),
        });

        assert!(
            runtime
                .selected
                .as_ref()
                .is_some_and(RepositoryFile::changed)
        );
        assert_eq!(
            runtime
                .selected
                .as_ref()
                .and_then(|selected| selected.status.as_deref()),
            Some(if tracked { " M" } else { "??" })
        );
        // Edit marks the saved change, so it reads the comparison at once,
        // and Diff then shows that same read.
        let loading =
            |runtime: &RepositoryRuntime| match runtime.diff_state(&DiffBasis::IndexToWorktree) {
                Some(DiffState::Loading { request, .. }) => Some(*request),
                _ => None,
            };
        let request = loading(&runtime).expect("Edit reads the saved change");
        drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
        assert_eq!(loading(&runtime), Some(request));
    }
}

#[test]
fn successful_save_marks_a_staged_file_as_staged_and_unstaged() {
    assert_eq!(status_with_unstaged_change(Some("M "), false), "MM");
    assert_eq!(status_with_unstaged_change(None, false), " M");
    for status in ["??", "UU", "D?", "AA", " R", " T"] {
        assert_eq!(status_with_unstaged_change(Some(status), true), status);
    }
}

#[test]
fn diff_completions_are_fenced_per_basis_and_preserve_the_active_viewport() {
    let view = RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repo/.git"),
        worktree: PathBuf::from("/repo"),
        reveal: None,
    };
    let mut runtime = RepositoryRuntime::new(view);
    let card = CardId::new();
    let path = PathBuf::from("notes.txt");
    runtime.generation = 1;
    runtime.selected = Some(RepositoryFile {
        path: path.clone(),
        staged_old_path: None,
        unstaged_old_path: None,
        staged: true,
        unstaged: true,
        status: Some("MM".into()),
        directory: false,
        index_oid: None,
        conflicted: false,
    });
    runtime.diff_basis = DiffBasis::IndexToWorktree;
    runtime.diff_change = 2;
    runtime.diff_viewport = ListViewport {
        offset: 600.0,
        height: 300.0,
    };
    runtime.set_diff_state(
        DiffBasis::HeadToIndex,
        DiffState::Loading {
            request: 3,
            cancellation: CancellationToken::new(),
        },
    );
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::Loading {
            request: 2,
            cancellation: CancellationToken::new(),
        },
    );
    let identity = AsyncIdentity {
        card,
        worktree: PathBuf::from("/repo"),
        path,
        generation: 1,
    };

    let _ = runtime.update(RepositoryAction::DiffLoaded {
        identity: identity.clone(),
        basis: DiffBasis::HeadToIndex,
        request: 3,
        content: Box::new(staged_text_diff(model_with(3))),
    });
    assert_eq!(runtime.diff_change, 2);
    assert_eq!(runtime.diff_viewport.offset, 600.0);

    let _ = runtime.update(RepositoryAction::DiffLoaded {
        identity: identity.clone(),
        basis: DiffBasis::IndexToWorktree,
        request: 2,
        content: Box::new(staged_text_diff(model_with(2))),
    });
    assert_eq!(runtime.diff_change, 0);
    assert_eq!(runtime.diff_viewport.offset, 600.0);
    let _ = runtime.update(RepositoryAction::DiffLoaded {
        identity,
        basis: DiffBasis::IndexToWorktree,
        request: 1,
        content: Box::new(staged_text_diff(model_with(1))),
    });
    assert!(matches!(
        runtime.diff_state(&DiffBasis::IndexToWorktree),
        Some(DiffState::Ready(RenderedDiff::Text { model, .. }, _)) if model.additions == 2
    ));
}

#[test]
fn stale_file_completion_cannot_replace_current_selection() {
    let view = RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repo/.git"),
        worktree: PathBuf::from("/repo"),
        reveal: None,
    };
    let mut runtime = RepositoryRuntime::new(view);
    runtime.generation = 9;
    runtime.selected = Some(RepositoryFile {
        path: PathBuf::from("current.rs"),
        staged_old_path: None,
        unstaged_old_path: None,
        staged: false,
        unstaged: true,
        status: Some(" M".into()),
        directory: false,
        index_oid: None,
        conflicted: false,
    });
    runtime.document = DocumentState::Loading { predecessor: None };
    let stale = AsyncIdentity {
        card: CardId::new(),
        worktree: PathBuf::from("/repo"),
        path: PathBuf::from("older.rs"),
        generation: 8,
    };
    let _ = runtime.update(RepositoryAction::FileLoaded {
        identity: stale,
        result: Ok(LoadedFile {
            source: "older.rs".into(),
            content: FileContent::Editable {
                text: "stale".into(),
                content_hash: blake3::hash(b"stale"),
                markdown: false,
            },
        }),
    });
    assert!(
        matches!(runtime.document, DocumentState::Loading { .. }),
        "a stale load neither fills nor clears the document still on its way"
    );
    assert_eq!(
        runtime.selected.as_ref().map(|file| file.path.as_path()),
        Some(Path::new("current.rs")),
        "the selection the load is for is untouched"
    );
}

#[test]
fn visible_row_projection_bounds_widgets_for_large_virtualized_lists() {
    const ROW_HEIGHT: f32 = 36.0;
    let top = visible_rows(
        100_000,
        ListViewport {
            offset: 0.0,
            height: 720.0,
        },
        ROW_HEIGHT,
    );
    let middle = visible_rows(
        1_000_000,
        ListViewport {
            offset: 12_345_678.0,
            height: 900.0,
        },
        DIFF_ROW_HEIGHT,
    );
    assert!(top.end - top.start <= (720.0 / ROW_HEIGHT).ceil() as usize + 1 + VISIBLE_ROW_OVERSCAN);
    // A partial row at each edge plus the overscan on both sides.
    assert!(
        middle.end - middle.start
            <= (900.0 / DIFF_ROW_HEIGHT).ceil() as usize + 1 + 2 * VISIBLE_ROW_OVERSCAN
    );
    assert_eq!(
        top.top_space + (top.end - top.start) as f32 * ROW_HEIGHT + top.bottom_space,
        100_000.0 * ROW_HEIGHT
    );
    assert_eq!(
        middle.top_space
            + (middle.end - middle.start) as f32 * DIFF_ROW_HEIGHT
            + middle.bottom_space,
        1_000_000.0 * DIFF_ROW_HEIGHT
    );
}

#[test]
fn annotation_measurement_uses_natural_layout_and_preserves_child_interaction() {
    let renderer = headless_renderer();
    let card = CardId::new();
    let (_, identity) = diff_runtime(card);
    let content = widget::column::with_children([
        iced::widget::Space::new().height(42.0).into(),
        widget::column::with_children([
            iced::widget::Space::new().height(DIFF_ROW_HEIGHT).into(),
            widget::button::standard("Reply to review")
                .height(64.0)
                .on_press(RepositoryAction::NextChange { card })
                .into(),
        ])
        .into(),
    ])
    .width(300.0)
    .into();
    let mut element = Element::new(DiffAnnotationMeasure {
        content,
        identity,
        basis: DiffBasis::IndexToWorktree,
        mode: DiffMode::Inline,
        layout_revision: 4,
        review_revision: (2, 3),
        expected_leading: 0.0,
        expected: BTreeMap::from([(8, 99.0), (20, 80.0)]),
        // Row 8's removed discussion is deliberately absent. An offscreen
        // discussion retains its last measured height until it mounts.
        retained: BTreeMap::from([(20, 80.0)]),
        slots: vec![(0, None), (1, Some((2, DIFF_ROW_HEIGHT)))],
        pending_anchor: false,
    });
    let mut tree = Tree::new(element.as_widget());
    let bounds = iced::Rectangle::with_size(iced::Size::new(300.0, 600.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, bounds.size()),
    );
    let mut messages = Vec::new();
    let cursor = iced::mouse::Cursor::Available(iced::Point::new(40.0, 90.0));
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Window(iced::window::Event::RedrawRequested(Instant::now())),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    assert!(
        matches!(&messages[..], [RepositoryAction::DiffAnnotations { leading, rows, review_revision: (2, 3), .. }] if *leading == 42.0 && rows == &[(2,64.0),(20,80.0)])
    );
    messages.clear();
    for event in [
        iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left),
        iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left),
    ] {
        element.as_widget_mut().update(
            &mut tree,
            &iced::Event::Mouse(event),
            Layout::new(&node),
            cursor,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &bounds,
        );
    }
    assert!(
        matches!(&messages[..], [RepositoryAction::NextChange { card: pressed }] if *pressed == card)
    );
    let accessible = element
        .as_widget()
        .a11y_nodes(Layout::new(&node), &tree, cursor);
    assert!(!accessible.root().is_empty() || !accessible.children().is_empty());
}

#[test]
fn annotation_measurements_reject_replaced_comparison_and_wrong_document() {
    let card = CardId::new();
    let (mut runtime, identity) = diff_runtime(card);
    let content = || staged_text_diff(crate::diff_view::build_diff("old\n", "new\n"));
    runtime.set_diff_state(DiffBasis::IndexToWorktree, DiffState::ready(content()));
    let measurement = RepositoryAction::DiffAnnotations {
        identity: identity.clone(),
        basis: DiffBasis::IndexToWorktree,
        mode: DiffMode::Inline,
        layout_revision: runtime.diff_layout_revision,
        review_revision: (0, 0),
        leading: 40.0,
        rows: vec![(0, 80.0)],
    };
    runtime.set_diff_state(DiffBasis::IndexToWorktree, DiffState::ready(content()));
    drop(runtime.update(measurement));
    assert_eq!(runtime.diff_rows().unwrap().leading_height(), 0.0);
    let mut stale = identity.clone();
    stale.path = "different.txt".into();
    for (identity, expected_leading) in [(stale, 0.0), (identity, 40.0)] {
        drop(runtime.update(RepositoryAction::DiffAnnotations {
            identity,
            basis: DiffBasis::IndexToWorktree,
            mode: DiffMode::Inline,
            layout_revision: runtime.diff_layout_revision,
            review_revision: (0, 0),
            leading: 40.0,
            rows: vec![(0, 80.0)],
        }));
        assert_eq!(
            runtime.diff_rows().unwrap().leading_height(),
            expected_leading
        );
    }
    assert_eq!(runtime.diff_rows().unwrap().leading_height(), 40.0);
    assert_eq!(
        runtime.diff_rows().unwrap().height(0),
        runtime.diff_typography().line_height + 80.0
    );
}

#[test]
fn gutter_ranges_preserve_side_and_original_anchor_when_backtracking() {
    use crate::github::ReviewDiffSide::{Left, Right};
    use crate::pull_request_review::{Action, discussion::Anchor, discussion_ui};
    use cosmic::iced::futures::StreamExt;
    let card = CardId::new();
    let (mut runtime, identity) = diff_runtime(card);
    for (line, side, extend, expected) in [
        (5, Right, false, (5, 5)),
        (9, Right, true, (5, 9)),
        (3, Right, true, (3, 5)),
        (2, Left, true, (2, 2)),
    ] {
        let task = runtime.update(RepositoryAction::ReviewLine {
            identity: identity.clone(),
            basis: DiffBasis::IndexToWorktree,
            extend,
            action: Box::new(Action::Discussion(discussion_ui::Action::Fenced {
                generation: 11,
                authority_revision: 7,
                action: Box::new(discussion_ui::Action::Begin(Anchor {
                    path: "notes.txt".into(),
                    side,
                    start_line: line,
                    line,
                })),
            })),
        });
        let mut stream = iced::runtime::task::into_stream(task).unwrap();
        let output = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(stream.next())
            .unwrap();
        let iced::runtime::Action::Output(RepositoryAction::Review { mut action, .. }) = output
        else {
            panic!("review action");
        };
        let anchor = review_begin_anchor(&mut action).unwrap();
        assert_eq!((anchor.start_line, anchor.line), expected);
        assert_eq!(anchor.side, side);
        assert!(matches!(
            action,
            Action::Discussion(discussion_ui::Action::Fenced { generation: 11, .. })
        ));
    }
}

#[test]
fn review_line_anchor_clears_after_cancel_post_and_refusal() {
    use crate::github::ReviewDiffSide::Right;
    use crate::pull_request_review::{
        self, Action,
        discussion::{Anchor, Outcome},
        discussion_ui,
    };
    use cosmic::iced::futures::StreamExt;

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let mut review = pull_request_review::discussion_ui::test_support::ready();
    let path = RepoPath::parse("file.rs").unwrap();
    let _ = review.apply_action(card, Action::SelectFile(path), &mut runtime);
    assert_eq!(runtime.selected_path(), Some(Path::new("file.rs")));

    let dispatch_line = |runtime: &mut RepositoryRuntime,
                         review: &mut pull_request_review::State,
                         start_line: u64,
                         line: u64,
                         extend: bool|
     -> Anchor {
        let identity = runtime.current_identity(card, PathBuf::from("file.rs"));
        let basis = runtime.selected_diff_basis().clone();
        let task = runtime.update(RepositoryAction::ReviewLine {
            identity,
            basis,
            extend,
            action: Box::new(review.review_action(discussion_ui::Action::Begin(Anchor {
                path: "file.rs".into(),
                side: Right,
                start_line,
                line,
            }))),
        });
        let mut stream = iced::runtime::task::into_stream(task).unwrap();
        let output = rt.block_on(stream.next()).unwrap();
        let iced::runtime::Action::Output(RepositoryAction::Review { mut action, .. }) = output
        else {
            panic!("review action");
        };
        let emitted = review_begin_anchor(&mut action).unwrap().clone();
        let _ = review.apply_action(card, action, runtime);
        emitted
    };

    // 1. Cancel clears the anchor so a later Shift-click starts a single-line comment.
    let anchor = dispatch_line(&mut runtime, &mut review, 10, 10, false);
    assert_eq!((anchor.start_line, anchor.line), (10, 10));
    assert_eq!(
        review
            .line_composer_anchor()
            .map(|anchor| (anchor.start_line, anchor.line)),
        Some((10, 10))
    );

    let cancel = review.review_action(discussion_ui::Action::Cancel);
    let _ = review.apply_action(card, cancel, &mut runtime);
    assert!(review.line_composer_anchor().is_none());
    assert!(runtime.review_line_anchor.is_none());

    let anchor = dispatch_line(&mut runtime, &mut review, 50, 50, true);
    assert_eq!((anchor.start_line, anchor.line), (50, 50));
    assert_eq!(
        review
            .line_composer_anchor()
            .map(|anchor| (anchor.start_line, anchor.line)),
        Some((50, 50))
    );

    // 2. Posting the comment clears the anchor too.
    let typed = review.review_action(discussion_ui::Action::Composer(
        iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Insert('x')),
    ));
    let _ = review.apply_action(card, typed, &mut runtime);
    let save = review.review_action(discussion_ui::Action::SaveNow);
    let _ = review.apply_action(card, save, &mut runtime);
    let finished = Action::Discussion(discussion_ui::Action::Finished {
        generation: review.selection_generation(),
        outcome: Outcome::Applied,
    });
    let _ = review.apply_action(card, finished, &mut runtime);
    assert!(review.line_composer_anchor().is_none());
    assert!(runtime.review_line_anchor.is_none());

    let anchor = dispatch_line(&mut runtime, &mut review, 60, 60, true);
    assert_eq!((anchor.start_line, anchor.line), (60, 60));

    // 3. A refused Begin (while another composer is open) must not leave a stale anchor.
    let cancel = review.review_action(discussion_ui::Action::Cancel);
    let _ = review.apply_action(card, cancel, &mut runtime);
    let file_comment = review.review_action(discussion_ui::Action::BeginFile("file.rs".into()));
    let _ = review.apply_action(card, file_comment, &mut runtime);
    // Unwritten, it would make way.
    let typed = review.review_action(discussion_ui::Action::Composer(
        iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Insert('x')),
    ));
    let _ = review.apply_action(card, typed, &mut runtime);
    assert!(review.line_composer_anchor().is_none());

    let refused = dispatch_line(&mut runtime, &mut review, 10, 10, false);
    assert_eq!((refused.start_line, refused.line), (10, 10));
    assert!(review.line_composer_anchor().is_none());
    assert!(runtime.review_line_anchor.is_none());

    let cancel = review.review_action(discussion_ui::Action::Cancel);
    let _ = review.apply_action(card, cancel, &mut runtime);
    let anchor = dispatch_line(&mut runtime, &mut review, 50, 50, true);
    assert_eq!((anchor.start_line, anchor.line), (50, 50));
}

#[test]
fn gutter_shift_click_extends_multiline_upward_without_truncation() {
    use crate::github::ReviewDiffSide::Right;
    use crate::pull_request_review::{self, Action, discussion::Anchor, discussion_ui};
    use cosmic::iced::futures::StreamExt;

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let mut review = pull_request_review::discussion_ui::test_support::ready();
    let path = RepoPath::parse("file.rs").unwrap();
    let _ = review.apply_action(card, Action::SelectFile(path), &mut runtime);

    let dispatch_line = |runtime: &mut RepositoryRuntime,
                         review: &mut pull_request_review::State,
                         start_line: u64,
                         line: u64,
                         extend: bool|
     -> (u64, u64) {
        let identity = runtime.current_identity(card, PathBuf::from("file.rs"));
        let basis = runtime.selected_diff_basis().clone();
        let task = runtime.update(RepositoryAction::ReviewLine {
            identity,
            basis,
            extend,
            action: Box::new(review.review_action(discussion_ui::Action::Begin(Anchor {
                path: "file.rs".into(),
                side: Right,
                start_line,
                line,
            }))),
        });
        let mut stream = iced::runtime::task::into_stream(task).unwrap();
        let output = rt.block_on(stream.next()).unwrap();
        let iced::runtime::Action::Output(RepositoryAction::Review { mut action, .. }) = output
        else {
            panic!("review action");
        };
        let emitted = review_begin_anchor(&mut action).unwrap().clone();
        let _ = review.apply_action(card, action, runtime);
        (emitted.start_line, emitted.line)
    };

    // Multi-line comment 10..=15 (e.g. "Comment on selected lines"):
    // Shift-clicking upward on line 7 must extend to 7..=15 without dropping 11..=15.
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 10, 15, false),
        (10, 15)
    );
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 7, 7, true),
        (7, 15)
    );
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 4, 4, true),
        (4, 15)
    );
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 20, 20, true),
        (10, 20)
    );
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 12, 12, true),
        (10, 12)
    );

    // Normal single-line flow: Shift-click down (10 -> 15), back inside (10 -> 12),
    // and backtrack upward around the original click origin (7 -> 10).
    let cancel = review.review_action(discussion_ui::Action::Cancel);
    let _ = review.apply_action(card, cancel, &mut runtime);
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 10, 10, false),
        (10, 10)
    );
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 15, 15, true),
        (10, 15)
    );
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 12, 12, true),
        (10, 12)
    );
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 7, 7, true),
        (7, 10)
    );
}

#[tokio::test]
async fn cached_offline_gutter_waits_for_verified_review_authority() {
    use crate::pull_request_review::{self, Action, Effect, LoadState, cache};
    use cosmic::iced::futures::StreamExt;

    async fn dispatch_gutter(
        runtime: &mut RepositoryRuntime,
        review: &mut pull_request_review::State,
        action: RepositoryAction,
    ) {
        let mut stream = iced::runtime::task::into_stream(runtime.update(action)).unwrap();
        let mut delivered = 0;
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(RepositoryAction::Review { action, .. }) = action {
                drop(review.update(action));
                delivered += 1;
            }
        }
        assert_eq!(
            delivered, 1,
            "the selected gutter action reaches the review"
        );
    }

    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(cache::JsonStore::new(directory.path().join("review.json")));
    cache::Store::save(
        store.as_ref(),
        &cache::fixture(),
        &cache::WriteOrder::capture().unwrap(),
    )
    .unwrap();
    let (review, _) = pull_request_review::test_support::state();
    let mut review = review.with_cache(Some(store));
    let open = review.update(Action::Open(pull_request_review::test_support::target(1)));
    let mut stream = iced::runtime::task::into_stream(open).unwrap();
    let Some(iced::runtime::Action::Output(cached @ Action::Cached { .. })) = stream.next().await
    else {
        panic!("opening the review reads its real cached snapshot");
    };
    assert!(stream.next().await.is_none());
    drop(review.update(cached));
    drop(review.update(Action::Loaded {
        generation: review.selection_generation(),
        load: 1,
        result: Err("Offline".into()),
    }));
    assert_eq!(review.load_state(), &LoadState::Ready);

    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let effects = review.take_effects();
    let [
        Effect::SelectionChanged(Some(1)),
        Effect::OpenFile {
            path,
            old_path,
            basis,
        },
    ] = effects.as_slice()
    else {
        panic!("the cached selection opens its pull request diff: {effects:?}");
    };
    drop(runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: path.clone(),
        old_path: old_path.clone(),
        basis: basis.clone(),
    }));
    let model = crate::diff_view::build_diff("old\n", "new\n");
    runtime.set_diff_state(basis.clone(), DiffState::ready(staged_text_diff(model)));
    assert_eq!(runtime.selected.as_ref().unwrap().path, path.as_path());
    assert_eq!(runtime.selected_diff_basis(), basis);
    assert_eq!(review.selected(), Some(path));
    let path = path.as_path().to_str().unwrap();
    let action =
        DiffReviewContext::new(card, &runtime, &review, path, runtime.diff_model().unwrap())
            .line_action(None, Some(1));
    // Dispatch before asserting availability so the unfixed path reaches its panic.
    if let Some(action) = action.clone() {
        dispatch_gutter(&mut runtime, &mut review, action).await;
    }
    assert!(
        action.is_none(),
        "cached review gutters offer no comment action"
    );
    assert!(!review.has_annotation(path, None, Some(1), false));

    pull_request_review::test_support::finish_load(
        &mut review,
        pull_request_review::test_support::loaded(
            vec![pull_request_review::test_support::entry(
                path,
                ChangeKind::Modified,
            )],
            vec![],
        ),
    );
    let action =
        DiffReviewContext::new(card, &runtime, &review, path, runtime.diff_model().unwrap())
            .line_action(None, Some(1))
            .expect("verified review authority restores gutter comments");
    dispatch_gutter(&mut runtime, &mut review, action).await;
    assert!(review.has_annotation(path, None, Some(1), false));

    // Discussions read the clock and code highlighted meanwhile, so a page
    // showing one is built at each layout, and one without is kept.
    let renderer = <cosmic::Renderer as iced::advanced::renderer::Headless>::new(
        Font::MONOSPACE,
        iced::Pixels(14.0),
        Some("tiny-skia"),
    )
    .await
    .expect("a headless renderer");
    for (review, builds) in [(Some(&review), 3), (None, 1)] {
        let model = runtime.diff_model().expect("a text comparison");
        let mut element = diff_model_view(card, &runtime, model, "Base", "Head", review);
        let mut tree = Tree::new(element.as_widget());
        let before = view::DIFF_PAGES_BUILT.get();
        for _ in 0..3 {
            element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(900.0, 600.0)),
            );
        }
        assert_eq!(view::DIFF_PAGES_BUILT.get() - before, builds);
    }

    // The line stays on screen for its draft when its change is hidden.
    // The review says where its discussions are as it opens files.
    drop(review.apply_repository_effects(card, &mut runtime));
    assert_eq!(runtime.selected_path(), Some(Path::new(path)));
    let basis = runtime.selected_diff_basis().clone();
    runtime.set_diff_state(
        basis,
        DiffState::ready(staged_text_diff(unspaced_diff("old\n", "  old\n"))),
    );
    assert!(runtime.diff_text_visible());
}

#[test]
fn measured_diff_blocks_preserve_anchor_and_change_navigation() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let mut model = model_with(2);
    model.inline_rows = (0..20)
        .map(|line| InlineDiffRow {
            old_line: Some(line + 1),
            new_line: Some(line + 1),
            text: "line".into(),
            kind: DiffRowKind::Context,
            changed: Vec::new(),
        })
        .collect();
    model.inline_change_starts = vec![2, 7];
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(model)),
    );
    let row = runtime.diff_typography().line_height;
    // Halfway through row 3, before any annotation is measured.
    runtime.diff_viewport = ListViewport {
        offset: 3.5 * row,
        height: 120.0,
    };
    runtime.diff_horizontal = 44.0;
    drop(runtime.set_diff_annotation_heights(DiffMode::Inline, 60.0, &[(1, 90.0), (3, 30.0)]));
    // Still halfway through row 3, which now carries its 30px block.
    assert_eq!(
        runtime.diff_viewport.offset,
        60.0 + 3.0 * row + 90.0 + 0.5 * (row + 30.0)
    );
    assert_eq!(runtime.diff_horizontal, 44.0);
    let unchanged = runtime.diff_viewport.offset;
    drop(runtime.set_diff_annotation_heights(DiffMode::Inline, 60.0, &[(1, 90.0), (3, 30.0)]));
    assert_eq!(runtime.diff_viewport.offset, unchanged);
    drop(runtime.update(RepositoryAction::NextChange { card }));
    assert_eq!(runtime.diff_viewport.offset, 60.0 + 7.0 * row + 90.0 + 30.0);
    drop(runtime.update(RepositoryAction::PreviousChange { card }));
    assert_eq!(runtime.diff_viewport.offset, 60.0 + 2.0 * row + 90.0);
    drop(runtime.set_diff_annotation_heights(DiffMode::Inline, 0.0, &[]));
    assert_eq!(runtime.diff_viewport.offset, 2.0 * row);
}

#[test]
fn change_navigation_follows_manual_scroll_and_stops_at_the_ends() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let mut model = model_with(2);
    model.inline_rows = (0..20)
        .map(|line| InlineDiffRow {
            old_line: Some(line + 1),
            new_line: Some(line + 1),
            text: "line".into(),
            kind: DiffRowKind::Context,
            changed: Vec::new(),
        })
        .collect();
    model.inline_change_starts = vec![2, 7, 15];
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(model)),
    );
    let middle = runtime.diff_rows().unwrap().offset(7);
    let last = runtime.diff_rows().unwrap().offset(15);
    runtime.diff_viewport.offset = middle + 1.0;
    runtime.navigate_change(true);
    assert_eq!(runtime.diff_change, 2);
    runtime.realize_current_change();
    assert_eq!(runtime.diff_viewport.offset, last);
    runtime.navigate_change(true);
    assert_eq!(runtime.diff_change, 2);
    runtime.diff_viewport.offset = middle + 1.0;
    runtime.navigate_change(false);
    assert_eq!(runtime.diff_change, 1);
    runtime.diff_viewport.offset = 0.0;
    assert!(!runtime.navigate_change(false));
    assert_eq!(runtime.diff_viewport.offset, 0.0);
}

#[test]
fn mutation_refresh_keeps_only_the_same_files_comparison_visible() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(model_with(3))),
    );
    runtime.diff_viewport.offset = 180.0;
    drop(runtime.refresh_after_mutation(card));
    assert!(runtime.diff_model().is_some());
    assert_eq!(runtime.diff_viewport.offset, 180.0);
    assert!(runtime.selected_staging_selection(true).is_none());
    runtime.selected.as_mut().unwrap().path = PathBuf::from("another.rs");
    assert!(runtime.diff_model().is_none());
}

#[test]
fn folded_changes_step_exactly_when_every_scroll_target_is_clamped() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let before = (0..100)
        .map(|row| format!("line {row}\n"))
        .collect::<String>();
    let after = before
        .replace("line 20\n", "first change\n")
        .replace("line 80\n", "second change\n");
    runtime.diff_viewport.height = 2000.0;
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
            &before, &after,
        ))),
    );
    assert_eq!(runtime.change_count(), 2);
    runtime.diff_change = 0;
    runtime.realize_current_change();
    assert_eq!(runtime.diff_viewport.offset, 0.0);
    assert!(runtime.navigate_change(true));
    runtime.realize_current_change();
    assert_eq!(runtime.diff_change, 1);
    assert_eq!(runtime.diff_viewport.offset, 0.0);
    assert!(!runtime.navigate_change(true));
    assert!(runtime.navigate_change(false));
    runtime.realize_current_change();
    assert_eq!(runtime.diff_change, 0);
    assert!(!runtime.navigate_change(false));
}

#[test]
fn changing_folding_preference_preserves_the_logical_viewport() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let before = (0..100)
        .map(|row| format!("line {row}\n"))
        .collect::<String>();
    let after = before.replace("line 50\n", "changed\n");
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
            &before, &after,
        ))),
    );
    let row = runtime
        .diff_model()
        .unwrap()
        .change_starts(runtime.diff_mode)[0];
    let display = runtime
        .diff_layout()
        .unwrap()
        .folded(runtime.diff_mode)
        .display(row);
    runtime.diff_viewport = ListViewport {
        offset: runtime.diff_rows().unwrap().offset(display),
        height: 20.0,
    };
    let folded_offset = runtime.diff_viewport.offset;
    drop(runtime.set_diff_hide_unchanged(false));
    assert_eq!(
        runtime.diff_viewport.offset,
        runtime.diff_rows().unwrap().offset(row)
    );
    drop(runtime.set_diff_hide_unchanged(true));
    assert_eq!(runtime.diff_viewport.offset, folded_offset);
}

#[test]
fn file_discussion_is_offered_only_where_the_diff_can_show_it() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::Loading {
            request: 1,
            cancellation: CancellationToken::new(),
        },
    );
    assert!(
        !runtime.can_show_file_discussion(),
        "a pending comparison may fail and strand a new file draft"
    );
    assert_eq!(runtime.comment_room(), CommentRoom::Shown, "it may not");
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(RenderedDiff::Error("unreadable".into())),
    );
    assert!(!runtime.can_show_file_discussion());
    assert_eq!(runtime.comment_room(), CommentRoom::Failed);
    // Once a retry provides a renderable diff, a draft can be offered.
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff("", "line\n"))),
    );
    assert!(runtime.can_show_file_discussion());
    assert_eq!(runtime.comment_room(), CommentRoom::Shown);
    runtime.source_surface = SourceSurface::Editor;
    assert_eq!(runtime.comment_room(), CommentRoom::Covered);
    let selected = runtime.selected.take();
    assert_eq!(runtime.comment_room(), CommentRoom::Elsewhere);
    runtime.selected = selected;
    runtime.source_surface = SourceSurface::Diff;
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(RenderedDiff::Error("unreadable".into())),
    );
    assert!(
        !runtime.can_show_file_discussion(),
        "\"Could not compute diff\" has no leading annotation"
    );
    runtime.basis_resolution = Some(BasisResolution::NoCommits);
    assert!(!runtime.can_show_file_discussion());

    // Pages that say there is nothing to compare have no comments either.
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff("", "line\n"))),
    );
    for resolution in [
        BasisResolution::NoCommits,
        BasisResolution::NeedsBase(Vec::new()),
        BasisResolution::Unavailable("No base.".into()),
    ] {
        runtime.basis_resolution = Some(resolution);
        assert_eq!(runtime.comment_room(), CommentRoom::Failed);
    }
    runtime.basis_resolution = None;
    assert_eq!(runtime.comment_room(), CommentRoom::Shown);
    runtime.diffs.clear();
    assert_eq!(runtime.comment_room(), CommentRoom::Failed);
}

/// A review can't open its file over edits that aren't saved, and says so when
/// it is asked to.
#[test]
fn a_review_says_why_its_file_does_not_open_over_unsaved_edits() {
    use crate::pull_request_review::{self, Action, Effect};

    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.md", "# Notes\n");
    let DocumentState::Editable(document) = &mut runtime.document else {
        panic!("the fixture opens a text file");
    };
    document.dirty = true;
    let mut review = pull_request_review::discussion_ui::test_support::ready();
    let path = RepoPath::parse("file.rs").unwrap();
    let _ = review.apply_action(card, Action::SelectFile(path.clone()), &mut runtime);
    assert_eq!(runtime.selected_path(), Some(Path::new("notes.md")));
    let said = pull_request_review::test_support::notice_text(&review).map(str::to_owned);
    assert!(said.unwrap().contains("Save or discard"));
    assert!(!review.take_effects().iter().any(|effect| matches!(
        effect,
        Effect::OpenFile { .. }
            | Effect::RevealFileDiscussion
            | Effect::RevealLineDiscussion { .. }
    )));

    let DocumentState::Editable(document) = &mut runtime.document else {
        unreachable!()
    };
    document.dirty = false;
    let _ = review.apply_action(card, Action::SelectFile(path), &mut runtime);
    assert_eq!(runtime.selected_path(), Some(Path::new("file.rs")));
    assert_eq!(
        pull_request_review::test_support::notice_text(&review),
        None
    );
}

#[test]
fn revealing_the_diff_top_survives_the_leading_block_being_measured() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
            "",
            &"line\n".repeat(40),
        ))),
    );
    runtime.source_surface = SourceSurface::Editor;
    runtime.diff_viewport.offset = 300.0;
    drop(runtime.update(RepositoryAction::RevealDiffTop { card }));
    assert_eq!(runtime.source_surface, SourceSurface::Diff);
    assert_eq!(runtime.diff_viewport.offset, 0.0);
    // A new file discussion is measured after it mounts. Holding the
    // first code row in place would scroll the discussion out of view.
    drop(runtime.set_diff_annotation_heights(DiffMode::Inline, 180.0, &[]));
    assert_eq!(runtime.diff_viewport.offset, 0.0);
    assert!(runtime.pending_diff_anchor.is_none());
}

#[test]
fn revealing_a_diff_line_waits_for_the_diff() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    runtime.source_surface = SourceSurface::Editor;
    let side = crate::github::ReviewDiffSide::Right;
    let line = 80;
    drop(runtime.update(RepositoryAction::RevealDiffLine { card, side, line }));
    assert_eq!(runtime.source_surface, SourceSurface::Diff);
    assert!(runtime.pending_diff_source.is_some());
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
            "",
            &"line\n".repeat(200),
        ))),
    );
    assert!(runtime.pending_diff_source.is_none());
    assert_eq!(diff_source_line(&runtime), Some(80));
}

/// The old side can have lines the new one doesn't.
#[test]
fn revealing_a_line_of_the_old_side_goes_to_that_line() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let removed: String = (1..=200).map(|line| format!("line {line}\n")).collect();
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
            &removed, "line 1\n",
        ))),
    );
    for mode in [DiffMode::Inline, DiffMode::Split] {
        runtime.diff_mode = mode;
        let side = crate::github::ReviewDiffSide::Left;
        let line = 80;
        drop(runtime.update(RepositoryAction::RevealDiffLine { card, side, line }));
        let Some(diff_layout::Anchor::Row { row, .. }) = runtime.current_diff_viewport().row else {
            panic!("a row is at the top");
        };
        let shown = diff_row_lines(runtime.diff_model().unwrap(), mode, row).0;
        assert_eq!(shown, Some(80), "{mode:?}");
    }
}

/// Jumping to a commented line after a large deletion hunk must land on the
/// commented row itself rather than dozens of deletion rows above it, which
/// would leave the row and its virtualized composer offscreen.
#[test]
fn revealing_a_diff_line_over_a_large_deletion_hunk_keeps_it_in_view() {
    use crate::github::ReviewDiffSide::Right;
    use crate::text_selection::document::Document as _;

    let prefix: String = (1..=9).map(|line| format!("keep {line}\n")).collect();
    let deleted: String = (1..=80).map(|line| format!("deleted {line}\n")).collect();
    let suffix: String = (10..=40).map(|line| format!("after {line}\n")).collect();
    let added: String = (10..=19).map(|line| format!("added {line}\n")).collect();
    let tail: String = (20..=40).map(|line| format!("tail {line}\n")).collect();

    let cases = [
        (
            "pure deletion",
            format!("{prefix}{deleted}{suffix}"),
            format!("{prefix}{suffix}"),
            10u32,
        ),
        (
            "replacement hunk",
            format!("{prefix}{deleted}{tail}"),
            format!("{prefix}{added}{tail}"),
            10u32,
        ),
        (
            "after replacement hunk",
            format!("{prefix}{deleted}{tail}"),
            format!("{prefix}{added}{tail}"),
            20u32,
        ),
    ];

    for (label, before, after, line) in cases {
        for mode in [DiffMode::Inline, DiffMode::Split] {
            let card = CardId::new();
            let (mut runtime, _) = diff_runtime(card);
            runtime.diff_mode = mode;
            runtime.diff_viewport.height = 300.0;
            runtime.set_diff_state(
                DiffBasis::IndexToWorktree,
                DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
                    &before, &after,
                ))),
            );
            drop(runtime.update(RepositoryAction::RevealDiffLine {
                card,
                side: Right,
                line,
            }));
            let model = runtime.diff_model().unwrap();
            let target_row = (0..model.row_count(mode))
                .find(|row| diff_row_lines(model, mode, *row).1 == Some(line))
                .expect("target new-side line exists");
            let folded = runtime.diff_layout().unwrap().folded(mode);
            assert!(
                matches!(folded.row(folded.display(target_row)), DisplayRow::Code(shown) if shown == target_row),
                "{label} ({mode:?}): target row {target_row} must be unfolded"
            );
            let (top, row_height) = runtime.extent(target_row);
            let offset = runtime.diff_viewport.offset;
            let height = runtime.diff_viewport.height;
            assert!(
                top >= offset && top + row_height <= offset + height,
                "{label} ({mode:?}): target row {target_row} ({top}..{}) outside viewport ({offset}..{})",
                top + row_height,
                offset + height
            );
        }
    }
}

/// `Effect::RevealLine` (`reveal_reviewed_line`) often arrives immediately
/// after `Effect::OpenFile`, while the comparison is still `DiffState::Loading`.
/// Holding the target until `DiffLoaded` ensures a folded reviewed line unfolds
/// and scrolls into view instead of being dropped in favor of `FIRST_CHANGE`.
#[test]
fn revealing_a_reviewed_line_while_loading_unfolds_and_scrolls_when_diff_loads() {
    use crate::github::ReviewDiffSide::Right;
    use crate::text_selection::document::Document as _;

    let before: String = (1..=200).map(|line| format!("line {line}\n")).collect();
    let after = before
        .replace("line 5\n", "changed 5\n")
        .replace("line 195\n", "changed 195\n");

    for mode in [DiffMode::Inline, DiffMode::Split] {
        let card = CardId::new();
        let (mut runtime, _) = diff_runtime(card);
        runtime.diff_mode = mode;
        runtime.diff_viewport.height = 300.0;
        let basis = pull_request_basis();
        drop(runtime.update(RepositoryAction::OpenCommittedFile {
            card,
            path: RepoPath::parse("notes.txt").unwrap(),
            old_path: None,
            basis: basis.clone(),
        }));
        let Some(DiffState::Loading { request, .. }) = runtime.diff_state(&basis) else {
            panic!("OpenCommittedFile must start loading the diff");
        };
        let request = *request;

        drop(runtime.reveal_reviewed_line(Right, 150));
        assert_eq!(runtime.pending_reviewed_line, Some((Right, 150)));

        let model = crate::diff_view::build_diff(&before, &after);
        let mut folded_check = diff_layout::DiffLayout::new(Some(&model), DIFF_ROW_HEIGHT);
        let _ = folded_check.set_folding(&model, true);
        let target_row = (0..model.row_count(mode))
            .find(|row| diff_row_lines(&model, mode, *row).1 == Some(150))
            .expect("line 150 exists in diff");
        assert!(
            matches!(
                folded_check
                    .folded(mode)
                    .row(folded_check.folded(mode).display(target_row)),
                DisplayRow::Fold { .. }
            ),
            "{mode:?}: line 150 must sit in a folded context region before reveal"
        );

        drop(runtime.update(RepositoryAction::DiffLoaded {
            identity: runtime.current_identity(card, PathBuf::from("notes.txt")),
            basis: basis.clone(),
            request,
            content: Box::new(staged_text_diff(model)),
        }));
        assert!(runtime.pending_reviewed_line.is_none());
        let folded = runtime.diff_layout().unwrap().folded(mode);
        assert!(
            matches!(folded.row(folded.display(target_row)), DisplayRow::Code(shown) if shown == target_row),
            "{mode:?}: line 150 must unfold when DiffLoaded arrives"
        );
        let (top, row_height) = runtime.extent(target_row);
        let offset = runtime.diff_viewport.offset;
        let height = runtime.diff_viewport.height;
        assert!(
            offset > 0.0,
            "{mode:?}: viewport must scroll past FIRST_CHANGE to line 150"
        );
        assert!(
            top >= offset && top + row_height <= offset + height,
            "{mode:?}: line 150 ({top}..{}) outside viewport ({offset}..{})",
            top + row_height,
            offset + height
        );
    }

    // Opening a different file or returning to the file list clears a pending
    // reviewed-line target so it never leaks into another file's diff.
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let basis = pull_request_basis();
    drop(runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: RepoPath::parse("notes.txt").unwrap(),
        old_path: None,
        basis: basis.clone(),
    }));
    drop(runtime.reveal_reviewed_line(Right, 150));
    assert_eq!(runtime.pending_reviewed_line, Some((Right, 150)));
    drop(runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: RepoPath::parse("other.txt").unwrap(),
        old_path: None,
        basis: basis.clone(),
    }));
    assert!(runtime.pending_reviewed_line.is_none());

    drop(runtime.reveal_reviewed_line(Right, 150));
    assert_eq!(runtime.pending_reviewed_line, Some((Right, 150)));
    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    assert!(runtime.pending_reviewed_line.is_none());
}

#[test]
fn annotated_file_reopen_restores_logical_anchor_after_async_load() {
    for (saved, scrolled, expected) in [
        (350.0, None, 350.0),
        (350.0, Some(60.0), 260.0),
        (100.0, None, 100.0),
    ] {
        let card = CardId::new();
        let (mut runtime, _) = diff_runtime(card);
        let content = || staged_text_diff(crate::diff_view::build_diff("", &"line\n".repeat(20)));
        runtime.set_diff_state(DiffBasis::IndexToWorktree, DiffState::ready(content()));
        drop(runtime.set_diff_annotation_heights(DiffMode::Inline, 200.0, &[]));
        runtime.diff_viewport.offset = saved;
        let file = runtime.selected.clone().unwrap();
        drop(runtime.open_file_entry(card, file.clone()));
        assert!(runtime.pending_diff_anchor.is_some());
        runtime.source_surface = SourceSurface::Diff;
        drop(runtime.ensure_current_diff(card));
        let Some(DiffState::Loading { request, .. }) =
            runtime.diff_state(&DiffBasis::IndexToWorktree)
        else {
            panic!("reopened comparison must load afresh");
        };
        let request = *request;
        drop(runtime.update(RepositoryAction::DiffLoaded {
            identity: runtime.current_identity(card, file.path),
            basis: DiffBasis::IndexToWorktree,
            request,
            content: Box::new(content()),
        }));
        assert_eq!(
            runtime.diff_viewport.offset,
            if saved >= 200.0 { saved - 200.0 } else { 0.0 }
        );
        // A redraw clamps the temporary uniform document into a taller
        // viewport. This is not the reader choosing a different line.
        drop(runtime.update(RepositoryAction::DiffViewport {
            user_initiated: false,
            card,
            offset: 0.0,
            height: 900.0,
            horizontal: 0.0,
        }));
        assert!(runtime.pending_diff_anchor.is_some());
        if let Some(offset) = scrolled {
            drop(runtime.update(RepositoryAction::DiffViewport {
                user_initiated: true,
                card,
                offset,
                height: 120.0,
                horizontal: 0.0,
            }));
        }
        // The pane returns to its reading height after the temporary
        // redraw; the retained line must then survive measurement.
        runtime.diff_viewport.height = 120.0;
        drop(runtime.set_diff_annotation_heights(DiffMode::Inline, 200.0, &[]));
        assert_eq!(runtime.diff_viewport.offset, expected);
        assert!(runtime.pending_diff_anchor.is_none());
    }
}

#[test]
fn diff_scroll_observer_distinguishes_redraw_from_wheel_without_duplicate_events() {
    let renderer = headless_renderer();
    let card = CardId::new();
    let content = widget::scrollable(iced::widget::Space::new().height(2000.0))
        .height(200.0)
        .width(300.0)
        .on_scroll(move |viewport| RepositoryAction::DiffViewport {
            card,
            offset: viewport.absolute_offset().y,
            height: viewport.bounds().height,
            horizontal: viewport.absolute_offset().x,
            user_initiated: false,
        });
    let mut element = Element::new(DiffScrollObserver {
        content: content.into(),
        policy: None,
    });
    let mut tree = Tree::new(element.as_widget());
    let bounds = iced::Rectangle::with_size(iced::Size::new(300.0, 200.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, bounds.size()),
    );
    let now = Instant::now();
    for (events, expected_input) in [
        (
            vec![iced::Event::Window(iced::window::Event::RedrawRequested(
                now,
            ))],
            false,
        ),
        (
            vec![
                iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
                    delta: iced::mouse::ScrollDelta::Lines { x: 0.0, y: -3.0 },
                }),
                iced::Event::Window(iced::window::Event::RedrawRequested(now)),
                iced::Event::Window(iced::window::Event::RedrawRequested(
                    now + Duration::from_millis(200),
                )),
            ],
            true,
        ),
    ] {
        let mut messages = Vec::new();
        for event in events {
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                iced::mouse::Cursor::Available(iced::Point::new(20.0, 20.0)),
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &bounds,
            );
        }
        assert_eq!(messages.len(), 1);
        assert!(
            matches!(messages[0], RepositoryAction::DiffViewport { user_initiated, .. } if user_initiated == expected_input)
        );
    }
}

#[test]
fn diff_scroll_observer_ignores_nested_scrollable_wheel_animation() {
    let renderer = headless_renderer();
    let card = CardId::new();
    let nested = widget::scrollable(iced::widget::Space::new().height(800.0))
        .height(100.0)
        .width(260.0);
    let content = widget::scrollable(widget::column::with_children(vec![
        nested.into(),
        iced::widget::Space::new().height(2000.0).into(),
    ]))
    .height(200.0)
    .width(300.0)
    .on_scroll(move |viewport| RepositoryAction::DiffViewport {
        card,
        offset: viewport.absolute_offset().y,
        height: viewport.bounds().height,
        horizontal: viewport.absolute_offset().x,
        user_initiated: false,
    });
    let mut element = Element::new(DiffScrollObserver {
        content: content.into(),
        policy: None,
    });
    let mut tree = Tree::new(element.as_widget());
    let bounds = iced::Rectangle::with_size(iced::Size::new(300.0, 200.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, bounds.size()),
    );
    // Start a wheel animation ONLY on the nested scrollable (y=20 is inside it).
    let now = Instant::now();
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
            delta: iced::mouse::ScrollDelta::Lines { x: 0.0, y: -2.0 },
        }),
        Layout::new(&node),
        iced::mouse::Cursor::Available(iced::Point::new(20.0, 20.0)),
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut Vec::new()),
        &bounds,
    );
    // The outer scrollable has not yet emitted its initial RedrawRequested
    // viewport report; when it does, the nested scrollable's wheel animation
    // must NOT mis-tag the outer report as `user_initiated: true`.
    let mut messages = Vec::new();
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Window(iced::window::Event::RedrawRequested(now)),
        Layout::new(&node),
        iced::mouse::Cursor::Available(iced::Point::new(20.0, 20.0)),
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    assert_eq!(messages.len(), 1);
    assert!(matches!(
        messages[0],
        RepositoryAction::DiffViewport {
            user_initiated: false,
            ..
        }
    ));
}

#[test]
fn diff_scroll_observer_policy_suppresses_per_frame_messages_within_overscan() {
    let renderer = headless_renderer();
    let card = CardId::new();
    let seen = Cell::new(None);
    let rows = RowOffsets::uniform(200, 20.0);
    let viewport = ListViewport {
        offset: 0.0,
        height: 200.0,
    };
    let visible = visible_diff_rows(&rows, viewport);
    let by_hand = Cell::new(0);
    let make = |pending_anchor, current_change, change_offsets: Vec<f32>| {
        let scrollable = widget::scrollable(
            iced::widget::Space::new()
                .width(600.0)
                .height(rows.total_height()),
        )
        .direction(iced::widget::scrollable::Direction::Both {
            vertical: crate::design::scrollbar(),
            horizontal: crate::design::scrollbar(),
        })
        .height(200.0)
        .width(300.0);
        Element::new(DiffScrollObserver {
            content: scrollable.into(),
            policy: Some(
                DiffScrollPolicy::new(
                    &seen,
                    &rows,
                    &visible,
                    viewport.height,
                    20.0,
                    0.0,
                    300.0,
                    Some(DiffViewportReport {
                        card,
                        pending_anchor,
                        current_change,
                        change_offsets,
                    }),
                )
                .counting(&by_hand),
            ),
        })
    };

    let mut element = make(false, 0, vec![0.0, 1200.0]);
    let mut tree = Tree::new(element.as_widget());
    let bounds = iced::Rectangle::with_size(iced::Size::new(300.0, 200.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, bounds.size()),
    );
    let now = Instant::now();
    let cursor = iced::mouse::Cursor::Available(iced::Point::new(20.0, 20.0));

    // Initial RedrawRequested at the initial offset leaves `seen` untouched
    // (avoiding clobbering a pending scroll_to restore or another active copy)
    // with zero DiffViewport messages and zero layout invalidation.
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Window(iced::window::Event::RedrawRequested(now)),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut shell,
        &bounds,
    );
    let layout_invalid = shell.is_layout_invalid();
    assert!(messages.is_empty());
    assert!(!layout_invalid);
    assert!(seen.get().is_none());
    assert_eq!(by_hand.get(), 0);

    // Scrolling within the mounted overscan band (without crossing change #1 at y=1200)
    // updates `seen` with ZERO DiffViewport messages and ZERO layout invalidation.
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
            delta: iced::mouse::ScrollDelta::Pixels { x: 0.0, y: -40.0 },
        }),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut shell,
        &bounds,
    );
    let layout_invalid = shell.is_layout_invalid();
    assert!(
        messages.is_empty(),
        "scrolling within overscan must emit 0 messages"
    );
    assert!(
        !layout_invalid,
        "scrolling within overscan must not invalidate layout"
    );
    assert!(seen.get().unwrap().offset >= 39.0);
    assert_eq!(by_hand.get(), 1, "a small scroll counts without a message");

    // Scrolling horizontally triggers a local layout invalidation with ZERO messages.
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
            delta: iced::mouse::ScrollDelta::Pixels { x: -50.0, y: 0.0 },
        }),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut shell,
        &bounds,
    );
    let layout_invalid = shell.is_layout_invalid();
    assert!(
        messages.is_empty(),
        "horizontal scrolling must emit 0 messages"
    );
    assert!(
        layout_invalid,
        "horizontal scrolling must invalidate layout locally"
    );
    assert!(seen.get().unwrap().horizontal >= 49.0);
    assert_eq!(by_hand.get(), 1);

    // Crossing the hunk boundary at y=1200 emits exactly one user-initiated DiffViewport.
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
            delta: iced::mouse::ScrollDelta::Pixels { x: 0.0, y: -1250.0 },
        }),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut shell,
        &bounds,
    );
    let layout_invalid = shell.is_layout_invalid();
    assert_eq!(messages.len(), 1);
    assert!(matches!(
        messages[0],
        RepositoryAction::DiffViewport {
            user_initiated: true,
            ..
        }
    ));
    assert!(
        layout_invalid,
        "crossing overscan must invalidate layout locally"
    );
}

#[test]
fn diff_scroll_observer_policy_preserves_existing_seen_before_scroll_or_from_undrawn_copy() {
    let renderer = headless_renderer();
    let card = CardId::new();
    let initial_seen = DiffScrollSeen {
        offset: 480.0,
        horizontal: 120.0,
        height: 200.0,
    };
    let seen = Cell::new(Some(initial_seen));
    let rows = RowOffsets::uniform(200, 20.0);
    let viewport = ListViewport {
        offset: 480.0,
        height: 200.0,
    };
    let visible = visible_diff_rows(&rows, viewport);
    let scrollable = widget::scrollable(
        iced::widget::Space::new()
            .width(600.0)
            .height(rows.total_height()),
    )
    .direction(iced::widget::scrollable::Direction::Both {
        vertical: crate::design::scrollbar(),
        horizontal: crate::design::scrollbar(),
    })
    .height(200.0)
    .width(300.0);
    let mut element = Element::new(DiffScrollObserver {
        content: scrollable.into(),
        policy: Some(DiffScrollPolicy::new(
            &seen,
            &rows,
            &visible,
            viewport.height,
            20.0,
            120.0,
            300.0,
            Some(DiffViewportReport {
                card,
                pending_anchor: false,
                current_change: 0,
                change_offsets: vec![0.0, 1200.0],
            }),
        )),
    });
    let mut tree = Tree::new(element.as_widget());
    let bounds = iced::Rectangle::with_size(iced::Size::new(300.0, 200.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, bounds.size()),
    );
    let cursor = iced::mouse::Cursor::Available(iced::Point::new(20.0, 20.0));

    for event in [
        iced::Event::Window(iced::window::Event::RedrawRequested(Instant::now())),
        iced::Event::Mouse(iced::mouse::Event::CursorMoved {
            position: iced::Point::new(24.0, 24.0),
        }),
    ] {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            cursor,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut shell,
            &bounds,
        );
        let layout_invalid = shell.is_layout_invalid();
        assert!(messages.is_empty());
        assert!(
            !layout_invalid,
            "unchanged fresh mount must not invalidate layout or clobber pending restore"
        );
        assert_eq!(seen.get(), Some(initial_seen));
    }
}

#[test]
fn diff_scroll_observer_policy_does_not_clear_anchor_on_non_scroll_after_programmatic_jump() {
    let renderer = headless_renderer();
    let card = CardId::new();
    let scroll_id = widget::Id::new("diff-scroll-programmatic-jump-test");
    let seen = Cell::new(None);
    let rows = RowOffsets::uniform(200, 20.0);
    let viewport = ListViewport {
        offset: 0.0,
        height: 200.0,
    };
    let visible = visible_diff_rows(&rows, viewport);
    let scrollable = widget::scrollable(
        iced::widget::Space::new()
            .width(600.0)
            .height(rows.total_height()),
    )
    .id(scroll_id.clone())
    .height(200.0)
    .width(300.0);
    let mut element = Element::new(DiffScrollObserver {
        content: scrollable.into(),
        policy: Some(DiffScrollPolicy::new(
            &seen,
            &rows,
            &visible,
            viewport.height,
            20.0,
            0.0,
            300.0,
            Some(DiffViewportReport {
                card,
                pending_anchor: true,
                current_change: 0,
                change_offsets: vec![0.0, 1200.0],
            }),
        )),
    });
    let mut tree = Tree::new(element.as_widget());
    let bounds = iced::Rectangle::with_size(iced::Size::new(300.0, 200.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, bounds.size()),
    );
    let cursor = iced::mouse::Cursor::Available(iced::Point::new(20.0, 20.0));

    // Seed initial observed offset at 0.0.
    let mut messages = Vec::new();
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Window(iced::window::Event::RedrawRequested(Instant::now())),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    assert!(messages.is_empty());

    // Simulate an async programmatic `scroll_to` jump to y=1400 (past change #1).
    let mut scroll_op = iced::advanced::widget::operation::scrollable::scroll_to::<()>(
        scroll_id,
        iced::widget::scrollable::AbsoluteOffset {
            x: None,
            y: Some(1400.0),
        },
    );
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut scroll_op);

    // Non-scroll pointer events arriving before RedrawRequested must notice the
    // programmatic jump (updating `seen` and invalidating layout) WITHOUT
    // misreporting it as user-initiated input that clears `pending_anchor`.
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Mouse(iced::mouse::Event::CursorMoved {
            position: iced::Point::new(24.0, 24.0),
        }),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut shell,
        &bounds,
    );
    let layout_invalid = shell.is_layout_invalid();
    assert!(
        messages.is_empty(),
        "CursorMoved after programmatic scroll_to must not emit user_initiated DiffViewport"
    );
    assert!(layout_invalid);
    assert!(seen.get().unwrap().offset >= 1399.0);

    let mut messages = Vec::new();
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
            iced::mouse::Button::Left,
        )),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    assert!(
        messages.is_empty(),
        "ButtonReleased without scrollbar movement must not clear pending_anchor"
    );

    // An actual user wheel scroll DOES clear `pending_anchor`.
    let mut messages = Vec::new();
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
            delta: iced::mouse::ScrollDelta::Pixels { x: 0.0, y: -40.0 },
        }),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    assert_eq!(messages.len(), 1);
    assert!(matches!(
        messages[0],
        RepositoryAction::DiffViewport {
            user_initiated: true,
            ..
        }
    ));
}

#[test]
fn diff_scroll_observer_policy_resets_relayout_dedup_when_mounted_window_shifts() {
    let renderer = headless_renderer();
    let scroll_id = widget::Id::new("diff-scroll-window-shift-test");
    let seen = Cell::new(None);
    let rows = RowOffsets::uniform(200, 20.0);
    let make = |offset: f32| {
        let viewport = ListViewport {
            offset,
            height: 200.0,
        };
        let visible = visible_diff_rows(&rows, viewport);
        let scrollable = widget::scrollable(
            iced::widget::Space::new()
                .width(600.0)
                .height(rows.total_height()),
        )
        .id(scroll_id.clone())
        .height(200.0)
        .width(300.0);
        Element::new(DiffScrollObserver {
            content: scrollable.into(),
            policy: Some(DiffScrollPolicy::new(
                &seen,
                &rows,
                &visible,
                viewport.height,
                20.0,
                0.0,
                300.0,
                None,
            )),
        })
    };

    let bounds = iced::Rectangle::with_size(iced::Size::new(300.0, 200.0));
    let cursor = iced::mouse::Cursor::Available(iced::Point::new(20.0, 20.0));

    // Start with the mounted window at y=1500 and the scrollable at y=1500.
    let mut element = make(1500.0);
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, bounds.size()),
    );
    let mut jump_1500 = iced::advanced::widget::operation::scrollable::scroll_to::<()>(
        scroll_id.clone(),
        iced::widget::scrollable::AbsoluteOffset {
            x: None,
            y: Some(1500.0),
        },
    );
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut jump_1500);
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Window(iced::window::Event::RedrawRequested(Instant::now())),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut Vec::new()),
        &bounds,
    );

    // Scroll all the way back to y=0.0; this triggers relayout and records
    // `last_relayout_for = Some(0.0)`.
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
            delta: iced::mouse::ScrollDelta::Pixels { x: 0.0, y: 2000.0 },
        }),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut shell,
        &bounds,
    );
    assert!(shell.is_layout_invalid());

    // Diff against the rebuilt window mounted at y=0.0, then jump to y=1500 and
    // diff against a window mounted at y=1500 again.
    let mut mounted_top = make(0.0);
    tree.diff(mounted_top.as_widget_mut());
    let node = mounted_top.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, bounds.size()),
    );
    let mut jump_1500 = iced::advanced::widget::operation::scrollable::scroll_to::<()>(
        scroll_id.clone(),
        iced::widget::scrollable::AbsoluteOffset {
            x: None,
            y: Some(1500.0),
        },
    );
    mounted_top
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut jump_1500);
    let mut mounted_1500 = make(1500.0);
    tree.diff(mounted_1500.as_widget_mut());
    let node = mounted_1500.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, bounds.size()),
    );

    // Returning to y=0.0 again MUST still invalidate layout even though
    // `last_relayout_for` previously held `0.0`.
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    mounted_1500.as_widget_mut().update(
        &mut tree,
        &iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
            delta: iced::mouse::ScrollDelta::Pixels { x: 0.0, y: 2000.0 },
        }),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut shell,
        &bounds,
    );
    assert!(
        shell.is_layout_invalid(),
        "returning to y=0.0 after mounted window shifted must invalidate layout"
    );
}

#[test]
fn diff_viewport_height_and_horizontal_survive_apply_and_realize_change() {
    let view = RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repo/.git"),
        worktree: PathBuf::from("/repo"),
        reveal: None,
    };
    let mut runtime = RepositoryRuntime::new(view);
    runtime.selected = Some(RepositoryFile {
        path: PathBuf::from("file.rs"),
        staged_old_path: None,
        unstaged_old_path: None,
        staged: false,
        unstaged: true,
        status: Some(" M".into()),
        directory: false,
        index_oid: None,
        conflicted: false,
    });
    let row = InlineDiffRow {
        old_line: Some(1),
        new_line: Some(1),
        text: "line".into(),
        kind: DiffRowKind::Context,
        changed: Vec::new(),
    };
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(DiffModel {
            line_counts: [0; 2],
            before: Arc::from(""),
            after: Arc::from(""),
            rows_digest: 0,
            hunks: Vec::new(),
            absent: [false; 2],
            executable: [false; 2],
            ignored_whitespace: None,
            inline_rows: vec![row; 200],
            split_rows: Vec::new(),
            inline_change_starts: vec![5, 100],
            split_change_starts: Vec::new(),
            unchanged: Default::default(),
            additions: 1,
            deletions: 1,
            max_line_width: [34; 2],
            syntax: DiffSyntax::default(),
        })),
    );
    runtime.diff_viewport_height.set(540.0);
    runtime.diff_scroll_seen.set(Some(DiffScrollSeen {
        offset: 320.0,
        horizontal: 85.0,
        height: 540.0,
    }));

    runtime.apply_diff_viewport(DiffViewportAnchor::FIRST_CHANGE);
    assert_eq!(runtime.diff_viewport.height, 540.0);
    assert_eq!(runtime.live_diff_viewport().height, 540.0);
    assert!(runtime.diff_scroll_seen.get().is_none());

    runtime.diff_scroll_seen.set(Some(DiffScrollSeen {
        offset: 320.0,
        horizontal: 85.0,
        height: 540.0,
    }));
    runtime.diff_change = 1;
    runtime.realize_current_change();
    assert_eq!(runtime.diff_viewport.height, 540.0);
    assert_eq!(runtime.diff_horizontal, 85.0);
    assert!(runtime.diff_scroll_seen.get().is_none());
}

#[test]
fn set_surface_mode_preserves_live_diff_scroll_across_editor_and_preview_roundtrips() {
    let view = RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repo/.git"),
        worktree: PathBuf::from("/repo"),
        reveal: None,
    };
    let mut runtime = RepositoryRuntime::new(view);
    runtime.source_surface = SourceSurface::Diff;
    runtime.markdown_mode = MarkdownMode::Edit;
    runtime.diff_viewport_height.set(540.0);
    runtime.diff_scroll_seen.set(Some(DiffScrollSeen {
        offset: 410.0,
        horizontal: 92.0,
        height: 540.0,
    }));

    // Diff -> Edit -> Diff preserves live offset, height, and horizontal.
    runtime.set_surface_mode(SourceSurface::Editor, MarkdownMode::Edit);
    assert!(runtime.diff_scroll_seen.get().is_none());
    assert_eq!(runtime.diff_viewport.offset, 410.0);
    assert_eq!(runtime.diff_viewport.height, 540.0);
    assert_eq!(runtime.diff_horizontal, 92.0);
    runtime.set_surface_mode(SourceSurface::Diff, MarkdownMode::Edit);
    assert_eq!(runtime.live_diff_viewport().offset, 410.0);
    assert_eq!(runtime.live_diff_viewport().height, 540.0);
    assert_eq!(runtime.live_diff_horizontal(), 92.0);

    // Diff -> Preview -> Diff preserves updated live offset and horizontal.
    runtime.diff_scroll_seen.set(Some(DiffScrollSeen {
        offset: 735.0,
        horizontal: 48.0,
        height: 540.0,
    }));
    runtime.set_surface_mode(SourceSurface::Editor, MarkdownMode::Preview);
    assert!(runtime.diff_scroll_seen.get().is_none());
    assert_eq!(runtime.diff_viewport.offset, 735.0);
    assert_eq!(runtime.diff_horizontal, 48.0);
    runtime.set_surface_mode(SourceSurface::Diff, MarkdownMode::Edit);
    assert_eq!(runtime.live_diff_viewport().offset, 735.0);
    assert_eq!(runtime.live_diff_horizontal(), 48.0);
}

#[test]
fn actual_widget_trees_stay_bounded_at_top_middle_and_end_of_100k_rows() {
    let view = RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repo/.git"),
        worktree: PathBuf::from("/repo"),
        reveal: None,
    };
    let mut runtime = RepositoryRuntime::new(view);
    let card = CardId::new();
    let inline = InlineDiffRow {
        old_line: Some(1),
        new_line: Some(1),
        text: "line".into(),
        kind: DiffRowKind::Context,
        changed: Vec::new(),
    };
    let split = SplitDiffRow {
        old_line: Some(1),
        new_line: Some(1),
        old_text: Some("line".into()),
        new_text: Some("line".into()),
        kind: DiffRowKind::Context,
        old_changed: Vec::new(),
        new_changed: Vec::new(),
    };
    runtime.selected = Some(RepositoryFile {
        path: PathBuf::from("large.txt"),
        staged_old_path: None,
        unstaged_old_path: None,
        staged: false,
        unstaged: true,
        status: Some(" M".into()),
        directory: false,
        index_oid: None,
        conflicted: false,
    });
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(DiffModel {
            line_counts: [100_000; 2],
            before: Arc::from(""),
            after: Arc::from(""),
            rows_digest: 0,
            hunks: Vec::new(),
            absent: [false; 2],
            executable: [false; 2],
            ignored_whitespace: None,
            inline_rows: vec![inline; 100_000],
            split_rows: vec![split; 100_000],
            inline_change_starts: vec![0, 50_000, 99_999],
            split_change_starts: vec![0, 50_000, 99_999],
            unchanged: Default::default(),
            additions: 1,
            deletions: 1,
            max_line_width: [34; 2],
            syntax: DiffSyntax::default(),
        })),
    );
    for offset in [
        0.0,
        50_000.0 * DIFF_ROW_HEIGHT,
        100_000.0 * DIFF_ROW_HEIGHT - 720.0,
    ] {
        runtime.diff_viewport = ListViewport {
            offset,
            height: 720.0,
        };
        let element = diff_surface(card, &runtime, None);
        assert!(widget_nodes(&element) < 1_500, "diff widget tree was eager");
    }
}

/// Opens the working comparison afresh and completes its load with `model`.
fn load_fresh_diff(runtime: &mut RepositoryRuntime, card: CardId, model: DiffModel) {
    runtime.diffs.clear();
    runtime.reset_diff_viewports();
    drop(runtime.ensure_current_diff(card));
    let Some(DiffState::Loading { request, .. }) = runtime.diff_state(&DiffBasis::IndexToWorktree)
    else {
        panic!("a fresh comparison loads");
    };
    let request = *request;
    let path = runtime.selected.as_ref().unwrap().path.clone();
    drop(runtime.update(RepositoryAction::DiffLoaded {
        identity: runtime.current_identity(card, path),
        basis: DiffBasis::IndexToWorktree,
        request,
        content: Box::new(staged_text_diff(model)),
    }));
}

/// Two changed lines, at lines 50 and 150 of 200.
fn two_change_model() -> DiffModel {
    let before: String = (1..=200).map(|line| format!("line {line}\n")).collect();
    let after = before
        .replace("line 50\n", "fifty\n")
        .replace("line 150\n", "one hundred fifty\n");
    crate::diff_view::build_diff(&before, &after)
}

/// The new-side source line the comparison's viewport is on.
fn diff_source_line(runtime: &RepositoryRuntime) -> Option<u32> {
    let Some(diff_layout::Anchor::Row { row, .. }) = runtime.current_diff_viewport().row else {
        return None;
    };
    runtime
        .diff_model()?
        .new_line_at_row(runtime.diff_mode, row)
}

#[test]
fn entering_diff_follows_the_editor_line_and_unfolds_it() {
    let card = CardId::new();
    let before = (0..200)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();
    let after = before
        .replace("line 20\n", "changed 20\n")
        .replace("line 180\n", "changed 180\n");
    for mode in [DiffMode::Inline, DiffMode::Split] {
        let (mut runtime, _) = working_diff_runtime(card, &before, &after);
        runtime.diff_mode = mode;
        runtime.source_surface = SourceSurface::Editor;
        let position = text_editor::ScrollPosition {
            line: 100,
            vertical: 3.0,
            horizontal: 12.0,
        };
        let DocumentState::Editable(document) = &mut runtime.document else {
            unreachable!()
        };
        document.content.restore_scroll_position(position);
        drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
        assert_eq!(diff_source_line(&runtime), Some(101), "{mode:?}");
        // Line 101 sat in the fold between the changes: it is revealed.
        let Some(diff_layout::Anchor::Row { row, .. }) = runtime.current_diff_viewport().row else {
            unreachable!()
        };
        let folded = runtime.diff_layout().unwrap().folded(mode);
        assert!(matches!(
            folded.row(folded.display(row)),
            DisplayRow::Code(_)
        ));
        // Only the part of the fold up to the line and a step past it
        // opens: the rest stays folded, keeping the next change near.
        let model = runtime.diff_model().unwrap();
        let next_change = model.change_starts(mode)[1];
        let between = folded.display(next_change) - folded.display(row);
        assert!(
            between <= diff_layout::FOLD_STEP + diff_layout::FOLD_CONTEXT + 2,
            "{mode:?}: {between} rows to the next change"
        );
        assert!(matches!(
            folded.row(folded.display(row) + diff_layout::FOLD_STEP + 1),
            DisplayRow::Fold { .. }
        ));
        assert!(runtime.pending_diff_source.is_none(), "rows are current");
        // And back: the editor returns to exactly where it was.
        drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: false }));
        let DocumentState::Editable(document) = &runtime.document else {
            unreachable!()
        };
        let restored = document.content.scroll_position();
        assert_eq!((restored.line, restored.horizontal), (100, 12.0));
        assert!((restored.vertical - 3.0).abs() < 0.01);
    }
}

#[test]
fn switching_layouts_after_entering_diff_keeps_the_editor_line() {
    let card = CardId::new();
    let before = (0..200)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();
    let after = before.replace("line 20\n", "changed 20\n");
    let (mut runtime, _) = working_diff_runtime(card, &before, &after);
    runtime.diff_mode = DiffMode::Inline;
    runtime.source_surface = SourceSurface::Diff;
    // Both layouts have been visited, so each has a saved place.
    drop(runtime.update(RepositoryAction::ApplyDiffMode { card, split: true }));
    drop(runtime.update(RepositoryAction::ApplyDiffMode { card, split: false }));
    assert!(runtime.viewports.diff.iter().all(Option::is_some));
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: false }));
    let DocumentState::Editable(document) = &mut runtime.document else {
        unreachable!()
    };
    document
        .content
        .restore_scroll_position(text_editor::ScrollPosition {
            line: 150,
            vertical: 0.0,
            horizontal: 0.0,
        });
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
    assert_eq!(diff_source_line(&runtime), Some(151));
    for split in [true, false] {
        drop(runtime.update(RepositoryAction::ApplyDiffMode { card, split }));
        assert_eq!(diff_source_line(&runtime), Some(151), "split: {split}");
    }
}

#[test]
fn an_editor_nobody_moved_keeps_the_comparisons_own_place() {
    let card = CardId::new();
    let before = (0..200)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();
    let after = before
        .replace("line 20\n", "changed 20\n")
        .replace("line 180\n", "changed 180\n");
    for mode in [DiffMode::Inline, DiffMode::Split] {
        // A file just opened in Edit: Diff starts at its first change.
        let (mut runtime, _) = working_diff_runtime(card, &before, &after);
        runtime.diff_mode = mode;
        runtime.diff_viewport.height = 300.0;
        runtime.source_surface = SourceSurface::Editor;
        runtime.reset_diff_viewports();
        let folded = runtime.diff_layout().unwrap().folded(mode).clone();
        drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
        assert_eq!(
            Some(runtime.diff_viewport.offset),
            runtime.first_change_offset(),
            "{mode:?}"
        );
        assert!(runtime.pending_diff_source.is_none());
        assert_eq!(
            runtime.diff_layout().unwrap().folded(mode),
            &folded,
            "{mode:?}: line 1 is not unfolded in place of the first change"
        );

        // Back to Edit from the top fold and straight back: the
        // comparison stays where it was left, with nothing unfolded.
        drop(runtime.update(RepositoryAction::DiffViewport {
            card,
            offset: 0.0,
            height: 300.0,
            horizontal: 0.0,
            user_initiated: true,
        }));
        assert!(matches!(folded.row(0), DisplayRow::Fold { .. }));
        drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: false }));
        drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
        assert_eq!(runtime.diff_viewport.offset, 0.0, "{mode:?}");
        assert_eq!(runtime.diff_layout().unwrap().folded(mode), &folded);
    }
}

#[tokio::test]
async fn entering_diff_holds_the_editor_line_until_stale_rows_rebuild() {
    for mode in [DiffMode::Inline, DiffMode::Split] {
        let card = CardId::new();
        let before = (0..100)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        let (mut runtime, _) = working_diff_runtime(card, &before, &before);
        runtime.diff_mode = mode;
        runtime.source_surface = SourceSurface::Editor;
        // Five lines inserted above the reader; the comparison is now
        // behind the buffer until its debounced rebuild.
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(
                "inserted\n".repeat(5),
            ))),
        }));
        let DocumentState::Editable(document) = &mut runtime.document else {
            unreachable!()
        };
        document
            .content
            .restore_scroll_position(text_editor::ScrollPosition {
                line: 80,
                vertical: 2.0,
                horizontal: 9.0,
            });
        drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
        assert!(!runtime.working_annotations_current());
        assert!(runtime.pending_diff_source.is_some(), "{mode:?}");
        drop(runtime.working_diff_task(card));
        runtime.working_diff.deadline = Some(Instant::now());
        let ticket = runtime.working_diff.timer.unwrap();
        let task = runtime.start_working_diff(card, ticket);
        finish_navigation_task(&mut runtime, task).await;
        assert!(runtime.working_annotations_current());
        assert!(runtime.pending_diff_source.is_none(), "{mode:?}");
        assert_eq!(diff_source_line(&runtime), Some(81), "{mode:?}");
        runtime.align_editor_to_diff();
        assert_eq!(runtime.viewports.editor.line, 80);
        assert!((runtime.viewports.editor.vertical - 2.0).abs() < 0.01);
        assert_eq!(runtime.viewports.editor.horizontal, 9.0);
    }
}

/// Colours arrive under a reader who has already scrolled, and only for the
/// comparison that asked for them. Plain or not, those rows are the saved
/// file's, so they are the live comparison until it is edited.
#[test]
fn colors_arriving_later_leave_a_shown_comparison_in_place() {
    let card = CardId::new();
    let before = (0..200)
        .map(|line| format!("let line_{line} = {line};\n"))
        .collect::<String>();
    let after = before.replace("line_150 = 150", "line_150 = 151");
    let (mut runtime, identity) = RepositoryRuntime::lsp_open_fixture(card, &after);
    runtime.source_surface = SourceSurface::Diff;
    let token = CancellationToken::new();
    let plain = staged_text_diff(crate::diff_view::build_diff(&before, &after));
    let colored = plain
        .colored(Path::new("sample.rs"), Font::MONOSPACE, &token)
        .expect("not cancelled");
    let arrive = |runtime: &mut RepositoryRuntime, request| {
        drop(runtime.update(RepositoryAction::DiffColored {
            identity: identity.clone(),
            basis: DiffBasis::IndexToWorktree,
            request,
            content: Some(Box::new(colored.clone())),
        }));
    };
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(plain.awaiting_colors(4, token.clone())),
    );
    runtime.diff_viewport.offset = 90.0;
    let rows = runtime
        .diff_layout()
        .unwrap()
        .folded(DiffMode::Inline)
        .clone();
    drop(runtime.working_diff_task(card));
    assert_eq!(runtime.working_diff.timer, None, "nothing to compare again");
    assert!(runtime.working_model_current());
    assert!(runtime.can_navigate_diff());
    assert_eq!(runtime.working_diff.additions, vec![150]);

    arrive(&mut runtime, 3);
    assert!(runtime.diff_model().unwrap().awaits_colors());
    arrive(&mut runtime, 4);
    let shown = Arc::clone(runtime.shared_diff_model().unwrap());
    assert!(!shown.awaits_colors());
    assert!(!shown.syntax.line(false, Some(151), true).is_empty());
    assert_eq!(runtime.diff_viewport.offset, 90.0);
    assert_eq!(
        runtime.diff_layout().unwrap().folded(DiffMode::Inline),
        &rows
    );
    assert!(token.is_cancelled(), "nothing shows the plain rows");

    drop(runtime.working_diff_task(card));
    assert_eq!(runtime.working_diff.timer, None);
    assert!(runtime.working_model_current());
    runtime.source_surface = SourceSurface::Editor;
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
    }));
    drop(runtime.working_diff_task(card));
    assert!(runtime.working_diff.timer.is_some());
    assert!(!runtime.working_model_current());
}

#[test]
fn entering_a_loading_diff_places_the_editor_line_when_rows_arrive() {
    let card = CardId::new();
    let text = (0..100)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();
    let (mut runtime, _) = working_diff_runtime(card, &text, &text);
    runtime.source_surface = SourceSurface::Editor;
    runtime.diff_basis = DiffBasis::HeadToIndex;
    runtime.viewports.editor = text_editor::ScrollPosition {
        line: 70,
        vertical: 3.0,
        horizontal: 8.0,
    };
    runtime.viewports.editor_moved = true;
    runtime.align_diff_to_editor();
    assert!(
        runtime.pending_diff_source.is_some(),
        "no rows to place it in yet"
    );
    runtime.source_surface = SourceSurface::Diff;
    runtime.set_diff_state(
        DiffBasis::HeadToIndex,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff(&text, &text))),
    );
    assert!(runtime.pending_diff_source.is_none());
    assert_eq!(diff_source_line(&runtime), Some(71));
    runtime.align_editor_to_diff();
    assert_eq!(runtime.viewports.editor.line, 70);
    assert!((runtime.viewports.editor.vertical - 3.0).abs() < 0.01);
    assert_eq!(runtime.viewports.editor.horizontal, 8.0);
}

#[test]
fn diff_and_editor_lines_reconcile_native_bare_cr_breaks() {
    let card = CardId::new();
    let text = "first\rsecond\nthird\nlast";
    let (mut runtime, _) = working_diff_runtime(card, text, text);
    runtime.source_surface = SourceSurface::Editor;
    // Editor line 2 is "third": the bare CR splits source line 1 natively.
    runtime.viewports.editor = text_editor::ScrollPosition {
        line: 2,
        vertical: 0.0,
        horizontal: 0.0,
    };
    runtime.viewports.editor_moved = true;
    runtime.align_diff_to_editor();
    runtime.source_surface = SourceSurface::Diff;
    assert_eq!(diff_source_line(&runtime), Some(2));
    runtime.align_editor_to_diff();
    assert_eq!(runtime.viewports.editor.line, 2);
}

#[test]
fn diff_rows_follow_the_editor_typography_and_keep_the_reading_row() {
    let card = CardId::new();
    let (mut runtime, identity) = diff_runtime(card);
    load_fresh_diff(&mut runtime, card, two_change_model());
    // The default editor line is the default row.
    assert_eq!(runtime.diff_typography().line_height, DIFF_ROW_HEIGHT);
    drop(runtime.update(RepositoryAction::DiffViewport {
        card,
        offset: 10.5 * DIFF_ROW_HEIGHT,
        // Short enough that the reading row stays reachable at both sizes.
        height: 40.0,
        horizontal: 0.0,
        user_initiated: true,
    }));
    let reading = |runtime: &RepositoryRuntime| match runtime.current_diff_viewport().row {
        Some(diff_layout::Anchor::Row { row, fraction }) => (row, (fraction * 1e3).round()),
        other => panic!("a code row is being read: {other:?}"),
    };
    let read = reading(&runtime);
    assert_eq!(read.1, 500.0);
    let baseline = Arc::clone(&runtime.diff_model().unwrap().before);

    runtime.set_editor_font(Font::MONOSPACE, 20.0);
    runtime.set_line_height(1.25);
    let typography = runtime.diff_typography();
    assert_eq!((typography.size, typography.line_height), (20.0, 25.0));
    let rows = runtime.diff_rows().unwrap();
    assert!((rows.offset(2) - rows.offset(1) - 25.0).abs() < 0.01);
    assert!(
        Arc::ptr_eq(&runtime.diff_model().unwrap().before, &baseline),
        "a size change scales the measured widths instead of rebuilding"
    );
    assert_eq!(reading(&runtime), read);
    assert!((runtime.diff_viewport.offset - 10.5 * 25.0).abs() < 0.01);

    // Another family has other advances: its rows are measured again,
    // the old ones staying readable until they arrive, and the reader
    // stays on the same logical row throughout.
    let family = Font {
        family: iced::font::Family::SansSerif,
        ..Font::MONOSPACE
    };
    runtime.set_editor_font(family, 20.0);
    assert!(runtime.stale_diff.is_some());
    assert!(runtime.diff_state(&DiffBasis::IndexToWorktree).is_none());
    assert_eq!(reading(&runtime), read);
    drop(runtime.refresh_diff_presentation(card));
    let Some(DiffState::Loading { request, .. }) = runtime.diff_state(&DiffBasis::IndexToWorktree)
    else {
        panic!("the dropped comparison is requested again");
    };
    let request = *request;
    drop(runtime.update(RepositoryAction::DiffLoaded {
        identity,
        basis: DiffBasis::IndexToWorktree,
        request,
        content: Box::new(staged_text_diff(two_change_model())),
    }));
    assert_eq!(reading(&runtime), read);
    assert!((runtime.diff_viewport.offset - 10.5 * 25.0).abs() < 0.01);
}

#[test]
fn a_syntax_theme_change_requests_the_comparison_again_on_the_same_row() {
    let card = CardId::new();
    let (mut runtime, identity) = diff_runtime(card);
    load_fresh_diff(&mut runtime, card, two_change_model());
    drop(runtime.update(RepositoryAction::DiffViewport {
        card,
        offset: 10.5 * DIFF_ROW_HEIGHT,
        height: 40.0,
        horizontal: 0.0,
        user_initiated: true,
    }));
    let reading = |runtime: &RepositoryRuntime| match runtime.current_diff_viewport().row {
        Some(diff_layout::Anchor::Row { row, fraction }) => (row, (fraction * 1e3).round()),
        other => panic!("a code row is being read: {other:?}"),
    };
    let read = reading(&runtime);

    runtime.set_syntax_theme(crate::settings::SyntaxTheme::Mocha);
    // The old rows stay readable while their successor is requested.
    assert!(runtime.diff_model().is_some());
    runtime.source_surface = SourceSurface::Diff;
    assert!(
        !runtime.shows_comparison(),
        "kept rows are not what the file has now"
    );
    drop(runtime.refresh_diff_presentation(card));
    let Some(DiffState::Loading { request, .. }) = runtime.diff_state(&DiffBasis::IndexToWorktree)
    else {
        panic!("the recoloured comparison is requested again");
    };
    let request = *request;
    drop(runtime.update(RepositoryAction::DiffLoaded {
        identity,
        basis: DiffBasis::IndexToWorktree,
        request,
        content: Box::new(staged_text_diff(two_change_model())),
    }));
    assert_eq!(reading(&runtime), read);
    assert!((runtime.diff_viewport.offset - 10.5 * DIFF_ROW_HEIGHT).abs() < 0.01);
    assert!(runtime.stale_diff.is_none());
    assert!(runtime.shows_comparison());
}

#[test]
fn a_presentation_change_keeps_what_was_unfolded_and_the_reading_row() {
    let theme = |runtime: &mut RepositoryRuntime| {
        runtime.set_syntax_theme(crate::settings::SyntaxTheme::Ocean);
    };
    let family = |runtime: &mut RepositoryRuntime| {
        runtime.set_editor_font(
            Font {
                family: cosmic::iced::font::Family::Serif,
                ..runtime.editor_font
            },
            runtime.editor_font_size,
        );
    };
    for change in [theme, family] {
        let card = CardId::new();
        let (mut runtime, identity) = diff_runtime(card);
        runtime.diff_viewport.height = 300.0;
        load_fresh_diff(&mut runtime, card, two_change_model());
        drop(runtime.update(RepositoryAction::ExpandDiffFold {
            identity: identity.clone(),
            basis: DiffBasis::IndexToWorktree,
            mode: DiffMode::Inline,
            fold: 1,
            run: 51..150,
            expansion: FoldExpansion::Down,
        }));
        // The reader is inside the rows they unfolded.
        let opened = runtime
            .diff_layout()
            .unwrap()
            .folded(DiffMode::Inline)
            .display(60);
        drop(runtime.update(RepositoryAction::DiffViewport {
            card,
            offset: opened as f32 * DIFF_ROW_HEIGHT,
            height: 300.0,
            horizontal: 0.0,
            user_initiated: true,
        }));
        let folded = runtime
            .diff_layout()
            .unwrap()
            .folded(DiffMode::Inline)
            .clone();
        assert_eq!(folded.row(opened), DisplayRow::Code(60));
        let reading = |runtime: &RepositoryRuntime| match runtime.current_diff_viewport().row {
            Some(diff_layout::Anchor::Row { row, fraction }) => (row, (fraction * 1e3).round()),
            other => panic!("a code row is being read: {other:?}"),
        };
        let read = reading(&runtime);

        change(&mut runtime);
        assert_eq!(
            runtime.diff_layout().unwrap().folded(DiffMode::Inline),
            &folded,
            "the comparison on screen stays as it was while it reloads"
        );
        drop(runtime.refresh_diff_presentation(card));
        let Some(DiffState::Loading { request, .. }) =
            runtime.diff_state(&DiffBasis::IndexToWorktree)
        else {
            panic!("the comparison is requested again");
        };
        let request = *request;
        drop(runtime.update(RepositoryAction::DiffLoaded {
            identity,
            basis: DiffBasis::IndexToWorktree,
            request,
            content: Box::new(staged_text_diff(two_change_model())),
        }));
        assert!(runtime.stale_diff.is_none());
        assert_eq!(
            runtime.diff_layout().unwrap().folded(DiffMode::Inline),
            &folded,
            "the rebuilt comparison keeps what was unfolded"
        );
        assert_eq!(reading(&runtime), read);
        assert_eq!(
            runtime.diff_viewport.offset,
            opened as f32 * DIFF_ROW_HEIGHT
        );
    }
}

#[test]
fn a_presentation_change_restyles_the_live_comparison_and_keeps_its_markers() {
    let card = CardId::new();
    let text = "added\nkept\n";
    let (mut runtime, identity) = working_diff_runtime(card, "removed\nkept\n", text);
    runtime.source_surface = SourceSurface::Diff;
    runtime.working_diff.applied = None;
    runtime.working_diff.gutter_applied = None;
    drop(runtime.working_diff_task(card));
    let ticket = runtime.working_diff.timer.unwrap();
    runtime.working_diff.deadline = Some(Instant::now());
    drop(runtime.start_working_diff(card, ticket));
    let active = runtime.working_diff.active.as_ref().unwrap();
    let (revision, before) = (active.revision, Arc::clone(&active.before));
    let cancellation = active.cancellation.clone();

    // The palette changes while a job styled the old way is running.
    runtime.set_syntax_theme(crate::settings::SyntaxTheme::Mocha);
    drop(runtime.refresh_diff_presentation(card));
    assert!(cancellation.is_cancelled());
    drop(runtime.finish_working_diff(
        identity.clone(),
        revision,
        ticket,
        Arc::clone(&before),
        Ok(Some(WorkingDiffOutcome::Full(Box::new(
            crate::diff_view::build_diff(&before, text),
        )))),
    ));
    assert!(
        runtime.working_diff.applied.is_none(),
        "a comparison in the old palette is not installed"
    );
    let next = runtime
        .working_diff
        .timer
        .expect("restarted in the new palette");
    runtime.working_diff.deadline = Some(Instant::now());
    drop(runtime.start_working_diff(card, next));
    let active = runtime.working_diff.active.as_ref().unwrap();
    assert_eq!(active.presentation, runtime.diff_presentation);
    let revision = active.revision;
    drop(runtime.finish_working_diff(
        identity.clone(),
        revision,
        next,
        Arc::clone(&before),
        Ok(Some(WorkingDiffOutcome::Full(Box::new(
            crate::diff_view::build_diff(&before, text),
        )))),
    ));
    assert!(runtime.working_annotations_current());

    // An applied comparison: its added-line markers name source lines,
    // which no palette or font changes, so they stay while it rebuilds.
    let family = Font {
        family: cosmic::iced::font::Family::Serif,
        ..runtime.editor_font
    };
    runtime.set_editor_font(family, runtime.editor_font_size);
    drop(runtime.refresh_diff_presentation(card));
    assert!(runtime.working_annotations_current());
    assert_eq!(runtime.working_diff.additions, vec![0]);
    let rebuild = runtime.working_diff.timer.expect("rows are measured again");
    runtime.working_diff.deadline = Some(Instant::now());
    drop(runtime.start_working_diff(card, rebuild));
    let revision = runtime.working_diff.active.as_ref().unwrap().revision;
    drop(runtime.finish_working_diff(
        identity,
        revision,
        rebuild,
        Arc::clone(&before),
        Ok(Some(WorkingDiffOutcome::Full(Box::new(
            crate::diff_view::build_diff(&before, text),
        )))),
    ));
    assert!(runtime.working_annotations_current());
    assert!(runtime.working_diff.timer.is_none());
    assert!(runtime.working_diff.active.is_none());
}

/// The buffer is what the reader compares: a Git comparison of the
/// file on disk must not replace the retained rows while they rebuild.
#[test]
fn a_restyle_rebuilds_from_the_buffer_without_asking_git() {
    let card = CardId::new();
    let (mut runtime, identity) = working_diff_runtime(card, "removed\nkept\n", "added\nkept\n");
    runtime.set_syntax_theme(crate::settings::SyntaxTheme::Mocha);
    drop(runtime.refresh_diff_presentation(card));
    assert!(runtime.diff_state(&DiffBasis::IndexToWorktree).is_none());
    assert!(runtime.diff_model().is_some(), "the retained rows stay");
    assert!(runtime.working_diff.timer.is_some());
    // Returning to Diff while the rows rebuild asks Git nothing either.
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: false }));
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
    assert!(runtime.diff_state(&DiffBasis::IndexToWorktree).is_none());

    // A rebuild that fails falls back to Git.
    let ticket = runtime.working_diff.timer.unwrap();
    runtime.working_diff.deadline = Some(Instant::now());
    drop(runtime.start_working_diff(card, ticket));
    let active = runtime.working_diff.active.as_ref().unwrap();
    let (revision, before) = (active.revision, Arc::clone(&active.before));
    drop(runtime.finish_working_diff(
        identity,
        revision,
        ticket,
        before,
        Err("Diff worker failed".into()),
    ));
    assert!(matches!(
        runtime.diff_state(&DiffBasis::IndexToWorktree),
        Some(DiffState::Loading { .. })
    ));
    assert!(runtime.diff_model().is_some(), "the retained rows stay");
}

/// Staging, unstaging or committing can move the index a retained
/// comparison was built against, so only Git can replace it, even
/// while a restyle was rebuilding it from the buffer.
#[test]
fn a_git_refresh_replaces_a_retained_comparison_from_git() {
    for restyled in [false, true] {
        let card = CardId::new();
        let (mut runtime, _) = working_diff_runtime(card, "removed\nkept\n", "added\nkept\n");
        if restyled {
            runtime.set_syntax_theme(crate::settings::SyntaxTheme::Mocha);
            drop(runtime.refresh_diff_presentation(card));
            assert!(runtime.diff_state(&DiffBasis::IndexToWorktree).is_none());
        }
        drop(runtime.refresh_after_mutation(card));
        assert!(runtime.diff_model().is_some(), "the rows stay readable");
        // The status listing that follows the mutation has arrived.
        runtime.mutation_refresh_pending = false;
        drop(runtime.ensure_current_diff(card));
        // Nor may the buffer race Git with a rebuild against the old index.
        drop(runtime.working_diff_task(card));
        if let Some(ticket) = runtime.working_diff.timer {
            runtime.working_diff.deadline = Some(Instant::now());
            drop(runtime.start_working_diff(card, ticket));
        }
        assert!(
            runtime.working_diff.active.is_none(),
            "restyled: {restyled}"
        );
        assert!(
            matches!(
                runtime.diff_state(&DiffBasis::IndexToWorktree),
                Some(DiffState::Loading { .. })
            ),
            "restyled: {restyled}"
        );
    }
}

#[test]
fn diff_rows_lay_out_at_the_editor_size_and_line_height() {
    use cosmic::iced::advanced::{Layout, layout, widget::Tree};
    let renderer = headless_renderer();
    let model = crate::diff_view::build_diff(
        "let value = 1;\n",
        "let value = 2; // a much longer replacement line\n",
    );
    let typography = DiffTypography {
        font: Font::MONOSPACE,
        size: 20.0,
        line_height: 30.0,
    };
    let code_width = typography.code_width(&model);
    let measured = model.max_line_width[usize::from(cosmic::theme::is_dark())] as f32;
    assert!((code_width - measured * 20.0 / DIFF_FONT_SIZE).abs() < 0.01);
    // Line numbers keep the default 12 px, 8 px a digit, beside the
    // default font, and grow with the editor's size.
    let default = DiffTypography::default();
    assert_eq!(default.gutter_size(), 12.0);
    assert_eq!(default.gutter_width(50_000), 5.0 * 8.0 + 12.0);
    assert!(typography.gutter_width(50_000) > default.gutter_width(50_000));
    let palette = DiffPalette::new(&cosmic::theme::active());
    for mode in [DiffMode::Inline, DiffMode::Split] {
        let mut row = match mode {
            DiffMode::Inline => inline_diff_row_with_review(
                &model,
                model.inline_rows.last().unwrap(),
                None,
                &palette,
                44.0,
                DrawnCode::one_line(code_width, 0.0),
                None,
                typography,
            ),
            DiffMode::Split => split_diff_row_with_review(
                &model,
                model.split_rows.last().unwrap(),
                None,
                &palette,
                44.0,
                DrawnCode::one_line(code_width, 0.0),
                None,
                typography,
            ),
        };
        let mut tree = Tree::new(row.as_widget());
        let node = row.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1200.0, 1000.0)),
        );
        assert_eq!(node.size().height, 30.0, "{mode:?} row is one editor line");
        let root = Layout::new(&node);
        let half = match mode {
            DiffMode::Inline => root,
            DiffMode::Split => root.children().last().unwrap(),
        };
        let code = half.children().next().unwrap().children().last().unwrap();
        let shaped = code.children().next().unwrap().children().next().unwrap();
        assert_eq!(shaped.bounds().height, 30.0, "{mode:?} text uses the line");
    }
}

#[test]
fn a_first_visit_opens_at_the_first_change_with_context() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    runtime.diff_viewport.height = 300.0;
    // Unfolded rows, as a model without unchanged runs has: the first
    // change is far below the top.
    let mut model = model_with(1);
    model.inline_rows = (0..100)
        .map(|line| InlineDiffRow {
            old_line: Some(line + 1),
            new_line: Some(line + 1),
            text: "line".into(),
            kind: DiffRowKind::Context,
            changed: Vec::new(),
        })
        .collect();
    model.inline_change_starts = vec![60, 80];
    load_fresh_diff(&mut runtime, card, model);
    assert_eq!(
        runtime.diff_viewport.offset,
        (60 - diff_layout::FOLD_CONTEXT - 1) as f32 * DIFF_ROW_HEIGHT
    );
    assert_eq!(runtime.diff_change, 0);

    // Folded, the first change is a fold and three context rows down, so
    // the comparison opens at its top.
    load_fresh_diff(&mut runtime, card, two_change_model());
    assert_eq!(runtime.diff_viewport.offset, 0.0);
    let layout = runtime.diff_layout().unwrap();
    let folded = layout.folded(DiffMode::Inline);
    assert!(matches!(folded.row(0), DisplayRow::Fold { fold: 0, .. }));
    assert_eq!(folded.display(49), 4, "the first change");
    assert!(
        folded.len() < 30,
        "two changes in 200 lines fold to a screen"
    );

    // A position the reader chose is theirs: a reload keeps it.
    let chosen = 2.5 * DIFF_ROW_HEIGHT;
    drop(runtime.update(RepositoryAction::DiffViewport {
        card,
        offset: chosen,
        height: 300.0,
        horizontal: 0.0,
        user_initiated: true,
    }));
    let file = runtime.selected.clone().unwrap();
    drop(runtime.open_file_entry(card, file.clone()));
    runtime.source_surface = SourceSurface::Diff;
    drop(runtime.ensure_current_diff(card));
    let Some(DiffState::Loading { request, .. }) = runtime.diff_state(&DiffBasis::IndexToWorktree)
    else {
        panic!("a reopened comparison loads");
    };
    let request = *request;
    drop(runtime.update(RepositoryAction::DiffLoaded {
        identity: runtime.current_identity(card, file.path),
        basis: DiffBasis::IndexToWorktree,
        request,
        content: Box::new(staged_text_diff(two_change_model())),
    }));
    assert_eq!(runtime.diff_viewport.offset, chosen);
}

#[test]
fn expanding_a_fold_keeps_the_rows_on_screen_and_navigation_exact() {
    let card = CardId::new();
    let (mut runtime, identity) = diff_runtime(card);
    runtime.diff_viewport.height = 100.0;
    load_fresh_diff(&mut runtime, card, two_change_model());
    let layout = runtime.diff_layout().unwrap();
    let folded = layout.folded(DiffMode::Inline).clone();
    // Model row 148, the second context row above the second change,
    // a third of the way in.
    let display = folded.display(148);
    assert!(matches!(
        folded.row(display - 2),
        DisplayRow::Fold { fold: 1, .. }
    ));
    drop(runtime.update(RepositoryAction::DiffViewport {
        card,
        offset: display as f32 * DIFF_ROW_HEIGHT + 10.0,
        height: 100.0,
        horizontal: 0.0,
        user_initiated: true,
    }));
    let expand = |run: Range<usize>, expansion| RepositoryAction::ExpandDiffFold {
        identity: identity.clone(),
        basis: DiffBasis::IndexToWorktree,
        mode: DiffMode::Inline,
        fold: 1,
        run,
        expansion,
    };
    // A click on a fold drawn from another model names another run.
    drop(runtime.update(expand(52..150, FoldExpansion::Up)));
    assert!(matches!(
        runtime.diff_layout().unwrap().folded(DiffMode::Inline).row(display - 2),
        DisplayRow::Fold { fold: 1, rows } if rows == (54..147)
    ));
    drop(runtime.update(expand(51..150, FoldExpansion::Up)));
    let folded = runtime
        .diff_layout()
        .unwrap()
        .folded(DiffMode::Inline)
        .clone();
    let display = folded.display(148);
    assert_eq!(
        display,
        folded.display(127) + 21,
        "twenty rows revealed above"
    );
    assert_eq!(
        runtime.diff_viewport.offset,
        display as f32 * DIFF_ROW_HEIGHT + 10.0,
        "the row that was on screen stays on screen"
    );

    // Change navigation lands on the change's row in the folded layout,
    // or as near it as the now short document can scroll.
    runtime.diff_viewport.height = 300.0;
    drop(runtime.update(RepositoryAction::NextChange { card }));
    let bottom = folded.len() as f32 * DIFF_ROW_HEIGHT + crate::design::SCROLLBAR_GUTTER - 300.0;
    assert!(bottom < folded.display(150) as f32 * DIFF_ROW_HEIGHT);
    assert_eq!(runtime.diff_viewport.offset, bottom);
    // Reveals are shared by both layouts.
    drop(runtime.update(RepositoryAction::ApplyDiffMode { card, split: true }));
    let split = runtime.diff_layout().unwrap().folded(DiffMode::Split);
    // Split row 126 is line 127, the first line revealed inline.
    let DisplayRow::Code(row) = split.row(split.display(126)) else {
        panic!("the rows revealed inline are revealed side by side");
    };
    assert_eq!(
        runtime.diff_model().unwrap().split_rows[row].new_line,
        Some(127)
    );
    assert!(matches!(
        split.row(split.display(125)),
        DisplayRow::Fold { fold: 1, .. }
    ));
}

#[test]
fn a_rebuild_keeps_what_was_unfolded_and_the_line_on_screen() {
    let card = CardId::new();
    let (mut runtime, identity) = diff_runtime(card);
    runtime.diff_viewport.height = 300.0;
    load_fresh_diff(&mut runtime, card, two_change_model());
    // The top of the viewport on the second fold itself, expanded down:
    // the fold's first rows take its place.
    let fold = runtime
        .diff_layout()
        .unwrap()
        .folded(DiffMode::Inline)
        .display(60);
    drop(runtime.update(RepositoryAction::DiffViewport {
        card,
        offset: fold as f32 * DIFF_ROW_HEIGHT,
        height: 300.0,
        horizontal: 0.0,
        user_initiated: true,
    }));
    drop(runtime.update(RepositoryAction::ExpandDiffFold {
        identity: identity.clone(),
        basis: DiffBasis::IndexToWorktree,
        mode: DiffMode::Inline,
        fold: 1,
        run: 51..150,
        expansion: FoldExpansion::Down,
    }));
    let folded = runtime
        .diff_layout()
        .unwrap()
        .folded(DiffMode::Inline)
        .clone();
    assert_eq!(folded.row(fold), DisplayRow::Code(54));
    assert_eq!(runtime.diff_viewport.offset, fold as f32 * DIFF_ROW_HEIGHT);

    // The same comparison read again keeps its reveal and its place.
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(two_change_model())),
    );
    assert_eq!(
        runtime.diff_layout().unwrap().folded(DiffMode::Inline),
        &folded
    );
    assert_eq!(runtime.diff_viewport.offset, fold as f32 * DIFF_ROW_HEIGHT);

    // An edit above renumbers the new side and shifts every row by one;
    // the runs keep their lengths, so the reveal holds, and the same line
    // stays at the top.
    let before: String = (1..=200).map(|line| format!("line {line}\n")).collect();
    let after = format!("new first line\n{}", before)
        .replace("line 50\n", "fifty\n")
        .replace("line 150\n", "one hundred fifty\n");
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
            &before, &after,
        ))),
    );
    let layout = runtime.diff_layout().unwrap();
    let line_54 = runtime
        .diff_model()
        .unwrap()
        .inline_rows
        .iter()
        .position(|row| row.old_line == Some(54))
        .unwrap();
    let diff_layout::Anchor::Row { row, .. } = layout
        .rows(DiffMode::Inline)
        .anchor(runtime.diff_viewport.offset)
    else {
        panic!("a code row is on screen");
    };
    assert_eq!(
        row,
        layout.folded(DiffMode::Inline).display(line_54),
        "line 54, first on screen before the edit, is still at the top"
    );
}

#[test]
fn a_rebuild_awaiting_its_anchor_still_keeps_what_was_unfolded() {
    let card = CardId::new();
    let (mut runtime, identity) = diff_runtime(card);
    runtime.diff_viewport.height = 300.0;
    load_fresh_diff(&mut runtime, card, two_change_model());
    drop(runtime.update(RepositoryAction::ExpandDiffFold {
        identity,
        basis: DiffBasis::IndexToWorktree,
        mode: DiffMode::Inline,
        fold: 1,
        run: 51..150,
        expansion: FoldExpansion::Down,
    }));
    let folded = runtime
        .diff_layout()
        .unwrap()
        .folded(DiffMode::Inline)
        .clone();

    // A working-diff rebuild lands while the viewport still waits to
    // place an anchor.
    runtime.pending_diff_anchor = Some(runtime.current_diff_viewport());
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(two_change_model())),
    );
    assert_eq!(
        runtime.diff_layout().unwrap().folded(DiffMode::Inline),
        &folded
    );
}

#[test]
fn a_rebuild_that_removes_the_anchored_line_keeps_visible_rows_mounted() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    runtime.diff_viewport.height = 300.0;
    let large: String = (1..=200).map(|line| format!("line {line}\n")).collect();
    load_fresh_diff(&mut runtime, card, crate::diff_view::build_diff("", &large));
    drop(runtime.update(RepositoryAction::DiffViewport {
        card,
        offset: 150.0 * DIFF_ROW_HEIGHT,
        height: 300.0,
        horizontal: 0.0,
        user_initiated: true,
    }));

    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff("", "only\n"))),
    );
    assert_eq!(runtime.diff_viewport.offset, 0.0);
    let visible = visible_diff_rows(runtime.diff_rows().unwrap(), runtime.diff_viewport);
    assert_eq!((visible.start, visible.end), (0, 1));
}

#[test]
fn change_navigation_realizes_far_rows_before_programmatic_scroll() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    runtime.diff_viewport.height = 720.0;
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(DiffModel {
            line_counts: [0; 2],
            before: Arc::from(""),
            after: Arc::from(""),
            rows_digest: 0,
            hunks: Vec::new(),
            absent: [false; 2],
            executable: [false; 2],
            ignored_whitespace: None,
            inline_rows: vec![
                InlineDiffRow {
                    old_line: Some(1),
                    new_line: Some(1),
                    text: "line".into(),
                    kind: DiffRowKind::Context,
                    changed: Vec::new(),
                };
                100_000
            ],
            split_rows: Vec::new(),
            inline_change_starts: vec![0, 50_000, 99_999],
            split_change_starts: Vec::new(),
            unchanged: Default::default(),
            additions: 1,
            deletions: 1,
            max_line_width: [34; 2],
            syntax: DiffSyntax::default(),
        })),
    );
    let _ = runtime.update(RepositoryAction::NextChange { card });
    let middle = visible_rows(100_000, runtime.diff_viewport, DIFF_ROW_HEIGHT);
    assert!(middle.start <= 50_000 && middle.end > 50_000);
    let _ = runtime.update(RepositoryAction::NextChange { card });
    let end = visible_rows(100_000, runtime.diff_viewport, DIFF_ROW_HEIGHT);
    assert!(end.start <= 99_999 && end.end > 99_999);
}

fn completion_edit(range: LspRange, new_text: &str) -> LspCompletionEdit {
    LspCompletionEdit {
        range,
        replace_range: None,
        new_text: new_text.into(),
        snippet: None,
    }
}

fn completion_item(
    edit: LspCompletionEdit,
    additional_edits: Vec<LspCompletionEdit>,
) -> LspCompletionItem {
    LspCompletionItem {
        label: "println!".into(),
        kind: None,
        detail: None,
        documentation: None,
        sort_text: None,
        filter_text: None,
        preselect: false,
        deprecated: false,
        edit,
        additional_edits,
    }
}

fn completion_pointer_step<M: Clone>(
    mut row: Element<'_, M>,
    tree: &mut iced::advanced::widget::Tree,
    renderer: &cosmic::Renderer,
    event: iced::mouse::Event,
) -> Vec<M> {
    use iced::advanced::{Layout, Shell, clipboard, layout, widget::Operation};
    use iced::{Event, Rectangle, Size, mouse};
    struct Bounds(Option<Rectangle>);
    impl Operation for Bounds {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            _: Option<&widget::Id>,
            bounds: Rectangle,
            _: &mut dyn iced::advanced::widget::operation::Focusable,
        ) {
            assert!(
                self.0.replace(bounds).is_none(),
                "one actual completion button"
            );
        }
    }
    tree.diff(row.as_widget_mut());
    let viewport = Rectangle::with_size(Size::new(360.0, 100.0));
    let node = row.as_widget_mut().layout(
        tree,
        renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let mut bounds = Bounds(None);
    row.as_widget_mut()
        .operate(tree, Layout::new(&node), renderer, &mut bounds);
    let point = bounds
        .0
        .expect("production completion is a focusable button")
        .center();
    let mut messages = Vec::new();
    row.as_widget_mut().update(
        tree,
        &Event::Mouse(event),
        Layout::new(&node),
        mouse::Cursor::Available(point),
        renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
        &viewport,
    );
    messages
}

#[test]
fn native_completion_press_belongs_to_the_original_response_including_same_label_edits() {
    use iced::mouse::{Button, Event};
    let renderer = headless_renderer();
    for replacement in [None, Some("old"), Some("new")] {
        let card = CardId::new();
        let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "foo\n");
        runtime.set_lsp_document(Some(LspDocumentId(41)));
        let item = completion_item(
            completion_edit(
                LspRange {
                    start: LspPosition::new(0, 0),
                    end: LspPosition::new(0, 3),
                },
                "old",
            ),
            vec![],
        );
        runtime.set_editor_completions(vec![item.clone()]);
        let held = runtime.editor_completion_targets(card).remove(0);
        let again = runtime.editor_completion_targets(card).remove(0);
        assert!(
            Arc::ptr_eq(&held.item, &again.item),
            "rendering reuses the accepted payload"
        );
        let row = completion_row(card, &runtime, 0).unwrap();
        let mut tree = Tree::new(row.as_widget());
        drop(row);
        assert!(
            completion_pointer_step(
                completion_row(card, &runtime, 0).unwrap(),
                &mut tree,
                &renderer,
                Event::ButtonPressed(Button::Left)
            )
            .is_empty()
        );
        if let Some(text) = replacement {
            let mut changed = item.clone();
            changed.edit.new_text = text.into();
            runtime.set_editor_completions(vec![changed]);
            assert!(
                !runtime.apply_completion_target(card, &held),
                "held intent cannot cross even an identical response"
            );
        }
        let messages = completion_pointer_step(
            completion_row(card, &runtime, 0).unwrap(),
            &mut tree,
            &renderer,
            Event::ButtonReleased(Button::Left),
        );
        let messages = if replacement.is_some() {
            assert!(
                messages.is_empty(),
                "old press cannot invoke a new response callback"
            );
            assert!(
                completion_pointer_step(
                    completion_row(card, &runtime, 0).unwrap(),
                    &mut tree,
                    &renderer,
                    Event::ButtonPressed(Button::Left)
                )
                .is_empty()
            );
            completion_pointer_step(
                completion_row(card, &runtime, 0).unwrap(),
                &mut tree,
                &renderer,
                Event::ButtonReleased(Button::Left),
            )
        } else {
            messages
        };
        let [
            RepositoryAction::Language {
                action: EditorLspAction::Choose { target, .. },
                ..
            },
        ] = messages.as_slice()
        else {
            panic!("actual button must emit its captured completion");
        };
        assert!(runtime.apply_completion_target(card, target));
        assert_eq!(
            runtime.editor_text().as_deref(),
            Some(if replacement == Some("new") {
                "new\n"
            } else {
                "old\n"
            })
        );
    }
}

#[test]
fn completion_intent_refuses_reopened_documents_and_actual_buffer_edits() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "foo\n");
    runtime.set_lsp_document(Some(LspDocumentId(1)));
    let item = completion_item(
        completion_edit(
            LspRange {
                start: LspPosition::new(0, 0),
                end: LspPosition::new(0, 3),
            },
            "old",
        ),
        vec![],
    );
    runtime.set_editor_completions(vec![item.clone()]);
    let old = runtime.editor_completion_targets(card).remove(0);
    assert!(!runtime.apply_completion_target(CardId::new(), &old));
    runtime.set_lsp_document(Some(LspDocumentId(2)));
    runtime.set_editor_completions(vec![item]);
    assert!(!runtime.apply_completion_target(card, &old));
    let current = runtime.editor_completion_targets(card).remove(0);
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
    }));
    let edited = runtime.editor_text().unwrap();
    assert_ne!(
        document_revision(&runtime),
        current.revision,
        "actual edit changes the captured revision"
    );
    assert!(!runtime.apply_completion_target(card, &current));
    assert_eq!(runtime.editor_text().unwrap(), edited);
}

fn buffer_text(runtime: &RepositoryRuntime) -> String {
    runtime
        .editor_text()
        .expect("test expects an editable buffer")
}

fn document_revision(runtime: &RepositoryRuntime) -> u64 {
    match &runtime.document {
        DocumentState::Editable(document) => document.revision,
        _ => panic!("test expects an editable buffer"),
    }
}

#[test]
fn editor_diagnostic_marks_map_unicode_and_bare_carriage_return_positions() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "α\rbeta\nsecond\n");
    runtime.set_editor_diagnostics(vec![crate::lsp::LspDiagnostic::new(
        LspRange::new(LspPosition::new(0, 2), LspPosition::new(0, 6)),
        crate::lsp::LspSeverity::Error,
        "bad beta".into(),
        None,
        None,
    )]);
    assert_eq!(runtime.language.marks.len(), 1);
    assert_eq!(
        runtime.language.marks[0].start,
        text_editor::Position { line: 1, column: 0 }
    );
    assert_eq!(
        runtime.language.marks[0].end,
        text_editor::Position { line: 1, column: 4 }
    );
    assert_eq!(runtime.language.diagnostics.len(), 1);
    runtime.set_lsp_document(Some(LspDocumentId(1)));
    assert!(
        runtime.language.marks.is_empty(),
        "a new document cannot retain the old document's ranges"
    );
}

#[test]
fn completion_keyboard_navigation_wraps_and_edits_dismiss_the_popup() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "hello\n");
    let item = completion_item(
        completion_edit(
            LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 5)),
            "world",
        ),
        vec![],
    );
    runtime.set_editor_completions(vec![item.clone(), item]);
    drop(runtime.update(RepositoryAction::Language {
        card,
        action: EditorLspAction::Next(false),
    }));
    assert_eq!(runtime.language.selected, 1);
    drop(runtime.update(RepositoryAction::Language {
        card,
        action: EditorLspAction::Next(true),
    }));
    assert_eq!(runtime.language.selected, 0);
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    }));
    assert!(runtime.language.completions.is_empty());
}

fn lsp_version(runtime: &RepositoryRuntime) -> i32 {
    match &runtime.document {
        DocumentState::Editable(document) => document.lsp_version,
        _ => panic!("test expects an editable buffer"),
    }
}

/// Normalises the caret without touching the buffer, and proves in passing
/// that a motion is not a document change.
fn move_to_start(runtime: &mut RepositoryRuntime, card: CardId) {
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Move(text_editor::Motion::DocumentStart),
    }));
    assert_eq!(
        runtime.take_lsp_intents(),
        Vec::new(),
        "moving the caret changes no text, so the server must hear nothing"
    );
}

#[test]
fn loading_an_editable_file_opens_it_at_the_first_version() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "fn main() {}\n");
    assert_eq!(
        runtime.take_lsp_intents(),
        vec![LspIntent::Open {
            // Absolute: `AsyncIdentity::path` is worktree-relative and no
            // document URI can be built from it alone.
            absolute_path: PathBuf::from("/repo/notes.txt"),
            worktree: PathBuf::from("/repo"),
            version: 1,
            text: "fn main() {}\n".into(),
        }]
    );
    assert_eq!(
        runtime.take_lsp_intents(),
        Vec::new(),
        "draining is destructive; a notification performed twice is worse than one performed late"
    );
}

/// A row that is a symbolic link opens the file behind it: the buffer is
/// that file's bytes, the language server is told about that file, the
/// chrome names it, and a save goes there rather than over the link.
#[test]
fn a_link_opens_edits_and_saves_its_target() {
    if super::test_support::isolated_test(
        "repository_widget::tests::a_link_opens_edits_and_saves_its_target",
    ) {
        return;
    }
    let card = CardId::new();
    let (_directory, mut runtime, _identity) =
        save_fixture_with_source(card, "AGENTS.md", "CLAUDE.md", "# Guidance\n");
    assert_eq!(runtime.selected_path(), Some(Path::new("AGENTS.md")));
    assert_eq!(runtime.linked_source(), Some(Path::new("CLAUDE.md")));
    assert!(matches!(
        runtime.take_lsp_intents().as_slice(),
        [LspIntent::Open { absolute_path, .. }] if absolute_path == &runtime.descriptor.worktree.join("CLAUDE.md")
    ));

    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
    }));
    drop(runtime.request_save(card, false));
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("the buffer stays editable while it saves");
    };
    let ticket = document
        .active_save
        .as_ref()
        .expect("a dirty buffer starts a save");
    assert_eq!(
        ticket.identity.path,
        Path::new("AGENTS.md"),
        "the save is matched back to the row that was opened"
    );
    assert_eq!(
        document.source,
        Path::new("CLAUDE.md"),
        "and its bytes go to the file the link resolves to"
    );

    let (mut plain, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "plain\n");
    assert_eq!(plain.linked_source(), None);
    drop(plain.take_lsp_intents());
}

/// The row stays the link. The comparison, its baseline, and staging
/// follow the target the buffer was read from.
#[test]
fn a_linked_buffer_compares_and_stages_the_target() {
    let card = CardId::new();
    let (mut runtime, identity) = RepositoryRuntime::selection_fixture(card, "AGENTS.md");
    runtime.files = FileListState::Ready(vec![
        RepositoryFile {
            path: "AGENTS.md".into(),
            staged: true,
            status: Some("M ".into()),
            ..RepositoryFile::default()
        },
        RepositoryFile {
            path: "CLAUDE.md".into(),
            unstaged: true,
            unstaged_old_path: Some(OldPath::Renamed("notes.md".into())),
            status: Some(" R".into()),
            ..RepositoryFile::default()
        },
    ]);
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity,
        result: Ok(LoadedFile {
            source: "CLAUDE.md".into(),
            content: FileContent::Editable {
                text: "new\n".into(),
                content_hash: blake3::hash(b"new\n"),
                markdown: false,
            },
        }),
    }));
    assert_eq!(runtime.selected_path(), Some(Path::new("AGENTS.md")));
    assert_eq!(
        runtime.diff_pathspec().as_deref(),
        Some(Path::new("CLAUDE.md")),
        "Git is asked for the file the buffer is, not the link row"
    );
    assert_eq!(
        runtime.comparison_old_path().as_deref(),
        Some(Path::new("notes.md")),
        "the old side is the target's rename, which is the index baseline"
    );
    let selection = runtime
        .selected_staging_selection(true)
        .expect("the target has unstaged changes to stage");
    assert_eq!(
        selection.path.as_path(),
        Path::new("CLAUDE.md"),
        "staging names the target"
    );
    assert_eq!(
        selection.old_path.as_ref().map(|path| path.as_path()),
        Some(Path::new("notes.md"))
    );
    assert!(
        runtime.selected_staging_selection(false).is_none(),
        "the link's own staged bit must not unstage the link"
    );
    assert!(runtime.can_show_diff());

    // A target with nothing to stage hides the command rather than
    // acting on the link entry.
    runtime.files = FileListState::Ready(vec![RepositoryFile {
        path: "AGENTS.md".into(),
        unstaged: true,
        status: Some(" M".into()),
        ..RepositoryFile::default()
    }]);
    assert!(runtime.selected_staging_selection(true).is_none());
    assert!(runtime.selected_staging_selection(false).is_none());
}

/// A save through a link changes a row other than the selected one, so
/// the list is asked again rather than the selected row marked modified.
#[test]
fn a_save_through_a_link_refreshes_the_list_instead_of_marking_the_link() {
    if super::test_support::isolated_test(
        "repository_widget::tests::a_save_through_a_link_refreshes_the_list_instead_of_marking_the_link",
    ) {
        return;
    }
    let card = CardId::new();
    let (_directory, mut runtime, identity) =
        save_fixture_with_source(card, "AGENTS.md", "CLAUDE.md", "# Guidance\n");
    drop(runtime.take_lsp_intents());
    if let Some(selected) = runtime.selected.as_mut() {
        selected.unstaged = false;
        selected.status = None;
    }
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
    }));
    drop(runtime.request_save(card, false));
    let ticket = match &runtime.document {
        DocumentState::Editable(document) => document.active_save.clone().unwrap(),
        _ => panic!("the buffer stays editable while it saves"),
    };
    drop(runtime.update(RepositoryAction::SaveFinished {
        identity,
        ticket: ticket.id,
        revision: ticket.revision,
        saved_text: ticket.snapshot.clone(),
        result: Ok(SaveOutcome::Saved {
            content_hash: blake3::hash(ticket.snapshot.as_bytes()),
            durability: SaveDurability::Durable,
        }),
    }));
    let selected = runtime.selected.as_ref().unwrap();
    assert!(
        !selected.unstaged && selected.status.is_none(),
        "the link itself did not change: {selected:?}"
    );
    assert!(
        runtime.mutation_refresh_pending,
        "the row that did change is learned from Git"
    );
}

/// The notice names the link that actually failed, which in a chain is
/// not the row, and the link's own target rather than the row's.
#[test]
fn a_refused_link_is_described_by_the_link_that_failed() {
    let card = CardId::new();
    let (mut runtime, identity) = RepositoryRuntime::selection_fixture(card, "to-dangling");
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity,
        result: Ok(LoadedFile {
            source: "dangling".into(),
            content: FileContent::ReadOnly(ReadOnlyReason::Symlink {
                target: "missing".into(),
                refusal: LinkRefusal::Dangling,
            }),
        }),
    }));
    let DocumentState::ReadOnly { path, reason } = &runtime.document else {
        panic!("a refused link is read-only");
    };
    assert_eq!(
        read_only_detail(path, reason),
        "dangling is a symbolic link to missing, which does not exist."
    );
    assert_eq!(runtime.linked_source(), Some(Path::new("dangling")));
    assert_eq!(
        read_only_detail(
            Path::new("escape"),
            &ReadOnlyReason::Symlink {
                target: "/etc/passwd".into(),
                refusal: LinkRefusal::LeavesWorktree,
            }
        ),
        "escape is a symbolic link to /etc/passwd, which is outside the worktree or reached through another link."
    );
    assert_eq!(
        read_only_detail(
            Path::new("loop-a"),
            &ReadOnlyReason::Symlink {
                target: "loop-b".into(),
                refusal: LinkRefusal::TooManyLinks,
            }
        ),
        "loop-a is a symbolic link to loop-b, which leads through too many links to follow."
    );
}

#[test]
fn a_read_only_or_unreadable_file_is_never_opened_at_the_boundary() {
    let card = CardId::new();
    for result in [
        Ok(LoadedFile {
            source: "notes.txt".into(),
            content: FileContent::ReadOnly(ReadOnlyReason::Binary),
        }),
        Err(FileIoError::Io("injected read failure".into())),
    ] {
        let (mut runtime, identity) = RepositoryRuntime::lsp_selection_fixture(card);
        drop(runtime.update(RepositoryAction::FileLoaded { identity, result }));
        assert_eq!(
            runtime.take_lsp_intents(),
            Vec::new(),
            "only an editable buffer is a document a language server can serve"
        );
    }
}

#[test]
fn image_preview_never_enters_edit_save_or_language_server_pipelines() {
    let card = CardId::new();
    let (mut runtime, identity) = RepositoryRuntime::lsp_selection_fixture(card);
    runtime.set_auto_save(true);
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity,
        result: Ok(LoadedFile {
            source: "notes.txt".into(),
            content: FileContent::Image {
                width: 1,
                height: 1,
                file_bytes: 0,
                has_transparency: false,
                tiles: vec![crate::editor::ImageTile {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                    rgba: vec![255, 0, 0, 255].into(),
                }],
            },
        }),
    }));
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
    }));
    drop(runtime.update(RepositoryAction::Save {
        card,
        overwrite: true,
    }));
    assert!(!runtime.is_dirty());
    assert!(!runtime.can_save());
    assert!(!runtime.is_saving());
    assert!(runtime.take_lsp_intents().is_empty());
    assert_eq!(runtime.inspector_context().document, "Image preview");
    assert!(matches!(runtime.document, DocumentState::Image { .. }));
}

/// A card with `book.pdf` open at its first page.
fn document_runtime(card: CardId, pages: usize) -> RepositoryRuntime {
    let (mut runtime, identity) = RepositoryRuntime::selection_fixture(card, "book.pdf");
    // What `open_file` records before dispatching the read, so the load
    // lands on the tone the test process's theme asks for and does not
    // immediately reconcile itself.
    runtime.document_tone = pdf_tone(&cosmic::theme::active());
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity,
        result: Ok(LoadedFile {
            source: "book.pdf".into(),
            content: FileContent::Pdf {
                pages,
                page: rendered_document_page(0, pages).page,
                copy: None,
            },
        }),
    }));
    runtime
}

fn rendered_document_page(index: usize, pages: usize) -> crate::editor::DocumentPage {
    crate::editor::DocumentPage {
        pages,
        page: crate::editor::PdfPage {
            index,
            width: 2,
            height: 2,
            points_wide: 612.0,
            rgba: vec![255; 16].into(),
        },
        sizes: vec![
            crate::editor::PageSize {
                width: 612.0,
                height: 792.0
            };
            pages
        ]
        .into(),
    }
}

/// The page, tone, in-flight request and message the viewer is showing.
fn document_view_state(
    runtime: &RepositoryRuntime,
) -> (
    usize,
    crate::editor::PdfTone,
    Option<PdfView>,
    Option<String>,
) {
    let DocumentState::Pdf {
        page,
        tone,
        rendering,
        message,
        ..
    } = &runtime.document
    else {
        panic!("the fixture opens a document");
    };
    (
        *page,
        *tone,
        rendering.as_ref().map(|active| active.requested),
        message.clone(),
    )
}

/// The zoom the viewer is drawing the open page at.
fn document_zoom(runtime: &RepositoryRuntime) -> crate::editor::PdfZoom {
    let DocumentState::Pdf { zoom, .. } = &runtime.document else {
        panic!("the fixture opens a document");
    };
    *zoom
}

/// The view a test expects to be rendering, at the zoom a document opens
/// at.
fn rendering_view(page: usize, tone: crate::editor::PdfTone) -> PdfView {
    PdfView {
        page,
        tone,
        zoom: crate::editor::PdfZoom::default(),
    }
}

/// A tone that is not `tone`, so a test can tell a restored tone from the
/// one it asked for whichever theme the test process runs under.
fn other_document_tone(tone: crate::editor::PdfTone) -> crate::editor::PdfTone {
    match tone {
        crate::editor::PdfTone::Original => crate::editor::PdfTone::Inverted {
            paper: [16, 16, 16],
        },
        crate::editor::PdfTone::Inverted { .. } => crate::editor::PdfTone::Original,
    }
}

#[test]
fn page_turns_taken_during_a_render_cost_one_more_render_and_land_on_the_last_one() {
    let card = CardId::new();
    let mut runtime = document_runtime(card, 30);
    let tone = document_view_state(&runtime).1;
    for page in 1..=20 {
        drop(runtime.update(RepositoryAction::PdfPage {
            card,
            page,
            tone,
            zoom: crate::editor::PdfZoom::default(),
        }));
    }
    let first = runtime.pdf_request;
    assert_eq!(
        first, 1,
        "each render reparses the document and rasterizes a page, so twenty turns over one \
             render must dispatch one render, not twenty"
    );
    let (page, _, requested, _) = document_view_state(&runtime);
    assert_eq!(page, 20, "the counter follows the reader, not the renderer");
    assert_eq!(requested, Some(rendering_view(1, tone)));
    drop(runtime.update(RepositoryAction::PdfPageRendered {
        card,
        request: first,
        result: Ok(rendered_document_page(1, 30)),
    }));
    assert_eq!(
        document_view_state(&runtime).2,
        Some(rendering_view(20, tone)),
        "the turn that was waiting is the last one the reader asked for"
    );
    assert_eq!(runtime.pdf_request, first + 1);
    drop(runtime.update(RepositoryAction::PdfPageRendered {
        card,
        request: first + 1,
        result: Ok(rendered_document_page(20, 30)),
    }));
    let (page, _, requested, _) = document_view_state(&runtime);
    assert_eq!(page, 20, "the reader ends on the page they last asked for");
    assert_eq!(requested, None, "nothing is left queued or in flight");
    assert_eq!(runtime.pdf_request, first + 1);
}

#[test]
fn a_zoom_the_reader_asks_for_renders_that_page_again_at_the_new_size() {
    let card = CardId::new();
    let mut runtime = document_runtime(card, 30);
    let (page, tone, requested, _) = document_view_state(&runtime);
    assert_eq!(requested, None, "the fixture opens with nothing in flight");
    let opened = document_zoom(&runtime);
    assert!(opened.is_fit(), "a document opens at the pane's width");
    let larger = opened.larger().expect("the default zoom can grow");
    drop(runtime.update(RepositoryAction::PdfZoom { card, zoom: larger }));
    assert_eq!(
        document_view_state(&runtime).2,
        Some(PdfView {
            page,
            tone,
            zoom: larger
        }),
        "a page drawn at one size and rendered for another is either soft or too large"
    );
    assert_eq!(document_zoom(&runtime), larger);
}

#[test]
fn a_failed_zoom_leaves_the_controls_describing_the_size_still_drawn() {
    let card = CardId::new();
    let mut runtime = document_runtime(card, 30);
    let opened = document_zoom(&runtime);
    let larger = opened.larger().expect("the default zoom can grow");
    drop(runtime.update(RepositoryAction::PdfZoom { card, zoom: larger }));
    drop(runtime.update(RepositoryAction::PdfPageRendered {
        card,
        request: runtime.pdf_request,
        result: Err("this page could not be rendered".into()),
    }));
    assert_eq!(
        document_zoom(&runtime),
        opened,
        "the zoom control has to describe the page that is on screen"
    );
}

#[test]
fn the_zoom_steps_stay_ordered_and_bounded() {
    let fit = crate::editor::PdfZoom::default();
    assert!(fit.is_fit(), "a document opens fitted to its pane");
    assert_eq!(
        fit.percent(),
        None,
        "a fitted page has no size of its own to report"
    );
    // Either control has to leave Fit for a size the reader can see is
    // different, which means skipping the printed size a fitted page is
    // usually already close to.
    assert_eq!(fit.smaller().and_then(|zoom| zoom.percent()), Some(75));
    assert_eq!(fit.larger().and_then(|zoom| zoom.percent()), Some(125));
    let mut zoom = fit.smaller().unwrap();
    while let Some(smaller) = zoom.smaller() {
        assert!(
            smaller.factor() < zoom.factor(),
            "stepping out has to draw the page smaller"
        );
        zoom = smaller;
    }
    assert_eq!(zoom.smaller(), None, "the smallest step offers no press");
    let mut zoom = fit.larger().unwrap();
    while let Some(larger) = zoom.larger() {
        assert!(
            larger.factor() > zoom.factor(),
            "stepping in has to draw the page larger"
        );
        zoom = larger;
    }
    assert_eq!(zoom.larger(), None, "the largest step offers no press");
    // A fitted page takes the pane's width, and every other step is the
    // size the page would print at times the step.
    assert_eq!(fit.logical_width(612.0), None);
    let printed = crate::editor::PdfZoom::Scaled(2);
    assert_eq!(printed.percent(), Some(100));
    // A point is 1/72 inch against a 96 pixel inch, so a 1000 point page
    // prints 1333.3 logical pixels wide however coarse or fine the raster
    // behind it turned out to be.
    let width = printed.logical_width(1000.0).unwrap();
    assert!(
        (width - 1333.33).abs() < 0.01,
        "{width} is not the width a 1000 point page prints at"
    );
    let doubled = crate::editor::PdfZoom::Scaled(5)
        .logical_width(1000.0)
        .unwrap();
    assert!(
        (doubled - 2.0 * width).abs() < 0.01,
        "{doubled} is not twice the printed width the 200% step promises"
    );
}

#[test]
fn a_failed_page_render_puts_back_the_page_and_tone_that_are_still_drawn() {
    let card = CardId::new();
    let mut runtime = document_runtime(card, 30);
    let (drawn_page, drawn_tone, ..) = document_view_state(&runtime);
    drop(runtime.update(RepositoryAction::PdfPage {
        card,
        page: 7,
        tone: other_document_tone(drawn_tone),
        zoom: crate::editor::PdfZoom::default(),
    }));
    assert_eq!(document_view_state(&runtime).0, 7);
    drop(runtime.update(RepositoryAction::PdfPageRendered {
        card,
        request: runtime.pdf_request,
        result: Err("page 8 is too large to render".into()),
    }));
    let (page, tone, requested, message) = document_view_state(&runtime);
    assert_eq!(
        page, drawn_page,
        "the counter has to describe the page that is on screen"
    );
    assert_eq!(
        tone, drawn_tone,
        "the tone toggle has to describe the page that is on screen"
    );
    assert_eq!(requested, None);
    assert_eq!(message.as_deref(), Some("page 8 is too large to render"));
    drop(runtime.update(RepositoryAction::PdfPage {
        card,
        page: drawn_page + 1,
        tone: drawn_tone,
        zoom: crate::editor::PdfZoom::default(),
    }));
    assert_eq!(
        document_view_state(&runtime).2,
        Some(rendering_view(drawn_page + 1, drawn_tone)),
        "the next turn moves one page from the drawn one rather than skipping it"
    );
}

#[test]
fn a_render_that_fails_under_a_queued_turn_still_takes_the_reader_there() {
    let card = CardId::new();
    let mut runtime = document_runtime(card, 30);
    let tone = document_view_state(&runtime).1;
    drop(runtime.update(RepositoryAction::PdfPage {
        card,
        page: 9,
        tone,
        zoom: crate::editor::PdfZoom::default(),
    }));
    let failing = runtime.pdf_request;
    drop(runtime.update(RepositoryAction::PdfPage {
        card,
        page: 4,
        tone,
        zoom: crate::editor::PdfZoom::default(),
    }));
    drop(runtime.update(RepositoryAction::PdfPageRendered {
        card,
        request: failing,
        result: Err("page 10 is too large to render".into()),
    }));
    let (page, _, requested, message) = document_view_state(&runtime);
    assert_eq!(
        requested,
        Some(rendering_view(4, tone)),
        "the queued turn still happens"
    );
    assert_eq!(page, 4);
    assert_eq!(
        message, None,
        "a failure the reader has already turned away from is not worth a notice"
    );
    drop(runtime.update(RepositoryAction::PdfPageRendered {
        card,
        request: runtime.pdf_request,
        result: Ok(rendered_document_page(4, 30)),
    }));
    assert_eq!(document_view_state(&runtime).0, 4);
}

/// A shell that changes under an open document leaves the page rendered
/// for the other one, so the page is rendered again exactly once, and a
/// theme that asks for the tone already drawn asks for no render at all.
#[test]
fn a_shell_theme_change_renders_the_open_page_again_for_the_new_theme() {
    let card = CardId::new();
    let mut runtime = document_runtime(card, 4);
    // The tone the open baked, which is the one the test process's theme
    // asks for, so nothing is stale before the shell changes.
    let opened = runtime.document_tone;
    drop(runtime.update(RepositoryAction::PdfPageRendered {
        card,
        request: runtime.pdf_request,
        result: Ok(rendered_document_page(0, 4)),
    }));
    assert_eq!(document_view_state(&runtime).1, opened);
    let dispatched = runtime.pdf_request;
    // The shell the open was not rendered for. Which of the two it is
    // follows from the theme the test process runs under, so the other
    // one is chosen rather than named.
    let (other, other_tone) = [cosmic::Theme::dark(), cosmic::Theme::light()]
        .into_iter()
        .map(|theme| (theme.clone(), pdf_tone(&theme)))
        .find(|(_, tone)| *tone != opened)
        .expect("the two shells ask for different tones");
    drop(runtime.retone_document(card, &other));
    let (_, tone, requested, _) = document_view_state(&runtime);
    assert_eq!(
        tone, other_tone,
        "a page rendered for one shell is wrong on the other"
    );
    assert_eq!(requested, Some(rendering_view(0, other_tone)));
    assert_eq!(runtime.pdf_request, dispatched + 1);
    drop(runtime.update(RepositoryAction::PdfPageRendered {
        card,
        request: runtime.pdf_request,
        result: Ok(rendered_document_page(0, 4)),
    }));
    drop(runtime.retone_document(card, &other));
    assert_eq!(
        runtime.pdf_request,
        dispatched + 1,
        "a theme that leaves the tone alone must not rasterize the page again"
    );
}

#[test]
fn a_theme_change_while_the_first_page_rendered_is_reconciled_when_it_arrives() {
    let card = CardId::new();
    let (mut runtime, identity) = RepositoryRuntime::selection_fixture(card, "book.pdf");
    let shell = pdf_tone(&cosmic::theme::active());
    // The load was dispatched under the other shell and the reader changed
    // it while the first page rasterized, when there was no page to
    // re-render.
    runtime.document_tone = other_document_tone(shell);
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity,
        result: Ok(LoadedFile {
            source: "book.pdf".into(),
            content: FileContent::Pdf {
                pages: 4,
                page: rendered_document_page(0, 4).page,
                copy: None,
            },
        }),
    }));
    let (page, tone, requested, _) = document_view_state(&runtime);
    assert_eq!(page, 0);
    assert_eq!(
        tone, shell,
        "the page the load baked for the old shell has to be rendered again for this one"
    );
    assert_eq!(requested, Some(rendering_view(0, shell)));
}

/// The page still drawn is in the old theme's tone, so a failed page is
/// followed by one in the new tone; that one failing too is the end of it.
#[test]
fn a_page_that_fails_in_the_new_theme_is_not_rendered_without_end() {
    let card = CardId::new();
    let mut runtime = document_runtime(card, 4);
    let other = other_document_tone(runtime.document_tone);
    runtime.document_tone = other;
    drop(runtime.update(RepositoryAction::PdfPage {
        card,
        page: 2,
        tone: other,
        zoom: crate::editor::PdfZoom::default(),
    }));
    let fail = |runtime: &mut RepositoryRuntime| {
        drop(runtime.update(RepositoryAction::PdfPageRendered {
            card,
            request: runtime.pdf_request,
            result: Err("this page could not be rendered".into()),
        }));
    };
    fail(&mut runtime);
    assert_eq!(
        document_view_state(&runtime).2,
        Some(rendering_view(0, other))
    );
    let dispatched = runtime.pdf_request;
    fail(&mut runtime);
    let (page, _, requested, message) = document_view_state(&runtime);
    assert_eq!((page, requested), (0, None));
    assert_eq!(runtime.pdf_request, dispatched);
    assert!(message.is_some());
}

/// A reader who turns a page back to its own colours did so to read it.
/// The shell changing underneath is no reason to take that away, and it
/// is the only thing that stops following the theme being right.
#[test]
fn a_tone_the_reader_chose_outlives_a_theme_change() {
    let card = CardId::new();
    let mut runtime = document_runtime(card, 4);
    drop(runtime.update(RepositoryAction::PdfPageRendered {
        card,
        request: runtime.pdf_request,
        result: Ok(rendered_document_page(0, 4)),
    }));
    let chosen = other_document_tone(runtime.document_tone);
    drop(runtime.update(RepositoryAction::PdfTone { card, tone: chosen }));
    drop(runtime.update(RepositoryAction::PdfPageRendered {
        card,
        request: runtime.pdf_request,
        result: Ok(rendered_document_page(0, 4)),
    }));
    let settled = runtime.pdf_request;
    assert_eq!(document_view_state(&runtime).1, chosen);
    for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
        drop(runtime.retone_document(card, &theme));
    }
    assert_eq!(
        runtime.pdf_request, settled,
        "neither shell may rasterize over the tone the reader asked for"
    );
    assert_eq!(document_view_state(&runtime).1, chosen);
}

#[test]
fn an_edit_reports_the_whole_document_at_the_next_version() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "fn main() {}\n");
    drop(runtime.take_lsp_intents());
    move_to_start(&mut runtime, card);

    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
    }));
    assert_eq!(
        runtime.take_lsp_intents(),
        vec![LspIntent::Change {
            version: 2,
            text: "xfn main() {}\n".into(),
        }]
    );
}

#[test]
fn an_exhausted_version_stops_reporting_changes_rather_than_rewinding() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "fn main() {}\n");
    drop(runtime.take_lsp_intents());
    move_to_start(&mut runtime, card);
    let DocumentState::Editable(document) = &mut runtime.document else {
        unreachable!("the fixture opened an editable buffer");
    };
    document.lsp_version = i32::MAX;

    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
    }));
    assert_eq!(
        runtime.take_lsp_intents(),
        Vec::new(),
        "the version space is spent; a wrapped version would rewind the server"
    );
    assert_eq!(
        buffer_text(&runtime),
        "xfn main() {}\n",
        "the buffer stays authoritative even when it can no longer be reported"
    );
    assert_eq!(lsp_version(&runtime), i32::MAX, "saturated, never wrapped");
}

#[test]
fn submitting_a_save_and_hitting_a_conflict_both_tell_the_server_nothing() {
    if super::test_support::isolated_test(
        "repository_widget::tests::submitting_a_save_and_hitting_a_conflict_both_tell_the_server_nothing",
    ) {
        return;
    }
    let card = CardId::new();
    let (_directory, mut runtime, _) = save_fixture(card, "notes.txt", "fn main() {}\n");
    drop(runtime.take_lsp_intents());
    move_to_start(&mut runtime, card);
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
    }));
    drop(runtime.take_lsp_intents());

    drop(runtime.request_save(card, false));
    assert_eq!(
        runtime.take_lsp_intents(),
        Vec::new(),
        "a submitted save has not reached disk, so `didSave` would be a lie"
    );

    let conflicted = runtime.conflicted_active_save_completion();
    drop(runtime.update(conflicted));
    assert!(runtime.has_save_conflict());
    assert_eq!(
        runtime.take_lsp_intents(),
        Vec::new(),
        "a conflict left the file on disk as it was"
    );
}

#[test]
fn a_completed_save_reports_what_reached_disk() {
    if super::test_support::isolated_test(
        "repository_widget::tests::a_completed_save_reports_what_reached_disk",
    ) {
        return;
    }
    let card = CardId::new();
    let (_directory, mut runtime, _) = save_fixture(card, "notes.txt", "fn main() {}\n");
    drop(runtime.take_lsp_intents());
    move_to_start(&mut runtime, card);
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
    }));
    drop(runtime.take_lsp_intents());
    drop(runtime.request_save(card, false));

    let completion = runtime.durable_active_save_completion();
    drop(runtime.update(completion));
    assert_eq!(
        runtime.take_lsp_intents(),
        vec![LspIntent::Save {
            text: "xfn main() {}\n".into(),
        }]
    );
}

#[test]
fn discarding_edits_resynchronises_the_server_with_the_saved_text() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "fn main() {}\n");
    drop(runtime.take_lsp_intents());
    move_to_start(&mut runtime, card);
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
    }));
    drop(runtime.take_lsp_intents());

    drop(runtime.update(RepositoryAction::DiscardEdits { card }));
    assert_eq!(
        runtime.take_lsp_intents(),
        vec![LspIntent::Change {
            version: 3,
            text: "fn main() {}\n".into(),
        }],
        "discarding rebuilds the buffer without going through an editor action"
    );
}

#[test]
fn abandoning_unsaved_changes_resynchronises_the_server() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "fn main() {}\n");
    drop(runtime.take_lsp_intents());
    move_to_start(&mut runtime, card);
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
    }));
    drop(runtime.take_lsp_intents());

    assert!(runtime.abandon_unsaved_changes());
    assert_eq!(
        runtime.take_lsp_intents(),
        vec![LspIntent::Change {
            version: 3,
            text: "fn main() {}\n".into(),
        }],
        "the dirty-close dialog discards the buffer behind the editor's back"
    );
}

#[test]
fn reloading_closes_the_document_before_opening_it_again() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "fn main() {}\n");
    drop(runtime.take_lsp_intents());

    drop(runtime.update(RepositoryAction::Reload { card }));
    assert_eq!(
        runtime.take_lsp_intents(),
        vec![LspIntent::Close],
        "the reloaded buffer is a different document, however identical its path"
    );

    let identity = AsyncIdentity {
        card,
        worktree: PathBuf::from("/repo"),
        path: PathBuf::from("notes.txt"),
        generation: runtime.generation,
    };
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity,
        result: Ok(LoadedFile {
            source: "notes.txt".into(),
            content: FileContent::Editable {
                text: "fn main() {}\n".into(),
                content_hash: blake3::hash(b"fn main() {}\n"),
                markdown: false,
            },
        }),
    }));
    assert_eq!(
        runtime.take_lsp_intents(),
        vec![LspIntent::Open {
            absolute_path: PathBuf::from("/repo/notes.txt"),
            worktree: PathBuf::from("/repo"),
            version: 1,
            text: "fn main() {}\n".into(),
        }]
    );
}

#[test]
fn opening_another_file_closes_the_one_it_replaces() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "fn main() {}\n");
    drop(runtime.take_lsp_intents());

    drop(runtime.update(RepositoryAction::OpenFile {
        card,
        path: PathBuf::from("other.txt"),
    }));
    assert_eq!(runtime.take_lsp_intents(), vec![LspIntent::Close]);
}

#[test]
fn returning_to_the_file_list_closes_the_document() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "fn main() {}\n");
    drop(runtime.take_lsp_intents());

    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    assert_eq!(runtime.take_lsp_intents(), vec![LspIntent::Close]);
    assert!(runtime.cursor_position().is_none());
}

#[test]
fn the_document_identity_is_stored_for_the_application_that_minted_it() {
    let card = CardId::new();
    // Loading alone does not register a protocol document. Unlike the LSP
    // fixture, this exercises the state before the frontend mints its ID.
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "fn main() {}\n");
    assert_eq!(runtime.lsp_document(), None);
    runtime.set_lsp_document(Some(LspDocumentId(7)));
    assert_eq!(runtime.lsp_document(), Some(LspDocumentId(7)));
    runtime.set_lsp_document(None);
    assert_eq!(runtime.lsp_document(), None);
}

#[test]
fn caret_columns_convert_between_bytes_and_scalars() {
    // Thirteen scalars in seventeen bytes: the accent and the arrow are
    // the whole point.
    let line = "héllo → wörld";
    assert_eq!(line.len(), 17);
    assert_eq!(scalar_column(line, line.len()), 13);
    assert_eq!(byte_column(line, 13), 17);
    assert_eq!(scalar_column(line, 7), 6, "the arrow starts at byte seven");
    assert_eq!(byte_column(line, 6), 7);
    assert_eq!(
        scalar_column(line, 8),
        6,
        "a byte index inside the arrow rounds down instead of panicking"
    );
    assert_eq!(scalar_column(line, 9), 6);
    assert_eq!(
        byte_column(line, 99),
        17,
        "a character past the end clamps to the end of the line"
    );
    assert_eq!(scalar_column(line, 99), 13);
}

#[test]
fn the_caret_round_trips_through_protocol_coordinates_on_a_non_ascii_line() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "héllo → wörld\nplain\n");
    drop(runtime.take_lsp_intents());

    for at in [
        LspPosition::new(0, 0),
        LspPosition::new(0, 6),
        LspPosition::new(0, 9),
        LspPosition::new(0, 13),
        LspPosition::new(1, 5),
    ] {
        assert!(runtime.move_cursor_to(at), "line {} exists", at.line);
        assert_eq!(
            runtime.cursor_position(),
            Some(at),
            "a caret placed at {at:?} must be reported there, not at its byte offset"
        );
    }
    assert_eq!(
        runtime.take_lsp_intents(),
        Vec::new(),
        "jumping the caret changes no text"
    );
    assert!(
        !runtime.move_cursor_to(LspPosition::new(9, 0)),
        "a line the buffer does not have is refused rather than clamped"
    );
}

#[test]
fn select_text_selects_first_match_and_clears_missing_matches() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "Alpha beta ALPHA");

    assert!(runtime.select_text("BETA"));
    let DocumentState::Editable(document) = &runtime.document else {
        unreachable!();
    };
    let cursor = document.content.cursor();
    assert_eq!(
        cursor.position,
        text_editor::Position {
            line: 0,
            column: 10,
        }
    );
    assert_eq!(
        cursor.selection,
        Some(text_editor::Position { line: 0, column: 6 })
    );

    assert_eq!(runtime.select_text_match("alpha", 1), Some(2));
    let DocumentState::Editable(document) = &runtime.document else {
        unreachable!();
    };
    let cursor = document.content.cursor();
    assert_eq!(
        cursor.position,
        text_editor::Position {
            line: 0,
            column: 16,
        }
    );
    assert_eq!(
        cursor.selection,
        Some(text_editor::Position {
            line: 0,
            column: 11,
        })
    );

    assert!(!runtime.select_text("missing"));
    let DocumentState::Editable(document) = &runtime.document else {
        unreachable!();
    };
    assert_eq!(document.content.cursor().selection, None);
}

#[test]
fn the_caret_round_trips_across_windows_line_endings() {
    let card = CardId::new();
    let (mut runtime, _) =
        RepositoryRuntime::lsp_open_fixture(card, "let a = 1;\r\nlet b = 2;\r\n");
    drop(runtime.take_lsp_intents());

    for at in [LspPosition::new(0, 10), LspPosition::new(1, 4)] {
        assert!(runtime.move_cursor_to(at));
        assert_eq!(
            runtime.cursor_position(),
            Some(at),
            "a `\\r\\n` is one terminator and belongs to neither line's content"
        );
    }
}

#[test]
fn a_bare_carriage_return_is_a_line_break_to_the_editor_and_not_to_the_protocol() {
    // The editor's `LineIter` breaks on a lone `\r`; `crate::lsp` counts
    // `\n` alone. This buffer therefore has three lines to the editor and
    // two to the protocol, and a caret that survives the trip proves the
    // conversion goes through byte offsets rather than through a line
    // index that means different things on each side.
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "old\rmac\n");
    drop(runtime.take_lsp_intents());

    let inside_the_second_editor_line = LspPosition::new(0, 5);
    assert!(runtime.move_cursor_to(inside_the_second_editor_line));
    assert_eq!(
        runtime.cursor_position(),
        Some(inside_the_second_editor_line)
    );
    assert!(
        !runtime.move_cursor_to(LspPosition::new(2, 0)),
        "the protocol sees two lines here, whatever the editor does"
    );
}

/// The external caret for the editor-native caret at `line` and byte
/// `column` in a fresh buffer holding `text`.
fn external_caret_at(
    text: &str,
    line: usize,
    column: usize,
) -> Option<crate::external_editor::Caret> {
    let (mut runtime, _) = RepositoryRuntime::open_fixture(CardId::new(), "notes.txt", text);
    let DocumentState::Editable(document) = &mut runtime.document else {
        unreachable!();
    };
    document.content.set_cursor(text_editor::Cursor {
        position: text_editor::Position { line, column },
        selection: None,
    });
    runtime.external_caret()
}

#[test]
fn the_external_caret_counts_lines_the_way_external_editors_break_them() {
    use crate::external_editor::Caret;
    // Every terminator the editor knows, one per line: `\n`, `\r\n`, a
    // lone `\r`, and `\n\r`, which the built-in editor reads as one
    // terminator and VS Code and Zed read as two line breaks.
    let text = "one\ntwo\r\nold\rmac\n\rlast é→😀x\n";
    assert_eq!(external_caret_at(text, 0, 2), Some(Caret::new(0, "on")));
    assert_eq!(external_caret_at(text, 1, 3), Some(Caret::new(1, "two")));
    assert_eq!(external_caret_at(text, 2, 0), Some(Caret::new(2, "")));
    assert_eq!(external_caret_at(text, 3, 1), Some(Caret::new(3, "m")));
    // The column is a byte offset into the editor line; this one is after
    // the emoji.
    assert_eq!(
        external_caret_at(text, 4, "last é→😀".len()),
        Some(Caret::new(5, "last é→😀"))
    );
    // A `\n\r` that ends the buffer is two breaks as well.
    assert_eq!(external_caret_at("x\n\r", 1, 0), Some(Caret::new(2, "")));
}

/// The built-in editor reads `\n\r\n` as `\n\r` and then `\n`, leaving
/// an empty line between the `\r` and its `\n`. External editors read
/// `\n` and then `\r\n`: two breaks, not three.
#[test]
fn the_external_caret_reads_a_newline_before_crlf_as_two_breaks() {
    use crate::external_editor::Caret;
    let text = "a\n\r\nb\n";
    assert_eq!(external_caret_at(text, 2, 1), Some(Caret::new(2, "b")));
    // Between the `\r` and its `\n` is no place an external caret can
    // be; the nearest is the start of the empty line before them.
    assert_eq!(external_caret_at(text, 1, 0), Some(Caret::new(1, "")));
    // `\n`, `\r\n`, then a lone `\r`.
    assert_eq!(
        external_caret_at("a\n\r\n\rb", 2, 1),
        Some(Caret::new(3, "b"))
    );
}

/// Editing can leave a lone `\r` followed by an empty line ending in
/// `\n`, which saves as `\r\n`: one break, not two.
#[test]
fn the_external_caret_pairs_a_lone_carriage_return_with_the_next_newline() {
    use crate::external_editor::Caret;
    let (mut runtime, _) = RepositoryRuntime::open_fixture(CardId::new(), "notes.txt", "a\rx\nb");
    let DocumentState::Editable(document) = &mut runtime.document else {
        unreachable!();
    };
    document.content.set_cursor(text_editor::Cursor {
        position: text_editor::Position { line: 1, column: 0 },
        selection: None,
    });
    document
        .content
        .perform(text_editor::Action::Edit(text_editor::Edit::Delete));
    assert_eq!(document.content.text(), "a\r\nb");
    assert_eq!(
        document
            .content
            .with_line(0, |text, ending| (text.to_owned(), ending)),
        Some(("a".to_owned(), text_editor::LineEnding::Cr))
    );
    assert_eq!(
        document
            .content
            .with_line(1, |text, ending| (text.to_owned(), ending)),
        Some((String::new(), text_editor::LineEnding::Lf))
    );
    let mut caret_at = |line, column| {
        let DocumentState::Editable(document) = &mut runtime.document else {
            unreachable!();
        };
        document.content.set_cursor(text_editor::Cursor {
            position: text_editor::Position { line, column },
            selection: None,
        });
        runtime.external_caret()
    };
    assert_eq!(caret_at(2, 1), Some(Caret::new(1, "b")));
    // Between the `\r` and the `\n`: the nearest external place is the
    // end of `a`.
    assert_eq!(caret_at(1, 0), Some(Caret::new(0, "a")));
    assert_eq!(caret_at(0, 1), Some(Caret::new(0, "a")));
}

#[test]
fn there_is_no_external_caret_without_the_selected_file_open_as_text() {
    let card = CardId::new();
    let (runtime, _) = RepositoryRuntime::selection_fixture(card, "notes.txt");
    assert_eq!(runtime.external_caret(), None);
}

/// A caret in one file must never position another.
#[test]
fn there_is_no_external_caret_when_the_open_buffer_is_not_the_selected_file() {
    let (mut runtime, _) =
        RepositoryRuntime::open_fixture(CardId::new(), "notes.txt", "one\ntwo\n");
    assert!(runtime.external_caret().is_some());
    runtime
        .selected
        .as_mut()
        .expect("the fixture selects its file")
        .path = PathBuf::from("other.txt");
    assert_eq!(runtime.external_caret(), None);
}

#[test]
fn a_caret_after_a_stripped_carriage_return_reports_a_position_the_protocol_can_hold() {
    // `crate::lsp` drops a `\r` sitting immediately before a line's
    // terminating `\n`, or at the end of the buffer, from that line's
    // content — while the editor treats the same `\r` as a terminator of
    // its own and will park a caret after it. A column that counted the
    // `\r` would name a character the protocol's line does not have, which
    // `Snapshot::utf16_position` refuses with `PositionOutOfRange`: every hover,
    // completion and definition asked from that caret would silently fail.
    assert_eq!(
        position_for_offset("a\r", 2),
        LspPosition::new(0, 1),
        "the buffer's trailing bare `\\r` is not a character of line zero"
    );
    assert_eq!(
        position_for_offset("x\n\r\ny", 3),
        LspPosition::new(1, 0),
        "the editor reads `\\n\\r` as one terminator, the protocol reads `\\r\\n`; \
             either way line one is empty"
    );

    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "a\r");
    drop(runtime.take_lsp_intents());
    // The end of this buffer is a place `move_cursor_to` cannot name, so
    // the caret is driven there the way a keypress would.
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Move(text_editor::Motion::DocumentEnd),
    }));
    assert_eq!(runtime.cursor_position(), Some(LspPosition::new(0, 1)));
    assert_eq!(runtime.take_lsp_intents(), Vec::new());
}

#[test]
fn every_reported_position_lands_inside_its_own_protocol_line() {
    // Exhaustive over the shapes that pull the editor's line numbering
    // apart from the protocol's: every terminator the editor recognises, a
    // multi-byte scalar, and an unterminated final line, in every order up
    // to four pieces.
    let atoms = ["", "a", "\n", "\r", "\r\n", "\n\r", "é"];
    let mut texts = vec![String::new()];
    for _ in 0..4 {
        texts = texts
            .iter()
            .flat_map(|text| atoms.iter().map(move |atom| format!("{text}{atom}")))
            .collect();
    }

    for text in &texts {
        for offset in (0..=text.len()).filter(|at| text.is_char_boundary(*at)) {
            let at = position_for_offset(text, offset);
            let span =
                line_span(text, at.line).expect("the line was counted out of this very text");
            let scalars = text[span].chars().count();
            assert!(
                usize::try_from(at.character).unwrap() <= scalars,
                "{text:?} offset {offset} reported {at:?}, but that line holds \
                     {scalars} scalars — `Snapshot::utf16_position` would refuse it"
            );
            let addressed =
                byte_offset(text, at).expect("a reported position addresses a real line");
            assert_eq!(
                position_for_offset(text, addressed),
                at,
                "{text:?} offset {offset} must survive a second conversion unchanged"
            );
        }
    }
}

/// #1488: the `\r` of `\n\r` belongs to the next protocol line, so everything
/// on that line was one character off, in both directions.
#[test]
fn a_caret_after_a_newline_and_carriage_return_counts_the_carriage_return() {
    let content: text_editor::Content<cosmic::Renderer> = text_editor::Content::with_text("a\n\rb");
    let before_b = text_editor::Position { line: 1, column: 0 };
    assert_eq!(
        super::caret_position(&content, before_b),
        Some(LspPosition::new(1, 1))
    );
    assert_eq!(
        caret_for_position(&content, LspPosition::new(1, 1)),
        Some(before_b)
    );

    let atoms = ["", "a", "\n", "\r", "\r\n", "\n\r", "é"];
    let mut texts = vec![String::new()];
    for _ in 0..3 {
        texts = texts
            .iter()
            .flat_map(|text| atoms.iter().map(move |atom| format!("{text}{atom}")))
            .collect();
    }
    texts.sort();
    texts.dedup();
    for source in &texts {
        let content: text_editor::Content<cosmic::Renderer> =
            text_editor::Content::with_text(source);
        let text = content.text();
        let lines = content.line_count();
        let mut start = 0;
        for line in 0..lines {
            let (editor_line, terminator) = content
                .with_line(line, |text, ending| {
                    (text.to_owned(), terminator_str(ending, line + 1 == lines))
                })
                .unwrap();
            for column in (0..=editor_line.len()).filter(|at| editor_line.is_char_boundary(*at)) {
                let caret = text_editor::Position { line, column };
                let expected = position_for_offset(&text, start + column);
                assert_eq!(
                    super::caret_position(&content, caret),
                    Some(expected),
                    "{text:?} at {caret:?}"
                );
                // Two carets can share a position where the protocol leaves a
                // `\r` out, so the way back is checked by position.
                let back = caret_for_position(&content, expected).unwrap();
                assert_eq!(
                    super::caret_position(&content, back),
                    Some(expected),
                    "{text:?}: {expected:?} led back to {back:?}"
                );
            }
            start += editor_line.len() + terminator.len();
        }
    }
}

/// The protocol has no position between a `\r` and the `\n` after it, so an
/// edit with an edge there sends the whole document.
#[test]
fn an_edit_beside_a_carriage_return_sends_the_whole_document() {
    let edit = |text: &str, start: (usize, usize), end: (usize, usize), inserted: &str| {
        let mut content: text_editor::Content<cosmic::Renderer> =
            text_editor::Content::with_text(text);
        let at = |(line, column)| text_editor::Position { line, column };
        let change = content
            .replace_range_recorded(at(start), at(end), inserted)
            .expect("the edit changes the text");
        protocol_edit(&content, &change)
    };
    // Between the `\r` and the `\n`, before the edit or after it.
    assert_eq!(edit("x\n\r\n", (1, 0), (1, 0), "b"), None);
    assert_eq!(edit("x\n\rb\n", (1, 0), (1, 1), ""), None);
    assert_eq!(edit("x\n\r\ny", (0, 1), (1, 0), ""), None);
    // Further along the line, the range counts the `\r`.
    assert_eq!(
        edit("x\n\rab\n", (1, 1), (1, 2), "c"),
        Some(LspTextEdit {
            range: LspRange::new(LspPosition::new(1, 2), LspPosition::new(1, 3)),
            new_text: "c".into(),
        })
    );
}

#[test]
fn a_completion_applies_every_edit_and_reports_one_version() {
    let card = CardId::new();
    let (mut runtime, _) =
        RepositoryRuntime::lsp_open_fixture(card, "use std::fmt;\n\nfn main() {\n    prin\n}\n");
    drop(runtime.take_lsp_intents());

    let item = completion_item(
        completion_edit(
            LspRange::new(LspPosition::new(3, 4), LspPosition::new(3, 8)),
            "println!()",
        ),
        vec![completion_edit(
            LspRange::new(LspPosition::new(1, 0), LspPosition::new(1, 0)),
            "use std::io;\n",
        )],
    );
    assert!(runtime.apply_completion(&item));

    let expected = "use std::fmt;\nuse std::io;\n\nfn main() {\n    println!()\n}\n";
    assert_eq!(buffer_text(&runtime), expected);
    assert_eq!(
        runtime.take_lsp_intents(),
        vec![LspIntent::Change {
            version: 2,
            text: expected.into(),
        }],
        "one completion is one document transition, not one per edit"
    );
    assert_eq!(lsp_version(&runtime), 2);
    assert_eq!(
        runtime.cursor_position(),
        Some(LspPosition::new(4, 14)),
        "the caret follows the text the user chose, past the edit inserted above it"
    );
    assert!(runtime.is_dirty());
}

#[test]
fn typing_without_an_attached_server_never_serializes_content() {
    let card = CardId::new();
    let source = "let value = 1;\n".repeat(50_000);
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "huge.rs", &source);
    drop(runtime.take_lsp_intents());
    text_editor::take_text_call_count();
    for character in "changed".chars() {
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert(character)),
        }));
        assert!(runtime.take_lsp_intents().is_empty());
    }
    assert!(runtime.is_dirty());
    drop(runtime.update(RepositoryAction::Undo { card }));
    assert!(runtime.take_lsp_intents().is_empty());
    assert_eq!(text_editor::take_text_call_count(), 0);
}

#[test]
fn diagnostic_navigation_uses_bounded_plain_text_and_shared_explicit_copy() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "first\nsecond\n");
    let item = crate::lsp::LspDiagnostic::new(
        LspRange::new(LspPosition::new(1, 0), LspPosition::new(1, 1)),
        crate::lsp::LspSeverity::Error,
        "λ".repeat(crate::lsp::DIAGNOSTIC_PREVIEW_BYTES) + " FULL MESSAGE END",
        None,
        None,
    );
    runtime.set_editor_diagnostics(vec![item.clone()]);
    runtime.navigate_diagnostic(true);
    assert_eq!(runtime.cursor_position(), Some(LspPosition::new(1, 0)));
    assert!(
        runtime.language.hover.is_empty(),
        "diagnostics bypass Markdown parsing"
    );
    let copy = runtime.language.hover_diagnostic.as_ref().unwrap();
    let text = copy.message_preview();
    assert!(text.len() <= crate::lsp::DIAGNOSTIC_PREVIEW_BYTES);
    assert!(text.contains("preview truncated"));
    assert!(!text.contains("FULL MESSAGE END"));
    assert!(std::sync::Arc::ptr_eq(&copy.protocol, &item.protocol));
    assert!(copy.copy_text().contains("FULL MESSAGE END"));
    runtime.set_editor_diagnostics(vec![]);
    assert!(runtime.language.hover_diagnostic.is_none());
    assert!(runtime.language.hover.is_empty());
}

#[test]
fn diagnostic_navigation_never_parses_html_metadata_or_empty_messages() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "first\nsecond\n");
    for message in [
        "<!--".to_owned() + &"x".repeat(crate::lsp::DIAGNOSTIC_PREVIEW_BYTES),
        "---\n".to_owned() + &"x".repeat(crate::lsp::DIAGNOSTIC_PREVIEW_BYTES),
        String::new(),
    ] {
        let item = crate::lsp::LspDiagnostic::new(
            LspRange::new(LspPosition::new(1, 0), LspPosition::new(1, 1)),
            crate::lsp::LspSeverity::Error,
            message.clone(),
            None,
            None,
        );
        runtime.set_editor_diagnostics(vec![item.clone()]);
        runtime.navigate_diagnostic(true);
        assert!(runtime.language.hover.is_empty());
        let shown = runtime
            .language
            .hover_diagnostic
            .as_ref()
            .expect("plain popup and copy remain available");
        assert!(std::sync::Arc::ptr_eq(&shown.protocol, &item.protocol));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&shown.copy_text()).unwrap()["message"],
            message
        );
        if !message.is_empty() {
            assert!(shown.message_preview().contains("preview truncated"));
        }
        runtime.dismiss_editor_results();
        assert!(runtime.language.hover_diagnostic.is_none());
    }
    runtime.set_editor_hover(
        Some("**actual hover markup**"),
        Some(LspPosition::new(0, 0)),
    );
    assert!(runtime.language.hover_diagnostic.is_none());
    assert!(
        !runtime.language.hover.is_empty(),
        "actual server hover still uses Markdown"
    );
}

#[test]
fn diagnostic_navigation_wraps_and_displays_the_message() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "first\nsecond\nthird\n");
    runtime.set_editor_diagnostics(vec![
        crate::lsp::LspDiagnostic::new(
            LspRange::new(LspPosition::new(2, 0), LspPosition::new(2, 3)),
            crate::lsp::LspSeverity::Error,
            "third error".into(),
            None,
            None,
        ),
        crate::lsp::LspDiagnostic::new(
            LspRange::new(LspPosition::new(1, 0), LspPosition::new(1, 3)),
            crate::lsp::LspSeverity::Warning,
            "second warning".into(),
            None,
            None,
        ),
    ]);
    runtime.move_cursor_to(LspPosition::new(0, 0));
    runtime.navigate_diagnostic(true);
    assert_eq!(runtime.cursor_position(), Some(LspPosition::new(1, 0)));
    assert!(runtime.language.hover_diagnostic.is_some());
    runtime.navigate_diagnostic(true);
    assert_eq!(runtime.cursor_position(), Some(LspPosition::new(2, 0)));
    runtime.navigate_diagnostic(true);
    assert_eq!(runtime.cursor_position(), Some(LspPosition::new(1, 0)));
    runtime.navigate_diagnostic(false);
    assert_eq!(runtime.cursor_position(), Some(LspPosition::new(2, 0)));
}

#[test]
fn a_completion_is_one_undo_step_that_restores_the_caret() {
    let card = CardId::new();
    let original = "use std::fmt;\n\nfn main() {\n    prin\n}\n";
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, original);
    drop(runtime.take_lsp_intents());
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Move(text_editor::Motion::Down),
    }));
    let item = completion_item(
        completion_edit(
            LspRange::new(LspPosition::new(3, 4), LspPosition::new(3, 8)),
            "println!()",
        ),
        vec![completion_edit(
            LspRange::new(LspPosition::new(1, 0), LspPosition::new(1, 0)),
            "use std::io;\n",
        )],
    );
    let caret = runtime.cursor_position();
    assert!(runtime.apply_completion(&item));
    drop(runtime.take_lsp_intents());

    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(
        buffer_text(&runtime),
        original,
        "both edits come back as one"
    );
    assert_eq!(runtime.cursor_position(), caret);
    assert!(!runtime.is_dirty());
    drop(runtime.update(RepositoryAction::Redo { card }));
    assert_eq!(
        buffer_text(&runtime),
        "use std::fmt;\nuse std::io;\n\nfn main() {\n    println!()\n}\n"
    );
    assert_eq!(runtime.cursor_position(), Some(LspPosition::new(4, 14)));
}

#[test]
fn undo_and_redo_step_through_typing_and_report_exact_edits() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "fn main() {}\n");
    // Scheduler pauses in a loaded parallel suite must not become a user
    // typing pause. Explicit idle-boundary coverage lives in editor_history.
    let DocumentState::Editable(document) = &mut runtime.document else {
        panic!("editable fixture");
    };
    document.history_time = Some(Instant::now());
    drop(runtime.take_lsp_intents());
    move_to_start(&mut runtime, card);
    for character in ['a', 'b'] {
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert(character)),
        }));
    }
    drop(runtime.take_lsp_intents());
    drop(runtime.take_lsp_edits());
    let revision = document_revision(&runtime);

    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(buffer_text(&runtime), "fn main() {}\n");
    assert!(
        !runtime.is_dirty(),
        "undoing to the saved text is not a modification"
    );
    assert_ne!(
        document_revision(&runtime),
        revision,
        "autosave must see the change"
    );
    assert_eq!(runtime.cursor_position(), Some(LspPosition::new(0, 0)));
    assert_eq!(
        runtime.take_lsp_intents(),
        vec![LspIntent::Change {
            version: 4,
            text: "fn main() {}\n".into(),
        }]
    );
    assert_eq!(
        runtime.take_lsp_edits(),
        vec![LspTextEdit {
            range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 2)),
            new_text: String::new(),
        }]
    );

    drop(runtime.update(RepositoryAction::Redo { card }));
    assert_eq!(buffer_text(&runtime), "abfn main() {}\n");
    assert!(runtime.is_dirty());
    assert_eq!(runtime.cursor_position(), Some(LspPosition::new(0, 2)));

    // Nothing left to redo, and undo with nothing to undo, are no-ops the
    // server never hears about.
    drop(runtime.take_lsp_intents());
    drop(runtime.update(RepositoryAction::Redo { card }));
    assert_eq!(runtime.take_lsp_intents(), Vec::new());
}

#[test]
fn discarding_unsaved_edits_can_itself_be_undone() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "one\ntwo\n");
    drop(runtime.take_lsp_intents());
    move_to_start(&mut runtime, card);
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new("zero\n".into()))),
    }));
    assert!(runtime.is_dirty());

    drop(runtime.update(RepositoryAction::DiscardEdits { card }));
    assert_eq!(buffer_text(&runtime), "one\ntwo\n");
    assert!(!runtime.is_dirty());

    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(
        buffer_text(&runtime),
        "zero\none\ntwo\n",
        "a discard is a step like any other, so the edits it dropped come back"
    );
    assert!(runtime.is_dirty());
    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(buffer_text(&runtime), "one\ntwo\n");
    drop(runtime.update(RepositoryAction::Redo { card }));
    drop(runtime.update(RepositoryAction::Redo { card }));
    assert_eq!(
        buffer_text(&runtime),
        "one\ntwo\n",
        "redo replays the discard too"
    );
}

#[tokio::test]
async fn file_history_survives_reopen_and_rejects_new_disk_bytes() {
    if super::test_support::isolated_test(
        "repository_widget::tests::file_history_survives_reopen_and_rejects_new_disk_bytes",
    ) {
        return;
    }
    let card = CardId::new();
    let (directory, mut runtime, _) = save_fixture(card, "a.txt", "original\n");
    let root = directory.path();
    std::fs::write(root.join("b.txt"), "other\n").unwrap();
    runtime.directory_only = true;
    drop(runtime.take_lsp_intents());
    move_to_start(&mut runtime, card);
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    }));
    let save = runtime.update(RepositoryAction::Save {
        card,
        overwrite: false,
    });
    finish_navigation_task(&mut runtime, save).await;
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "!original\n"
    );
    assert!(!runtime.is_dirty());

    for path in ["b.txt", "a.txt"] {
        let task = runtime.update(RepositoryAction::OpenFile {
            card,
            path: path.into(),
        });
        finish_navigation_task(&mut runtime, task).await;
    }
    assert!(!runtime.is_dirty());
    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(buffer_text(&runtime), "original\n");
    assert!(runtime.is_dirty());
    drop(runtime.update(RepositoryAction::Redo { card }));
    assert_eq!(buffer_text(&runtime), "!original\n");
    assert!(!runtime.is_dirty());

    let task = runtime.update(RepositoryAction::BackToFiles { card });
    finish_navigation_task(&mut runtime, task).await;
    // The old edit could still match the leading '!'. Checking only what an
    // individual transaction replaces would incorrectly allow it.
    std::fs::write(root.join("a.txt"), "!different\n").unwrap();
    let task = runtime.update(RepositoryAction::OpenFile {
        card,
        path: "a.txt".into(),
    });
    finish_navigation_task(&mut runtime, task).await;
    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(buffer_text(&runtime), "!different\n");
    assert!(!runtime.is_dirty());
}

#[test]
fn file_history_does_not_move_to_a_renamed_file_or_a_recreated_path() {
    let card = CardId::new();
    let (directory, mut runtime, _) = reload_read_fixture(card);
    let path = directory.path().join("notes.txt");
    let original = std::fs::read_to_string(&path).unwrap();
    move_to_start(&mut runtime, card);
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    }));
    drop(runtime.update(RepositoryAction::Undo { card }));
    assert!(!runtime.is_dirty());

    let open = |runtime: &mut RepositoryRuntime, path: &str| {
        drop(runtime.update(RepositoryAction::OpenFile {
            card,
            path: path.into(),
        }));
        finish_reload_read(runtime, runtime.current_identity(card, path.into()));
    };
    std::fs::write(directory.path().join("other.txt"), &original).unwrap();
    open(&mut runtime, "other.txt");
    drop(runtime.update(RepositoryAction::Redo { card }));
    assert_eq!(buffer_text(&runtime), original);
    open(&mut runtime, "notes.txt");
    drop(runtime.update(RepositoryAction::Redo { card }));
    assert_eq!(buffer_text(&runtime), format!("!{original}"));
    drop(runtime.update(RepositoryAction::Undo { card }));
    open(&mut runtime, "other.txt");

    // Leave the old inode at the new name so that this test does not depend
    // on filesystem inode reuse or on opening the missing path first.
    std::fs::rename(&path, directory.path().join("renamed.txt")).unwrap();
    std::fs::write(&path, &original).unwrap();
    for name in ["renamed.txt", "notes.txt"] {
        open(&mut runtime, name);
        drop(runtime.update(RepositoryAction::Redo { card }));
        assert_eq!(buffer_text(&runtime), original, "{name}");
    }
}

#[test]
fn undo_and_redo_work_while_find_stays_open() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "alpha\n");
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('z')),
    }));
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(buffer_text(&runtime), "alpha\n");
    assert!(runtime.find_is_open());
    drop(runtime.update(RepositoryAction::Redo { card }));
    assert_eq!(buffer_text(&runtime), "zalpha\n");
    assert!(runtime.find_is_open());
}

#[test]
fn a_completion_whose_edits_overlap_is_refused_rather_than_half_applied() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "let value = 1;\n");
    drop(runtime.take_lsp_intents());

    let overlapping = completion_item(
        completion_edit(
            LspRange::new(LspPosition::new(0, 4), LspPosition::new(0, 9)),
            "other",
        ),
        vec![completion_edit(
            LspRange::new(LspPosition::new(0, 6), LspPosition::new(0, 11)),
            "clash",
        )],
    );
    assert!(!runtime.apply_completion(&overlapping));

    let unaddressable = completion_item(
        completion_edit(
            LspRange::new(LspPosition::new(40, 0), LspPosition::new(40, 1)),
            "nowhere",
        ),
        Vec::new(),
    );
    assert!(!runtime.apply_completion(&unaddressable));

    assert_eq!(buffer_text(&runtime), "let value = 1;\n");
    assert_eq!(lsp_version(&runtime), 1);
    assert_eq!(
        runtime.take_lsp_intents(),
        Vec::new(),
        "a refused completion is not a document change"
    );
    assert!(!runtime.is_dirty());
}

#[test]
fn a_servers_layout_is_one_step_that_leaves_the_caret_on_its_text() {
    let edit = |from: (u32, u32), to: (u32, u32), new_text: &str| LspTextEdit {
        range: LspRange::new(
            LspPosition::new(from.0, from.1),
            LspPosition::new(to.0, to.1),
        ),
        new_text: new_text.into(),
    };
    let text = "fn a(){\r\nb( );\r\n}\r\n";
    let laid_out = "fn a() {\r\n    b();\r\n}\r\n";
    for edits in [
        // Each change by itself, as rust-analyzer answers.
        vec![
            edit((0, 6), (0, 6), " "),
            edit((1, 0), (1, 0), "    "),
            edit((1, 2), (1, 3), ""),
        ],
        // The whole text again, as others do, which moves the caret alike.
        vec![edit((0, 0), (3, 0), "fn a() {\n    b();\n}\n")],
    ] {
        let card = CardId::new();
        let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, text);
        drop(runtime.take_lsp_intents());
        assert!(runtime.move_cursor_to(LspPosition::new(1, 4)));
        assert!(runtime.apply_formatting(&edits));
        assert_eq!(buffer_text(&runtime), laid_out);
        assert_eq!(runtime.cursor_position(), Some(LspPosition::new(1, 7)));
        assert_eq!(runtime.take_lsp_intents().len(), 1);
        // Text that is laid out already is not an edit.
        assert!(!runtime.apply_formatting(&[edit((0, 0), (0, 2), "fn")]));
        assert!(!runtime.apply_formatting(&[]));
        assert!(runtime.take_lsp_intents().is_empty());
        let _ = runtime.update(RepositoryAction::Undo { card });
        assert_eq!(buffer_text(&runtime), text);
        assert!(!runtime.is_dirty());
    }
}

/// Past the number of changes made one by one, a line added above still moves
/// the caret with its text.
#[test]
fn a_caret_keeps_its_line_through_thousands_of_changes() {
    let text = |changed: &str| {
        (0..6000)
            .map(|line| format!("{line}{}\n", if line % 2 == 0 { changed } else { "" }))
            .collect::<String>()
    };
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, &text(" ;"));
    assert!(runtime.move_cursor_to(LspPosition::new(4001, 2)));
    let laid_out = format!("added\n{}", text(";"));
    assert!(runtime.apply_formatting(&[LspTextEdit {
        range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(6000, 0)),
        new_text: laid_out.clone(),
    }]));
    assert_eq!(buffer_text(&runtime), laid_out);
    assert_eq!(runtime.cursor_position(), Some(LspPosition::new(4002, 2)));
}

#[test]
fn a_snippet_completion_inserts_its_literal_text() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "    prin\n");
    drop(runtime.take_lsp_intents());

    let mut edit = completion_edit(
        LspRange::new(LspPosition::new(0, 4), LspPosition::new(0, 8)),
        "println!()",
    );
    edit.snippet = Some(LspSnippet {
        text: "println!()".into(),
        stops: vec![LspSnippetStop {
            index: 1,
            range: 9..9,
        }],
    });
    assert!(runtime.apply_completion(&completion_item(edit, Vec::new())));
    assert_eq!(
        buffer_text(&runtime),
        "    println!()\n",
        "tab stops are carried but not entered in this pass"
    );
}

#[test]
fn nothing_is_reported_for_a_card_with_no_editable_buffer() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_selection_fixture(card);
    assert_eq!(runtime.cursor_position(), None);
    assert!(!runtime.move_cursor_to(LspPosition::new(0, 0)));
    assert!(!runtime.apply_completion(&completion_item(
        completion_edit(LspRange::default(), "x"),
        Vec::new()
    )));
    assert_eq!(runtime.take_lsp_intents(), Vec::new());
}

/// A basis switch is a new request. The diff still in flight for the basis
/// the user left must not be able to answer for the one they moved to, and
/// a request the counter has already superseded must not answer at all.
#[test]
fn a_diff_for_a_superseded_basis_cannot_answer_for_the_current_one() {
    let card = CardId::new();
    let (mut runtime, identity) = diff_runtime(card);
    let commit = DiffBasis::CommitToParent {
        oid: fixture_oid(1),
        parent: Some(fixture_oid(2)),
    };

    // The unstaged diff is in flight when the user switches to the commit
    // comparison, which starts a request of its own.
    runtime.diff_basis = DiffBasis::IndexToWorktree;
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::Loading {
            request: 1,
            cancellation: CancellationToken::new(),
        },
    );
    runtime.next_diff_request = 1;
    let _ = runtime.update(RepositoryAction::ApplyDiffBasis {
        card,
        basis: commit.clone(),
    });
    assert_eq!(runtime.diff_basis, commit);
    assert!(matches!(
        runtime.diff_state(&commit),
        Some(DiffState::Loading { request: 2, .. })
    ));

    // A cancelled answer may still arrive. It must neither recreate its
    // slot nor reset the viewport/change cursor of the active comparison.
    runtime.diff_viewport = ListViewport {
        offset: 480.0,
        height: 300.0,
    };
    runtime.diff_change = 3;
    let _ = runtime.update(RepositoryAction::DiffLoaded {
        identity: identity.clone(),
        basis: DiffBasis::IndexToWorktree,
        request: 1,
        content: Box::new(staged_text_diff(model_with(9))),
    });
    assert!(
        matches!(
            runtime.diff_state(&commit),
            Some(DiffState::Loading { request: 2, .. })
        ),
        "the superseded basis answered for the current one"
    );
    assert!(runtime.diff_model().is_none());
    assert_eq!(runtime.diff_viewport.offset, 480.0);
    assert_eq!(runtime.diff_change, 3);
    assert!(runtime.diff_state(&DiffBasis::IndexToWorktree).is_none());

    // A superseded request for the *current* basis is dropped outright.
    let _ = runtime.update(RepositoryAction::DiffLoaded {
        identity,
        basis: commit.clone(),
        request: 1,
        content: Box::new(staged_text_diff(model_with(7))),
    });
    assert!(matches!(
        runtime.diff_state(&commit),
        Some(DiffState::Loading { request: 2, .. })
    ));
}

/// A resolution nobody is waiting for cannot install a basis: the
/// selection, or the choice, has moved on since it started.
#[test]
fn a_stale_basis_resolution_cannot_install_a_basis() {
    let card = CardId::new();
    let (mut runtime, identity) = diff_runtime(card);
    runtime.diff_basis = DiffBasis::IndexToWorktree;

    // Nothing outstanding at all.
    let _ = runtime.update(RepositoryAction::DiffBasisResolved {
        identity: identity.clone(),
        choice: CommittedChoice::Branch,
        result: Ok(ResolvedBasis::Ready(DiffBasis::HeadToIndex)),
    });
    assert_eq!(runtime.diff_basis, DiffBasis::IndexToWorktree);
    assert!(runtime.basis_resolution.is_none());

    // Outstanding, but for the other committed choice.
    runtime.basis_resolution = Some(BasisResolution::Resolving(CommittedChoice::LastCommit));
    let _ = runtime.update(RepositoryAction::DiffBasisResolved {
        identity: identity.clone(),
        choice: CommittedChoice::Branch,
        result: Ok(ResolvedBasis::Ready(DiffBasis::HeadToIndex)),
    });
    assert_eq!(
        runtime.basis_resolution,
        Some(BasisResolution::Resolving(CommittedChoice::LastCommit))
    );

    // Outstanding for this choice, but from a selection the card has left.
    runtime.basis_resolution = Some(BasisResolution::Resolving(CommittedChoice::Branch));
    let _ = runtime.update(RepositoryAction::DiffBasisResolved {
        identity: AsyncIdentity {
            generation: 99,
            ..identity.clone()
        },
        choice: CommittedChoice::Branch,
        result: Ok(ResolvedBasis::Ready(DiffBasis::HeadToIndex)),
    });
    assert_eq!(
        runtime.basis_resolution,
        Some(BasisResolution::Resolving(CommittedChoice::Branch))
    );

    // The one that is waited for is accepted, and clears the wait.
    let _ = runtime.update(RepositoryAction::DiffBasisResolved {
        identity,
        choice: CommittedChoice::Branch,
        result: Ok(ResolvedBasis::Ready(DiffBasis::HeadToIndex)),
    });
    assert!(runtime.basis_resolution.is_none());
}

/// The branch comparison's default base is the remote's own symbolic
/// `HEAD`. Without one, nothing is guessed: the refs that could serve as a
/// base are offered instead.
#[test]
fn a_branch_basis_reports_a_missing_default_base_and_offers_the_refs() {
    let root = tempdir().unwrap();
    git_fixture(root.path());
    std::fs::write(root.path().join("file.txt"), "one\n").unwrap();
    run_git(root.path(), ["add", "file.txt"]);
    run_git(root.path(), ["commit", "-qm", "base"]);
    run_git(root.path(), ["branch", "release"]);

    let resolved = resolve_basis(root.path(), CommittedChoice::Branch).unwrap();
    let ResolvedBasis::NeedsBase { candidates } = &resolved else {
        panic!("a repository with no remote HEAD has no default base, got {resolved:?}");
    };
    assert_eq!(
        candidates
            .iter()
            .map(ValidatedRefName::as_str)
            .collect::<Vec<_>>(),
        vec!["refs/heads/release"],
        "the checked-out branch is not a base for itself"
    );

    // A symbolic remote HEAD is the default base, and is used verbatim.
    run_git(
        root.path(),
        ["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    run_git(
        root.path(),
        [
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    assert_eq!(
        resolve_basis(root.path(), CommittedChoice::Branch).unwrap(),
        ResolvedBasis::Ready(DiffBasis::MergeBaseToHead {
            base_ref: ValidatedRefName::parse("refs/remotes/origin/main").unwrap(),
            head: head_oid(root.path()),
            merge_base: head_oid(root.path()),
        })
    );
}

/// The commit comparison is `HEAD` against its own first parent. A root
/// commit has none, which the service compares against the empty tree, and
/// an unborn branch has no commit at all.
#[test]
fn the_commit_basis_resolves_head_against_its_own_parent() {
    let root = tempdir().unwrap();
    git_fixture(root.path());
    assert_eq!(
        resolve_basis(root.path(), CommittedChoice::LastCommit).unwrap(),
        ResolvedBasis::NoCommit
    );

    std::fs::write(root.path().join("file.txt"), "one\n").unwrap();
    run_git(root.path(), ["add", "file.txt"]);
    run_git(root.path(), ["commit", "-qm", "root"]);
    let first = head_oid(root.path());
    assert_eq!(
        resolve_basis(root.path(), CommittedChoice::LastCommit).unwrap(),
        ResolvedBasis::Ready(DiffBasis::CommitToParent {
            oid: first.clone(),
            parent: None,
        })
    );

    std::fs::write(root.path().join("file.txt"), "one\ntwo\n").unwrap();
    run_git(root.path(), ["commit", "-qam", "second"]);
    assert_eq!(
        resolve_basis(root.path(), CommittedChoice::LastCommit).unwrap(),
        ResolvedBasis::Ready(DiffBasis::CommitToParent {
            oid: head_oid(root.path()),
            parent: Some(first),
        })
    );
}

/// With no default base the card says so and offers the choice; picking one
/// installs that comparison and clears the outstanding resolution.
#[test]
fn an_unresolvable_branch_base_offers_the_choice_instead_of_guessing() {
    let card = CardId::new();
    let (mut runtime, identity) = diff_runtime(card);
    runtime.diff_basis = DiffBasis::IndexToWorktree;
    let candidate = ValidatedRefName::parse("refs/remotes/origin/main").unwrap();
    runtime.basis_resolution = Some(BasisResolution::Resolving(CommittedChoice::Branch));

    let _ = runtime.update(RepositoryAction::DiffBasisResolved {
        identity,
        choice: CommittedChoice::Branch,
        result: Ok(ResolvedBasis::NeedsBase {
            candidates: vec![candidate.clone()],
        }),
    });
    assert_eq!(
        runtime.basis_resolution,
        Some(BasisResolution::NeedsBase(vec![candidate.clone()]))
    );
    let context = runtime.inspector_context();
    assert_eq!(context.diff_state, Some("Choose a base"));
    assert_eq!(
        runtime.diff_basis,
        DiffBasis::IndexToWorktree,
        "no base may be guessed"
    );
    assert!(!context.can_retry_diff);
    let _ = diff_surface(card, &runtime, None);

    // The same surface with nothing to offer still says what is wrong.
    runtime.basis_resolution = Some(BasisResolution::NeedsBase(Vec::new()));
    let _ = diff_surface(card, &runtime, None);
    assert_eq!(
        runtime.inspector_context().diff_state,
        Some("Choose a base")
    );

    runtime.basis_resolution = Some(BasisResolution::NeedsBase(vec![candidate.clone()]));
    let basis = DiffBasis::MergeBaseToHead {
        base_ref: candidate,
        head: fixture_oid(1),
        merge_base: fixture_oid(2),
    };
    let _ = runtime.update(RepositoryAction::ApplyDiffBasis {
        card,
        basis: basis.clone(),
    });
    assert_eq!(runtime.diff_basis, basis);
    assert!(runtime.basis_resolution.is_none());
    assert!(matches!(
        runtime.diff_state(&basis),
        Some(DiffState::Loading { .. })
    ));
}

/// A committed comparison does not depend on local status: a file with no
/// staged half can still be compared against committed history, and
/// choosing that comparison is what starts reading it.
#[test]
fn a_committed_basis_is_offered_for_a_file_with_no_staged_half() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let selected = runtime
        .selected
        .as_mut()
        .expect("the fixture selects a file");
    selected.staged = false;
    runtime.diff_basis = DiffBasis::IndexToWorktree;
    let branch = DiffBasis::MergeBaseToHead {
        base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        head: fixture_oid(1),
        merge_base: fixture_oid(2),
    };

    let _ = runtime.update(RepositoryAction::ApplyDiffBasis {
        card,
        basis: DiffBasis::HeadToIndex,
    });
    assert_eq!(
        runtime.diff_basis,
        DiffBasis::IndexToWorktree,
        "a file with no staged half has no staged comparison"
    );

    let _ = runtime.update(RepositoryAction::ApplyDiffBasis {
        card,
        basis: branch.clone(),
    });
    assert_eq!(runtime.diff_basis, branch);
    assert!(matches!(
        runtime.diff_state(&branch),
        Some(DiffState::Loading { .. })
    ));
}

/// A file with no local change at all still has a diff surface, and still
/// reaches the committed comparisons — which is the only way to review a
/// file the branch changed and the worktree has not.
#[test]
fn a_file_with_no_local_change_still_reaches_a_committed_comparison() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let selected = runtime
        .selected
        .as_mut()
        .expect("the fixture selects a file");
    selected.staged = false;
    selected.unstaged = false;
    selected.status = None;
    runtime.source_surface = SourceSurface::Editor;
    runtime.diff_basis = DiffBasis::HeadToIndex;

    let _ = runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true });
    assert_eq!(runtime.source_surface, SourceSurface::Editor);
    assert!(runtime.diff_state(&DiffBasis::HeadToIndex).is_none());
    assert!(!runtime.can_show_diff());

    let commit = DiffBasis::CommitToParent {
        oid: fixture_oid(4),
        parent: Some(fixture_oid(5)),
    };
    let _ = runtime.update(RepositoryAction::ApplyDiffBasis {
        card,
        basis: commit.clone(),
    });
    assert_eq!(runtime.diff_basis, commit);
    assert_eq!(runtime.source_surface, SourceSurface::Diff);
    assert!(runtime.can_show_diff());
    assert!(matches!(
        runtime.diff_state(&commit),
        Some(DiffState::Loading { .. })
    ));

    // With no file selected there is no diff surface to open.
    runtime.selected = None;
    runtime.source_surface = SourceSurface::Editor;
    let _ = runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true });
    assert_eq!(runtime.source_surface, SourceSurface::Editor);
}

/// A committed comparison that does not resolve replaces the body of the
/// diff surface. The control that chose it must survive that, or the user
/// is stranded in a basis with their own diff still cached behind it.
#[test]
fn an_unresolved_comparison_still_offers_the_way_back() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(model_with(1))),
    );
    runtime.source_surface = SourceSurface::Diff;

    for resolution in [
        BasisResolution::Resolving(CommittedChoice::Branch),
        // No candidates at all, so even the ref selector offers nothing.
        BasisResolution::NeedsBase(Vec::new()),
        BasisResolution::NoCommits,
    ] {
        runtime.basis_resolution = Some(resolution.clone());
        // The diff the user was reading is still cached, and the basis
        // never moved - so changing basis back is a real escape.
        assert_eq!(runtime.diff_basis, DiffBasis::IndexToWorktree);
        assert!(matches!(
            runtime.diff_state(&DiffBasis::IndexToWorktree),
            Some(DiffState::Ready(RenderedDiff::Text { .. }, _))
        ));
        let _ = runtime.update(RepositoryAction::ApplyDiffBasis {
            card,
            basis: DiffBasis::IndexToWorktree,
        });
        assert!(runtime.basis_resolution.is_none());
    }
}

/// A committed basis is named by a commit id, so the per-basis diff cache
/// has an open keyspace where the two working bases were a closed one.
/// Stepping through history must not retain one diff model per commit
/// visited, and the eviction must never take the comparison on screen, a
/// working basis, or resurrect an abandoned slot.
#[test]
fn stepping_through_commits_does_not_retain_a_diff_per_commit() {
    let card = CardId::new();
    let (mut runtime, identity) = diff_runtime(card);
    // Previously viewed working comparisons remain cached.
    for basis in [DiffBasis::HeadToIndex, DiffBasis::IndexToWorktree] {
        runtime.set_diff_state(basis, DiffState::ready(staged_text_diff(model_with(1))));
    }
    let commit = |step: u8| DiffBasis::CommitToParent {
        oid: fixture_oid(step * 2),
        parent: Some(fixture_oid(step * 2 + 1)),
    };

    const STEPS: u8 = 12;
    for step in 0..STEPS {
        let basis = commit(step);
        let _ = runtime.update(RepositoryAction::ApplyDiffBasis {
            card,
            basis: basis.clone(),
        });
        drop(runtime.update(RepositoryAction::DiffLoaded {
            identity: identity.clone(),
            basis: basis.clone(),
            request: runtime.next_diff_request,
            content: Box::new(staged_text_diff(model_with(1))),
        }));
        assert_eq!(runtime.diff_basis, basis, "step {step} was not applied");
        assert!(
            runtime
                .diffs
                .iter()
                .filter(|(basis, _)| is_committed_choice(basis))
                .count()
                <= MAX_RETAINED_COMMITTED_DIFFS,
            "the cache exceeded its cap at step {step}"
        );
    }

    // Neither working basis was evicted to make room.
    assert!(runtime.diff_state(&DiffBasis::HeadToIndex).is_some());
    assert!(runtime.diff_state(&DiffBasis::IndexToWorktree).is_some());
    // The comparison on screen survived, and so did the ones just before
    // it, which is what makes stepping back instant.
    let kept = usize::from(STEPS) - MAX_RETAINED_COMMITTED_DIFFS;
    for step in 0..STEPS {
        let present = runtime.diff_state(&commit(step)).is_some();
        assert_eq!(
            present,
            usize::from(step) >= kept,
            "step {step} retention is wrong"
        );
    }

    // A duplicate answer for an evicted slot must not recreate it.
    let _ = runtime.update(RepositoryAction::DiffLoaded {
        identity,
        basis: commit(0),
        request: 1,
        content: Box::new(staged_text_diff(model_with(9))),
    });
    assert!(runtime.diff_state(&commit(0)).is_none());
    assert_eq!(runtime.diff_basis, commit(STEPS - 1));
}

/// A commit diff and unstaged work must not read the same. The heading
/// names the comparison, and the inspector has its own static word for it.
#[test]
fn every_basis_names_itself_in_the_chrome() {
    let commit = DiffBasis::CommitToParent {
        oid: fixture_oid(1),
        parent: Some(fixture_oid(2)),
    };
    let root_commit = DiffBasis::CommitToParent {
        oid: fixture_oid(1),
        parent: None,
    };
    let branch = DiffBasis::MergeBaseToHead {
        base_ref: ValidatedRefName::parse("refs/remotes/origin/main").unwrap(),
        head: fixture_oid(1),
        merge_base: fixture_oid(2),
    };
    let pull_request = DiffBasis::PullRequest {
        number: 7,
        base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        head: fixture_oid(1),
        merge_base: fixture_oid(2),
    };
    let labels = [
        &DiffBasis::IndexToWorktree,
        &DiffBasis::HeadToIndex,
        &branch,
        &commit,
        &root_commit,
        &pull_request,
    ]
    .map(basis_label);
    assert_eq!(
        labels,
        [
            "Unstaged changes".to_owned(),
            "Staged changes".to_owned(),
            "Branch vs origin/main".to_owned(),
            format!("Commit {}", fixture_oid(1).short()),
            format!("Root commit {}", fixture_oid(1).short()),
            "#7 vs main".to_owned(),
        ]
    );
    let mut distinct = labels.to_vec();
    distinct.sort();
    distinct.dedup();
    assert_eq!(distinct.len(), labels.len(), "two bases share their chrome");

    assert_eq!(basis_choice_label(&DiffBasis::IndexToWorktree), "Unstaged");
    assert_eq!(basis_choice_label(&DiffBasis::HeadToIndex), "Staged");
    assert_eq!(basis_choice_label(&branch), "Branch");
    assert_eq!(basis_choice_label(&commit), "Commit");
    assert_eq!(basis_choice_label(&root_commit), "Commit");
    assert_eq!(basis_choice_label(&pull_request), "Pull request");
}

/// A comparison with no text rows reports what it actually is, including
/// the states #45's loader could not produce. A conflicted path reports as
/// conflicted and has no two-sided model at all.
#[test]
fn a_comparison_without_rows_reports_what_it_is() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    runtime.diff_basis = DiffBasis::IndexToWorktree;
    let text = || DiffSide::Text {
        text: "a\n".into(),
        bytes: 2,
        executable: false,
    };

    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(RenderedDiff::NoText(DiffContent::Unmerged {
            base: text(),
            ours: text(),
            theirs: text(),
            worktree: DiffSide::Absent,
            conflict: None,
        })),
    );
    assert_eq!(runtime.inspector_context().diff_state, Some("Conflicted"));
    assert!(
        runtime.diff_model().is_none(),
        "a conflict has no two-sided model"
    );
    let _ = diff_surface(card, &runtime, None);

    for (new, expected) in [
        (DiffSide::Binary { bytes: 3 }, "Binary"),
        (DiffSide::InvalidUtf8 { bytes: 1 }, "Invalid UTF-8"),
        (DiffSide::Oversize { bytes: 1 << 30 }, "Too large"),
        (DiffSide::NotRegularFile, "Not a regular file"),
        (DiffSide::Submodule { oid: None }, "Submodule"),
        (
            DiffSide::Submodule {
                oid: Some(fixture_oid(3)),
            },
            "Submodule",
        ),
        (
            DiffSide::Unreadable {
                reason: "permission denied".into(),
            },
            "Unreadable",
        ),
        (
            DiffSide::Symlink {
                target: PathBuf::from("elsewhere"),
            },
            "Symlink",
        ),
    ] {
        runtime.set_diff_state(
            DiffBasis::IndexToWorktree,
            DiffState::ready(RenderedDiff::NoText(DiffContent::Comparison {
                old: text(),
                new,
                old_label: "Index".into(),
                new_label: "Working tree".into(),
            })),
        );
        assert_eq!(runtime.inspector_context().diff_state, Some(expected));
        assert!(runtime.diff_model().is_none());
        // The surface renders the fact instead of panicking on a state
        // #45's reduced content type had no variant for.
        let _ = diff_surface(card, &runtime, None);
    }
}

/// A side is named by its branch, and only the conflict on screen can be
/// resolved, while nothing else is changing it.
#[test]
fn a_conflict_offers_each_side_by_name() {
    let card = CardId::new();
    let (mut runtime, shown) = RepositoryRuntime::shown_conflict_fixture(card);
    let labels = element_labels(diff_surface(card, &runtime, None));
    for label in [
        "Keep the version of main (this branch)",
        "Delete the file, as in topic (being merged)",
    ] {
        assert!(labels.iter().any(|said| said == label), "{labels:?}");
    }
    assert_eq!(
        runtime.conflict_resolution(&shown, ConflictSide::Theirs),
        Some(ResolveConflictRequest {
            worktree: "/repo".into(),
            path: RepoPath::parse("notes.txt").unwrap(),
            shown: shown.clone(),
            keep: ConflictSide::Theirs,
        })
    );
    let edited = ShownConflict {
        file: "other".into(),
        ..shown.clone()
    };
    assert_eq!(
        runtime.conflict_resolution(&edited, ConflictSide::Theirs),
        None
    );
    runtime.index_mutation_started();
    assert_eq!(
        runtime.conflict_resolution(&shown, ConflictSide::Theirs),
        None
    );
}

/// A runtime with one selected file that has both working halves and the
/// diff surface showing, which is what every basis fence needs to be
/// observable.
fn diff_runtime(card: CardId) -> (RepositoryRuntime, AsyncIdentity) {
    let mut runtime = RepositoryRuntime::new(RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repo/.git"),
        worktree: PathBuf::from("/repo"),
        reveal: None,
    });
    let path = PathBuf::from("notes.txt");
    let file = RepositoryFile {
        path: path.clone(),
        staged_old_path: None,
        unstaged_old_path: None,
        staged: true,
        unstaged: true,
        status: Some("MM".into()),
        directory: false,
        index_oid: None,
        conflicted: false,
    };
    runtime.generation = 1;
    runtime.files = FileListState::Ready(vec![file.clone()]);
    runtime.selected = Some(file);
    runtime.source_surface = SourceSurface::Diff;
    let identity = AsyncIdentity {
        card,
        worktree: PathBuf::from("/repo"),
        path,
        generation: 1,
    };
    (runtime, identity)
}

/// A ready text diff carrying the labels the staged basis produces.
pub(super) fn staged_text_diff(model: DiffModel) -> RenderedDiff {
    RenderedDiff::Text {
        model: Arc::new(model),
        old_label: "HEAD".into(),
        new_label: "Index".into(),
    }
}

/// `runtime`'s comparison of the worktree, between `old` and `new`.
fn show_sides(
    runtime: &mut RepositoryRuntime,
    old: crate::repository::DiffSide,
    new: crate::repository::DiffSide,
) {
    let rendered = RenderedDiff::from_content(
        crate::repository::DiffContent::Comparison {
            old,
            new,
            old_label: "HEAD".into(),
            new_label: "Index".into(),
        },
        Path::new("notes.txt"),
        crate::settings::SyntaxTheme::Auto,
        Font::MONOSPACE,
        &CancellationToken::new(),
    );
    let basis = runtime.diff_basis.clone();
    runtime.set_diff_state(basis, DiffState::ready(rendered));
}

fn text_side(text: &str, executable: bool) -> crate::repository::DiffSide {
    crate::repository::DiffSide::Text {
        text: text.into(),
        bytes: text.len() as u64,
        executable,
    }
}

fn pull_request_basis() -> DiffBasis {
    DiffBasis::PullRequest {
        number: 1,
        base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        head: fixture_oid(1),
        merge_base: fixture_oid(2),
    }
}

/// An empty file that was added or deleted has no line to say so, in a pull
/// request either.
#[test]
fn an_empty_file_says_whether_it_was_added_or_deleted() {
    use crate::repository::DiffSide;
    let card = CardId::new();
    let (review, _) = crate::pull_request_review::test_support::state();
    for (old, new, title, detail) in [
        (
            DiffSide::Absent,
            text_side("", false),
            "Empty file added",
            "The file is empty in Index.",
        ),
        (
            text_side("", false),
            DiffSide::Absent,
            "Empty file deleted",
            "The file was empty in HEAD.",
        ),
        (
            text_side("", false),
            text_side("", false),
            "No content changes",
            "HEAD and Index hold identical text.",
        ),
    ] {
        let (mut runtime, _) = working_diff_runtime(card, "", "");
        show_sides(&mut runtime, old.clone(), new.clone());
        let labels = element_labels(diff_surface(card, &runtime, None));
        assert!(labels.iter().any(|label| label == title), "{labels:?}");
        assert!(labels.iter().any(|label| label == detail), "{labels:?}");

        runtime.diff_basis = pull_request_basis();
        show_sides(&mut runtime, old, new);
        let labels = element_labels(diff_surface(card, &runtime, Some(&review)));
        assert!(labels.iter().any(|label| label == title), "{labels:?}");
        // It has no lines a discussion could keep there instead.
        runtime.set_discussed_files(DiscussedFiles {
            everywhere: true,
            ..DiscussedFiles::default()
        });
        assert!(!runtime.shows_unchanged_lines(runtime.diff_model().unwrap()));
    }
}

/// Writing about an empty file in a pull request doesn't hide what became of
/// it.
#[test]
fn an_empty_file_under_discussion_still_says_it_was_added() {
    use crate::pull_request_review::{
        Action, discussion_ui::Action as Discuss, test_support as review_support,
    };
    use crate::repository::DiffSide;
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let (mut review, _) = review_support::state();
    drop(review.update(Action::Open(review_support::target(1))));
    let loaded = review_support::loaded(
        vec![review_support::entry("a.rs", ChangeKind::Added)],
        vec![],
    );
    let basis = loaded.range.basis();
    review_support::finish_load(&mut review, loaded);
    let path = RepoPath::parse("a.rs").unwrap();
    drop(review.update(Action::SelectFile(path.clone())));
    drop(runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path,
        old_path: None,
        basis,
    }));
    show_sides(&mut runtime, DiffSide::Absent, text_side("", false));
    let says_added = |review: &crate::pull_request_review::State| {
        element_labels(diff_surface(card, &runtime, Some(review)))
            .iter()
            .any(|label| label == "Empty file added")
    };
    assert!(says_added(&review));
    let begin = review.review_action(Discuss::BeginFile("a.rs".into()));
    drop(review.update(begin));
    assert!(review.has_leading_annotation("a.rs", [0; 2]));
    assert!(says_added(&review));
}

/// A file with the same text under another name says which, and calls only a
/// rename one.
#[test]
fn a_file_with_the_same_text_names_where_it_came_from() {
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "a\n", "a\n");
    let says = |runtime: &RepositoryRuntime, title: &str, detail: &str| {
        let labels = element_labels(diff_surface(card, runtime, None));
        assert!(labels.iter().any(|label| label == title), "{labels:?}");
        assert!(labels.iter().any(|label| label == detail), "{labels:?}");
    };
    let from = |runtime: &mut RepositoryRuntime, old: OldPath| {
        runtime.selected.as_mut().unwrap().unstaged_old_path = Some(old);
    };
    from(&mut runtime, OldPath::Renamed("old.txt".into()));
    says(&runtime, "Renamed", "Same text as old.txt.");
    from(&mut runtime, OldPath::Copied("old.txt".into()));
    says(&runtime, "No content changes", "Same text as old.txt.");

    from(&mut runtime, OldPath::Renamed("old.txt".into()));
    show_sides(
        &mut runtime,
        text_side("a\n", false),
        text_side("a\n", true),
    );
    says(&runtime, "Renamed", "Same text as old.txt. Now executable.");

    // A commit's own list of changes names the source.
    let commit = DiffBasis::CommitToParent {
        oid: fixture_oid(1),
        parent: Some(fixture_oid(2)),
    };
    runtime.diff_basis = commit.clone();
    runtime.committed_selection = Some((commit, Some("older.txt".into())));
    show_sides(
        &mut runtime,
        text_side("a\n", false),
        text_side("a\n", false),
    );
    says(&runtime, "Renamed", "Same text as older.txt.");
}

/// Changed lines don't hide that a file can now be run, in a pull request
/// either.
#[test]
fn a_change_of_mode_is_noted_beside_changed_lines() {
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "a\n", "b\n");
    assert_eq!(super::view::mode_note(&runtime), None);
    for basis in [DiffBasis::IndexToWorktree, pull_request_basis()] {
        runtime.diff_basis = basis;
        show_sides(
            &mut runtime,
            text_side("a\n", false),
            text_side("b\n", true),
        );
        assert!(!runtime.diff_model().unwrap().is_empty());
        assert_eq!(super::view::mode_note(&runtime), Some("Now executable"));
        show_sides(
            &mut runtime,
            text_side("a\n", true),
            text_side("b\n", false),
        );
        assert_eq!(
            super::view::mode_note(&runtime),
            Some("No longer executable")
        );
    }
}

/// A side without text is told together with what the other side is, so that
/// an added file doesn't read like a changed one.
#[test]
fn a_comparison_without_text_says_what_both_sides_are() {
    use crate::repository::{DiffContent, DiffSide};
    let detail = |old, new| {
        super::no_text_summary(&DiffContent::Comparison {
            old,
            new,
            old_label: "HEAD".into(),
            new_label: "Index".into(),
        })
        .1
    };
    let binary = DiffSide::Binary { bytes: 9 };
    assert_eq!(
        detail(DiffSide::Absent, binary.clone()),
        "HEAD: not present\nIndex: binary, 9 bytes"
    );
    assert_eq!(
        detail(binary, DiffSide::Absent),
        "HEAD: binary, 9 bytes\nIndex: not present"
    );
    assert_eq!(
        detail(
            text_side("text\n", false),
            DiffSide::Symlink {
                target: "elsewhere".into()
            }
        ),
        "HEAD: 5 bytes of text\nIndex: a symlink to elsewhere"
    );
}

fn model_with(additions: u32) -> DiffModel {
    DiffModel {
        line_counts: [0; 2],
        before: Arc::from(""),
        after: Arc::from(""),
        rows_digest: 0,
        hunks: Vec::new(),
        absent: [false; 2],
        executable: [false; 2],
        ignored_whitespace: None,
        inline_rows: Vec::new(),
        split_rows: Vec::new(),
        inline_change_starts: Vec::new(),
        split_change_starts: Vec::new(),
        unchanged: Default::default(),
        additions,
        deletions: 0,
        max_line_width: [0; 2],
        syntax: DiffSyntax::default(),
    }
}

/// Every node in the widget tree an element actually builds.
fn widget_nodes(element: &Element<'_, RepositoryAction>) -> usize {
    fn count(tree: &iced::advanced::widget::Tree) -> usize {
        1 + tree.children.iter().map(count).sum::<usize>()
    }
    count(&iced::advanced::widget::Tree::new(element))
}

pub(super) fn fixture_oid(seed: u8) -> Oid {
    Oid::parse_object(format!("{}{seed:02x}", "ab".repeat(19))).expect("a valid object id")
}

fn head_oid(root: &Path) -> Oid {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .unwrap();
    assert!(output.status.success(), "git rev-parse HEAD failed");
    Oid::parse_object(String::from_utf8(output.stdout).unwrap().trim()).unwrap()
}

/// An unborn branch has no `HEAD` for a merge base to be taken against —
/// even when the remote's own `HEAD` names a base ref perfectly well, which
/// is what makes this different from the commit basis's own empty case.
#[test]
fn an_unborn_branch_reports_no_commit_for_the_branch_basis_too() {
    let origin = tempdir().unwrap();
    git_fixture(origin.path());
    std::fs::write(origin.path().join("seed.txt"), "seed\n").unwrap();
    run_git(origin.path(), ["add", "seed.txt"]);
    run_git(origin.path(), ["commit", "-qm", "seed"]);

    let fetched = tempdir().unwrap();
    git_fixture(fetched.path());
    run_git(
        fetched.path(),
        [
            "remote",
            "add",
            "origin",
            origin.path().to_str().expect("a UTF-8 fixture path"),
        ],
    );
    run_git(fetched.path(), ["fetch", "-q", "origin"]);
    run_git(fetched.path(), ["remote", "set-head", "origin", "-a"]);

    // The base ref resolves: this repository really does know what the
    // remote's default branch is.
    let snapshot = RepositoryService::system("git")
        .snapshot(fetched.path(), &CancellationToken::new())
        .expect("snapshot");
    assert!(snapshot.default_branch_base().is_some());
    // Nothing has been committed here, so there is no HEAD to compare that
    // base with, and both committed choices must say so rather than
    // installing a comparison that dies in Git.
    assert_eq!(
        resolve_basis(fetched.path(), CommittedChoice::Branch),
        Ok(ResolvedBasis::NoCommit)
    );
    assert_eq!(
        resolve_basis(fetched.path(), CommittedChoice::LastCommit),
        Ok(ResolvedBasis::NoCommit)
    );
}

/// Git reports a symlink as the link itself. The buffer behind that link
/// is the target's text, and that text is what a comparison has to read
/// — including the index side a gutter tint is measured from.
#[test]
fn a_symlink_comparison_reads_the_target_text() {
    use std::os::unix::fs::symlink;
    let root = tempdir().unwrap();
    git_fixture(root.path());
    std::fs::write(root.path().join("CLAUDE.md"), "old\n").unwrap();
    symlink("CLAUDE.md", root.path().join("AGENTS.md")).unwrap();
    run_git(root.path(), ["add", "CLAUDE.md", "AGENTS.md"]);
    run_git(root.path(), ["commit", "-qm", "add both"]);
    std::fs::write(root.path().join("CLAUDE.md"), "new\n").unwrap();
    let token = CancellationToken::new();
    let link = crate::diff_view::load_repository_diff(
        root.path(),
        Path::new("AGENTS.md"),
        &DiffBasis::IndexToWorktree,
        None,
        crate::settings::SyntaxTheme::Auto,
        Font::MONOSPACE,
        &token,
    );
    assert!(
        matches!(link, RenderedDiff::NoText(_)),
        "the link row is not a text diff: {link:?}"
    );
    let target = crate::diff_view::load_repository_diff(
        root.path(),
        Path::new("CLAUDE.md"),
        &DiffBasis::IndexToWorktree,
        None,
        crate::settings::SyntaxTheme::Auto,
        Font::MONOSPACE,
        &token,
    );
    let RenderedDiff::Text { model, .. } = target else {
        panic!("the target is a text diff: {target:?}");
    };
    assert_eq!(
        model.before.as_ref(),
        "old\n",
        "the baseline is the target's index content"
    );
    assert!(model.additions >= 1);
}

/// An empty repository on a named initial branch, because the branch tests
/// name `main` and Git's default depends on the host's configuration.
fn git_fixture(root: &Path) {
    run_git(root, ["init", "-q", "-b", "main"]);
    run_git(root, ["config", "user.name", "Fixture"]);
    run_git(root, ["config", "user.email", "fixture@example.invalid"]);
}

fn run_git<const N: usize>(root: &Path, args: [&str; N]) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success());
}

/// A buffer whose tokens are exactly the ones the smoke run found
/// indistinguishable: a comment, a keyword, a string, and a macro call.
const HIGHLIGHTABLE: &str =
    "// what main does\nfn main() {\n    let hello = \"world\";\n    println!(\"{hello}\");\n}\n";

#[test]
fn nested_horizontal_diff_preserves_virtual_offsets_for_descendants() {
    use crate::workspace_widget::forwarding_test::{Traverse, leaf, renderer};
    use cosmic::iced::{Point, Size, Vector};

    let mut renderer = renderer();
    // The canvas cancels horizontal scrolling while a row applies it to
    // its text. Neither real translation may consume the enclosing
    // scrollable's virtual offset before a descendant opens an overlay
    // or participates in an operation.
    for offset in [
        Vector::ZERO,
        Vector::new(4.0, -20.0),
        Vector::new(-9.0, 35.0),
    ] {
        let (content, visits) = leaf::<RepositoryAction>(Size::new(500.0, 60.0), vec![]);
        let row = Element::new(DiffHorizontalContent {
            content,
            width: Length::Fixed(300.0),
            content_width: 500.0,
            offset: 80.0,
            accessible_text: None,
            viewport: None,
        });
        let mut canvas = Element::new(DiffHorizontalContent {
            content: row,
            width: Length::Fixed(100.0),
            content_width: 300.0,
            offset: -80.0,
            accessible_text: None,
            viewport: None,
        });
        let mut tree = Tree::new(&canvas);
        let node = canvas
            .as_widget_mut()
            .layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(100.0, 60.0)),
            )
            .move_to(Point::new(30.0, 40.0));
        let layout = Layout::new(&node).with_virtual_offset(offset);
        canvas
            .as_widget_mut()
            .operate(&mut tree, layout, &renderer, &mut Traverse);
        assert!(
            canvas
                .as_widget_mut()
                .overlay(&mut tree, layout, &renderer, &layout.bounds(), Vector::ZERO)
                .is_none()
        );
        let mut messages = Vec::new();
        canvas.as_widget_mut().update(
            &mut tree,
            &iced::Event::Mouse(iced::mouse::Event::CursorMoved {
                position: Point::new(50.0, 50.0),
            }),
            layout,
            iced::mouse::Cursor::Unavailable,
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &layout.bounds(),
        );
        canvas.as_widget().mouse_interaction(
            &tree,
            layout,
            iced::mouse::Cursor::Unavailable,
            &layout.bounds(),
            &renderer,
        );
        canvas.as_widget().draw(
            &tree,
            &mut renderer,
            &cosmic::Theme::default(),
            &renderer::Style::default(),
            layout,
            iced::mouse::Cursor::Unavailable,
            &layout.bounds(),
        );
        for kind in ["operate", "overlay", "update", "mouse_interaction", "draw"] {
            assert_eq!(visits.offsets(kind), vec![offset], "{kind}");
        }
    }
}

#[test]
fn horizontal_diff_forwards_translated_and_clipped_drop_targets() {
    use crate::workspace_widget::forwarding_test::{leaf, renderer};
    use cosmic::iced::{
        Point, Rectangle, Size, Vector, advanced::clipboard::DndDestinationRectangles,
    };
    let renderer = renderer();
    let (content, visits) = leaf::<RepositoryAction>(
        Size::new(300.0, 60.0),
        vec![
            (1, Rectangle::new(Point::ORIGIN, Size::new(50.0, 60.0))),
            (
                2,
                Rectangle::new(Point::new(60.0, 0.0), Size::new(80.0, 60.0)),
            ),
            (
                3,
                Rectangle::new(Point::new(150.0, 0.0), Size::new(80.0, 60.0)),
            ),
        ],
    );
    let mut widget = Element::new(DiffHorizontalContent {
        content,
        width: Length::Fixed(100.0),
        content_width: 300.0,
        offset: 80.0,
        accessible_text: None,
        viewport: None,
    });
    let mut tree = Tree::new(&widget);
    let node = widget
        .as_widget_mut()
        .layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(100.0, 60.0)),
        )
        .move_to(Point::new(30.0, 40.0));
    let offset = Vector::new(4.0, -20.0);
    let mut destinations = DndDestinationRectangles::new();
    widget.as_widget().drag_destinations(
        &tree,
        Layout::new(&node).with_virtual_offset(offset),
        &renderer,
        &mut destinations,
    );
    let actual: Vec<_> = destinations
        .into_native_rectangles()
        .into_iter()
        .map(|destination| {
            (
                destination.id,
                destination.rectangle.x,
                destination.rectangle.y,
                destination.rectangle.width,
                destination.rectangle.height,
            )
        })
        .collect();
    assert_eq!(
        actual,
        vec![(3, 100.0, 40.0, 30.0, 60.0), (2, 30.0, 40.0, 60.0, 60.0)]
    );
    assert_eq!(visits.offsets("drag"), vec![offset]);
}

/// A headless `cosmic::Renderer`. With no graphics device it falls back to
/// `tiny-skia`, which needs neither a device nor a surface and which can
/// hand back the pixels it drew.
///
/// One per render: the renderer accumulates the layers it is drawn into.
fn headless_renderer() -> cosmic::Renderer {
    use cosmic::iced::Pixels;
    use cosmic::iced::advanced::renderer::Headless;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("executor")
        .block_on(cosmic::Renderer::new(
            Font::MONOSPACE,
            Pixels(14.0),
            Some("tiny-skia"),
        ))
        .expect("a headless renderer")
}

#[test]
fn markdown_and_plain_text_buffers_wrap_as_prose() {
    for (path, markdown, prose) in [
        ("notes.md", true, true),
        ("README", true, true),
        ("notes.txt", false, true),
        ("NOTES.TEXT", false, true),
        ("src/main.rs", false, false),
        ("CMakeLists.txt", false, false),
        ("Dockerfile.txt", false, false),
        ("Makefile", false, false),
    ] {
        let document = EditorDocument::unlinked(
            PathBuf::from(path),
            String::new(),
            blake3::hash(b""),
            markdown,
        );
        assert_eq!(document.is_prose(), prose, "{path}");
    }
}

/// Opens `name` holding one long line and a second, edits it, and for each
/// wrap setting asserts on which logical line a click below the first visual
/// row lands: 1 unwrapped, 0 wrapped. Each step reflows the mounted editor.
fn assert_wrap_reflows(name: &str, steps: &[(crate::settings::EditorWrap, u32)]) {
    let card = CardId::new();
    let text = format!("{}\nsecond line", "x".repeat(256));
    let (mut runtime, identity) = RepositoryRuntime::selection_fixture(card, name);
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity: identity.clone(),
        result: Ok(LoadedFile {
            source: identity.path.clone(),
            content: FileContent::Editable {
                content_hash: blake3::hash(text.as_bytes()),
                text,
                markdown: name.ends_with(".md"),
            },
        }),
    }));
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    }));
    let edited = match &runtime.document {
        DocumentState::Editable(document) => document.content.text(),
        _ => panic!("fixture must be editable"),
    };
    let renderer = headless_renderer();
    let mut tree = Tree::new(editor_surface(card, &runtime, TabFocus::default()).as_widget());

    for &(wrap, expected_line) in steps {
        let cursor = runtime.cursor_position();
        drop(runtime.set_wrap(wrap));
        assert_eq!(runtime.cursor_position(), cursor);
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Move(text_editor::Motion::DocumentStart),
        }));
        {
            let mut element = editor_surface(card, &runtime, TabFocus::default());
            tree.diff(element.as_widget_mut());
            element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(260.0, 200.0)),
            );
        }
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Click(iced::Point::new(20.0, 40.0)),
        }));
        assert_eq!(
            runtime.cursor_position().unwrap().line,
            expected_line,
            "{name} with {wrap:?}"
        );
        let DocumentState::Editable(document) = &runtime.document else {
            panic!("changing presentation must keep the document open");
        };
        assert_eq!(document.content.text(), edited);
        assert!(document.dirty);
    }
}

#[test]
fn wrapping_reflows_an_open_dirty_buffer_without_changing_its_text() {
    use crate::settings::EditorWrap;
    let lines = |lines| EditorWrap {
        lines,
        prose: false,
    };
    assert_wrap_reflows(
        "notes.txt",
        &[(lines(false), 1), (lines(true), 0), (lines(false), 1)],
    );
}

#[test]
fn prose_wrapping_reflows_markdown_and_text_but_not_code() {
    use crate::settings::EditorWrap;
    let prose = |prose| EditorWrap {
        lines: false,
        prose,
    };
    for name in ["notes.md", "notes.txt"] {
        assert_wrap_reflows(
            name,
            &[(prose(true), 0), (prose(false), 1), (prose(true), 0)],
        );
    }
    for name in ["src/main.rs", "CMakeLists.txt"] {
        assert_wrap_reflows(name, &[(prose(true), 1)]);
    }
}

/// The RGBA pixels the card's own `view` rasterises, at `size` logical
/// pixels on the dark COSMIC palette.
fn rendered_card(card: CardId, runtime: &RepositoryRuntime, size: (u32, u32)) -> Vec<u8> {
    use cosmic::iced::advanced::renderer::{Headless, Style};
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    use cosmic::iced::{Color, Rectangle, Size};

    let (width, height) = size;
    let mut renderer = headless_renderer();
    let mut element = view(card, runtime);
    let mut tree = Tree::new(element.as_widget());
    let viewport = Rectangle::with_size(Size::new(width as f32, height as f32));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    element.as_widget().draw(
        &tree,
        &mut renderer,
        &cosmic::Theme::dark(),
        &Style::default(),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &viewport,
    );
    renderer.screenshot(Size::new(width, height), 1.0, Color::BLACK)
}

#[test]
fn opening_an_image_reconciles_the_mounted_file_list_and_renders_pixels() {
    use cosmic::iced::advanced::renderer::{Headless, Style};
    use cosmic::iced::{Color, Rectangle, Size};
    let card = CardId::new();
    let mut runtime = RepositoryRuntime::new(RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: "/repo/.git".into(),
        worktree: "/repo".into(),
        reveal: None,
    });
    let file = RepositoryFile {
        path: "picture.png".into(),
        staged_old_path: None,
        unstaged_old_path: None,
        staged: false,
        unstaged: true,
        status: Some("??".into()),
        directory: false,
        index_oid: None,
        conflicted: false,
    };
    runtime.files = FileListState::Ready(vec![file.clone()]);
    let mut tree = Tree::new(view(card, &runtime).as_widget());
    let mut renderer = headless_renderer();
    let viewport = Rectangle::with_size(Size::new(320.0, 240.0));
    let _ = runtime.update(RepositoryAction::OpenFile {
        card,
        path: file.path,
    });
    {
        let mut element = view(card, &runtime);
        tree.diff(element.as_widget_mut());
        element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
    }
    let _ = runtime.update(RepositoryAction::FileLoaded {
        identity: AsyncIdentity {
            card,
            worktree: runtime.descriptor.worktree.clone(),
            path: "picture.png".into(),
            generation: runtime.generation,
        },
        result: Ok(LoadedFile {
            source: "picture.png".into(),
            content: FileContent::Image {
                width: 1,
                height: 1,
                file_bytes: 0,
                has_transparency: false,
                tiles: vec![crate::editor::ImageTile {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                    rgba: vec![200, 20, 40, 255].into(),
                }],
            },
        }),
    });
    let mut element = view(card, &runtime);
    tree.diff(element.as_widget_mut());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    element.as_widget().draw(
        &tree,
        &mut renderer,
        &cosmic::Theme::dark(),
        &Style::default(),
        Layout::new(&node),
        iced::mouse::Cursor::Unavailable,
        &viewport,
    );
    let pixels = renderer.screenshot(Size::new(320, 240), 1.0, Color::BLACK);
    let center = (120 * 320 + 160) * 4;
    assert_eq!(&pixels[center..center + 4], &[200, 20, 40, 255]);
}

/// The colour families a render puts on screen, as (brightest channel,
/// dimmest channel) pairs.
///
/// Counting *distinct colours* would count anti-aliasing: a single
/// coloured glyph fades into the background over a dozen shades. Which
/// channel leads is what survives that fade, so this counts token colours
/// rather than blend steps. Achromatic pixels — the background, the
/// chrome's greys, and unhighlighted text — are excluded outright, and a
/// family needs a real population to count so a stray fringe pixel cannot
/// invent one.
fn colour_families(pixels: &[u8]) -> BTreeSet<(usize, usize)> {
    const MIN_CHROMA: u8 = 32;
    const MIN_PIXELS: usize = 16;

    let mut counts: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    for pixel in pixels.chunks_exact(4) {
        let rgb = [pixel[0], pixel[1], pixel[2]];
        let high = rgb.iter().copied().max().expect("three channels");
        let low = rgb.iter().copied().min().expect("three channels");
        if high - low < MIN_CHROMA {
            continue;
        }
        let brightest = rgb
            .iter()
            .enumerate()
            .max_by_key(|&(_, v)| v)
            .expect("max")
            .0;
        let dimmest = rgb
            .iter()
            .enumerate()
            .min_by_key(|&(_, v)| v)
            .expect("min")
            .0;
        *counts.entry((brightest, dimmest)).or_default() += 1;
    }
    counts
        .into_iter()
        .filter(|&(_, count)| count >= MIN_PIXELS)
        .map(|(family, _)| family)
        .collect()
}

/// With nothing selected the card reports its file-listing state instead
/// of a second browser. Each state renders its own surface, so a stuck
/// or failed list cannot hide behind "no file selected" — and the
/// failure surface keeps the retry that re-arms the load.
#[test]
fn empty_selection_reports_file_listing_state() {
    let card = CardId::new();
    let view = RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repo/.git"),
        worktree: PathBuf::from("/repo"),
        reveal: None,
    };
    let render = |files: FileListState| {
        let mut runtime = RepositoryRuntime::new(view.clone());
        runtime.files = files;
        rendered_card(card, &runtime, (520, 200))
    };
    let loading = render(FileListState::Loading);
    let failed = render(FileListState::Failed("status failed".into()));
    let ready = render(FileListState::Ready(Vec::new()));
    for (name, frame) in [
        ("loading", &loading),
        ("failed", &failed),
        ("ready", &ready),
    ] {
        assert!(
            frame.iter().any(|&channel| channel != 0),
            "{name} rendered nothing at all, so the comparisons below would pass vacuously"
        );
    }
    assert_ne!(loading, failed, "a failed list renders as loading");
    assert_ne!(failed, ready, "a failed list renders as no selection");
    assert_ne!(loading, ready, "a loading list renders as no selection");

    let mut runtime = RepositoryRuntime::new(view);
    runtime.files = FileListState::Failed("status failed".into());
    drop(runtime.update(RepositoryAction::RefreshFiles { card }));
    assert!(
        matches!(runtime.files, FileListState::Loading),
        "the failure surface's retry must re-arm the file load"
    );
}

/// GitHub issue #1 asks for editable *syntax-highlighted* buffers, and the
/// editor that first landed drew every token in one colour. This renders
/// the same bytes twice, changing nothing but the name they were opened
/// under, and reads the pixels back.
#[test]
fn the_editable_buffer_is_highlighted_by_the_grammar_its_name_names() {
    let card = CardId::new();
    let render = |name: &str| {
        let (runtime, _) = RepositoryRuntime::open_fixture(card, name, HIGHLIGHTABLE);
        rendered_card(card, &runtime, (520, 200))
    };
    // `.txt` is plain text to every grammar set, so this is the same card
    // with the highlighting switched off by the only input that chooses it.
    let rust = render("main.rs");
    let plain = render("main.txt");

    assert_eq!(rust.len(), plain.len(), "both renders are one size");
    assert!(
        rust.iter().any(|&channel| channel != 0),
        "the harness drew nothing at all, so every comparison below would pass vacuously"
    );

    // Not a comparison of the two frames byte for byte: the header prints
    // the file name, so they differ on a row that has nothing to do with
    // highlighting, and such a check would pass with the highlighter
    // deleted. Colour is what separates them. Every one of this card's own
    // greys and its single chromatic accent is drawn identically in both,
    // so a colour family the Rust render has and the plain-text one lacks
    // can only have come from a grammar.
    let highlighted = colour_families(&rust);
    let unhighlighted = colour_families(&plain);
    assert!(
        unhighlighted.is_subset(&highlighted),
        "the plain render has a colour the highlighted one lacks, so these two renders differ \
             in more than the grammar and the comparison below proves nothing: {unhighlighted:?} \
             against {highlighted:?}"
    );
    assert!(
        highlighted.len() >= unhighlighted.len() + 2,
        "a keyword, a string and a comment must not all read the same: the highlighted render \
             put {} colour families on screen against the plain render's {} — {highlighted:?} \
             against {unhighlighted:?}",
        highlighted.len(),
        unhighlighted.len()
    );
}

/// Both inputs the highlighter takes, checked where they are decided.
#[test]
fn the_grammar_follows_the_file_name_and_the_scheme_follows_the_palette() {
    use cosmic::iced::{advanced::text::Highlighter as _, highlighter};

    /// Whether a token resolves to a grammar that actually colours
    /// `line`, rather than to the plain-text fallback that colours nothing.
    fn colours(token: &str, line: &str) -> bool {
        let settings = highlighter::Settings {
            theme: highlighter::Theme::Base16Ocean,
            token: token.to_owned(),
        };
        highlighter::Highlighter::new(&settings)
            .highlight_line(line)
            .any(|(_, highlight): (_, highlighter::Highlight)| highlight.color().is_some())
    }

    for (path, line) in [
        ("src/main.rs", "fn main() {}"),
        ("README.MD", "# heading"),
        ("Makefile", "all: build"),
        ("deploy/Dockerfile", "FROM scratch"),
        ("deploy/Dockerfile.dev", "FROM scratch"),
        ("src/kernel.cu", "__global__ void kernel() { return; }"),
    ] {
        let settings = crate::diff_view::highlighter_settings(
            Path::new(path),
            crate::settings::SyntaxTheme::Auto,
            true,
        );
        assert!(
            colours(&settings.token, line),
            "{path} must resolve to a grammar rather than render as flat plain text"
        );
    }

    assert!(
        !colours("no-such-grammar", "fn main() {}"),
        "an unrecognised token must fall back to plain text rather than colour arbitrarily; \
             without that the check above cannot tell a grammar from the fallback"
    );

    // A scheme picks its foregrounds for a background of its own kind, so
    // reading a dark one off a light surface is what makes highlighted
    // text illegible.
    let dark = |app_is_dark: bool| {
        let code = crate::diff_view::highlighter_settings(
            Path::new("main.rs"),
            crate::settings::SyntaxTheme::Auto,
            app_is_dark,
        );
        let ground = crate::syntax_theme::syntect_theme(code.theme, code.dark)
            .settings
            .background
            .unwrap();
        u16::from(ground.r) + u16::from(ground.g) + u16::from(ground.b) < 3 * 128
    };
    assert!(
        dark(true),
        "a dark application must highlight with a dark scheme"
    );
    assert!(
        !dark(false),
        "a light application must highlight with a light scheme"
    );
}

/// Moving the caret is not enough to *show* a jump: an unfocused
/// `text_editor` draws no caret at all, which is what made
/// jump-to-location look like it did nothing. The affordance the
/// application chains after a caret move has to name a target that the
/// view really carries, on the frame after the one that asked for it.
#[test]
fn the_editable_buffer_offers_a_stable_focus_target_the_view_really_carries() {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::widget::Operation as _;
    use cosmic::iced::advanced::widget::operation::{self, Outcome};
    use cosmic::iced::advanced::{Layout, layout, widget::Tree};

    let card = CardId::new();
    let expected = editor_focus_id(card).to_string();
    assert_eq!(
        editor_focus_id(card).to_string(),
        expected,
        "the id must be derived from the card rather than minted: a focus operation is \
             delivered on a later frame than the one that asked for it, and an id that changed in \
             between would address nothing"
    );
    assert_ne!(
        editor_focus_id(CardId::new()).to_string(),
        expected,
        "two repository cards must not contend for one focus target"
    );

    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "main.rs", HIGHLIGHTABLE);
    assert_eq!(
        runtime.editor_focus_target(card).map(|id| id.to_string()),
        Some(expected.clone()),
        "an open editable buffer is exactly the surface a jump lands in"
    );

    // The id is only worth having if the widget tree answers to it, so ask
    // the real `view` to focus it and then ask it back what is focused.
    let landed = {
        let renderer = headless_renderer();
        let mut element = view(card, &runtime);
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(520.0, 200.0)),
        );
        let mut focus = operation::focusable::focus::<()>(editor_focus_id(card));
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut focus);
        // `Widget::operate` only takes an `Operation<()>`; `black_box` is
        // how iced runs an operation that reports an outcome through one.
        let mut focused = operation::focusable::find_focused();
        let mut probe = operation::black_box::<_, ()>(&mut focused);
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut probe);
        drop(probe);
        match focused.finish() {
            Outcome::Some(id) => Some(id.to_string()),
            Outcome::None | Outcome::Chain(_) => None,
        }
    };
    assert_eq!(
        landed,
        Some(expected.clone()),
        "the focus operation reached no focusable widget under that id: the editor the view \
             builds does not carry it"
    );

    // A surface that builds no editor has nothing to focus, and a focus
    // operation aimed at it would be delivered to no widget at all.
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.markdown = true;
    }
    runtime.markdown_mode = MarkdownMode::Preview;
    assert!(
        runtime.editor_focus_target(card).is_none(),
        "a Markdown preview renders the buffer, it does not edit it"
    );

    runtime.markdown_mode = MarkdownMode::Edit;
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
    assert!(
        runtime.editor_focus_target(card).is_none(),
        "the diff surface replaces the editor rather than sitting beside it"
    );

    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    assert!(
        runtime.editor_focus_target(card).is_none(),
        "the file list has no buffer for a caret to be in"
    );
}

#[test]
fn directory_editor_accepts_unlisted_nested_files_but_not_escaping_paths() {
    let root = tempfile::tempdir().unwrap();
    let card = CardId::new();
    let mut runtime = RepositoryRuntime::new_directory(RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: root.path().to_path_buf(),
        worktree: root.path().to_path_buf(),
        reveal: None,
    });
    let nested = Path::new("nested/child.txt");
    assert!(runtime.can_open_file(nested));
    assert!(!runtime.can_open_file(Path::new("../outside.txt")));
    assert!(!runtime.can_open_file(Path::new("/outside.txt")));
    drop(runtime.update(RepositoryAction::OpenFile {
        card,
        path: nested.to_path_buf(),
    }));
    assert_eq!(runtime.selected_path(), Some(nested));
}

#[test]
fn repository_browser_opens_ignored_files_without_a_git_listing_entry() {
    let root = tempfile::tempdir().unwrap();
    let card = CardId::new();
    let mut runtime = RepositoryRuntime::file_list_fixture(
        RepositoryView {
            selected_file: None,
            project: ProjectId::new(),
            repository: root.path().to_path_buf(),
            worktree: root.path().to_path_buf(),
            reveal: None,
        },
        &["tracked.rs"],
    );
    let path = RepoPath::parse("generated/nested/output.txt").unwrap();
    assert!(!runtime.can_open_file(path.as_path()));
    drop(runtime.update(RepositoryAction::OpenFileFromBrowser {
        card,
        path: path.clone(),
    }));
    assert_eq!(runtime.selected_path(), Some(path.as_path()));
    assert!(matches!(runtime.document, DocumentState::Loading { .. }));
    assert!(
        !runtime.selected.as_ref().unwrap().changed(),
        "ignored files are not working changes"
    );
    assert_eq!(runtime.source_surface, SourceSurface::Editor);
}

#[test]
fn ignored_folder_errors_preserve_other_entries_and_wait_for_explicit_retry() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("good")).unwrap();
    std::fs::write(root.path().join("good/output.txt"), "generated").unwrap();
    // A folder can be replaced while its expansion is still mounted.
    std::fs::write(root.path().join("bad"), "replaced directory").unwrap();
    let bad = RepoPath::parse("bad").unwrap();
    let good = RepoPath::parse("good").unwrap();
    let expanded = vec![bad.clone(), good.clone()];
    let fresh_listing = || crate::repository::WorkingFiles {
        ignored_directories: expanded.clone(),
        ..Default::default()
    };
    let mut files = fresh_listing();
    expand_ignored_directories(
        root.path(),
        &mut files,
        &expanded,
        &BTreeMap::new(),
        &CancellationToken::default(),
    )
    .unwrap();
    assert!(files.ignored_directory_errors.contains_key(&bad));
    assert!(
        files
            .ignored
            .contains(&RepoPath::parse("good/output.txt").unwrap())
    );
    let failures = files.ignored_directory_errors.clone();

    std::fs::remove_file(root.path().join("bad")).unwrap();
    std::fs::create_dir(root.path().join("bad")).unwrap();
    std::fs::write(root.path().join("bad/recovered.txt"), "recovered").unwrap();
    let mut files = fresh_listing();
    expand_ignored_directories(
        root.path(),
        &mut files,
        &expanded,
        &failures,
        &CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(files.ignored_directory_errors, failures);
    assert!(
        !files
            .ignored
            .contains(&RepoPath::parse("bad/recovered.txt").unwrap()),
        "background refreshes must not retry failed folders"
    );

    let mut files = fresh_listing();
    expand_ignored_directories(
        root.path(),
        &mut files,
        &expanded,
        &BTreeMap::new(),
        &CancellationToken::default(),
    )
    .unwrap();
    assert!(files.ignored_directory_errors.is_empty());
    assert!(
        files
            .ignored
            .contains(&RepoPath::parse("bad/recovered.txt").unwrap()),
        "clearing the failure explicitly must retry the listing"
    );
}

#[test]
fn directory_listings_are_one_level_until_a_folder_is_opened() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("nested/deeper")).unwrap();
    std::fs::write(root.path().join("top.txt"), "a").unwrap();
    std::fs::write(root.path().join("nested/child.txt"), "b").unwrap();
    std::fs::write(root.path().join("nested/deeper/leaf.txt"), "c").unwrap();
    let listed = load_directory_files(root.path()).unwrap();
    let names: Vec<_> = listed
        .iter()
        .map(|file| (file.path.to_string_lossy().into_owned(), file.directory))
        .collect();
    assert_eq!(
        names,
        vec![("nested".into(), true), ("top.txt".into(), false)],
        "the first paint must not walk Documents-sized trees"
    );

    let nested = load_directory_listing(root.path(), Path::new("nested")).unwrap();
    let nested_names: Vec<_> = nested
        .iter()
        .map(|file| file.path.to_string_lossy().into_owned())
        .collect();
    assert_eq!(nested_names, vec!["nested/child.txt", "nested/deeper"]);
}

#[test]
fn a_folder_that_is_a_symlink_lists_the_folder_it_names() {
    // `~/.gemini` opened as a folder, where it links into a dotfiles checkout.
    let fixture = tempfile::tempdir().unwrap();
    let physical = fixture.path().join("dotfiles/gemini");
    std::fs::create_dir_all(physical.join("brain")).unwrap();
    std::fs::write(physical.join("GEMINI.md"), "a").unwrap();
    std::fs::write(physical.join("brain/notes.md"), "b").unwrap();
    let linked = fixture.path().join(".gemini");
    std::os::unix::fs::symlink(&physical, &linked).unwrap();
    let names: Vec<_> = load_directory_files(&linked)
        .unwrap()
        .iter()
        .map(|file| (file.path.to_string_lossy().into_owned(), file.directory))
        .collect();
    assert_eq!(
        names,
        vec![("GEMINI.md".into(), false), ("brain".into(), true)]
    );
    let nested: Vec<_> = load_directory_listing(&linked, Path::new("brain"))
        .unwrap()
        .iter()
        .map(|file| file.path.to_string_lossy().into_owned())
        .collect();
    assert_eq!(nested, vec!["brain/notes.md"]);
}

#[test]
fn directory_search_is_on_demand_and_capped_to_visible_rows() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("nested/deeper")).unwrap();
    std::fs::write(root.path().join("top.txt"), "a").unwrap();
    std::fs::write(root.path().join("nested/note.md"), "b").unwrap();
    std::fs::write(root.path().join("nested/deeper/note.txt"), "c").unwrap();
    std::fs::write(root.path().join("other.rs"), "d").unwrap();
    let found = search_directory_files(root.path(), "note", &CancellationToken::new()).unwrap();
    let names: Vec<_> = found
        .files
        .iter()
        .map(|file| file.path.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        vec!["nested/deeper/note.txt", "nested/note.md"],
        "search must find nested files without listing the whole tree first"
    );
    assert_eq!(
        (found.hidden, found.coverage),
        (0, SearchCoverage::default())
    );
    let none = search_directory_files(root.path(), "missing", &CancellationToken::new()).unwrap();
    assert_eq!(none, FileMatches::default());
    assert!(
        search_directory_files(&root.path().join("gone"), "note", &CancellationToken::new())
            .is_err()
    );
}

#[test]
fn plain_folder_walk_and_search_honor_gitignore_ignore_and_global_excludes() {
    let root = tempfile::tempdir().unwrap();
    // Plain folder (no .git directory): .gitignore, .ignore and global excludes
    // still prune ignored trees and files, while hidden files stay visible like
    // the folder tree.
    std::fs::create_dir_all(root.path().join("node_modules/pkg")).unwrap();
    std::fs::create_dir_all(root.path().join("src")).unwrap();
    std::fs::create_dir_all(root.path().join("sub")).unwrap();
    std::fs::create_dir_all(root.path().join(".agents")).unwrap();
    std::fs::write(root.path().join(".gitignore"), "node_modules/\n*.log\n").unwrap();
    std::fs::write(root.path().join(".ignore"), "!important.log\n*.tmp\n").unwrap();
    std::fs::write(root.path().join("sub/.gitignore"), "local-skip.txt\n").unwrap();
    std::fs::write(root.path().join("node_modules/pkg/note.js"), "ignored").unwrap();
    std::fs::write(root.path().join("debug.log"), "ignored").unwrap();
    std::fs::write(root.path().join("important.log"), "kept by .ignore").unwrap();
    std::fs::write(root.path().join("scratch.tmp"), "ignored by .ignore").unwrap();
    std::fs::write(root.path().join("global.swp"), "ignored by global").unwrap();
    std::fs::write(root.path().join("src/note.md"), "kept").unwrap();
    std::fs::write(root.path().join("sub/local-skip.txt"), "ignored").unwrap();
    std::fs::write(root.path().join("sub/keep.txt"), "kept").unwrap();
    std::fs::write(root.path().join(".agents/note.md"), "hidden kept").unwrap();

    let mut global_builder = ignore::gitignore::GitignoreBuilder::new("");
    global_builder.add_line(None, "*.swp").unwrap();
    let global = global_builder.build().unwrap();

    let walked = walk_directory_files_with_global(
        root.path(),
        &CancellationToken::new(),
        &global,
        MAX_FILE_SEARCH_VISITS,
    )
    .unwrap();
    let mut paths: Vec<_> = walked
        .files
        .iter()
        .map(|file| file.path.to_string_lossy().into_owned())
        .collect();
    paths.sort();
    assert_eq!(
        paths,
        vec![
            ".agents/note.md",
            ".gitignore",
            ".ignore",
            "important.log",
            "src/note.md",
            "sub/.gitignore",
            "sub/keep.txt",
        ]
    );
    assert_eq!(walked.coverage, SearchCoverage::default());

    let searched = search_directory_files_with_global(
        root.path(),
        "note",
        &CancellationToken::new(),
        &global,
        MAX_FILE_SEARCH_VISITS,
    )
    .unwrap();
    let searched_paths: Vec<_> = searched
        .files
        .iter()
        .map(|file| file.path.to_string_lossy().into_owned())
        .collect();
    assert_eq!(searched_paths, vec![".agents/note.md", "src/note.md"]);
}

#[test]
fn plain_folder_visit_limit_counts_only_kept_entries() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("node_modules/nested")).unwrap();
    std::fs::write(root.path().join(".gitignore"), "node_modules/\n").unwrap();
    for index in 0..25 {
        std::fs::write(
            root.path()
                .join(format!("node_modules/nested/dep-{index}.js")),
            "x",
        )
        .unwrap();
    }
    std::fs::write(root.path().join("a.md"), "a").unwrap();
    std::fs::write(root.path().join("b.md"), "b").unwrap();

    // Limit is 5 kept entries (here: .gitignore, a.md, b.md = 3 kept entries).
    // The 25 files inside ignored node_modules must not spend the visit budget.
    let walked = walk_directory_files_with_global(
        root.path(),
        &CancellationToken::new(),
        &ignore::gitignore::Gitignore::empty(),
        5,
    )
    .unwrap();
    let mut paths: Vec<_> = walked
        .files
        .iter()
        .map(|file| file.path.to_string_lossy().into_owned())
        .collect();
    paths.sort();
    assert_eq!(paths, vec![".gitignore", "a.md", "b.md"]);
    assert_eq!(walked.coverage.stopped, None);

    // Tightening the limit below the kept count still reports the stop cleanly.
    let capped = walk_directory_files_with_global(
        root.path(),
        &CancellationToken::new(),
        &ignore::gitignore::Gitignore::empty(),
        2,
    )
    .unwrap();
    assert_eq!(capped.coverage.stopped, Some(SearchStop::Entries(2)));
    assert_eq!(capped.files.len(), 2);
}

#[test]
fn a_listed_search_skips_an_unreadable_folder_but_fails_when_the_listing_does() {
    let entry = |path: &str, directory: bool| RepositoryFile {
        path: PathBuf::from(path),
        directory,
        ..RepositoryFile::default()
    };
    let tree = |fail: Option<&'static str>| {
        move |folder: &Path| -> Result<Option<Vec<RepositoryFile>>, String> {
            match folder.to_str().unwrap() {
                "" => Ok(Some(vec![
                    entry("locked", true),
                    entry("notes", true),
                    entry("top-note.md", false),
                ])),
                "locked" => Ok(None),
                name if Some(name) == fail => Err("Lost the connection.".into()),
                "notes" => Ok(Some(vec![entry("notes/deep-note.md", false)])),
                other => panic!("listed {other}"),
            }
        }
    };
    let token = CancellationToken::new();
    let found = search_listed_files("note", &token, 10, tree(None)).unwrap();
    let names: Vec<_> = found
        .files
        .iter()
        .map(|file| file.path.to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["notes/deep-note.md", "top-note.md"]);
    assert_eq!(found.hidden, 0);
    assert_eq!(
        found.coverage,
        SearchCoverage {
            stopped: None,
            skipped_folders: true,
        }
    );
    let capped = search_listed_files("missing", &token, 2, tree(None)).unwrap();
    assert!(capped.files.is_empty());
    assert_eq!(
        capped.coverage,
        SearchCoverage {
            stopped: Some(SearchStop::Folders(2)),
            skipped_folders: true,
        }
    );
    assert_eq!(
        search_listed_files("note", &token, 10, tree(Some("notes"))),
        Err("Lost the connection.".to_owned()),
        "a search that lost its listing midway must not present the matches found so far as all of them"
    );
}

/// A walk that runs out of folders before the tree does reports where it
/// stopped and counts only matches it found: it neither invents a hidden
/// match nor calls a walk that reached every folder incomplete.
#[test]
fn a_listed_search_reports_where_it_stopped_without_inventing_matches() {
    let entry = |path: String, directory: bool| RepositoryFile {
        path: PathBuf::from(path),
        directory,
        ..RepositoryFile::default()
    };
    // A chain of folders, `f0/f1/…`, each holding one file named for it.
    let chain = |depth: usize| {
        move |folder: &Path| -> Result<Option<Vec<RepositoryFile>>, String> {
            let level = folder.components().count();
            let mut entries = vec![entry(
                folder.join(format!("file{level}.md")).display().to_string(),
                false,
            )];
            if level + 1 < depth {
                entries.push(entry(
                    folder.join(format!("f{level}")).display().to_string(),
                    true,
                ));
            }
            Ok(Some(entries))
        }
    };
    let token = CancellationToken::new();

    let stopped = search_listed_files("missing", &token, 3, chain(10)).unwrap();
    assert_eq!(
        stopped,
        FileMatches {
            files: Vec::new(),
            hidden: 0,
            coverage: SearchCoverage {
                stopped: Some(SearchStop::Folders(3)),
                skipped_folders: false,
            },
        },
        "an unsearched folder is not a hidden match"
    );
    let partial = search_listed_files("file", &token, 3, chain(10)).unwrap();
    assert_eq!(partial.files.len(), 3);
    assert_eq!(
        (partial.hidden, partial.coverage.stopped),
        (0, Some(SearchStop::Folders(3)))
    );
    assert_eq!(
        search_listed_files("file", &token, 3, chain(3))
            .unwrap()
            .coverage
            .stopped,
        None,
        "a walk that listed every folder searched them all"
    );
}

/// More matches than the panel lists are counted, not dropped: the count is
/// what a narrower filter would bring into view.
#[test]
fn a_listed_search_counts_the_matches_it_does_not_return() {
    let extra = 7;
    let files = (0..crate::sidebar::MAX_VISIBLE_FILE_ROWS + extra)
        .map(|index| RepositoryFile {
            path: PathBuf::from(format!("note-{index:04}.md")),
            ..RepositoryFile::default()
        })
        .collect::<Vec<_>>();
    let found = search_listed_files("note", &CancellationToken::new(), 1, |_| {
        Ok(Some(files.clone()))
    })
    .unwrap();
    assert_eq!(found.files.len(), crate::sidebar::MAX_VISIBLE_FILE_ROWS);
    assert_eq!(
        (found.hidden, found.coverage),
        (extra, SearchCoverage::default())
    );
}

/// A search of this computer stops after so many files and folders, however
/// few folders that took, and says so.
#[test]
fn a_search_reports_the_entries_it_stopped_after() {
    let found = search_listed_files("missing", &CancellationToken::new(), usize::MAX, |folder| {
        let entries = if folder.as_os_str().is_empty() {
            (0..5)
                .map(|index| RepositoryFile {
                    path: PathBuf::from(format!("folder-{index}")),
                    directory: true,
                    ..RepositoryFile::default()
                })
                .collect()
        } else {
            (0..(MAX_FILE_SEARCH_VISITS / 5))
                .map(|index| RepositoryFile {
                    path: folder.join(format!("entry-{index}")),
                    ..RepositoryFile::default()
                })
                .collect()
        };
        Ok(Some(entries))
    })
    .unwrap();
    assert_eq!(
        found,
        FileMatches {
            files: Vec::new(),
            hidden: 0,
            coverage: SearchCoverage {
                stopped: Some(SearchStop::Entries(MAX_FILE_SEARCH_VISITS)),
                skipped_folders: false,
            },
        }
    );
}

#[test]
fn an_unchanged_worktree_is_reported_without_rebuilding_the_file_list() {
    let root = tempdir().unwrap();
    git_fixture(root.path());
    std::fs::write(root.path().join("tracked.txt"), "a").unwrap();
    run_git(root.path(), ["add", "tracked.txt"]);

    let cancellation = CancellationToken::new();
    let FileListRead::Listed(Some((digest, _)), files) =
        read_repository_files(root.path(), None, &cancellation).unwrap()
    else {
        panic!("a read with nothing to compare against always lists");
    };
    assert_eq!(files.len(), 1);
    assert!(
        matches!(
            read_repository_files(root.path(), Some(digest), &cancellation).unwrap(),
            FileListRead::Unchanged
        ),
        "an idle refresh tick must not rebuild a list nothing has moved"
    );

    std::fs::write(root.path().join("new.txt"), "b").unwrap();
    assert!(matches!(
        read_repository_files(root.path(), Some(digest), &cancellation).unwrap(),
        FileListRead::Listed(..)
    ));
}

#[test]
fn a_failed_file_list_read_reports_what_git_said() {
    let root = tempdir().unwrap();
    // A directory that does not exist fails wherever the temporary
    // directory lives, even inside some other checkout.
    let Err(error) = read_repository_files(
        &root.path().join("missing"),
        None,
        &CancellationToken::new(),
    ) else {
        panic!("a missing directory has no file list");
    };
    let detail = error
        .strip_prefix("Git failed while listing repository files: ")
        .unwrap_or_else(|| panic!("{error}"));
    // Git's own words, in whatever language it speaks, not an exit status.
    assert!(!detail.is_empty(), "{error}");
    assert!(!detail.contains("process exited with status"), "{error}");
}

#[test]
fn a_superseded_or_abandoned_file_list_read_is_cancelled() {
    let card = CardId::new();
    let mut runtime = RepositoryRuntime::new(RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repo"),
        worktree: PathBuf::from("/repo"),
        reveal: None,
    });
    let outstanding = |runtime: &RepositoryRuntime| {
        runtime
            .file_list_read
            .as_ref()
            .expect("a file-list read is outstanding")
            .0
            .clone()
    };

    drop(runtime.load_files(card));
    let first = outstanding(&runtime);
    drop(runtime.load_files(card));
    let second = outstanding(&runtime);
    assert!(first.is_cancelled(), "a newer read supersedes the first");
    assert!(!second.is_cancelled());

    let abandoned = std::io::Error::from(std::io::ErrorKind::NotFound);
    runtime.fail_file_open(card, PathBuf::from("missing.txt"), &abandoned);
    assert!(
        second.is_cancelled(),
        "a card that gives up on its file abandons its read"
    );
    assert!(runtime.file_list_read.is_none());

    drop(runtime.load_files(card));
    let third = outstanding(&runtime);
    drop(runtime);
    assert!(third.is_cancelled(), "closing the card abandons its read");
}

#[test]
fn a_refresh_tick_keeps_expanded_folders_expanded() {
    let root = tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("nested")).unwrap();
    std::fs::write(root.path().join("top.txt"), "a").unwrap();
    std::fs::write(root.path().join("nested/child.txt"), "b").unwrap();
    let card = CardId::new();
    let mut runtime = RepositoryRuntime::new_directory(RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: root.path().to_path_buf(),
        worktree: root.path().to_path_buf(),
        reveal: None,
    });
    let identity = |runtime: &RepositoryRuntime, path: &str| AsyncIdentity {
        card,
        worktree: runtime.descriptor.worktree.clone(),
        path: PathBuf::from(path),
        generation: runtime.file_list_generation,
    };

    drop(runtime.initial_load(card));
    drop(runtime.update(RepositoryAction::FilesLoaded {
        identity: identity(&runtime, "."),
        result: Ok(load_directory_files(root.path()).unwrap()),
    }));
    drop(runtime.update(RepositoryAction::ListDirectory {
        card,
        path: "nested".into(),
    }));
    drop(runtime.update(RepositoryAction::DirectoryListed {
        identity: identity(&runtime, "nested"),
        result: Ok(load_directory_listing(root.path(), Path::new("nested")).unwrap()),
    }));
    assert!(runtime.file(Path::new("nested/child.txt")).is_some());

    drop(runtime.refresh_visible(card));
    drop(runtime.update(RepositoryAction::FilesLoaded {
        identity: identity(&runtime, "."),
        result: Ok(load_directory_files(root.path()).unwrap()),
    }));
    assert!(
        runtime.file(Path::new("nested/child.txt")).is_some(),
        "a refresh must not collapse the tree the user opened"
    );
    assert!(runtime.listed_directories.contains(Path::new("nested")));

    // A folder that disappeared underneath the card takes its rows and
    // its expansion with it.
    std::fs::remove_dir_all(root.path().join("nested")).unwrap();
    drop(runtime.refresh_visible(card));
    drop(runtime.update(RepositoryAction::FilesLoaded {
        identity: identity(&runtime, "."),
        result: Ok(load_directory_files(root.path()).unwrap()),
    }));
    assert!(runtime.file(Path::new("nested/child.txt")).is_none());
    assert!(!runtime.listed_directories.contains(Path::new("nested")));
}

#[test]
fn discarding_edits_keeps_the_viewport_where_the_user_left_it() {
    let text = "line\n".repeat(400);
    let mut document = EditorDocument::unlinked(
        PathBuf::from("notes.txt"),
        text.clone(),
        blake3::hash(text.as_bytes()),
        false,
    );
    let anchor = text_editor::ScrollPosition {
        line: 120,
        vertical: 0.0,
        horizontal: 0.0,
    };
    document.apply(text_editor::Action::Edit(text_editor::Edit::Insert('x')));
    assert!(document.dirty);

    // Whatever the buffer was showing when the user gave up on the edit
    // is what it must still be showing afterwards.
    document.content.restore_scroll_position(anchor);
    document.discard_edits();
    assert!(!document.dirty);
    assert_eq!(
        document.content.scroll_position(),
        anchor,
        "abandoning an edit is no reason to throw the reader back to line one"
    );
}

#[test]
fn an_edit_that_restores_the_saved_text_is_not_a_modification() {
    let text = "hello\nworld\n";
    let mut document = EditorDocument::unlinked(
        PathBuf::from("notes.txt"),
        text.into(),
        blake3::hash(text.as_bytes()),
        false,
    );
    document.apply(text_editor::Action::Edit(text_editor::Edit::Insert('!')));
    assert!(document.dirty);
    document.apply(text_editor::Action::Edit(text_editor::Edit::Backspace));
    assert!(
        !document.dirty,
        "dirtiness is the buffer against the saved text, not a count of keystrokes"
    );

    // Same length, different content: the cheap length check cannot
    // answer this one and must not be trusted to.
    document.apply(text_editor::Action::Edit(text_editor::Edit::Delete));
    document.apply(text_editor::Action::Edit(text_editor::Edit::Insert('H')));
    assert_eq!(document.content.text().len(), text.len());
    assert!(document.dirty);
}

#[test]
fn an_edit_at_a_final_bare_carriage_return_resends_the_whole_document() {
    // The protocol does not count a buffer's final bare `\r`, so removing
    // it has no protocol range measured on the edited buffer alone.
    let text = "a\r";
    let mut document = EditorDocument::unlinked(
        PathBuf::from("mac.txt"),
        text.into(),
        blake3::hash(text.as_bytes()),
        false,
    );
    document.apply(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
    assert_eq!(
        document.apply(text_editor::Action::Edit(text_editor::Edit::Backspace)),
        Applied::Changed(None)
    );
    assert_eq!(document.content.text(), "a");
}

#[test]
fn replay_at_a_final_bare_carriage_return_resends_the_whole_document() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "a\r");
    drop(runtime.take_lsp_intents());
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Move(text_editor::Motion::DocumentEnd),
    }));
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Backspace),
    }));
    drop(runtime.take_lsp_intents());
    drop(runtime.take_lsp_edits());

    for (action, version, text) in [
        (RepositoryAction::Undo { card }, 3, "a\r"),
        (RepositoryAction::Redo { card }, 4, "a"),
    ] {
        drop(runtime.update(action));
        assert_eq!(buffer_text(&runtime), text);
        assert!(
            !runtime.lsp_edits_exact,
            "a trailing CR cannot be addressed by a protocol range"
        );
        assert_eq!(
            runtime.take_lsp_intents(),
            vec![LspIntent::Change {
                version,
                text: text.into(),
            }]
        );
        assert!(runtime.take_lsp_edits().is_empty());
    }
}

#[test]
fn retained_reload_restores_input_after_real_toolbar_blur() {
    use cosmic::iced::advanced::{clipboard, widget::operation};
    use cosmic::iced::futures::{StreamExt, executor::block_on};

    fn controls(card: CardId, runtime: &RepositoryRuntime) -> Element<'_, RepositoryAction> {
        let Some(find) = find_strip(card, runtime) else {
            return editor_surface(card, runtime, TabFocus::default());
        };
        widget::column::with_children(vec![
            icon_button(Icon::Refresh, "Reload file from disk")
                .on_press(RepositoryAction::Reload { card })
                .into(),
            find,
            editor_surface(card, runtime, TabFocus::default()),
        ])
        .height(Length::Fill)
        .width(Length::Fill)
        .into()
    }

    fn apply(
        card: CardId,
        runtime: &RepositoryRuntime,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        task: Task<RepositoryAction>,
    ) {
        let mut element = controls(card, runtime);
        tree.diff(element.as_widget_mut());
        let node = element.as_widget_mut().layout(
            tree,
            renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(640.0, 480.0)),
        );
        block_on(async {
            if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                while let Some(action) = stream.next().await {
                    let iced::runtime::Action::Widget(mut operation) = action else {
                        panic!("the focus handoff must only operate on widgets");
                    };
                    loop {
                        element.as_widget_mut().operate(
                            tree,
                            Layout::new(&node),
                            renderer,
                            operation.as_mut(),
                        );
                        match operation.finish() {
                            operation::Outcome::Chain(next) => operation = next,
                            _ => break,
                        }
                    }
                }
            }
        });
    }

    fn event(
        card: CardId,
        runtime: &RepositoryRuntime,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        event: iced::Event,
        hit: Option<usize>,
    ) -> Vec<RepositoryAction> {
        let mut element = controls(card, runtime);
        tree.diff(element.as_widget_mut());
        let bounds = iced::Rectangle::with_size(iced::Size::new(640.0, 480.0));
        let node = element.as_widget_mut().layout(
            tree,
            renderer,
            &layout::Limits::new(iced::Size::ZERO, bounds.size()),
        );
        struct Bounds(widget::Id, Option<iced::Rectangle>);
        impl Operation for Bounds {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                bounds: iced::Rectangle,
                _: &mut dyn operation::Focusable,
            ) {
                if id.is_some_and(|id| iced::core::id::IdEq::eq(&id.0, &self.0.0)) {
                    self.1 = Some(bounds);
                }
            }
        }
        let replace = if hit == Some(3) {
            let mut probe = Bounds(replace_focus_id(card), None);
            element
                .as_widget_mut()
                .operate(tree, Layout::new(&node), renderer, &mut probe);
            Some(probe.1.expect("the real replacement input must be mounted"))
        } else {
            None
        };
        let cursor = hit.map_or(iced::mouse::Cursor::Unavailable, |index| {
            let child = replace.unwrap_or_else(|| node.children()[index].bounds());
            iced::mouse::Cursor::Available(iced::Point::new(
                child.x + child.width.min(60.0) / 2.0,
                child.y + 12.0,
            ))
        });
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            tree,
            &event,
            Layout::new(&node),
            cursor,
            renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &bounds,
        );
        messages
    }

    fn key(value: &str) -> iced::Event {
        iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Character(value.into()),
            modified_key: keyboard::Key::Character(value.into()),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: Some(value.into()),
            repeat: false,
        })
    }

    let renderer = headless_renderer();
    for owner in [EditorInput::Find, EditorInput::Source, EditorInput::Replace] {
        let card = CardId::new();
        let (directory, mut runtime, _) = reload_read_fixture(card);
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
        }));
        let focus = runtime.update(RepositoryAction::OpenFind { card });
        drop(runtime.update(RepositoryAction::FindQueryChanged {
            card,
            query: "line".into(),
        }));
        if owner == EditorInput::Replace {
            drop(runtime.update(RepositoryAction::ToggleReplace { card }));
        }
        let mut tree = Tree::new(controls(card, &runtime).as_widget());
        apply(card, &runtime, &mut tree, &renderer, focus);
        assert!(
            !runtime.find_input_is_focused(),
            "programmatic focus has no model callback"
        );
        let messages = event(
            card,
            &runtime,
            &mut tree,
            &renderer,
            iced::Event::Window(iced::window::Event::RedrawRequested(Instant::now())),
            None,
        );
        for message in messages {
            drop(runtime.update(message));
        }
        drop(runtime.update(RepositoryAction::FindQueryChanged {
            card,
            query: "line".into(),
        }));
        if owner == EditorInput::Source {
            for mouse in [
                iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left),
                iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left),
            ] {
                let messages = event(
                    card,
                    &runtime,
                    &mut tree,
                    &renderer,
                    iced::Event::Mouse(mouse),
                    Some(2),
                );
                for message in messages {
                    drop(runtime.update(message));
                }
            }
        } else if owner == EditorInput::Replace {
            for mouse in [
                iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left),
                iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left),
            ] {
                let messages = event(
                    card,
                    &runtime,
                    &mut tree,
                    &renderer,
                    iced::Event::Mouse(mouse),
                    Some(3),
                );
                for message in messages {
                    drop(runtime.update(message));
                }
            }
            let messages = event(card, &runtime, &mut tree, &renderer, key("r"), None);
            for message in messages {
                drop(runtime.update(message));
            }
            assert_eq!(runtime.replace_query, "r");
        }
        assert_eq!(runtime.last_editor_input, owner);
        let edited = runtime.editor_text().unwrap();
        let DocumentState::Editable(document) = &runtime.document else {
            panic!()
        };
        let cursor = document.content.cursor();
        if owner != EditorInput::Source {
            assert!(cursor.selection.is_some());
        }
        std::fs::remove_file(directory.path().join("notes.txt")).unwrap();
        let pressed = event(
            card,
            &runtime,
            &mut tree,
            &renderer,
            iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left)),
            Some(0),
        );
        if owner == EditorInput::Find {
            assert!(
                pressed.iter().any(|message| matches!(
                    message,
                    RepositoryAction::FindInputFocus { focused: false, .. }
                )),
                "the real outside press must blur Find before Reload"
            );
        }
        for message in pressed {
            drop(runtime.update(message));
        }
        let released = event(
            card,
            &runtime,
            &mut tree,
            &renderer,
            iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                iced::mouse::Button::Left,
            )),
            Some(0),
        );
        assert!(
            released
                .iter()
                .any(|message| matches!(message, RepositoryAction::Reload { .. }))
        );
        for message in released {
            drop(runtime.update(message));
        }
        assert!(runtime.retains_reload_buffer());
        assert_eq!(runtime.reload_input, Some(owner));
        // Mount the actual Loading surface, retiring the focused field.
        apply(card, &runtime, &mut tree, &renderer, Task::none());
        let identity = runtime.current_identity(card, "notes.txt".into());
        finish_reload_read(&mut runtime, identity);
        let target = runtime.loaded_focus_target(card).unwrap();
        let expected = match owner {
            EditorInput::Find => find_focus_id(card),
            EditorInput::Source => editor_focus_id(card),
            EditorInput::Replace => replace_focus_id(card),
        };
        assert_eq!(target, expected);
        apply(
            card,
            &runtime,
            &mut tree,
            &renderer,
            crate::workspace_widget::focus_after_loading(editor_focus_id(card), target),
        );
        // Drain passive native callbacks before checking retained selection.
        let messages = event(
            card,
            &runtime,
            &mut tree,
            &renderer,
            iced::Event::Window(iced::window::Event::RedrawRequested(Instant::now())),
            None,
        );
        for message in messages {
            drop(runtime.update(message));
        }
        let DocumentState::Editable(document) = &runtime.document else {
            panic!()
        };
        assert_eq!(
            document.content.cursor(),
            cursor,
            "restoring {owner:?} changed source selection"
        );
        let messages = event(card, &runtime, &mut tree, &renderer, key("q"), None);
        for message in messages {
            drop(runtime.update(message));
        }
        match owner {
            EditorInput::Find => {
                assert_eq!(runtime.find_query, "lineq");
                assert_eq!(runtime.editor_text().as_deref(), Some(edited.as_str()));
            }
            EditorInput::Replace => {
                assert_eq!(runtime.replace_query, "rq");
                assert_eq!(runtime.editor_text().as_deref(), Some(edited.as_str()));
            }
            EditorInput::Source => {
                assert_eq!(runtime.find_query, "line");
                assert_ne!(runtime.editor_text().as_deref(), Some(edited.as_str()));
            }
        }
    }
}

#[test]
fn programmatic_query_focus_routes_find_keys_once_before_native_input() {
    use cosmic::iced::{
        Event, Rectangle, Size,
        advanced::{
            Layout, Shell, clipboard,
            widget::{Tree, operation},
        },
        mouse,
    };
    let renderer = headless_renderer();
    for (key, modifiers, focused, captured, expected) in [
        (
            keyboard::key::Named::Enter,
            keyboard::Modifiers::empty(),
            false,
            false,
            None,
        ),
        (
            keyboard::key::Named::Enter,
            keyboard::Modifiers::empty(),
            true,
            false,
            Some("next"),
        ),
        (
            keyboard::key::Named::Enter,
            keyboard::Modifiers::SHIFT,
            true,
            false,
            Some("previous"),
        ),
        (
            keyboard::key::Named::Escape,
            keyboard::Modifiers::empty(),
            true,
            false,
            Some("close"),
        ),
        (
            keyboard::key::Named::Escape,
            keyboard::Modifiers::empty(),
            true,
            true,
            None,
        ),
        (
            keyboard::key::Named::ArrowDown,
            keyboard::Modifiers::empty(),
            true,
            false,
            None,
        ),
    ] {
        let card = CardId::new();
        let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "a.rs", "hit\nhit\nhit\n");
        drop(runtime.update(RepositoryAction::OpenFind { card }));
        drop(runtime.update(RepositoryAction::FindQueryChanged {
            card,
            query: "hit".into(),
        }));
        assert!(
            !runtime.find_input_is_focused(),
            "operation focus emits no model callback"
        );
        let mut element = find_strip(card, &runtime).unwrap();
        let mut tree = Tree::new(&element);
        let bounds = Rectangle::with_size(Size::new(600.0, 240.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, bounds.size()),
        );
        if focused {
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut operation::focusable::focus::<()>(find_focus_id(card)),
            );
        }
        let event = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key),
            modified_key: keyboard::Key::Named(key),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        });
        let mut published = Vec::new();
        let mut shell = Shell::new(&mut published);
        if captured {
            shell.capture_event();
        }
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &bounds,
        );
        if expected.is_some() {
            assert!(shell.is_event_captured());
        }
        drop(shell);
        drop(element);
        if let Some(expected) = expected {
            assert_eq!(
                published.len(),
                1,
                "one widget event must emit exactly one Find command"
            );
            assert!(matches!(
                (&published[0], expected),
                (RepositoryAction::FindNext { .. }, "next")
                    | (RepositoryAction::FindPrevious { .. }, "previous")
                    | (RepositoryAction::CloseFind { .. }, "close")
            ));
            drop(runtime.update(published.pop().unwrap()));
            match expected {
                "next" => assert_eq!(runtime.find_match_position(), Some((1, 3))),
                "previous" => assert_eq!(runtime.find_match_position(), Some((2, 3))),
                "close" => assert!(!runtime.find_is_open()),
                _ => unreachable!(),
            }
        } else {
            assert!(
                published.is_empty(),
                "unfocused/captured/non-Find keys belong to their original owner"
            );
            assert_eq!(runtime.find_match_position(), Some((0, 3)));
        }
    }
}

#[test]
fn stepping_back_from_the_first_match_wraps_to_the_last_one() {
    // `index.wrapping_sub(1) % total` looks like it wraps and does not:
    // `usize::MAX % total` is `total - 1` only where `total` divides
    // 2^64, so Previous on three or five matches silently re-selects the
    // first one and looks like a dead button.
    for total in [1usize, 2, 3, 5, 7] {
        let card = CardId::new();
        let text = "alpha\n".repeat(total);
        let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", &text);
        drop(runtime.update(RepositoryAction::OpenFind { card }));
        drop(runtime.update(RepositoryAction::FindQueryChanged {
            card,
            query: "alpha".into(),
        }));
        assert_eq!(runtime.find_total, total);
        assert_eq!(runtime.find_index, 0);

        drop(runtime.update(RepositoryAction::FindPrevious { card }));
        assert_eq!(
            runtime.find_index,
            total - 1,
            "Previous from the first of {total} matches must land on the last"
        );
        let DocumentState::Editable(document) = &runtime.document else {
            unreachable!();
        };
        assert_eq!(
            document.content.cursor().position.line,
            total - 1,
            "the reported occurrence must be the one actually selected"
        );
    }
}

#[test]
fn find_stays_editable_and_closing_it_preserves_the_caret() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "alpha\n");
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    assert!(runtime.find_is_open());

    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('z')),
    }));
    let DocumentState::Editable(document) = &runtime.document else {
        unreachable!();
    };
    assert_eq!(
        document.content.text(),
        "zalpha\n",
        "find leaves the buffer editable while it is open"
    );

    drop(runtime.update(RepositoryAction::CloseFind { card }));
    assert!(!runtime.find_is_open());
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('z')),
    }));
    let DocumentState::Editable(document) = &runtime.document else {
        unreachable!();
    };
    assert_eq!(
        document.content.text(),
        "zzalpha\n",
        "closing find preserves the caret after edits"
    );
}

#[test]
#[ignore = "explicit complete 8MiB worker admission/planning/native publication benchmark"]
fn benchmark_dense_eight_mib_replace_worker_and_native_publication() {
    const BYTES: usize = 8 * 1024 * 1024;
    for irregular in [false, true] {
        let original = if irregular {
            format!("{}{}", "aλ".repeat(BYTES / 3), "a".repeat(BYTES % 3))
        } else {
            "a".repeat(BYTES)
        };
        assert_eq!(original.len(), BYTES);
        let count = if irregular {
            2 * (BYTES / 3) + BYTES % 3
        } else {
            BYTES
        };
        let card = CardId::new();
        let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "dense.txt", &original);
        update_find_settled(&mut runtime, RepositoryAction::OpenFind { card });
        if irregular {
            update_find_settled(
                &mut runtime,
                RepositoryAction::FindOptionsChanged {
                    card,
                    option: crate::ui_controls::FindOption::Regex,
                    enabled: true,
                },
            );
        }
        update_find_settled(
            &mut runtime,
            RepositoryAction::FindQueryChanged {
                card,
                query: if irregular { "." } else { "a" }.into(),
            },
        );
        assert_eq!(runtime.find_total, count);
        update_find_settled(
            &mut runtime,
            RepositoryAction::ReplaceQueryChanged {
                card,
                query: "b".into(),
            },
        );
        text_editor::take_text_call_count();
        let started = Instant::now();
        let planning = runtime.update(RepositoryAction::ReplaceMatch { card, all: true });
        let admission = started.elapsed();
        assert!(runtime.find_replacement.is_some());
        assert_eq!(text_editor::take_text_call_count(), 0);
        let started = Instant::now();
        let prepared = find_output(planning);
        let worker_wait = started.elapsed();
        let started = Instant::now();
        let refresh = runtime.update(prepared);
        let publication = started.elapsed();
        let output = buffer_text(&runtime);
        assert_eq!(output.len(), count);
        assert!(output.bytes().all(|byte| byte == b'b'));
        settle_find_tasks(&mut runtime, refresh);
        assert_eq!(runtime.find_total, if irregular { count } else { 0 });
        let started = Instant::now();
        let refresh = runtime.update(RepositoryAction::Undo { card });
        let undo_update = started.elapsed();
        assert_eq!(buffer_text(&runtime), original);
        settle_find_tasks(&mut runtime, refresh);
        assert_eq!(runtime.find_total, count);
        let started = Instant::now();
        let refresh = runtime.update(RepositoryAction::Redo { card });
        let redo_update = started.elapsed();
        assert_eq!(buffer_text(&runtime), output);
        settle_find_tasks(&mut runtime, refresh);
        eprintln!(
            "find8MiB_worker irregular={irregular} input_bytes={BYTES} matches={count} output_bytes={} admission={admission:?} worker_wait={worker_wait:?} native_publication_update={publication:?} undo_update={undo_update:?} redo_update={redo_update:?}; headless native content/update only, no glyph layout/render or application RSS",
            output.len()
        );
    }
}

#[test]
#[ignore = "explicit complete 100k-match Replace All and history benchmark"]
fn large_replace_all_and_history_microbenchmark() {
    let card = CardId::new();
    let original = "token\r\n".repeat(100_000);
    let replaced = "replacement\r\n".repeat(100_000);
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "large.txt", &original);
    update_find_settled(&mut runtime, RepositoryAction::OpenFind { card });
    let scan = runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "token".into(),
    });
    update_find_settled(&mut runtime, find_output(scan));
    assert_eq!(runtime.find_total, 100_000);
    update_find_settled(
        &mut runtime,
        RepositoryAction::ReplaceQueryChanged {
            card,
            query: "replacement".into(),
        },
    );
    let started = std::time::Instant::now();
    update_find_settled(
        &mut runtime,
        RepositoryAction::ReplaceMatch { card, all: true },
    );
    let replace_elapsed = started.elapsed();
    assert_eq!(buffer_text(&runtime), replaced);
    update_find_settled(&mut runtime, RepositoryAction::CloseFind { card });
    let started = std::time::Instant::now();
    update_find_settled(&mut runtime, RepositoryAction::Undo { card });
    let undo_elapsed = started.elapsed();
    assert_eq!(buffer_text(&runtime), original);
    let started = std::time::Instant::now();
    update_find_settled(&mut runtime, RepositoryAction::Redo { card });
    let redo_elapsed = started.elapsed();
    assert_eq!(buffer_text(&runtime), replaced);
    eprintln!(
        "100k matches complete Replace All: {replace_elapsed:?}; undo: {undo_elapsed:?}; redo: {redo_elapsed:?} (unoptimized test profile, excludes layout)"
    );
}

#[test]
fn find_edits_refresh_counts_without_moving_the_editing_caret() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "alpha alpha");
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    drop(runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "alpha".into(),
    }));
    assert_eq!(runtime.find_total, 2);
    if let DocumentState::Editable(document) = &mut runtime.document {
        // Native move_to(None) preserves an existing selection. A click
        // places a fresh caret, so replace the selected Find match here.
        document.content.set_cursor(text_editor::Cursor {
            position: text_editor::Position {
                line: 0,
                column: 11,
            },
            selection: None,
        });
        assert!(document.content.selection().is_none());
    }
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
    }));
    assert_eq!(buffer_text(&runtime), "alpha alphax");
    // Literal search still matches a prefix until whole-word is enabled.
    assert_eq!(runtime.find_total, 2);
    assert_eq!(runtime.cursor_position(), Some(LspPosition::new(0, 12)));
    drop(runtime.update(RepositoryAction::FindOptionsChanged {
        card,
        option: crate::ui_controls::FindOption::WholeWord,
        enabled: true,
    }));
    assert_eq!(runtime.find_total, 1);
    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(runtime.find_total, 2);
    assert!(runtime.find_is_open());
    drop(runtime.update(RepositoryAction::Redo { card }));
    assert_eq!(runtime.find_total, 1);
}

#[test]
fn find_options_scope_and_invalid_patterns_are_applied_to_current_revision() {
    let card = CardId::new();
    let (mut runtime, _) =
        RepositoryRuntime::open_fixture(card, "notes.txt", "alpha ALPHA alpha_beta alpha");
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.content.move_to(text_editor::Cursor {
            position: text_editor::Position {
                line: 0,
                column: 11,
            },
            selection: Some(text_editor::Position { line: 0, column: 0 }),
        });
    }
    update_find_settled(&mut runtime, RepositoryAction::OpenFind { card });
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindQueryChanged {
            card,
            query: "alpha".into(),
        },
    );
    assert_eq!(runtime.find_total, 4);
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindSelectionChanged {
            card,
            enabled: true,
        },
    );
    assert_eq!(runtime.find_total, 2);
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindOptionsChanged {
            card,
            option: crate::ui_controls::FindOption::CaseSensitive,
            enabled: true,
        },
    );
    assert_eq!(runtime.find_total, 1);
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindSelectionChanged {
            card,
            enabled: false,
        },
    );
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindOptionsChanged {
            card,
            option: crate::ui_controls::FindOption::WholeWord,
            enabled: true,
        },
    );
    assert_eq!(runtime.find_total, 2);
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindOptionsChanged {
            card,
            option: crate::ui_controls::FindOption::Regex,
            enabled: true,
        },
    );
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindQueryChanged {
            card,
            query: "[".into(),
        },
    );
    assert_eq!(runtime.find_total, 0);
    assert!(runtime.find_error.is_some());
}

#[test]
fn find_selection_refuses_moved_scope_after_edits_and_history_until_recaptured() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "foo foo foo");
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.content.move_to(text_editor::Cursor {
            position: text_editor::Position { line: 0, column: 7 },
            selection: Some(text_editor::Position { line: 0, column: 4 }),
        });
    }
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    drop(runtime.update(RepositoryAction::FindSelectionChanged {
        card,
        enabled: true,
    }));
    assert_eq!(runtime.find_total, 1);
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Move(text_editor::Motion::DocumentStart),
    }));
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new("xxxx".into()))),
    }));
    assert_eq!(buffer_text(&runtime), "xxxxfoo foo foo");
    assert_eq!(runtime.find_total, 0);
    assert!(
        runtime
            .find_error
            .as_deref()
            .unwrap()
            .contains("captured selection changed")
    );
    drop(runtime.update(RepositoryAction::ReplaceQueryChanged {
        card,
        query: "bar".into(),
    }));
    drop(runtime.update(RepositoryAction::ReplaceMatch { card, all: true }));
    assert_eq!(
        buffer_text(&runtime),
        "xxxxfoo foo foo",
        "stale scope must never replace a different occurrence"
    );
    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(buffer_text(&runtime), "foo foo foo");
    assert_eq!(
        runtime.find_total, 0,
        "Undo does not silently recapture coordinates"
    );
    drop(runtime.update(RepositoryAction::Redo { card }));
    assert_eq!(buffer_text(&runtime), "xxxxfoo foo foo");
    assert_eq!(runtime.find_total, 0);
    // Deliberate native selection and toggle recaptures the new middle
    // occurrence, even though a global query selection moves the caret.
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Move(text_editor::Motion::DocumentStart),
    }));
    for _ in 0..8 {
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Move(text_editor::Motion::Right),
        }));
    }
    for _ in 0..3 {
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Select(text_editor::Motion::Right),
        }));
    }
    drop(runtime.update(RepositoryAction::FindSelectionChanged {
        card,
        enabled: false,
    }));
    drop(runtime.update(RepositoryAction::FindSelectionChanged {
        card,
        enabled: true,
    }));
    assert_eq!(runtime.find_total, 1);
    assert!(runtime.find_error.is_none());
    drop(runtime.update(RepositoryAction::ReplaceMatch { card, all: true }));
    assert_eq!(buffer_text(&runtime), "xxxxfoo bar foo");
    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(buffer_text(&runtime), "xxxxfoo foo foo");
}

#[test]
fn replacement_output_refusal_preserves_buffer_history_revision_and_selection() {
    let card = CardId::new();
    for (original, all, replacement_bytes) in [
        (
            "a".to_owned(),
            false,
            crate::editor::MAX_EDITABLE_FILE_BYTES as usize + 1,
        ),
        (
            "aa".to_owned(),
            true,
            crate::editor::MAX_EDITABLE_FILE_BYTES as usize / 2 + 1,
        ),
        (
            format!("aa{}", "x".repeat(70_000)),
            true,
            crate::editor::MAX_EDITABLE_FILE_BYTES as usize / 2,
        ),
        (
            format!("{}{}", "a".repeat(257), "x".repeat(70_000)),
            true,
            40_000,
        ),
    ] {
        let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", &original);
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
        }));
        drop(runtime.update(RepositoryAction::Undo { card }));
        assert_eq!(buffer_text(&runtime), original);
        update_find_settled(&mut runtime, RepositoryAction::OpenFind { card });
        update_find_settled(
            &mut runtime,
            RepositoryAction::FindQueryChanged {
                card,
                query: "a".into(),
            },
        );
        update_find_settled(
            &mut runtime,
            RepositoryAction::ReplaceQueryChanged {
                card,
                query: "z".repeat(replacement_bytes),
            },
        );
        let DocumentState::Editable(document) = &runtime.document else {
            unreachable!()
        };
        let cursor = document.content.cursor();
        let revision = document.history.revision();
        let undo = document.history.can_undo();
        let redo = document.history.can_redo();
        assert!(redo, "refusal must preserve an existing redo transaction");
        update_find_settled(&mut runtime, RepositoryAction::ReplaceMatch { card, all });
        assert!(
            runtime
                .find_error
                .as_deref()
                .unwrap()
                .contains("result size limit")
        );
        let DocumentState::Editable(document) = &runtime.document else {
            unreachable!()
        };
        assert_eq!(document.content.cursor(), cursor);
        assert_eq!(document.history.revision(), revision);
        assert_eq!(document.history.can_undo(), undo);
        assert_eq!(document.history.can_redo(), redo);
        assert_eq!(buffer_text(&runtime), original);
    }
}

#[test]
fn sparse_replace_all_near_editable_limit_retains_one_small_undo_transaction() {
    let card = CardId::new();
    let middle = format!("{}\n", "x".repeat(127)).repeat(65_535);
    let original = format!("target\n{middle}target\n");
    let expected = original.replace("target", "value");
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "large.txt", &original);
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    let scan = runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "target".into(),
    });
    drop(runtime.update(find_output(scan)));
    assert_eq!(runtime.find_total, 2);
    let previous_version = lsp_version(&runtime);
    drop(runtime.update(RepositoryAction::ReplaceQueryChanged {
        card,
        query: "value".into(),
    }));
    let scan = runtime.update(RepositoryAction::ReplaceMatch { card, all: true });
    drop(runtime.update(find_output(scan)));
    assert_eq!(buffer_text(&runtime), expected);
    assert_eq!(lsp_version(&runtime), previous_version + 1);
    let DocumentState::Editable(document) = &runtime.document else {
        unreachable!()
    };
    assert!(document.history.can_undo());
    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(buffer_text(&runtime), original);
    drop(runtime.update(RepositoryAction::Redo { card }));
    assert_eq!(buffer_text(&runtime), expected);
}

#[test]
fn regex_capture_replace_all_and_preserve_case_are_each_one_undo_step() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "call1 call2");
    update_find_settled(&mut runtime, RepositoryAction::OpenFind { card });
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindOptionsChanged {
            card,
            option: crate::ui_controls::FindOption::Regex,
            enabled: true,
        },
    );
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindQueryChanged {
            card,
            query: r"call(\d)".into(),
        },
    );
    update_find_settled(
        &mut runtime,
        RepositoryAction::ReplaceQueryChanged {
            card,
            query: "item$1".into(),
        },
    );
    update_find_settled(
        &mut runtime,
        RepositoryAction::ReplaceMatch { card, all: true },
    );
    assert_eq!(buffer_text(&runtime), "item1 item2");
    update_find_settled(&mut runtime, RepositoryAction::Undo { card });
    assert_eq!(buffer_text(&runtime), "call1 call2");
    assert!(runtime.find_is_open());

    let (mut runtime, _) =
        RepositoryRuntime::open_fixture(card, "notes.txt", "word Word WORD wOrd");
    update_find_settled(&mut runtime, RepositoryAction::OpenFind { card });
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindQueryChanged {
            card,
            query: "word".into(),
        },
    );
    update_find_settled(
        &mut runtime,
        RepositoryAction::ReplaceQueryChanged {
            card,
            query: "value".into(),
        },
    );
    update_find_settled(
        &mut runtime,
        RepositoryAction::PreserveCaseChanged {
            card,
            enabled: true,
        },
    );
    update_find_settled(
        &mut runtime,
        RepositoryAction::ReplaceMatch { card, all: true },
    );
    assert_eq!(buffer_text(&runtime), "value Value VALUE value");
    update_find_settled(&mut runtime, RepositoryAction::Undo { card });
    assert_eq!(buffer_text(&runtime), "word Word WORD wOrd");
}

#[test]
fn unicode_find_replace_all_is_one_edit_and_renews_matches() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "Straße STRASSE\n");
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    drop(runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "strasse".into(),
    }));
    assert_eq!(runtime.find_total, 2);
    drop(runtime.update(RepositoryAction::ReplaceQueryChanged {
        card,
        query: "road".into(),
    }));
    drop(runtime.update(RepositoryAction::ReplaceMatch { card, all: true }));
    let DocumentState::Editable(document) = &runtime.document else {
        unreachable!()
    };
    assert_eq!(document.content.text(), "road road\n");
    assert!(runtime.is_dirty());
    assert_eq!(runtime.find_total, 0);
    drop(runtime.update(RepositoryAction::CloseFind { card }));
    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(buffer_text(&runtime), "Straße STRASSE\n");
    drop(runtime.update(RepositoryAction::Redo { card }));
    assert_eq!(buffer_text(&runtime), "road road\n");
    assert_eq!(runtime.find_total, 0);
}

#[test]
fn replace_all_preserve_case_keeps_greek_context_and_one_undo() {
    for replacement in ["ΟΣ", "ΟΣ\u{301}"] {
        let card = CardId::new();
        let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "greek.txt", "foo foo");
        drop(runtime.update(RepositoryAction::OpenFind { card }));
        drop(runtime.update(RepositoryAction::FindQueryChanged {
            card,
            query: "foo".into(),
        }));
        drop(runtime.update(RepositoryAction::ReplaceQueryChanged {
            card,
            query: replacement.into(),
        }));
        drop(runtime.update(RepositoryAction::PreserveCaseChanged {
            card,
            enabled: true,
        }));
        drop(runtime.update(RepositoryAction::ReplaceMatch { card, all: true }));
        let expected = replacement.to_lowercase();
        assert_eq!(buffer_text(&runtime), format!("{expected} {expected}"));
        drop(runtime.update(RepositoryAction::Undo { card }));
        assert_eq!(buffer_text(&runtime), "foo foo");
        drop(runtime.update(RepositoryAction::Redo { card }));
        assert_eq!(buffer_text(&runtime), format!("{expected} {expected}"));
    }
}

#[test]
fn compact_dense_find_preserves_all_occurrences_wraps_and_one_undo_replace_all() {
    let card = CardId::new();
    let text = "a".repeat(16 * 1024);
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "dense.txt", &text);
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    drop(runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "a".into(),
    }));
    assert_eq!(runtime.find_total, text.len());
    assert!(runtime.find_matches.retained_bytes() < 1024);
    let allocation = runtime.find_matches.allocation_id();
    drop(runtime.update(RepositoryAction::FindPrevious { card }));
    assert_eq!(runtime.find_index, text.len() - 1);
    assert_eq!(
        runtime
            .find_matches
            .get(runtime.find_index)
            .unwrap()
            .0
            .column,
        text.len() - 1
    );
    drop(runtime.update(RepositoryAction::FindNext { card }));
    assert_eq!(runtime.find_index, 0);
    assert_eq!(runtime.find_matches.allocation_id(), allocation);
    drop(runtime.update(RepositoryAction::ReplaceQueryChanged {
        card,
        query: "b".into(),
    }));
    drop(runtime.update(RepositoryAction::ReplaceMatch { card, all: true }));
    assert_eq!(buffer_text(&runtime), "b".repeat(text.len()));
    assert_eq!(runtime.find_total, 0);
    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(buffer_text(&runtime), text);
    assert_eq!(runtime.find_total, text.len());
    drop(runtime.update(RepositoryAction::Redo { card }));
    assert_eq!(buffer_text(&runtime), "b".repeat(text.len()));
}

fn place_caret(runtime: &mut RepositoryRuntime, cursor: text_editor::Cursor) {
    let DocumentState::Editable(document) = &mut runtime.document else {
        unreachable!()
    };
    document.content.set_cursor(cursor);
}

fn editor_cursor(runtime: &RepositoryRuntime) -> text_editor::Cursor {
    let DocumentState::Editable(document) = &runtime.document else {
        unreachable!()
    };
    document.content.cursor()
}

fn caret(line: usize, column: usize) -> text_editor::Position {
    text_editor::Position { line, column }
}

fn selected(start: text_editor::Position, end: text_editor::Position) -> text_editor::Cursor {
    text_editor::Cursor {
        position: end,
        selection: Some(start),
    }
}

/// Replace all leaves the reader's caret and view on the same text for
/// every replacement path: matches edited one by one, a dense replacement
/// rebuilt on the update thread, and one prepared off it for a large file.
/// Undo then returns the caret to where it was rather than leaving the
/// whole document selected.
#[test]
fn replace_all_keeps_the_caret_and_view_and_undo_restores_the_caret() {
    // 200 matches, 2,000 in 16 KB, and 10,000 in 80 KB.
    for lines in [100, 1_000, 5_000] {
        let card = CardId::new();
        let original = "foo pad foo end\n".repeat(lines);
        let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", &original);
        update_find_settled(&mut runtime, RepositoryAction::OpenFind { card });
        update_find_settled(
            &mut runtime,
            RepositoryAction::FindQueryChanged {
                card,
                query: "foo".into(),
            },
        );
        update_find_settled(
            &mut runtime,
            RepositoryAction::ReplaceQueryChanged {
                card,
                query: "quux".into(),
            },
        );
        assert_eq!(runtime.find_total, lines * 2);
        let line = lines / 2;
        // "foo pad [foo ]end": the second match and the space after it.
        let before = selected(caret(line, 8), caret(line, 12));
        place_caret(&mut runtime, before);
        let DocumentState::Editable(document) = &mut runtime.document else {
            unreachable!()
        };
        let scroll = text_editor::ScrollPosition {
            line: line - 5,
            vertical: 3.0,
            horizontal: 0.0,
        };
        document.content.restore_scroll_position(scroll);

        update_find_settled(
            &mut runtime,
            RepositoryAction::ReplaceMatch { card, all: true },
        );

        assert_eq!(
            buffer_text(&runtime),
            original.replace("foo", "quux"),
            "{lines} lines"
        );
        assert_eq!(
            editor_cursor(&runtime),
            selected(caret(line, 9), caret(line, 14)),
            "the caret stays on the same text ({lines} lines)"
        );
        let DocumentState::Editable(document) = &runtime.document else {
            unreachable!()
        };
        assert_eq!(
            document.content.scroll_position(),
            scroll,
            "the view stays where it was ({lines} lines)"
        );
        assert!(runtime.is_dirty());

        update_find_settled(&mut runtime, RepositoryAction::Undo { card });
        assert_eq!(buffer_text(&runtime), original);
        assert_eq!(
            editor_cursor(&runtime),
            before,
            "Undo restores the caret Replace all started from ({lines} lines)"
        );
        update_find_settled(&mut runtime, RepositoryAction::Redo { card });
        assert_eq!(buffer_text(&runtime), original.replace("foo", "quux"));
    }
}

/// Lines the replacement adds above the caret move it, and the first line
/// in view, down by as many.
#[test]
fn replace_all_carries_the_caret_past_inserted_lines() {
    for lines in [10, 1_000] {
        let card = CardId::new();
        let original = "a-b\n".repeat(lines);
        let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", &original);
        update_find_settled(&mut runtime, RepositoryAction::OpenFind { card });
        update_find_settled(
            &mut runtime,
            RepositoryAction::FindQueryChanged {
                card,
                query: "-".into(),
            },
        );
        update_find_settled(
            &mut runtime,
            RepositoryAction::ReplaceQueryChanged {
                card,
                query: "\n".into(),
            },
        );
        let line = lines / 2;
        place_caret(
            &mut runtime,
            text_editor::Cursor {
                position: caret(line, 3),
                selection: None,
            },
        );
        update_find_settled(
            &mut runtime,
            RepositoryAction::ReplaceMatch { card, all: true },
        );
        assert_eq!(buffer_text(&runtime), original.replace('-', "\n"));
        assert_eq!(
            editor_cursor(&runtime).position,
            caret(line * 2 + 1, 1),
            "{lines} lines"
        );
    }
}

/// Replace edits the selected match and selects the next one after what
/// it inserted, so pressing it again walks the file instead of replacing
/// the replacement. A search that runs off the update thread selects it
/// once it settles.
#[test]
fn replace_selects_the_next_match_after_the_inserted_text() {
    for regex in [false, true] {
        let card = CardId::new();
        let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "foo foo foo");
        update_find_settled(&mut runtime, RepositoryAction::OpenFind { card });
        update_find_settled(
            &mut runtime,
            RepositoryAction::FindOptionsChanged {
                card,
                option: crate::ui_controls::FindOption::Regex,
                enabled: regex,
            },
        );
        update_find_settled(
            &mut runtime,
            RepositoryAction::FindQueryChanged {
                card,
                query: "foo".into(),
            },
        );
        update_find_settled(
            &mut runtime,
            RepositoryAction::ReplaceQueryChanged {
                card,
                query: "foobar".into(),
            },
        );
        assert_eq!(editor_cursor(&runtime), selected(caret(0, 0), caret(0, 3)));

        update_find_settled(
            &mut runtime,
            RepositoryAction::ReplaceMatch { card, all: false },
        );
        assert_eq!(buffer_text(&runtime), "foobar foo foo", "regex: {regex}");
        assert_eq!(
            editor_cursor(&runtime),
            selected(caret(0, 7), caret(0, 10)),
            "regex: {regex}"
        );
        assert_eq!(runtime.find_match_position(), Some((1, 3)));

        update_find_settled(
            &mut runtime,
            RepositoryAction::ReplaceMatch { card, all: false },
        );
        assert_eq!(buffer_text(&runtime), "foobar foobar foo", "regex: {regex}");
        assert_eq!(
            editor_cursor(&runtime),
            selected(caret(0, 14), caret(0, 17))
        );

        // One Undo takes back one Replace and reselects what it replaced.
        update_find_settled(&mut runtime, RepositoryAction::Undo { card });
        assert_eq!(buffer_text(&runtime), "foobar foo foo");
        assert_eq!(editor_cursor(&runtime), selected(caret(0, 7), caret(0, 10)));
    }
}

fn open_regex_replace(runtime: &mut RepositoryRuntime, card: CardId, query: &str, with: &str) {
    update_find_settled(runtime, RepositoryAction::OpenFind { card });
    update_find_settled(
        runtime,
        RepositoryAction::FindOptionsChanged {
            card,
            option: crate::ui_controls::FindOption::Regex,
            enabled: true,
        },
    );
    update_find_settled(
        runtime,
        RepositoryAction::FindQueryChanged {
            card,
            query: query.into(),
        },
    );
    update_find_settled(
        runtime,
        RepositoryAction::ReplaceQueryChanged {
            card,
            query: with.into(),
        },
    );
}

/// An expression that can match empty text matches again right where the
/// replacement ended. Replace passes over that spot instead of replacing
/// at it forever.
#[test]
fn replace_moves_past_an_empty_match_at_the_inserted_text() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "foo\nbar\nbaz");
    open_regex_replace(&mut runtime, card, "$", ";");
    update_find_settled(
        &mut runtime,
        RepositoryAction::ReplaceMatch { card, all: false },
    );
    assert_eq!(buffer_text(&runtime), "foo;\nbar\nbaz");
    assert_eq!(editor_cursor(&runtime).position, caret(1, 3));
    update_find_settled(
        &mut runtime,
        RepositoryAction::ReplaceMatch { card, all: false },
    );
    assert_eq!(buffer_text(&runtime), "foo;\nbar;\nbaz");

    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "a  \nb \nc");
    open_regex_replace(&mut runtime, card, r"\s*$", "");
    for expected in ["a\nb \nc", "a\nb\nc"] {
        update_find_settled(
            &mut runtime,
            RepositoryAction::ReplaceMatch { card, all: false },
        );
        assert_eq!(buffer_text(&runtime), expected);
    }
}

/// A caret at an empty match ends up after what was inserted there, the
/// same whether matches are replaced one by one or the text is rebuilt.
#[test]
fn replace_all_places_a_caret_at_an_empty_match_after_the_insertion() {
    // 10 matches edited one by one, and 300 rebuilt.
    for lines in [10, 300] {
        let card = CardId::new();
        let original = vec!["x"; lines].join("\n");
        let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", &original);
        open_regex_replace(&mut runtime, card, "^", "// ");
        let line = lines / 2;
        place_caret(
            &mut runtime,
            text_editor::Cursor {
                position: caret(line, 0),
                selection: None,
            },
        );
        update_find_settled(
            &mut runtime,
            RepositoryAction::ReplaceMatch { card, all: true },
        );
        assert_eq!(buffer_text(&runtime), vec!["// x"; lines].join("\n"));
        assert_eq!(
            editor_cursor(&runtime).position,
            caret(line, 3),
            "{lines} lines"
        );
    }
}

/// A caret the reader moves while a large replacement is prepared stays on
/// their text rather than being reset.
#[test]
fn prepared_replace_all_keeps_a_caret_moved_while_it_was_prepared() {
    let card = CardId::new();
    let original = "foo pad foo end\n".repeat(5_000);
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", &original);
    update_find_settled(&mut runtime, RepositoryAction::OpenFind { card });
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindQueryChanged {
            card,
            query: "foo".into(),
        },
    );
    update_find_settled(
        &mut runtime,
        RepositoryAction::ReplaceQueryChanged {
            card,
            query: "quux".into(),
        },
    );
    let callback = find_output(runtime.update(RepositoryAction::ReplaceMatch { card, all: true }));
    let moved = text_editor::Cursor {
        position: caret(2_500, 15),
        selection: None,
    };
    place_caret(&mut runtime, moved);
    let task = runtime.update(callback);
    settle_find_tasks(&mut runtime, task);
    assert_eq!(buffer_text(&runtime), original.replace("foo", "quux"));
    assert_eq!(editor_cursor(&runtime), moved);
    update_find_settled(&mut runtime, RepositoryAction::Undo { card });
    assert_eq!(editor_cursor(&runtime), moved);
}

/// A replacement equal to the match changes nothing but still moves on.
#[test]
fn replace_with_the_same_text_still_advances() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "foo foo");
    update_find_settled(&mut runtime, RepositoryAction::OpenFind { card });
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindQueryChanged {
            card,
            query: "foo".into(),
        },
    );
    update_find_settled(
        &mut runtime,
        RepositoryAction::ReplaceQueryChanged {
            card,
            query: "foo".into(),
        },
    );
    update_find_settled(
        &mut runtime,
        RepositoryAction::ReplaceMatch { card, all: false },
    );
    assert_eq!(buffer_text(&runtime), "foo foo");
    assert!(!runtime.is_dirty());
    assert_eq!(editor_cursor(&runtime), selected(caret(0, 4), caret(0, 7)));
}

/// After the reader moves the caret, Replace first selects the next match
/// from there rather than editing one that is no longer on screen; Next
/// and Previous likewise step from the caret. A match the reader selected
/// themselves is the one they step from.
#[test]
fn find_steps_and_replace_start_from_a_caret_the_reader_moved() {
    let card = CardId::new();
    let (mut runtime, _) =
        RepositoryRuntime::open_fixture(card, "notes.txt", "foo foo foo foo\nfoo\n");
    update_find_settled(&mut runtime, RepositoryAction::OpenFind { card });
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindQueryChanged {
            card,
            query: "foo".into(),
        },
    );
    update_find_settled(
        &mut runtime,
        RepositoryAction::ReplaceQueryChanged {
            card,
            query: "bar".into(),
        },
    );
    assert_eq!(runtime.find_match_position(), Some((0, 5)));
    let moved = text_editor::Cursor {
        position: caret(0, 9),
        selection: None,
    };

    place_caret(&mut runtime, moved);
    update_find_settled(&mut runtime, RepositoryAction::FindNext { card });
    assert_eq!(
        editor_cursor(&runtime),
        selected(caret(0, 12), caret(0, 15))
    );
    assert_eq!(runtime.find_match_position(), Some((3, 5)));

    place_caret(&mut runtime, moved);
    update_find_settled(&mut runtime, RepositoryAction::FindPrevious { card });
    assert_eq!(editor_cursor(&runtime), selected(caret(0, 8), caret(0, 11)));
    assert_eq!(runtime.find_match_position(), Some((2, 5)));

    // Before the first match, Previous wraps to the last one.
    place_caret(
        &mut runtime,
        text_editor::Cursor {
            position: caret(0, 0),
            selection: None,
        },
    );
    update_find_settled(&mut runtime, RepositoryAction::FindPrevious { card });
    assert_eq!(runtime.find_match_position(), Some((4, 5)));

    // A match selected by hand, backwards, is where stepping starts.
    place_caret(&mut runtime, selected(caret(0, 7), caret(0, 4)));
    update_find_settled(&mut runtime, RepositoryAction::FindNext { card });
    assert_eq!(runtime.find_match_position(), Some((2, 5)));

    place_caret(&mut runtime, moved);
    update_find_settled(
        &mut runtime,
        RepositoryAction::ReplaceMatch { card, all: false },
    );
    assert_eq!(
        buffer_text(&runtime),
        "foo foo foo foo\nfoo\n",
        "the first press only shows the match it would replace"
    );
    assert_eq!(
        editor_cursor(&runtime),
        selected(caret(0, 12), caret(0, 15))
    );
    update_find_settled(
        &mut runtime,
        RepositoryAction::ReplaceMatch { card, all: false },
    );
    assert_eq!(buffer_text(&runtime), "foo foo foo bar\nfoo\n");
    assert_eq!(editor_cursor(&runtime), selected(caret(1, 0), caret(1, 3)));
}

#[test]
fn replace_field_enter_replaces_and_ctrl_or_ctrl_alt_enter_replaces_all() {
    let card = CardId::new();
    let press = |modifiers: keyboard::Modifiers, key: keyboard::key::Named| {
        super::replace_field_key(
            card,
            false,
            &keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(key),
                modified_key: keyboard::Key::Named(key),
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers,
                text: None,
                repeat: false,
            },
        )
    };
    let enter = keyboard::key::Named::Enter;
    assert!(matches!(
        press(keyboard::Modifiers::empty(), enter),
        Some(RepositoryAction::ReplaceMatch { all: false, .. })
    ));
    for modifiers in [
        keyboard::Modifiers::CTRL,
        keyboard::Modifiers::CTRL | keyboard::Modifiers::ALT,
        keyboard::Modifiers::LOGO,
    ] {
        assert!(
            matches!(
                press(modifiers, enter),
                Some(RepositoryAction::ReplaceMatch { all: true, .. })
            ),
            "{modifiers:?}"
        );
    }
    assert!(matches!(
        press(keyboard::Modifiers::SHIFT, enter),
        Some(RepositoryAction::FindPrevious { .. })
    ));
    assert!(press(keyboard::Modifiers::ALT, enter).is_none());
    assert!(matches!(
        press(keyboard::Modifiers::empty(), keyboard::key::Named::Escape),
        Some(RepositoryAction::CloseFind { .. })
    ));
    assert!(press(keyboard::Modifiers::empty(), keyboard::key::Named::Tab).is_none());
}

/// Ctrl+H opens Find with its Replace row. With the query seeded from the
/// selection, the Replace field takes the keyboard; otherwise the query
/// still has to be typed and Find keeps it.
#[test]
fn open_replace_shows_the_replace_row_and_focuses_what_is_next_to_type() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "foo bar foo");
    drop(runtime.update(RepositoryAction::OpenReplace { card }));
    assert!(runtime.find_is_open());
    assert!(runtime.replace_open);
    assert_eq!(runtime.last_editor_input, EditorInput::Find);
    drop(runtime.update(RepositoryAction::CloseFind { card }));

    place_caret(&mut runtime, selected(caret(0, 0), caret(0, 3)));
    drop(runtime.update(RepositoryAction::OpenReplace { card }));
    assert!(runtime.replace_open);
    assert_eq!(runtime.find_query, "foo");
    assert_eq!(runtime.last_editor_input, EditorInput::Replace);
    assert_eq!(
        runtime.loaded_focus_target(card),
        Some(replace_focus_id(card))
    );
}

fn large_unicode_replacement_fixture() -> (CardId, RepositoryRuntime, String) {
    let card = CardId::new();
    let original = "λa𝄞\r\n".repeat(10_000);
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "unicode.txt", &original);
    update_find_settled(&mut runtime, RepositoryAction::OpenFind { card });
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindOptionsChanged {
            card,
            option: crate::ui_controls::FindOption::Regex,
            enabled: true,
        },
    );
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindQueryChanged {
            card,
            query: "λ(a)𝄞".into(),
        },
    );
    update_find_settled(
        &mut runtime,
        RepositoryAction::ReplaceQueryChanged {
            card,
            query: "$1β".into(),
        },
    );
    assert_eq!(runtime.find_total, 10_000);
    (card, runtime, original)
}

#[test]
fn large_replace_planning_keeps_edits_live_and_rejects_obsolete_output() {
    let (card, mut runtime, original) = large_unicode_replacement_fixture();
    use cosmic::iced::futures::{FutureExt, StreamExt};
    // Drop the pause sender before the executor on unwind so its blocking
    // worker always leaves the pause before runtime teardown waits for it.
    let executor = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    runtime.find_replacement_pause = Some((entered_tx, release_rx));
    text_editor::take_text_call_count();
    let held = runtime.update(RepositoryAction::ReplaceMatch { card, all: true });
    assert!(runtime.find_replacement.is_some());
    assert_eq!(
        text_editor::take_text_call_count(),
        0,
        "admission must capture immutable lines without serializing on UI"
    );
    assert_eq!(buffer_text(&runtime), original);
    let mut stream = iced::runtime::task::into_stream(held).unwrap();
    let admitted = Instant::now();
    executor.block_on(std::future::poll_fn(|cx| {
        assert!(stream.next().poll_unpin(cx).is_pending());
        if entered_rx.try_recv().is_ok() {
            return std::task::Poll::Ready(());
        }
        assert!(admitted.elapsed() < std::time::Duration::from_secs(5));
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    }));
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.content.set_cursor(text_editor::Cursor {
            position: text_editor::Position { line: 0, column: 0 },
            selection: None,
        });
    }
    let edited = runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('z')),
    });
    assert!(
        runtime
            .find_replacement
            .as_ref()
            .unwrap()
            .cancellation
            .is_cancelled()
    );
    release_tx.send(()).unwrap();
    let released = Instant::now();
    let completion = executor.block_on(std::future::poll_fn(|cx| {
        if let std::task::Poll::Ready(completion) = stream.next().poll_unpin(cx) {
            return std::task::Poll::Ready(completion);
        }
        assert!(
            released.elapsed() < std::time::Duration::from_secs(5),
            "replacement fixture did not complete after release"
        );
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    }));
    let iced::runtime::Action::Output(callback) = completion.unwrap() else {
        panic!("replacement completion");
    };
    assert!(matches!(
        &callback,
        RepositoryAction::FindReplacementLoaded {
            result: Ok(None),
            ..
        }
    ));
    drop(runtime.update(callback));
    settle_find_tasks(&mut runtime, edited);
    assert_eq!(buffer_text(&runtime), format!("z{original}"));
    assert!(runtime.find_replacement.is_none());
    update_find_settled(&mut runtime, RepositoryAction::Undo { card });
    assert_eq!(buffer_text(&runtime), original);
}

#[test]
fn prepared_replace_result_is_revision_and_intent_fenced_and_one_unicode_undo() {
    let (card, mut runtime, original) = large_unicode_replacement_fixture();
    let task = runtime.update(RepositoryAction::ReplaceMatch { card, all: true });
    let obsolete = find_output(task);
    assert_eq!(
        buffer_text(&runtime),
        original,
        "worker completion alone cannot mutate native state"
    );
    update_find_settled(
        &mut runtime,
        RepositoryAction::ReplaceQueryChanged {
            card,
            query: "$1γ".into(),
        },
    );
    drop(runtime.update(obsolete));
    assert_eq!(
        buffer_text(&runtime),
        original,
        "already-completed output retains its original replacement intent"
    );
    let task = runtime.update(RepositoryAction::ReplaceMatch { card, all: true });
    assert_eq!(buffer_text(&runtime), original);
    settle_find_tasks(&mut runtime, task);
    let expected = "aγ\r\n".repeat(10_000);
    assert_eq!(buffer_text(&runtime), expected);
    assert!(runtime.find_replacement.is_none());
    update_find_settled(&mut runtime, RepositoryAction::Undo { card });
    assert_eq!(buffer_text(&runtime), original);
    update_find_settled(&mut runtime, RepositoryAction::Redo { card });
    assert_eq!(buffer_text(&runtime), expected);
}

#[test]
fn closed_or_replaced_runtime_rejects_prepared_replace_callback() {
    let (card, mut runtime, original) = large_unicode_replacement_fixture();
    let task = runtime.update(RepositoryAction::ReplaceMatch { card, all: true });
    let callback = find_output(task);
    update_find_settled(&mut runtime, RepositoryAction::CloseFind { card });
    drop(runtime.update(callback.clone()));
    assert_eq!(buffer_text(&runtime), original);
    assert!(runtime.find_replacement.is_none());
    let (mut successor, _) = RepositoryRuntime::open_fixture(card, "unicode.txt", &original);
    drop(successor.update(callback));
    assert_eq!(buffer_text(&successor), original);
}

#[test]
fn even_small_regex_search_runs_off_update_thread_without_changing_greedy_matches() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "regex.txt", "AAAA");
    update_find_settled(&mut runtime, RepositoryAction::OpenFind { card });
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindOptionsChanged {
            card,
            option: crate::ui_controls::FindOption::Regex,
            enabled: true,
        },
    );
    let task = runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "A.*|A".into(),
    });
    assert_eq!(runtime.find_total, 0);
    assert!(runtime.find_active.is_some());
    settle_find_tasks(&mut runtime, task);
    assert_eq!(runtime.find_total, 1);
    assert_eq!(runtime.find_matches.get(0).unwrap().1.column, 4);
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindQueryChanged {
            card,
            query: ".*[^A-Z]|[A-Z]".into(),
        },
    );
    assert_eq!(runtime.find_total, 4);
}

#[test]
fn shared_find_preferences_dispatch_refreshed_regex_results() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "a1 a.");
    update_find_settled(&mut runtime, RepositoryAction::OpenFind { card });
    update_find_settled(
        &mut runtime,
        RepositoryAction::FindQueryChanged {
            card,
            query: "a.".into(),
        },
    );
    assert_eq!(runtime.find_total, 1);
    let mut options = runtime.find_preferences().0;
    options.regex = true;
    let task = runtime.update_find_preferences(card, options, true);
    assert_eq!(runtime.find_total, 0);
    assert!(runtime.find_active.is_some());
    settle_find_tasks(&mut runtime, task);
    assert_eq!(runtime.find_total, 2);
    assert_eq!(runtime.find_preferences(), (options, true));
}

#[test]
fn find_navigation_reuses_cached_match_storage_and_open_starts_from_selection() {
    let card = CardId::new();
    let (mut runtime, _) =
        RepositoryRuntime::open_fixture(card, "notes.txt", "alpha alpha alpha\n");
    assert_eq!(runtime.select_text_match("alpha", 1), Some(3));
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    assert_eq!(runtime.find_index, 1);
    let cached = runtime.find_matches.allocation_id();
    for _ in 0..100 {
        drop(runtime.update(RepositoryAction::FindNext { card }));
        assert_eq!(runtime.find_matches.allocation_id(), cached);
        drop(runtime.update(RepositoryAction::FindPrevious { card }));
        assert_eq!(runtime.find_matches.allocation_id(), cached);
        assert_eq!(runtime.find_index, 1);
    }
}

pub(super) fn settle_find_tasks(runtime: &mut RepositoryRuntime, task: Task<RepositoryAction>) {
    use cosmic::iced::futures::StreamExt;
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            let mut pending = vec![task];
            while let Some(task) = pending.pop() {
                let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                    continue;
                };
                while let Some(action) = stream.next().await {
                    if let iced::runtime::Action::Output(action) = action {
                        assert!(matches!(
                            &action,
                            RepositoryAction::FindLoaded { .. }
                                | RepositoryAction::DiffFindLoaded { .. }
                                | RepositoryAction::FindReplacementLoaded { .. }
                        ));
                        pending.push(runtime.update(action));
                    }
                }
            }
        });
}

fn update_find_settled(runtime: &mut RepositoryRuntime, action: RepositoryAction) {
    let task = runtime.update(action);
    settle_find_tasks(runtime, task);
}

fn find_output(task: Task<RepositoryAction>) -> RepositoryAction {
    use cosmic::iced::futures::StreamExt;
    let mut stream = iced::runtime::task::into_stream(task).expect("find worker");
    let output = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(stream.next())
        .unwrap();
    let iced::runtime::Action::Output(action) = output else {
        panic!("find output");
    };
    action
}

#[test]
fn large_find_fences_superseded_queries_reuses_snapshot_and_rejects_closed_results() {
    let card = CardId::new();
    let (mut runtime, _) =
        RepositoryRuntime::open_fixture(card, "notes.txt", &"alpha beta\r\n".repeat(3000));
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    let first = runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "alpha".into(),
    });
    assert_eq!(
        runtime.find_total, 0,
        "large queries must leave the UI thread"
    );
    let snapshot = Arc::clone(&runtime.find_snapshot.as_ref().unwrap().2);
    drop(runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "beta".into(),
    }));
    assert!(
        runtime
            .find_active
            .as_ref()
            .unwrap()
            .cancellation
            .is_cancelled()
    );
    // Retire the only outstanding worker before the latest query gets one.
    let latest = runtime.update(find_output(first));
    assert!(Arc::ptr_eq(
        &snapshot,
        &runtime.find_snapshot.as_ref().unwrap().2
    ));
    assert_eq!(runtime.find_total, 0);
    drop(runtime.update(find_output(latest)));
    assert_eq!(runtime.find_total, 3000);
    let cached = runtime.find_matches.allocation_id();
    drop(runtime.update(RepositoryAction::FindNext { card }));
    assert_eq!(runtime.find_matches.allocation_id(), cached);
    assert!(runtime.find_active.is_none());

    let DocumentState::Editable(document) = &mut runtime.document else {
        unreachable!();
    };
    document.content.set_cursor(text_editor::Cursor {
        position: text_editor::Position { line: 0, column: 0 },
        selection: None,
    });
    document.apply(text_editor::Action::Edit(text_editor::Edit::Insert('x')));
    runtime.push_lsp_change(None);
    let revised = runtime.find_task(card);
    assert_eq!(
        runtime.find_index, 1,
        "pending searches preserve the selected occurrence"
    );
    drop(runtime.update(find_output(revised)));
    assert_eq!(runtime.find_total, 3000);
    assert_eq!(runtime.find_index, 1);

    let closed = runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "alpha".into(),
    });
    drop(runtime.update(RepositoryAction::CloseFind { card }));
    drop(runtime.update(find_output(closed)));
    assert_eq!(runtime.find_total, 0);
    assert!(runtime.find_matches.is_empty());
    assert!(runtime.find_snapshot.is_none());
    assert!(runtime.find_active.is_none());
}

#[test]
fn large_find_rejects_a_result_for_the_previous_document_revision() {
    let card = CardId::new();
    let (mut runtime, _) =
        RepositoryRuntime::open_fixture(card, "notes.txt", &"alpha beta\n".repeat(3000));
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    let old = runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "alpha".into(),
    });
    let snapshot = Arc::clone(&runtime.find_snapshot.as_ref().unwrap().2);
    let DocumentState::Editable(document) = &mut runtime.document else {
        unreachable!();
    };
    // A buffer edit delivered outside the find bar (such as completion or
    // discard) must invalidate a worker as well as its displayed matches.
    document.content.perform(text_editor::Action::SelectAll);
    document.apply(text_editor::Action::Edit(text_editor::Edit::Paste(
        Arc::new("beta gamma\n".repeat(3000)),
    )));
    let current = runtime.update(find_output(old));
    assert!(!Arc::ptr_eq(
        &snapshot,
        &runtime.find_snapshot.as_ref().unwrap().2
    ));
    assert_eq!(runtime.find_total, 0);
    drop(runtime.update(find_output(current)));
    assert_eq!(runtime.find_total, 0);
    assert!(runtime.find_matches.is_empty());
    assert!(runtime.find_active.is_none());
}

#[test]
fn large_find_rejects_a_completed_result_from_a_replaced_card_runtime() {
    let card = CardId::new();
    let (mut old, _) = RepositoryRuntime::open_fixture(card, "notes.txt", &"alpha\n".repeat(3000));
    drop(old.update(RepositoryAction::OpenFind { card }));
    let old_task = old.update(RepositoryAction::FindQueryChanged {
        card,
        query: "alpha".into(),
    });
    // Completion can already be in the application's event queue when
    // Retry replaces a clean repository runtime under the same card ID.
    let old_output = find_output(old_task);
    drop(old);

    let (mut replacement, _) =
        RepositoryRuntime::open_fixture(card, "notes.txt", &"alpha beta\n".repeat(3000));
    drop(replacement.update(RepositoryAction::OpenFind { card }));
    let current = replacement.update(RepositoryAction::FindQueryChanged {
        card,
        query: "beta".into(),
    });
    let ticket = replacement.find_active.as_ref().unwrap().ticket;
    drop(replacement.update(old_output));
    assert_eq!(replacement.find_active.as_ref().unwrap().ticket, ticket);
    assert!(replacement.find_matches.is_empty());
    assert_eq!(replacement.find_total, 0);

    drop(replacement.update(find_output(current)));
    assert_eq!(replacement.find_total, 3000);
    assert_eq!(replacement.find_matches.get(0).unwrap().0.column, 6);
    assert!(replacement.find_active.is_none());
}

#[test]
fn returning_from_diff_to_edit_preserves_the_visible_source_line() {
    let card = CardId::new();
    let (mut runtime, _) =
        RepositoryRuntime::open_fixture(card, "notes.txt", "line\n".repeat(100).as_str());
    runtime.source_surface = SourceSurface::Diff;
    let mut model = model_with(1);
    model.inline_rows = (0..100)
        .map(|line| InlineDiffRow {
            old_line: Some(line + 1),
            new_line: Some(line + 1),
            text: "line".into(),
            kind: DiffRowKind::Context,
            changed: Vec::new(),
        })
        .collect();
    runtime.set_diff_state(
        runtime.diff_basis.clone(),
        DiffState::ready(staged_text_diff(model)),
    );
    drop(runtime.update(RepositoryAction::DiffViewport {
        card,
        offset: 30.0 * DIFF_ROW_HEIGHT,
        height: 300.0,
        horizontal: 0.0,
        user_initiated: true,
    }));
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: false,
    }));
    assert_eq!(runtime.viewports.editor.line, 30);
    assert_eq!(runtime.source_surface, SourceSurface::Editor);
}

#[test]
fn changing_the_buffer_under_find_renews_the_count_it_reports() {
    let card = CardId::new();
    let (mut runtime, _) =
        RepositoryRuntime::open_fixture(card, "notes.txt", "alpha alpha alpha\n");
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new("alpha ".into()))),
    }));
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    drop(runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "alpha".into(),
    }));
    assert_eq!(runtime.find_total, 4);
    drop(runtime.update(RepositoryAction::FindPrevious { card }));
    assert_eq!(runtime.find_index, 3);

    // Discarding rebuilds the buffer behind the open strip: one of the
    // four occurrences it was counting no longer exists.
    drop(runtime.update(RepositoryAction::DiscardEdits { card }));
    assert_eq!(
        runtime.find_total, 3,
        "a stale total keeps claiming matches the buffer no longer has"
    );
    assert!(
        runtime.find_index < runtime.find_total,
        "the selected occurrence must stay inside the total"
    );
    let DocumentState::Editable(document) = &runtime.document else {
        unreachable!();
    };
    assert_eq!(document.content.cursor().position.column, 17);
    assert!(
        document.content.selection().is_none(),
        "refreshing matches preserves the clamped editing caret instead of selecting another occurrence"
    );
    drop(runtime.update(RepositoryAction::FindNext { card }));
    let DocumentState::Editable(document) = &runtime.document else {
        unreachable!();
    };
    assert_eq!(
        document.content.selection().as_deref(),
        Some("alpha"),
        "explicit Find navigation still selects the next occurrence"
    );
}

#[test]
fn an_empty_query_counts_nothing_and_selects_nothing() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "alpha beta\n");
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    drop(runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "alpha".into(),
    }));
    assert_eq!(runtime.find_total, 1);

    drop(runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "   ".into(),
    }));
    assert_eq!(runtime.find_total, 0);
    assert_eq!(runtime.find_index, 0);
    let DocumentState::Editable(document) = &runtime.document else {
        unreachable!();
    };
    assert_eq!(
        document.content.cursor().selection,
        None,
        "a query the user cleared leaves nothing highlighted behind it"
    );
}
#[test]
fn sidebar_working_diff_opens_exact_status_without_a_file_list_refresh() {
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "old\n", "working\n");
    let generation = runtime.file_list_generation;
    let file = RepositoryFile {
        path: "new-name.txt".into(),
        staged: true,
        staged_old_path: Some(OldPath::Renamed("old-name.txt".into())),
        ..Default::default()
    };
    drop(runtime.update(RepositoryAction::OpenWorkingDiff {
        card,
        file,
        basis: DiffBasis::HeadToIndex,
    }));
    assert_eq!(runtime.file_list_generation, generation);
    assert_eq!(
        runtime.selected.as_ref().unwrap().path,
        Path::new("new-name.txt")
    );
    assert_eq!(
        runtime.comparison_old_path(),
        Some(PathBuf::from("old-name.txt"))
    );
    assert_eq!(runtime.source_surface, SourceSurface::Diff);
    assert!(matches!(
        runtime.diff_state(&DiffBasis::HeadToIndex),
        Some(DiffState::Loading { .. })
    ));
}

/// A copy reads its source for the diff, but the source is a file of its
/// own: unstaging the copy must not also reset the source's index entry,
/// which can hold a deliberately staged version nothing else keeps.
#[test]
fn a_copy_compares_against_its_source_but_mutates_only_itself() {
    let card = CardId::new();
    for (old_path, mutated_source) in [
        (OldPath::Copied("source.txt".into()), None),
        (
            OldPath::Renamed("source.txt".into()),
            Some(Path::new("source.txt")),
        ),
    ] {
        let (mut runtime, _) = working_diff_runtime(card, "old\n", "working\n");
        drop(runtime.update(RepositoryAction::OpenWorkingDiff {
            card,
            file: RepositoryFile {
                path: "copy.txt".into(),
                staged: true,
                staged_old_path: Some(old_path.clone()),
                ..Default::default()
            },
            basis: DiffBasis::HeadToIndex,
        }));
        assert_eq!(
            runtime.comparison_old_path(),
            Some(PathBuf::from("source.txt")),
            "{old_path:?}"
        );
        let selection = runtime
            .selected_staging_selection(false)
            .expect("the staged path can be unstaged");
        assert_eq!(selection.path.as_path(), Path::new("copy.txt"));
        assert_eq!(
            selection.old_path.as_ref().map(|path| path.as_path()),
            mutated_source,
            "{old_path:?}"
        );
    }
}

#[test]
fn a_copy_source_keeps_its_own_row() {
    let files = listed_files(
        b"H source.md\0H copy.md\0",
        b"2 C. N... 100644 100644 100644 a b C100 copy.md\0source.md\0",
    );
    assert_eq!(
        files
            .iter()
            .map(|file| file.path.as_path())
            .collect::<Vec<_>>(),
        vec![Path::new("copy.md"), Path::new("source.md")]
    );
    assert_eq!(
        files[0].staged_old_path,
        Some(OldPath::Copied("source.md".into()))
    );
}

const AGENT_REPLY: &str = "\
## Summary

The build failed because the **cache key** ignored `Cargo.lock`:

1. CI restored a stale target directory.
2. The linker picked up an old object.

```sh
cargo clean
```
";

async fn context_menu_paste_reply(
    runtime: &mut RepositoryRuntime,
    card: CardId,
    before_reply: impl FnOnce(&mut RepositoryRuntime),
) -> RepositoryAction {
    use iced::futures::StreamExt;
    use iced::runtime::{Action, clipboard, task};

    let task = runtime.update(RepositoryAction::Clipboard {
        card,
        op: ClipboardOp::Paste,
    });
    let mut stream = task::into_stream(task).expect("paste starts a clipboard task");
    let Some(Action::Clipboard(clipboard::Action::Read { channel, .. })) = stream.next().await
    else {
        panic!("paste requests clipboard text");
    };
    before_reply(runtime);
    channel.send(Ok(Some("pasted ".into()))).unwrap();
    let Some(Action::Output(reply)) = stream.next().await else {
        panic!("the clipboard read produces a paste reply");
    };
    reply
}

#[tokio::test]
async fn context_menu_paste_updates_the_current_buffer() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "first\n");
    drop(runtime.take_lsp_intents());
    move_to_start(&mut runtime, card);

    let reply = context_menu_paste_reply(&mut runtime, card, |_| {}).await;
    drop(runtime.update(reply));
    assert_eq!(runtime.editor_text().as_deref(), Some("pasted first\n"));

    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(runtime.editor_text().as_deref(), Some("first\n"));
}

#[tokio::test]
async fn context_menu_paste_drops_a_reply_after_the_buffer_is_replaced() {
    fn open(runtime: &mut RepositoryRuntime, card: CardId, path: &str, text: &str) {
        drop(runtime.update(RepositoryAction::OpenFile {
            card,
            path: path.into(),
        }));
        drop(runtime.update(RepositoryAction::FileLoaded {
            identity: runtime.current_identity(card, path.into()),
            result: Ok(LoadedFile {
                source: path.into(),
                content: FileContent::Editable {
                    text: text.into(),
                    content_hash: blake3::hash(text.as_bytes()),
                    markdown: false,
                },
            }),
        }));
        assert_eq!(runtime.editor_text().as_deref(), Some(text));
    }

    // The path check alone would let a late reply edit the re-opened source.
    for (path, text) in [("other.txt", "second\n"), ("notes.txt", "first\n")] {
        let card = CardId::new();
        let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "first\n");
        let reply = context_menu_paste_reply(&mut runtime, card, |runtime| {
            open(runtime, card, "other.txt", "second\n");
            if path == "notes.txt" {
                open(runtime, card, path, text);
            }
        })
        .await;
        drop(runtime.update(reply));
        assert_eq!(runtime.editor_text().as_deref(), Some(text), "{path}");
    }
}

fn paste(runtime: &mut RepositoryRuntime, card: CardId, text: &str) {
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Paste(std::sync::Arc::new(
            text.into(),
        ))),
    }));
}

/// Lets the edit debounce fire as though typing had stopped long enough ago.
fn settle(runtime: &mut RepositoryRuntime, card: CardId) {
    let ticket = runtime
        .markdown_debounce
        .timer
        .expect("an edit to a nameless buffer arms the debounce");
    runtime.markdown_debounce.deadline = None;
    drop(runtime.update(RepositoryAction::MarkdownDue { card, ticket }));
}

fn editable(runtime: &RepositoryRuntime) -> &EditorDocument {
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("the fixture opens an editable buffer");
    };
    document
}

fn highlight_token(runtime: &RepositoryRuntime) -> String {
    editable(runtime)
        .highlighter(crate::settings::SyntaxTheme::Auto, true)
        .token
}

#[test]
fn a_nameless_buffer_reads_as_its_content_once_typing_settles_never_per_frame() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "Untitled", "");
    assert!(!editable(&runtime).markdown);
    assert_eq!(runtime.language_offer(), Some((false, None)));
    // It holds the Markdown grammar it may turn to, so that turning never
    // loads it on the UI thread.
    assert!(editable(&runtime)._markdown_grammar.is_some());

    // Pasting a reply in pieces, in the edit surface, reads nothing yet: the
    // language waits for the debounce, which is armed even though nothing
    // parsed is on screen.
    let (head, tail) = AGENT_REPLY.split_at(AGENT_REPLY.len() / 2);
    paste(&mut runtime, card, head);
    paste(&mut runtime, card, tail);
    assert_eq!(runtime.markdown_mode, MarkdownMode::Edit);
    assert_eq!(editable(&runtime).inferences, 0);
    assert!(runtime.markdown_debounce.timer.is_some());

    // Drawing, however often, never infers: the view only reads the result.
    for _ in 0..3 {
        drop(view(card, &runtime));
        drop(selected_file_toolbar(card, &runtime));
        assert_eq!(highlight_token(&runtime), "txt");
    }
    assert_eq!(editable(&runtime).inferences, 0);

    // Plain text until then, which wraps as prose as Markdown will.
    assert!(editable(&runtime).is_prose());
    settle(&mut runtime, card);
    assert_eq!(editable(&runtime).inferences, 1);
    assert!(editable(&runtime).markdown);
    // Edit-mode highlighting and prose wrapping follow the same language as
    // the preview.
    assert_eq!(highlight_token(&runtime), "md");
    assert!(editable(&runtime).is_prose());
    // Edit mode does not pay for the preview's parse.
    assert!(editable(&runtime).markdown_items.is_empty());

    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert!(!editable(&runtime).markdown_items.is_empty());
    for _ in 0..3 {
        drop(view(card, &runtime));
    }
    assert_eq!(
        editable(&runtime).inferences,
        1,
        "nothing changed to re-read"
    );
}

#[test]
fn a_markdown_buffer_holds_while_an_edit_is_half_typed() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "Untitled", "");
    paste(&mut runtime, card, AGENT_REPLY);
    settle(&mut runtime, card);
    assert!(editable(&runtime).markdown);

    // Select everything and start a new reply: the unclosed emphasis and
    // the lone heading would not have made plain text Markdown, but they
    // keep a Markdown buffer Markdown.
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::SelectAll,
    }));
    paste(&mut runtime, card, "# Plan\n\nThe **ca");
    settle(&mut runtime, card);
    assert!(editable(&runtime).markdown);

    // Prose with no Markdown left in it is plain text again.
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::SelectAll,
    }));
    paste(&mut runtime, card, "Remember to call the dentist.\n");
    settle(&mut runtime, card);
    assert!(!editable(&runtime).markdown);
    assert_eq!(highlight_token(&runtime), "txt");
    assert!(editable(&runtime).is_prose());
}

#[test]
fn a_chosen_language_wins_over_the_content_and_outlives_a_reload() {
    let card = CardId::new();
    let (mut runtime, identity) = RepositoryRuntime::open_fixture(card, "Untitled", AGENT_REPLY);
    // The load inferred the language on its worker; the fixture says plain,
    // so the runtime keeps what the load reported until an edit.
    drop(runtime.update(RepositoryAction::ChooseLanguage {
        card,
        language: Some(DocumentLanguage::PlainText),
    }));
    assert!(!editable(&runtime).markdown);
    assert_eq!(highlight_token(&runtime), "txt");
    // Chosen plain text is prose, and wraps as prose does.
    assert!(editable(&runtime).is_prose());
    assert_eq!(
        runtime.language_offer(),
        Some((false, Some(DocumentLanguage::PlainText)))
    );

    // Edits no longer arm inference, and the debounce reads nothing.
    let before = editable(&runtime).inferences;
    paste(&mut runtime, card, "\n| a | b |\n|---|---|\n");
    assert!(!editable(&runtime).language_stale());
    if let Some(ticket) = runtime.markdown_debounce.timer {
        runtime.markdown_debounce.deadline = None;
        drop(runtime.update(RepositoryAction::MarkdownDue { card, ticket }));
    }
    assert_eq!(editable(&runtime).inferences, before);
    assert!(!editable(&runtime).markdown);

    // The choice belongs to the file, so the buffer it reloads into keeps it.
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity,
        result: Ok(LoadedFile {
            source: PathBuf::from("Untitled"),
            content: FileContent::Editable {
                text: AGENT_REPLY.into(),
                content_hash: blake3::hash(AGENT_REPLY.as_bytes()),
                markdown: true,
            },
        }),
    }));
    assert!(!editable(&runtime).markdown);
    assert_eq!(
        runtime.language_choice(Path::new("Untitled")),
        Some(DocumentLanguage::PlainText)
    );

    // Markdown, chosen, previews at once.
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert!(editable(&runtime).markdown_items.is_empty());
    drop(runtime.update(RepositoryAction::ChooseLanguage {
        card,
        language: Some(DocumentLanguage::Markdown),
    }));
    assert!(editable(&runtime).markdown);
    assert!(!editable(&runtime).markdown_items.is_empty());

    // Automatic hands it back to the content, read straight away.
    drop(runtime.update(RepositoryAction::ChooseLanguage {
        card,
        language: None,
    }));
    assert_eq!(runtime.language_offer(), Some((true, None)));
    assert_eq!(runtime.language_choice(Path::new("Untitled")), None);
}

#[test]
fn a_named_buffer_offers_no_language_and_highlights_by_its_name() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", AGENT_REPLY);
    assert_eq!(runtime.language_offer(), None);
    assert!(editable(&runtime)._markdown_grammar.is_none());
    drop(runtime.update(RepositoryAction::ChooseLanguage {
        card,
        language: Some(DocumentLanguage::Markdown),
    }));
    assert!(!editable(&runtime).markdown);
    assert_eq!(runtime.language_choice(Path::new("notes.txt")), None);
    paste(&mut runtime, card, "x");
    assert!(!editable(&runtime).language_stale());
    assert_eq!(highlight_token(&runtime), "txt");

    // A README is Markdown by name, and now highlights as Markdown too.
    let (runtime, identity) = RepositoryRuntime::selection_fixture(card, "README");
    let mut runtime = runtime;
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity,
        result: Ok(LoadedFile {
            source: PathBuf::from("README"),
            content: FileContent::Editable {
                text: "# Title\n".into(),
                content_hash: blake3::hash(b"# Title\n"),
                markdown: true,
            },
        }),
    }));
    assert_eq!(runtime.language_offer(), None);
    assert_eq!(highlight_token(&runtime), "md");
}

#[test]
fn a_fresh_read_of_a_markdown_buffer_holds_it_as_an_edit_would() {
    let card = CardId::new();
    let (mut runtime, identity) = RepositoryRuntime::open_fixture(card, "NOTES", "");
    paste(&mut runtime, card, AGENT_REPLY);
    settle(&mut runtime, card);
    assert!(editable(&runtime).markdown);
    let reload = |runtime: &mut RepositoryRuntime, text: &str| {
        drop(runtime.update(RepositoryAction::FileLoaded {
            identity: identity.clone(),
            result: Ok(LoadedFile {
                source: PathBuf::from("NOTES"),
                content: FileContent::Editable {
                    text: text.into(),
                    content_hash: blake3::hash(text.as_bytes()),
                    // What the worker reads from the text alone.
                    markdown: crate::editor::language::infer_markdown(text, false),
                },
            }),
        }));
    };

    // An agent rewrote the note mid-reply: read afresh it would be plain
    // text, but the buffer it replaces was Markdown, and stays so.
    reload(&mut runtime, "# Plan\n\nThe **ca");
    assert!(editable(&runtime).markdown);
    assert!(!editable(&runtime).language_stale());
    // With no Markdown left it is plain text again, and stays so.
    reload(&mut runtime, "Remember to call the dentist.\n");
    assert!(!editable(&runtime).markdown);
    reload(&mut runtime, "# Plan\n\nThe **ca");
    assert!(!editable(&runtime).markdown);
}

#[test]
fn a_nameless_script_is_code_rather_than_prose() {
    let card = CardId::new();
    let text = "#!/bin/sh\n## Deploy\nset -e\n";
    let (runtime, _) = RepositoryRuntime::open_fixture(card, "deploy", text);
    assert!(!editable(&runtime).markdown);
    assert_eq!(highlight_token(&runtime), "deploy");
    assert!(!editable(&runtime).is_prose());
}

#[test]
fn a_name_a_grammar_goes_by_keeps_its_highlighting() {
    let card = CardId::new();
    let text = "## Build\n\nall: `cargo build`\n";
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "Makefile", text);
    assert_eq!(runtime.language_offer(), None);
    paste(&mut runtime, card, text);
    assert!(!editable(&runtime).language_stale());
    assert!(!editable(&runtime).markdown);
    assert_eq!(highlight_token(&runtime), "Makefile");
}

/// Loads `view`'s selected file from disk into `runtime`, as the shell would.
fn load_selected_file(runtime: &mut RepositoryRuntime, card: CardId, view: &RepositoryView) {
    let path = view.selected_file.clone().unwrap();
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity: runtime.current_identity(card, path.clone()),
        result: crate::editor::load_file(&view.worktree, &path, crate::editor::PdfTone::Original),
    }));
}

#[test]
fn a_language_choice_stays_with_its_worktree_when_the_pane_moves_to_another() {
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for directory in [&first, &second] {
        std::fs::write(directory.path().join("NOTES"), AGENT_REPLY).unwrap();
    }
    let view = |directory: &tempfile::TempDir| RepositoryView {
        project: crate::model::ProjectId::new(),
        repository: directory.path().to_path_buf(),
        worktree: directory.path().to_path_buf(),
        selected_file: Some("NOTES".into()),
        reveal: None,
    };
    let (first, second) = (view(&first), view(&second));
    let card = CardId::new();
    let mut runtime = RepositoryRuntime::new(first.clone());
    drop(runtime.initial_load(card));
    load_selected_file(&mut runtime, card, &first);
    drop(runtime.update(RepositoryAction::ChooseLanguage {
        card,
        language: Some(DocumentLanguage::PlainText),
    }));

    // Another worktree's NOTES is a different file, read from its content.
    drop(runtime.retarget_file(card, second.clone()));
    load_selected_file(&mut runtime, card, &second);
    assert_eq!(runtime.language_offer(), Some((true, None)));

    // Back in the first worktree, its choice still holds.
    drop(runtime.retarget_file(card, first.clone()));
    load_selected_file(&mut runtime, card, &first);
    assert_eq!(
        runtime.language_offer(),
        Some((false, Some(DocumentLanguage::PlainText)))
    );
}

#[cfg(unix)]
#[test]
fn a_language_chosen_through_a_link_is_the_shown_files_choice() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("NOTES"), AGENT_REPLY).unwrap();
    std::os::unix::fs::symlink("NOTES", directory.path().join("alias")).unwrap();
    let view = RepositoryView {
        project: crate::model::ProjectId::new(),
        repository: directory.path().to_path_buf(),
        worktree: directory.path().to_path_buf(),
        selected_file: Some("alias".into()),
        reveal: None,
    };
    let card = CardId::new();
    let mut runtime = RepositoryRuntime::new(view.clone());
    drop(runtime.initial_load(card));
    load_selected_file(&mut runtime, card, &view);
    assert_eq!(runtime.linked_source(), Some(Path::new("NOTES")));
    drop(runtime.update(RepositoryAction::ChooseLanguage {
        card,
        language: Some(DocumentLanguage::PlainText),
    }));
    // The choice belongs to the file the link names, and the pane reports it
    // for the selection that reached it.
    assert_eq!(
        runtime.language_choice(Path::new("NOTES")),
        Some(DocumentLanguage::PlainText)
    );
    assert_eq!(
        runtime.shown_language_choice(),
        Some(DocumentLanguage::PlainText)
    );
    // While a reload of it is read, the kept buffer still answers: a session
    // saved then keeps the choice.
    let DocumentState::Editable(document) =
        std::mem::replace(&mut runtime.document, DocumentState::None)
    else {
        panic!("the linked file is open");
    };
    runtime.document = DocumentState::Loading {
        predecessor: Some(document),
    };
    assert_eq!(
        runtime.shown_language_choice(),
        Some(DocumentLanguage::PlainText)
    );
}

/// A one-page document has no pages to turn, so its toolbar offers no page
/// controls; a longer one offers all four.
#[test]
fn a_one_page_document_draws_no_page_controls() {
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    let renderer = headless_renderer();
    let handle = iced::widget::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
    let message = None;
    let names = |pages: usize| -> Vec<String> {
        let mut element = pdf_document_view(
            CardId::new(),
            pages,
            rendering_view(0, crate::editor::PdfTone::Original),
            &handle,
            1,
            1,
            612.0,
            false,
            &message,
        );
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(900.0, 700.0)),
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .filter_map(|node| node.node().label().map(ToOwned::to_owned))
            .collect()
    };
    let controls = ["First page", "Previous page", "Next page", "Last page"];
    let one = names(1);
    assert!(
        one.iter().any(|name| name == "Draw the page larger"),
        "{one:?}"
    );
    for control in controls {
        assert!(
            !one.iter().any(|name| name == control),
            "{control}: {one:?}"
        );
    }
    let three = names(3);
    for control in controls {
        assert!(
            three.iter().any(|name| name == control),
            "{control}: {three:?}"
        );
    }
}

/// Staging new contents of a file that was already staged and modified
/// leaves its `MM` as it was; only the index object says the comparisons
/// against the index are out of date.
#[test]
fn restaging_a_file_under_the_same_status_refreshes_its_comparisons() {
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "old\n", "new\n");
    let staged = Some("1111111111111111111111111111111111111111".to_owned());
    runtime
        .selected
        .as_mut()
        .unwrap()
        .index_oid
        .clone_from(&staged);
    let selected = runtime.selected.clone().unwrap();
    let FileListState::Ready(files) = &runtime.files else {
        panic!("file list")
    };
    let mut files = files.clone();
    let file = files
        .iter_mut()
        .find(|file| file.path == selected.path)
        .unwrap();
    file.index_oid = Some("2222222222222222222222222222222222222222".into());
    assert_eq!(file.status, selected.status, "the same status code");
    runtime.file_list_loading = true;
    runtime.background_file_refresh = true;
    let identity = AsyncIdentity {
        card,
        path: ".".into(),
        worktree: runtime.descriptor.worktree.clone(),
        generation: runtime.file_list_generation,
    };
    let task = runtime.update(RepositoryAction::FilesLoaded {
        identity,
        result: Ok(files),
    });
    assert!(task.units() > 0, "the selected file's status is read again");
    assert!(
        !runtime.diffs.iter().any(|(basis, state)| {
            !basis.is_immutable() && matches!(state, DiffState::Ready(..))
        }),
        "no comparison against the old index is kept as current"
    );
}

/// A save marks the selected row modified without learning what the index
/// holds, so the listed index object that the next read brings is not news:
/// the visible comparison stays.
#[test]
fn a_listed_index_object_the_selection_never_recorded_keeps_its_comparisons() {
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "old\n", "new\n");
    let selected = runtime.selected.clone().unwrap();
    assert_eq!(selected.index_oid, None, "a save records no index object");
    let FileListState::Ready(files) = &runtime.files else {
        panic!("file list")
    };
    let mut files = files.clone();
    let file = files
        .iter_mut()
        .find(|file| file.path == selected.path)
        .unwrap();
    *file = RepositoryFile {
        index_oid: Some("1111111111111111111111111111111111111111".into()),
        ..selected.clone()
    };
    runtime.file_list_loading = true;
    runtime.background_file_refresh = true;
    let identity = AsyncIdentity {
        card,
        path: ".".into(),
        worktree: runtime.descriptor.worktree.clone(),
        generation: runtime.file_list_generation,
    };
    let _ = runtime.update(RepositoryAction::FilesLoaded {
        identity,
        result: Ok(files),
    });
    assert!(
        matches!(
            runtime.diff_state(&DiffBasis::IndexToWorktree),
            Some(DiffState::Ready(..))
        ),
        "the visible comparison is kept"
    );
}

/// A digest of some real read; only the `HEAD` deposited beside it matters.
fn any_inventory_digest() -> FileInventoryDigest {
    let root = tempdir().unwrap();
    git_fixture(root.path());
    let FileListRead::Listed(Some((digest, _)), _) =
        read_repository_files(root.path(), None, &CancellationToken::new()).unwrap()
    else {
        panic!("a first read lists");
    };
    digest
}

fn list_identity(runtime: &RepositoryRuntime, card: CardId) -> AsyncIdentity {
    AsyncIdentity {
        card,
        path: ".".into(),
        worktree: runtime.descriptor.worktree.clone(),
        generation: runtime.file_list_generation,
    }
}

/// The read that first sees a commit is the only one that sees `HEAD`
/// move, whether the periodic refresh or the reader asked for it, so it
/// retires the staged and unstaged comparisons even though no row changed.
#[test]
fn a_moved_head_retires_the_comparisons_against_the_old_index() {
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "old\n", "new\n");
    runtime.set_diff_state(
        DiffBasis::HeadToIndex,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
            "old\n", "new\n",
        ))),
    );
    runtime.list_head = Some(Some("1".repeat(40)));
    *runtime.file_list_deposit.lock().unwrap() = Some(ListDeposit {
        generation: runtime.file_list_generation,
        digest: any_inventory_digest(),
        head: Some("2".repeat(40)),
    });
    let FileListState::Ready(files) = &runtime.files else {
        panic!("file list")
    };
    let files = files.clone();
    runtime.file_list_loading = true;
    runtime.background_file_refresh = false;
    let identity = list_identity(&runtime, card);
    let _ = runtime.update(RepositoryAction::FilesLoaded {
        identity,
        result: Ok(files),
    });
    for basis in [DiffBasis::HeadToIndex, DiffBasis::IndexToWorktree] {
        assert!(
            !matches!(runtime.diff_state(&basis), Some(DiffState::Ready(..))),
            "{basis:?} is not kept as current"
        );
    }
}

/// A comparison Git cannot name for a `HEAD` is not asked for again on
/// every read, while one set aside only because a save began meanwhile is.
#[test]
fn a_committed_comparison_is_named_again_once_per_head() {
    let card = CardId::new();
    let (mut runtime, identity) = working_diff_runtime(card, "old\n", "new\n");
    let shown = DiffBasis::CommitToParent {
        oid: fixture_oid(1),
        parent: Some(fixture_oid(2)),
    };
    runtime.diff_basis = shown.clone();
    runtime.list_head = Some(Some(fixture_oid(3).as_str().into()));
    let unchanged = |runtime: &mut RepositoryRuntime| {
        let identity = list_identity(runtime, card);
        runtime
            .update(RepositoryAction::FileListUnchanged { identity })
            .units()
    };
    assert!(unchanged(&mut runtime) > 0, "a moved HEAD asks");
    assert_eq!(unchanged(&mut runtime), 0, "once at a time");
    let _ = runtime.update(RepositoryAction::DiffBasisRefreshed {
        identity: identity.clone(),
        previous: shown.clone(),
        result: Err("git failed".into()),
    });
    assert_eq!(
        unchanged(&mut runtime),
        0,
        "a failure for this HEAD is final"
    );
    assert_eq!(runtime.diff_basis, shown, "and keeps the old comparison");

    runtime.list_head = Some(Some(fixture_oid(4).as_str().into()));
    assert!(unchanged(&mut runtime) > 0, "a newer HEAD asks again");
    let DocumentState::Editable(document) = &mut runtime.document else {
        panic!("an editable buffer")
    };
    document.active_save = Some(SaveTicket {
        id: 1,
        identity: identity.clone(),
        revision: document.revision,
        history_revision: u64::MAX,
        basis: None,
        snapshot_source: document.content.text_snapshot(),
        snapshot: document.content.text(),
    });
    let _ = runtime.update(RepositoryAction::DiffBasisRefreshed {
        identity,
        previous: shown.clone(),
        result: Ok(ResolvedBasis::Ready(DiffBasis::CommitToParent {
            oid: fixture_oid(4),
            parent: Some(fixture_oid(3)),
        })),
    });
    assert_eq!(runtime.diff_basis, shown, "not replaced under a save");
    let DocumentState::Editable(document) = &mut runtime.document else {
        panic!("an editable buffer")
    };
    document.active_save = None;
    assert!(unchanged(&mut runtime) > 0, "asked again after the save");
}

/// Each hunk of the working comparison stages as its own patch against the
/// index, built from the comparison on screen; a comparison the buffer has
/// moved past offers nothing to stage.
#[test]
fn each_working_hunk_stages_as_its_own_index_patch() {
    let card = CardId::new();
    let before = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n";
    let after = "a\nB\nc\nd\ne\nf\ng\nh\nI\nj\n";
    let (mut runtime, _) = working_diff_runtime(card, before, after);
    let model = runtime.current_diff_model().unwrap().clone();
    assert_eq!(model.hunks.len(), 2);
    assert_eq!(
        runtime.hunk_offers(),
        HunkOffers {
            stage: Some(true),
            revert: true
        }
    );
    for index in 0..model.hunks.len() {
        let hunk = &model.hunk_ref(index).unwrap();
        let Some(HunkStaging::Patch(request)) = runtime.hunk_staging(hunk, true) else {
            panic!("hunk {index} stages as a patch");
        };
        assert_eq!(
            request.hunks,
            model.hunk_patch(index, PatchTarget::Before).unwrap()
        );
        assert_eq!(request.index, *model.before);
        assert_eq!(request.worktree_text.as_deref(), Some(&*model.after));
        assert_eq!(request.path.as_os_str(), "notes.txt");
        // Staging is not unstaging.
        assert_eq!(runtime.hunk_staging(hunk, false), None);
    }
    // A hunk with the same lines from another comparison names nothing here.
    let elsewhere = crate::diff_view::build_diff(before, after);
    assert_eq!(elsewhere.hunks, model.hunks);
    assert_eq!(
        runtime.hunk_staging(&elsewhere.hunk_ref(0).unwrap(), true),
        None
    );
    // An admitted Git mutation retires every hunk action until the refresh
    // after it: reverting a hunk it is staging would split index and file.
    assert!(runtime.can_revert_hunks());
    runtime.index_mutation_started();
    assert_eq!(
        runtime.hunk_staging(&model.hunk_ref(0).unwrap(), true),
        None
    );
    assert!(!runtime.can_revert_hunks());
    runtime.index_mutation_finished();
    assert!(runtime.can_revert_hunks());
    runtime.source_surface = SourceSurface::Editor;
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    }));
    assert_ne!(buffer_text(&runtime), after);
    assert_eq!(
        runtime.hunk_staging(&model.hunk_ref(0).unwrap(), true),
        None
    );
    assert!(!runtime.can_revert_hunks());

    // A refresh for any other reason, such as a save or Refresh, does not
    // end a mutation; only the host's report of its completion does.
    let (mut runtime, _) = working_diff_runtime(card, before, after);
    runtime.index_mutation_started();
    drop(runtime.refresh_after_mutation(card));
    assert!(runtime.index_mutation_in_flight);
    runtime.index_mutation_finished();
    assert!(!runtime.index_mutation_in_flight);
}

/// `before` and `after` compared without their whitespace.
pub(super) fn unspaced_diff(before: impl Into<Arc<str>>, after: impl Into<Arc<str>>) -> DiffModel {
    build_working_diff(
        before.into(),
        after.into(),
        Path::new("notes.txt"),
        crate::settings::SyntaxTheme::Auto,
        Font::MONOSPACE,
        true,
        &CancellationToken::new(),
    )
    .expect("not cancelled")
}

/// Shows `runtime`'s file compared without its whitespace, as the choice in
/// the header has it once the comparison was built again.
fn ignore_whitespace(runtime: &mut RepositoryRuntime, card: CardId) {
    let model = runtime.diff_model().unwrap();
    let (before, after) = (Arc::clone(&model.before), Arc::clone(&model.after));
    drop(runtime.update(RepositoryAction::SetDiffIgnoreWhitespace { card, ignore: true }));
    assert!(
        runtime.diff_model().is_some(),
        "the old rows stay until then"
    );
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(unspaced_diff(before, after))),
    );
}

/// A hunk or patch taken while changes are hidden would leave them behind,
/// so one change waits until they are shown. The whole file can be staged.
#[test]
fn hidden_whitespace_withholds_one_change_and_not_the_file() {
    let card = CardId::new();
    let letters = "a\nb\nc\nd\ne\nf\ng\nh\n";
    for (before, after, withheld) in [
        (letters, "  a\nb\nc\nd\ne\nf\ng\nH\n", true),
        (letters, "a\nb\nc\nd\ne\nf\ng\nH\n", false),
        // Nothing is hidden, but another line is taken for the moved one.
        ("y\nx\n  x\n", "x\ny\n", true),
    ] {
        let (mut runtime, _) = working_diff_runtime(card, before, after);
        assert!(runtime.can_stage_hunks() && runtime.can_revert_hunks());
        ignore_whitespace(&mut runtime, card);
        let hunk = runtime.diff_model().unwrap().hunk_ref(0).unwrap();
        assert_eq!(runtime.hunks_withheld(), withheld);
        assert_eq!(runtime.can_stage_hunks(), !withheld, "{after:?}");
        assert_eq!(runtime.can_revert_hunks(), !withheld, "{after:?}");
        assert_eq!(runtime.hunk_staging(&hunk, true).is_none(), withheld);
        assert_eq!(
            runtime.hunk_offers(),
            HunkOffers {
                stage: Some(true),
                revert: true
            },
            "the buttons stay, and say why"
        );
        assert!(runtime.selected_staging_selection(true).is_some());
    }
}

/// A place in the comparison names a row, which another choice numbers
/// differently, so none that was saved or is waiting outlives a change of it.
#[test]
fn toggling_whitespace_forgets_places_in_the_old_rows() {
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "a\nb\n", "  a\nc\n");
    // The reader has moved from where the comparison opened.
    runtime.pending_diff_anchor = None;
    let place = DiffViewportAnchor {
        first_change: false,
        row: Some(diff_layout::Anchor::Row {
            row: 1,
            fraction: 0.0,
        }),
        ..DiffViewportAnchor::FIRST_CHANGE
    };
    runtime.retained_viewports.push_back((
        "other.txt".into(),
        FileViewportAnchors {
            preview: 12.0,
            diff: [Some(place); 2],
            ..FileViewportAnchors::default()
        },
    ));
    drop(runtime.update(RepositoryAction::SetDiffIgnoreWhitespace { card, ignore: true }));
    let (_, retained) = &runtime.retained_viewports[0];
    assert!(retained.diff.iter().all(Option::is_none));
    assert_eq!(retained.preview, 12.0, "the preview has no rows");

    // The old rows are on screen until the comparison is built again. A
    // reader who leaves them now comes back to other ones.
    assert!(runtime.diff_model().unwrap().ignored_whitespace.is_none());
    runtime.capture_diff_viewport();
    assert!(runtime.viewports.diff.iter().all(Option::is_none));

    // Without rows there is no line to follow to the next ones.
    runtime.diffs.clear();
    runtime.stale_diff = None;
    runtime.pending_diff_anchor = Some(place);
    runtime.set_diff_ignore_whitespace(false);
    assert!(runtime.pending_diff_anchor.unwrap().first_change);
}

/// The editor marks the lines that were re-indented whatever the comparison
/// shows of them.
#[test]
fn ignoring_whitespace_leaves_the_editors_marks_alone() {
    let (before, after) = ("a\nb\nc\n", "a\n  b\nC\n");
    let exact = crate::diff_view::build_diff(before, after);
    let unspaced = unspaced_diff(before, after);
    assert_eq!((exact.additions, unspaced.additions), (2, 1));
    assert_eq!(added_source_lines(&exact), [1, 2]);
    assert_eq!(added_source_lines(&unspaced), [1, 2]);
}

/// The choice drops changes above the reader, and gives them back, without
/// moving the line they are on or the change they stepped to.
#[test]
fn toggling_whitespace_keeps_the_readers_line_and_change() {
    let before: String = (1..=200).map(|line| format!("line {line}\n")).collect();
    let after = before
        .replace("line 20\n", "    line 20\n")
        .replace("line 21\n", "    line 21\n")
        .replace("line 100\n", "one hundred\n")
        .replace("line 180\n", "    line 180\n");
    // The place can still be waiting for discussions to be measured above it.
    for (mode, waiting) in [
        (DiffMode::Inline, false),
        (DiffMode::Split, false),
        (DiffMode::Inline, true),
        (DiffMode::Split, true),
    ] {
        let card = CardId::new();
        let (mut runtime, _) = working_diff_runtime(card, &before, &after);
        runtime.diff_mode = mode;
        runtime.diff_viewport.height = 200.0;
        drop(runtime.set_diff_hide_unchanged(false));
        let row = runtime
            .diff_model()
            .unwrap()
            .row_at_new_line(mode, 98)
            .unwrap();
        runtime.apply_diff_viewport(DiffViewportAnchor {
            first_change: false,
            row: Some(diff_layout::Anchor::Row { row, fraction: 0.0 }),
            change: 1,
            ..DiffViewportAnchor::FIRST_CHANGE
        });
        assert_eq!(diff_source_line(&runtime), Some(98), "{mode:?}");
        if waiting {
            runtime.pending_diff_anchor = Some(runtime.current_diff_viewport());
        }

        ignore_whitespace(&mut runtime, card);
        assert_eq!(runtime.change_count(), 1);
        assert_eq!(runtime.diff_change, 0, "{mode:?}");
        assert_eq!(diff_source_line(&runtime), Some(98), "{mode:?}");

        drop(runtime.update(RepositoryAction::SetDiffIgnoreWhitespace {
            card,
            ignore: false,
        }));
        runtime.set_diff_state(
            DiffBasis::IndexToWorktree,
            DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
                &before, &after,
            ))),
        );
        assert_eq!(runtime.change_count(), 3);
        assert_eq!(runtime.diff_change, 1, "{mode:?}");
        assert_eq!(diff_source_line(&runtime), Some(98), "{mode:?}");
    }
}

/// The buffer on screen is compared again under the new choice, and an answer
/// to the old one that was still on its way is not taken.
#[tokio::test]
async fn the_live_comparison_is_built_again_when_whitespace_is_ignored() {
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "a\nb\n", "  a\nb\n");
    for (ignore, additions) in [(true, 0), (false, 1)] {
        drop(runtime.update(RepositoryAction::SetDiffIgnoreWhitespace { card, ignore }));
        assert_eq!(runtime.diff_ignore_whitespace(), ignore);
        assert!(runtime.requests_shown_diff());
        assert!(!runtime.can_stage_hunks(), "the rows are the old choice's");
        runtime.working_diff.deadline = Some(Instant::now());
        let ticket = runtime.working_diff.timer.unwrap();
        let task = runtime.start_working_diff(card, ticket);
        finish_navigation_task(&mut runtime, task).await;
        let model = runtime.current_diff_model().unwrap();
        assert_eq!(model.additions, additions);
        assert_eq!(model.hidden_whitespace(), 1 - additions);
        assert_eq!(runtime.working_diff.additions, [0]);
    }
    let unchanged = runtime.diff_presentation;
    drop(runtime.update(RepositoryAction::SetDiffIgnoreWhitespace {
        card,
        ignore: false,
    }));
    assert_eq!(runtime.diff_presentation, unchanged);
}

/// A file whose changes are all hidden is not called unchanged: its pane
/// offers to show them, also in a pull request, and a change of its mode is
/// said too.
#[test]
fn a_file_with_only_hidden_changes_says_so() {
    use crate::ui_controls::accessibility_probe::control_bounds;
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "a\nb\n", "  a\n\tb\n");
    ignore_whitespace(&mut runtime, card);
    assert!(runtime.diff_model().unwrap().is_empty());
    let (review, _) = crate::pull_request_review::test_support::state();
    let offers = |runtime: &RepositoryRuntime, review| {
        control_bounds(diff_surface(card, runtime, review), 900.0)
            .iter()
            .any(|(name, _)| name == "Show whitespace")
    };
    let says = |runtime: &RepositoryRuntime, title: &str| {
        element_labels(diff_surface(card, runtime, None))
            .iter()
            .any(|label| label == title)
    };
    assert!(offers(&runtime, None));
    assert!(says(&runtime, "Only whitespace changed"));
    assert_eq!(super::view::hidden_whitespace_note(&runtime), None);
    assert!(!runtime.diff_text_visible());

    let mut model = runtime.diff_model().unwrap().clone();
    model.executable = [false, true];
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(model.clone())),
    );
    assert!(offers(&runtime, None));
    assert!(says(&runtime, "Now executable"));
    assert!(!says(&runtime, "Only whitespace changed"));

    runtime.diff_basis = pull_request_basis();
    let basis = runtime.diff_basis.clone();
    runtime.set_diff_state(basis, DiffState::ready(staged_text_diff(model)));
    // The page says it once, and has no lines to find.
    assert_eq!(super::view::hidden_whitespace_note(&runtime), None);
    assert_eq!(super::view::mode_note(&runtime), None);
    assert!(offers(&runtime, Some(&review)));
    assert!(!runtime.diff_text_visible());

    // A discussion shows the lines, with the notes beside their controls.
    runtime.set_discussed_files(DiscussedFiles {
        everywhere: true,
        ..DiscussedFiles::default()
    });
    assert_eq!(
        super::view::hidden_whitespace_note(&runtime).as_deref(),
        Some("2 whitespace changes hidden")
    );
    assert_eq!(super::view::mode_note(&runtime), Some("Now executable"));
    assert!(runtime.diff_text_visible());
}

/// Discarding the only draft in a file whose changes are all hidden leaves
/// its lines on screen, until the reader goes to another file or asks again
/// for whitespace to be ignored.
#[test]
fn lines_shown_for_a_discussion_stay_when_it_ends() {
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "a\nb\n", "  a\n\tb\n");
    ignore_whitespace(&mut runtime, card);
    let model = runtime.diff_model().unwrap().clone();
    let basis = pull_request_basis();
    runtime.diff_basis = basis.clone();
    runtime.set_diff_state(basis.clone(), DiffState::ready(staged_text_diff(model)));
    let path = runtime.selected_path().unwrap().to_owned();
    let discussed = || DiscussedFiles {
        paths: [path.to_str().unwrap().to_owned()].into(),
        everywhere: false,
    };
    runtime.set_discussed_files(DiscussedFiles::default());
    assert!(!runtime.diff_text_visible(), "nothing was shown to keep");

    runtime.set_discussed_files(discussed());
    assert!(runtime.diff_text_visible());
    for _ in 0..2 {
        runtime.set_discussed_files(DiscussedFiles::default());
        assert!(runtime.diff_text_visible());
    }

    // Another file, and another pull request's file of that name.
    runtime.selected.as_mut().unwrap().path = "other.txt".into();
    assert!(!runtime.diff_text_visible());
    runtime.selected.as_mut().unwrap().path.clone_from(&path);
    assert!(runtime.diff_text_visible());
    let DiffBasis::PullRequest { number, .. } = &mut runtime.diff_basis else {
        unreachable!()
    };
    *number = 2;
    runtime.set_discussed_files(DiscussedFiles::default());
    runtime.diff_basis = basis;
    assert!(!runtime.diff_text_visible(), "the reader left them");

    runtime.set_discussed_files(discussed());
    runtime.set_discussed_files(DiscussedFiles::default());
    assert!(runtime.diff_text_visible());
    runtime.set_diff_ignore_whitespace(false);
    runtime.set_discussed_files(DiscussedFiles::default());
    assert!(
        runtime.diff_text_visible(),
        "they stay until the exact comparison is there"
    );
    runtime.set_diff_ignore_whitespace(true);
    assert!(!runtime.diff_text_visible());
}

/// A push that changes a line of a file whose changes were all hidden opens at
/// that change where the pane had no lines, and keeps the reader's line where
/// a discussion had them there.
#[test]
fn a_push_to_a_file_with_only_hidden_changes_opens_at_its_change() {
    let before = numbered(1..=200);
    let after = before.replace("line 20\n", "    line 20\n");
    let pushed = after.replace("line 150\n", "one hundred fifty\n");
    for discussed in [false, true] {
        let card = CardId::new();
        let (mut runtime, _) = diff_runtime(card);
        runtime.diff_viewport.height = 200.0;
        drop(runtime.set_diff_hide_unchanged(false));
        runtime.set_diff_ignore_whitespace(true);
        runtime.set_discussed_files(DiscussedFiles {
            everywhere: discussed,
            ..DiscussedFiles::default()
        });
        let open = |runtime: &mut RepositoryRuntime, basis: &DiffBasis, after: &str| {
            drop(runtime.update(RepositoryAction::OpenCommittedFile {
                card,
                path: RepoPath::parse("notes.txt").unwrap(),
                old_path: None,
                basis: basis.clone(),
            }));
            let model = unspaced_diff(before.as_str(), after);
            runtime.set_diff_state(basis.clone(), DiffState::ready(staged_text_diff(model)));
        };
        open(&mut runtime, &pull_request_basis(), &after);
        assert_eq!(runtime.diff_text_visible(), discussed);
        if discussed {
            super::test_support::read_line(&mut runtime, card, 50);
        }

        let mut head = pull_request_basis();
        if let DiffBasis::PullRequest { head, .. } = &mut head {
            *head = fixture_oid(3);
        }
        open(&mut runtime, &head, &pushed);
        assert_eq!(runtime.change_count(), 1);
        if discussed {
            assert_eq!(top_text(&runtime), "line 50");
        } else {
            let change = runtime.first_change_offset().unwrap();
            assert!(change > 0.0);
            assert_eq!(runtime.diff_viewport.offset, change);
        }
    }
}

/// Discarding edits and undoing that, or an agent that restores a file and
/// edits it again, takes every change away for a moment. The line the reader
/// was at is still theirs.
#[test]
fn a_reader_keeps_their_line_when_the_changes_go_and_come_back() {
    let card = CardId::new();
    let before = numbered(1..=200);
    let after = before
        .replace("line 20\n", "was 20\n")
        .replace("line 150\n", "was 150\n");
    let (mut runtime, _) = working_diff_runtime(card, &before, &after);
    drop(runtime.set_diff_hide_unchanged(false));
    let show = |runtime: &mut RepositoryRuntime, after: &str| {
        let model = unspaced_diff(before.as_str(), after);
        runtime.set_diff_state(
            DiffBasis::IndexToWorktree,
            DiffState::ready(staged_text_diff(model)),
        );
    };
    runtime.set_diff_ignore_whitespace(true);
    show(&mut runtime, &after);
    super::test_support::read_line(&mut runtime, card, 140);
    assert_eq!(top_text(&runtime), "line 140");

    show(&mut runtime, &before);
    assert_eq!(runtime.change_count(), 0);
    show(&mut runtime, &after);
    assert_eq!(runtime.change_count(), 2);
    assert_eq!(top_text(&runtime), "line 140");
}

/// Whitespace can be ignored while the rows from before a push still stand in
/// for the new ones. Git is asked again, and the reader keeps their line.
#[test]
fn ignoring_whitespace_during_a_push_keeps_the_readers_line() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let new = numbered(1..=200);
    let old = new
        .replace("line 90\n", "was 90\n")
        .replace("line 100\n", "    line 100\n");
    let base = old.replace("line 10\n", "was 10\n");
    let pushed = format!("pushed 1\npushed 2\n{new}");
    read_committed(
        &mut runtime,
        card,
        "notes.txt",
        &pull_request_basis(),
        (&old, &new),
    );
    super::test_support::read_line(&mut runtime, card, 120);

    let mut head = pull_request_basis();
    if let DiffBasis::PullRequest { head, .. } = &mut head {
        *head = fixture_oid(3);
    }
    drop(runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: RepoPath::parse("notes.txt").unwrap(),
        old_path: None,
        basis: head.clone(),
    }));
    drop(runtime.update(RepositoryAction::SetDiffIgnoreWhitespace { card, ignore: true }));
    assert_eq!(top_text(&runtime), "line 120", "the rows stay meanwhile");
    assert!(runtime.shows_earlier_rows() && runtime.requests_shown_diff());

    let model = unspaced_diff(base, pushed);
    runtime.set_diff_state(head, DiffState::ready(staged_text_diff(model)));
    assert_eq!(runtime.diff_model().unwrap().hidden_whitespace(), 1);
    assert_eq!(top_text(&runtime), "line 120");
}

/// A line of the new version is looked for in that version, not among the
/// rows that stand in for it until it is read.
#[test]
fn revealing_a_diff_line_during_a_push_waits_for_the_new_rows() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let new = numbered(1..=200);
    let old = new.replace("line 90\n", "was 90\n");
    let pushed = format!("pushed 1\npushed 2\n{new}");
    read_committed(
        &mut runtime,
        card,
        "notes.txt",
        &pull_request_basis(),
        (&old, &new),
    );
    let mut head = pull_request_basis();
    if let DiffBasis::PullRequest { head, .. } = &mut head {
        *head = fixture_oid(3);
    }
    drop(runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: RepoPath::parse("notes.txt").unwrap(),
        old_path: None,
        basis: head.clone(),
    }));
    assert!(runtime.shows_earlier_rows());
    let side = crate::github::ReviewDiffSide::Right;
    let line = 92;
    drop(runtime.update(RepositoryAction::RevealDiffLine { card, side, line }));
    let model = crate::diff_view::build_diff(&old, &pushed);
    runtime.set_diff_state(head, DiffState::ready(staged_text_diff(model)));
    assert!(runtime.pending_diff_source.is_none());
    assert_eq!(diff_source_line(&runtime), Some(92));
}

/// A fold doesn't call lines unchanged whose whitespace changes are hidden.
#[test]
fn a_fold_says_how_many_whitespace_changes_it_hides() {
    use super::view::folded_lines;
    assert_eq!(folded_lines(43, 0), "43 unchanged lines");
    assert_eq!(
        folded_lines(43, 1),
        "43 lines, 1 with a whitespace change hidden"
    );
    assert_eq!(
        folded_lines(43, 3),
        "43 lines, 3 with whitespace changes hidden"
    );

    let before: String = (1..=200).map(|line| format!("line {line}\n")).collect();
    let after = before
        .replace("line 100\n", "one hundred\n")
        .replace("line 180\n", "    line 180\n");
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    load_fresh_diff(&mut runtime, card, unspaced_diff(before, after));
    for mode in [DiffMode::Inline, DiffMode::Split] {
        runtime.diff_mode = mode;
        let labels = element_labels(diff_surface(card, &runtime, None));
        for ending in [
            " unchanged lines",
            " lines, 1 with a whitespace change hidden",
        ] {
            assert_eq!(
                labels
                    .iter()
                    .filter(|label| label.starts_with("Show all ") && label.ends_with(ending))
                    .count(),
                1,
                "{mode:?} {ending:?}: {labels:?}"
            );
        }
    }
}

/// Pressing the note takes it away. The keyboard then goes to the choice in
/// the header, or to the button whose menu holds it where there is none.
#[test]
fn the_whitespace_note_has_a_control_to_leave_the_keyboard_on() {
    use super::view::{whitespace_note_id, whitespace_toggle_id};
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "a\nb\n", "  a\nc\n");
    ignore_whitespace(&mut runtime, card);
    let mut ids = Vec::new();
    collect_focusable_ids(selected_file_toolbar(card, &runtime).unwrap(), &mut ids);
    assert!(ids.contains(&whitespace_note_id(card)), "{ids:?}");
    assert!(ids.contains(&toolbar_overflow_id(card)), "{ids:?}");

    let header = selected_file_chrome_mapped_with(
        card,
        &runtime,
        None,
        &crate::shortcut_hints::EditorChords::default(),
        TabFocus::default(),
        Some(DiffReview {
            stepper: None,
            action: None,
            files: [false; 2],
        }),
        std::convert::identity,
    );
    ids.clear();
    collect_focusable_ids(header.unwrap(), &mut ids);
    assert!(ids.contains(&whitespace_note_id(card)), "{ids:?}");
    assert!(ids.contains(&whitespace_toggle_id(card)), "{ids:?}");
}

/// A pane whose diff has no header keeps its controls in the toolbar's
/// overflow. That whitespace is ignored is said outside it, and undone there.
#[test]
fn a_toolbar_says_that_whitespace_is_ignored_with_its_overflow_closed() {
    use crate::ui_controls::accessibility_probe::control_bounds;
    let card = CardId::new();
    for (after, note) in [
        ("a\nc\n", "Ignoring whitespace"),
        ("  a\nc\n", "1 whitespace change hidden"),
    ] {
        let (mut runtime, _) = working_diff_runtime(card, "a\nb\n", after);
        let shown = |runtime: &RepositoryRuntime, width| {
            control_bounds(selected_file_toolbar(card, runtime).unwrap(), width)
                .into_iter()
                .find(|(name, _)| name == note)
                .map(|(_, bounds)| bounds)
        };
        assert!(shown(&runtime, 320.0).is_none());
        ignore_whitespace(&mut runtime, card);
        assert!(!runtime.toolbar_overflow_open);
        for width in [320.0_f32, 600.0, 1200.0] {
            let bounds = shown(&runtime, width).expect(note);
            assert!(
                bounds.x >= 0.0 && bounds.x + bounds.width <= width,
                "{note} at {bounds:?} leaves a toolbar {width} wide"
            );
        }
        runtime.source_surface = SourceSurface::Editor;
        assert!(shown(&runtime, 320.0).is_none());
    }
}

/// Reverting one hunk edits the buffer, CR and missing final newline
/// included, and one Undo, there or in the editor, brings the change back.
#[test]
fn reverting_a_hunk_is_one_undoable_buffer_edit() {
    let card = CardId::new();
    for (before, after) in [
        (
            "one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven\r\n",
            "one\r\n2\r\nthree\r\nfour\r\nfive\r\nsix\r\n7\r\n",
        ),
        ("a\nb\nc\nd\ne\nf\ng\nh\n", "a\nb\nc\nd\ne\nf\ng\nh\ni"),
        ("keep\nold\n", "keep\n"),
    ] {
        let (mut runtime, _) = working_diff_runtime(card, before, after);
        let model = runtime.current_diff_model().unwrap().clone();
        let last = model.hunks.len() - 1;
        let hunk = model.hunk_ref(last).unwrap();
        let line = hunk.hunk.after.start + 1;
        assert_eq!(runtime.take_reverted(), None);
        drop(runtime.update(RepositoryAction::RevertHunk { card, hunk }));
        assert_eq!(
            runtime.take_reverted(),
            Some(format!("the change at line {line}"))
        );
        assert_eq!(runtime.take_reverted(), None, "it is said once");
        let (span, restored) = model.hunk_reversal(last).unwrap();
        let mut expected = after.to_owned();
        expected.replace_range(span, restored);
        assert_eq!(buffer_text(&runtime), expected, "{after:?}");
        assert!(runtime.is_dirty());
        // The comparison now lags the buffer, so nothing else can revert
        // against it until it is rebuilt.
        assert!(!runtime.can_revert_hunks());
        drop(runtime.update(RepositoryAction::Undo { card }));
        assert_eq!(buffer_text(&runtime), after, "{after:?}");
        assert!(!runtime.is_dirty());
        drop(runtime.update(RepositoryAction::Redo { card }));
        assert_eq!(buffer_text(&runtime), expected, "{after:?}");
        // The staged comparison doesn't show the buffer a step would change.
        runtime.diff_basis = DiffBasis::HeadToIndex;
        drop(runtime.update(RepositoryAction::Undo { card }));
        assert_eq!(buffer_text(&runtime), expected, "{after:?}");
        runtime.diff_basis = DiffBasis::IndexToWorktree;
        runtime.source_surface = SourceSurface::Editor;
        drop(runtime.update(RepositoryAction::Undo { card }));
        assert_eq!(buffer_text(&runtime), after, "{after:?}");
    }
}

/// Reverting puts back the old lines' own endings, and leaves those of the
/// lines between two changes, in a file that mixes them.
#[test]
fn reverting_lines_keeps_every_line_ending() {
    let card = CardId::new();
    for (before, after) in [
        ("a\r\nb\r\nmid\nc\nend\n", "a\r\nB\r\nmid\nC\nend\n"),
        ("one\ntwo\r\nthree\n", "one\ntwo\nthree\n"),
    ] {
        let (mut runtime, _) = working_diff_runtime(card, before, after);
        drop(runtime.diff_text_command(card, DiffTextCommand::SelectAll));
        let delete = keyboard::Key::Named(keyboard::key::Named::Delete);
        let action = runtime.diff_text_key(card, &delete).unwrap();
        drop(runtime.update(action));
        assert_eq!(buffer_text(&runtime), before);
        drop(runtime.update(RepositoryAction::Undo { card }));
        assert_eq!(buffer_text(&runtime), after);
    }
}

/// Git compares a file it checks out with CRLF with the LF it stores, so every
/// line differs. Reverting puts back the words, and the endings only where
/// nothing else changed.
#[test]
fn reverting_a_file_with_converted_endings_keeps_them() {
    let card = CardId::new();
    for (before, after, reverted) in [
        ("a\nb\nc\n", "a\r\nB\r\nc\r\n", "a\r\nb\r\nc\r\n"),
        ("a\nb", "a\r\nB", "a\r\nb"),
        ("a\r\nb\r\n", "a\nB\n", "a\nb\n"),
        ("a\nb\n", "a\r\nb\r\n", "a\nb\n"),
    ] {
        let (mut runtime, _) = working_diff_runtime(card, before, after);
        drop(runtime.diff_text_command(card, DiffTextCommand::SelectAll));
        let delete = keyboard::Key::Named(keyboard::key::Named::Delete);
        let action = runtime.diff_text_key(card, &delete).unwrap();
        drop(runtime.update(action));
        assert_eq!(buffer_text(&runtime), reverted, "{after:?}");
        drop(runtime.update(RepositoryAction::Undo { card }));
        assert_eq!(buffer_text(&runtime), after, "{after:?}");
    }
}

/// The staged comparison unstages against the index, its new side, and has
/// no buffer to revert; a created file is one hunk staged as the file.
#[test]
fn staged_hunks_unstage_and_a_new_file_stages_whole() {
    let card = CardId::new();
    let (mut runtime, _) = working_diff_runtime(card, "a\nb\n", "a\nB\n");
    let mut staged = crate::diff_view::build_diff("a\nb\n", "a\nB\n");
    runtime.diff_basis = DiffBasis::HeadToIndex;
    runtime.set_diff_state(
        DiffBasis::HeadToIndex,
        DiffState::ready(staged_text_diff(staged.clone())),
    );
    assert_eq!(
        runtime.hunk_offers(),
        HunkOffers {
            stage: Some(false),
            revert: false
        }
    );
    let Some(HunkStaging::Patch(request)) =
        runtime.hunk_staging(&staged.hunk_ref(0).unwrap(), false)
    else {
        panic!("a staged hunk unstages as a patch");
    };
    assert_eq!(
        request.hunks,
        staged.hunk_patch(0, PatchTarget::After).unwrap()
    );
    assert_eq!(request.index, *staged.after);
    assert_eq!(request.worktree_text, None);

    staged.absent = [true, false];
    runtime.selected = Some(RepositoryFile {
        path: PathBuf::from("notes.txt"),
        staged: true,
        status: Some("A ".into()),
        ..RepositoryFile::default()
    });
    runtime.set_diff_state(
        DiffBasis::HeadToIndex,
        DiffState::ready(staged_text_diff(staged.clone())),
    );
    assert!(matches!(
        runtime.hunk_staging(&staged.hunk_ref(0).unwrap(), false),
        Some(HunkStaging::File(selection)) if selection.path.as_os_str() == "notes.txt"
    ));
}

/// Escape closes the toolbar's overflow back on its More control; a press
/// outside leaves the keyboard alone.
#[test]
fn dismissing_the_toolbar_overflow_returns_to_its_control() {
    use crate::ui_controls::focuses;
    let directory = tempfile::tempdir().unwrap();
    let mut runtime = RepositoryRuntime::new(RepositoryView {
        project: ProjectId::new(),
        repository: directory.path().into(),
        worktree: directory.path().into(),
        selected_file: None,
        reveal: None,
    });
    let card = CardId::new();
    let more = toolbar_overflow_id(card);
    drop(runtime.update(RepositoryAction::ToggleToolbarOverflow { card }));
    assert!(runtime.toolbar_overflow_open);
    let task = runtime.update(RepositoryAction::DismissToolbarOverflow {
        card,
        opener: more.clone(),
    });
    assert!(!runtime.toolbar_overflow_open);
    assert!(focuses(task, &more));

    drop(runtime.update(RepositoryAction::ToggleToolbarOverflow { card }));
    let task = runtime.update(RepositoryAction::CloseToolbarOverflow { card });
    assert!(!runtime.toolbar_overflow_open);
    assert!(!focuses(task, &more));
}

/// More opens with the keyboard on its first command, and a command that
/// closes it gives the keyboard back to More.
#[test]
fn the_toolbar_overflow_takes_the_keyboard_and_gives_it_back() {
    use crate::ui_controls::{accessibility_probe::keyboard_enters, focuses};
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::selection_fixture(card, "notes.txt");
    let task = runtime.update(RepositoryAction::ToggleToolbarOverflow { card });
    let toolbar = selected_file_toolbar(card, &runtime).expect("a selected file has a toolbar");
    assert!(keyboard_enters(
        toolbar,
        task,
        &toolbar_overflow_content_id(card)
    ));

    // The comparison it shows is read on a worker.
    let executor = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let _entered = executor.enter();
    let more = toolbar_overflow_id(card);
    let diff = RepositoryAction::ApplySourceSurface { card, diff: true };
    let task = runtime.update(diff.clone());
    assert!(!runtime.toolbar_overflow_open);
    assert!(focuses(task, &more));
    // With nothing open, the same command from the toolbar moves nothing.
    assert!(!focuses(runtime.update(diff), &more));
}

/// #3430: the preview's fences are drawn in the editor's syntax theme, which
/// a change of that theme recolours without waiting for an edit.
#[test]
fn the_preview_highlights_its_fences_in_the_editor_syntax_theme() {
    const GUIDE: &str = "# Guide\n\n```sh\ncargo clean && cargo build --locked\n```\n";
    let card = CardId::new();
    let (mut runtime, identity) = RepositoryRuntime::selection_fixture(card, "GUIDE.md");
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity,
        result: Ok(LoadedFile {
            source: "GUIDE.md".into(),
            content: FileContent::Editable {
                text: GUIDE.into(),
                content_hash: blake3::hash(GUIDE.as_bytes()),
                markdown: true,
            },
        }),
    }));
    assert_eq!(
        editable(&runtime).fences.theme(),
        None,
        "nothing is highlighted before the preview"
    );
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert_eq!(
        editable(&runtime).fences.theme(),
        Some(crate::settings::SyntaxTheme::default())
    );
    assert_eq!(editable(&runtime).fences.len(), 1);
    drop(view(card, &runtime));

    runtime.set_editor_hover(Some("```rust\nfn hovered() {}\n```\n"), None);
    assert_eq!(runtime.language.hover_fences.len(), 1);

    runtime.set_syntax_theme(crate::settings::SyntaxTheme::Mocha);
    assert_eq!(
        editable(&runtime).fences.theme(),
        Some(crate::settings::SyntaxTheme::Mocha)
    );
    assert_eq!(
        runtime.language.hover_fences.theme(),
        Some(crate::settings::SyntaxTheme::Mocha)
    );
}

#[test]
fn rehover_reuses_one_compact_markdown_response_and_releases_a_larger_one() {
    let (mut runtime, _) = RepositoryRuntime::selection_fixture(CardId::new(), "lib.rs");
    const SIGNATURE: &str = "```rust\nfn hovered() -> usize\n```\n";
    runtime.set_editor_hover(Some(SIGNATURE), None);
    let compact = Arc::downgrade(&runtime.language.hover);
    assert_eq!(runtime.language.hover_items().len(), 1);

    runtime.dismiss_editor_results();
    assert!(runtime.language.hover_items().is_empty());
    assert_eq!(runtime.language.hover_fences.len(), 1);
    runtime.set_editor_hover(Some(SIGNATURE), None);
    assert!(Arc::ptr_eq(
        &runtime.language.hover,
        &compact.upgrade().unwrap()
    ));

    let notes = "Detailed signature notes. ";
    let large = format!(
        "{SIGNATURE}\n{}",
        notes.repeat(HOVER_CACHE_BYTES.div_ceil(notes.len()))
    );
    runtime.set_editor_hover(Some(&large), None);
    let large_items = Arc::downgrade(&runtime.language.hover);
    runtime.dismiss_editor_results();
    assert!(runtime.language.hover_items().is_empty());
    assert!(large_items.upgrade().is_none());
    assert!(compact.upgrade().is_none());
    assert_eq!(runtime.language.hover_fences.len(), 0);
}

#[test]
fn caret_status_counts_characters_and_selected_lines() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::selection_fixture(card, "notes.txt");
    let text = "first\nnaïve café\nthird\n";
    runtime.document = DocumentState::Editable(EditorDocument::unlinked(
        "notes.txt".into(),
        text.into(),
        blake3::hash(text.as_bytes()),
        false,
    ));
    let mut place = |position: (usize, usize), anchor: Option<(usize, usize)>| {
        let DocumentState::Editable(document) = &mut runtime.document else {
            panic!()
        };
        let at = |(line, column)| text_editor::Position { line, column };
        document.content.set_cursor(text_editor::Cursor {
            position: at(position),
            selection: anchor.map(at),
        });
        runtime.caret_status().map(|status| status.label())
    };
    // "naïve " is six characters but seven bytes.
    assert_eq!(place((1, 7), None).as_deref(), Some("Ln 2, Col 7"));
    assert_eq!(
        place((1, 7), Some((1, 0))).as_deref(),
        Some("Ln 2, Col 7 (6 selected)")
    );
    assert_eq!(
        place((2, 1), Some((0, 3))).as_deref(),
        Some("Ln 3, Col 2 (3 lines selected)")
    );
    // Ending at the start of a line doesn't take that line in.
    assert_eq!(
        place((2, 0), Some((0, 3))).as_deref(),
        Some("Ln 3, Col 1 (2 lines selected)")
    );
    assert_eq!(
        place((0, 3), Some((1, 0))).as_deref(),
        Some("Ln 1, Col 4 (1 line selected)")
    );
    assert_eq!(runtime.line_count(), Some(4));
}

#[test]
fn going_to_a_line_leaves_the_preview_and_clamps_to_the_text() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::selection_fixture(card, "notes.md");
    let text = "# Title\n\nnaïve café\nlast";
    runtime.document = DocumentState::Editable(EditorDocument::unlinked(
        "notes.md".into(),
        text.into(),
        blake3::hash(text.as_bytes()),
        true,
    ));
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert!(runtime.caret_status().is_none());
    assert!(runtime.go_to_line(card, 3, Some(4)).is_some());
    assert!(runtime.editable_surface_visible());
    let status = runtime.caret_status().unwrap();
    assert_eq!((status.line, status.column), (3, 4));
    assert_eq!(
        editable(&runtime).content.cursor().position,
        // The fourth character starts after the two-byte "ï".
        text_editor::Position { line: 2, column: 4 }
    );
    // Past the end goes to the last line, and past a line's end to its end.
    drop(runtime.go_to_line(card, 99, Some(99)));
    let status = runtime.caret_status().unwrap();
    assert_eq!((status.line, status.column), (4, 5));
}

#[test]
fn going_to_a_line_needs_text() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::selection_fixture(card, "notes.txt");
    assert!(runtime.go_to_line(card, 1, None).is_none());
    assert!(runtime.caret_status().is_none());
    assert_eq!(runtime.line_count(), None);
}

fn caret_position(runtime: &RepositoryRuntime) -> (usize, usize) {
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("native buffer")
    };
    let cursor = document.content.cursor();
    (cursor.position.line, cursor.position.column)
}

/// Find over a Markdown preview searches what the preview shows rather than
/// the source, leaves the hidden buffer's caret where the reader left it,
/// offers no replacement, and hands over to the buffer's own search on the
/// way back to Edit.
#[test]
fn find_over_the_preview_searches_the_rendered_text() {
    let card = CardId::new();
    let text = "# Plan\n\nShip **the plan** today.\n\n```\nplan b\n```\n";
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.md", text);
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert!(!runtime.editable_surface_visible());
    assert!(runtime.find_available(), "the preview has text to find");
    let before = caret_position(&runtime);

    let focus = runtime.update(RepositoryAction::OpenFind { card });
    assert!(focus.units() > 0, "the find field takes the keyboard");
    assert!(runtime.find_is_open());
    drop(runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "the plan".into(),
    }));
    assert_eq!(
        runtime.preview_find.total(),
        1,
        "the emphasis markers are not on screen"
    );

    let reveal = runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "plan".into(),
    });
    assert!(reveal.units() > 0, "a new query scrolls to its first match");
    assert_eq!(
        (runtime.preview_find.current(), runtime.preview_find.total()),
        (0, 3)
    );
    for expected in [1, 2, 0] {
        let reveal = runtime.update(RepositoryAction::FindNext { card });
        assert!(reveal.units() > 0, "each step scrolls to its match");
        assert_eq!(runtime.preview_find.current(), expected);
    }
    drop(runtime.update(RepositoryAction::FindPrevious { card }));
    assert_eq!(
        runtime.preview_find.current(),
        2,
        "Previous wraps to the last"
    );
    assert_eq!(
        caret_position(&runtime),
        before,
        "the hidden buffer's caret stays put"
    );

    drop(runtime.update(RepositoryAction::FindOptionsChanged {
        card,
        option: crate::ui_controls::FindOption::CaseSensitive,
        enabled: true,
    }));
    assert_eq!(
        runtime.preview_find.total(),
        2,
        "the heading's Plan is capitalised"
    );

    drop(runtime.update(RepositoryAction::ReplaceQueryChanged {
        card,
        query: "goal".into(),
    }));
    drop(runtime.update(RepositoryAction::ReplaceMatch { card, all: true }));
    assert_eq!(buffer_text(&runtime), text, "the preview replaces nothing");

    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: false,
    }));
    assert!(runtime.find_is_open(), "Find stays open across the switch");
    assert_eq!(
        runtime.find_total, 2,
        "the buffer is searched with the same query"
    );

    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert_eq!(runtime.preview_find.total(), 2);
    drop(runtime.update(RepositoryAction::CloseFind { card }));
    assert!(!runtime.find_is_open());
    assert_eq!(runtime.preview_find.total(), 0);
}

/// Go to line from the preview, with Find open, lands on that line even when
/// the buffer search the switch to Edit starts finishes afterwards.
#[test]
fn going_to_a_line_from_the_preview_outlasts_a_running_find() {
    use cosmic::iced::futures::StreamExt;
    let card = CardId::new();
    let text = "# Plan\n\nShip the plan.\n\nlast\n";
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.md", text);
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    // A regex search runs off the update thread, so it finishes after the jump.
    drop(runtime.update(RepositoryAction::FindOptionsChanged {
        card,
        option: crate::ui_controls::FindOption::Regex,
        enabled: true,
    }));
    drop(runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "plan".into(),
    }));
    let jump = runtime
        .go_to_line(card, 5, None)
        .expect("the buffer is shown");
    assert!(
        runtime.find_active.is_some(),
        "the buffer search is running"
    );
    assert_eq!(caret_position(&runtime), (4, 0));
    let loaded: Vec<_> = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            let Some(stream) = iced::runtime::task::into_stream(jump) else {
                return Vec::new();
            };
            stream
                .filter_map(|action| async move {
                    match action {
                        iced::runtime::Action::Output(
                            action @ RepositoryAction::FindLoaded { .. },
                        ) => Some(action),
                        _ => None,
                    }
                })
                .collect()
                .await
        });
    assert!(!loaded.is_empty(), "the search reported back");
    for action in loaded {
        drop(runtime.update(action));
    }
    assert_eq!(runtime.find_total, 2);
    assert_eq!(
        caret_position(&runtime),
        (4, 0),
        "the caret stays on line 5"
    );
}

/// A diagnostic clicked from the preview, with Find open, lands on its line
/// even when the buffer search the switch to Edit starts finishes afterwards.
#[test]
fn revealing_a_position_from_the_preview_outlasts_a_running_find() {
    use cosmic::iced::futures::StreamExt;
    let card = CardId::new();
    let text = "# Plan\n\nShip the plan.\n\nlast\n";
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.md", text);
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    // A regex search runs off the update thread, so it finishes after the jump.
    drop(runtime.update(RepositoryAction::FindOptionsChanged {
        card,
        option: crate::ui_controls::FindOption::Regex,
        enabled: true,
    }));
    drop(runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "plan".into(),
    }));
    let jump = runtime
        .reveal_position(card, LspPosition::new(4, 0))
        .expect("the buffer is shown");
    assert!(runtime.editable_surface_visible());
    assert!(
        runtime.find_active.is_some(),
        "the buffer search is running"
    );
    assert_eq!(caret_position(&runtime), (4, 0));
    let loaded: Vec<_> = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            let Some(stream) = iced::runtime::task::into_stream(jump) else {
                return Vec::new();
            };
            stream
                .filter_map(|action| async move {
                    match action {
                        iced::runtime::Action::Output(
                            action @ RepositoryAction::FindLoaded { .. },
                        ) => Some(action),
                        _ => None,
                    }
                })
                .collect()
                .await
        });
    assert!(!loaded.is_empty(), "the search reported back");
    for action in loaded {
        drop(runtime.update(action));
    }
    assert_eq!(runtime.find_total, 2);
    assert_eq!(
        caret_position(&runtime),
        (4, 0),
        "the caret stays on line 5"
    );
}

/// Closing Find over the preview gives the keyboard back to the preview, so
/// Page Down still scrolls it, as closing it over the buffer gives it back to
/// the buffer.
#[test]
fn closing_find_over_the_preview_hands_it_the_keyboard() {
    use crate::ui_controls::focuses;
    let card = CardId::new();
    let mut runtime = markdown_fixture(card);
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    assert!(runtime.find_is_open());
    let close = runtime.update(RepositoryAction::CloseFind { card });
    assert!(!runtime.find_is_open());
    assert!(focuses(close, &preview_focus_id(card)));
}

/// A diagram file previews as a picture, so Find has nothing to search there
/// and the Find command says so instead of opening an empty strip.
#[test]
fn find_is_unavailable_over_a_diagram_preview() {
    let card = CardId::new();
    let (mut runtime, _) =
        RepositoryRuntime::open_fixture(card, "flow.mmd", "flowchart LR; A-->B\n");
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert!(!runtime.find_available());
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    assert!(!runtime.find_is_open());
}

/// The accessible names of the toolbar's always-visible controls.
fn toolbar_labels(card: CardId, runtime: &RepositoryRuntime) -> Vec<String> {
    element_labels(selected_file_toolbar(card, runtime).expect("a selected file has a toolbar"))
}

/// The accessible names in `element`, laid out at a desktop pane's size.
pub(super) fn element_labels(mut element: Element<'_, RepositoryAction>) -> Vec<String> {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    let renderer = headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(1200.0, 800.0)),
    );
    let nodes =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    nodes
        .root()
        .iter()
        .chain(nodes.children())
        .filter_map(|node| node.node().label().map(str::to_owned))
        .collect()
}

/// The narrowest pane is narrower than a diff header's controls in one
/// line. They wrap rather than run past the pane's edge.
#[test]
fn the_diff_header_keeps_every_control_inside_a_narrow_pane() {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    let card = CardId::new();
    let mut plain = RepositoryRuntime::shown_diff_fixture(card);
    plain.source_surface = SourceSurface::Diff;
    let mut noted = RepositoryRuntime::shown_diff_fixture(card);
    noted.set_diff_ignore_whitespace(true);
    noted.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(unspaced_diff("a\nb\n", "  a\nc\n"))),
    );
    let note = "1 whitespace change hidden";
    let renderer = headless_renderer();
    let widths = |runtime: &RepositoryRuntime| {
        ["1024/2048", "Not on this branch \u{b7} 3 left"]
            .into_iter()
            .flat_map(move |position| {
                let one_line = super::view::diff_header_one_line(runtime, Some(position), true);
                [320.0_f32, 400.0, 520.0, one_line - 1.0, one_line, 1400.0]
                    .map(|width| (position, width, width >= one_line))
            })
    };
    let cases = [&plain, &noted].into_iter().flat_map(|runtime| {
        widths(runtime).map(move |(position, width, one_line)| (runtime, position, width, one_line))
    });
    for (runtime, position, width, one_line) in cases {
        let review = DiffReview {
            stepper: Some(FileStepper {
                position: position.into(),
                description: "File 2 of 5 unstaged".into(),
                previous: Some(RepositoryAction::RetryDiff { card }),
                next: Some(RepositoryAction::RetryDiff { card }),
                previous_chord: None,
                next_chord: None,
            }),
            action: Some(ReviewAction {
                label: "Stage file",
                labels: &[
                    "Stage file",
                    "Save and stage",
                    "Mark resolved",
                    "Unstage file",
                ],
                message: Some(RepositoryAction::RetryDiff { card }),
                disabled_reason: None,
                chord: None,
            }),
            files: [false; 2],
        };
        let mut header = diff_header(
            card,
            runtime,
            review,
            &crate::shortcut_hints::EditorChords::default(),
            std::convert::identity,
        );
        let mut tree = Tree::new(header.as_widget());
        let node = header.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, 400.0)),
        );
        assert_eq!(
            node.bounds().height <= crate::design::HEADER_CONTENT_HEIGHT,
            one_line,
            "{width}"
        );
        let nodes =
            header
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let mut names = Vec::new();
        for control in nodes.root().iter().chain(nodes.children()) {
            let (Some(name), Some(bounds)) = (control.node().label(), control.node().bounds())
            else {
                continue;
            };
            assert!(
                bounds.x0 >= 0.0
                    && bounds.x1 <= f64::from(width)
                    && bounds.y1 <= f64::from(node.bounds().height),
                "{name} at {bounds:?} leaves a header {width} wide"
            );
            if name == "Stage file" {
                let shown = bounds.x1 - bounds.x0;
                assert!(
                    shown >= f64::from(crate::design::DENSE_ROW_HEIGHT),
                    "{shown}"
                );
                // It says what it does as soon as its own line has the room.
                if width >= 520.0 {
                    assert!(shown > 80.0, "{position} at {width}: {shown}");
                }
            }
            names.push(name.to_owned());
        }
        for expected in [
            "Previous changed file",
            "Next changed file",
            "Stage file",
            "Compare",
            "Side by side",
            "Wrap long lines",
            "Ignore whitespace",
            "Next change",
        ] {
            assert!(names.iter().any(|name| name == expected), "{names:?}");
        }
        assert_eq!(
            names.iter().any(|name| name == note),
            std::ptr::eq(runtime, &noted),
            "{names:?}"
        );
    }
}

/// What is said of a comparison comes and goes without moving the controls
/// around it, on one line or two.
#[test]
fn the_diff_header_keeps_its_controls_in_place_as_its_notes_change() {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    let card = CardId::new();
    let renderer = headless_renderer();
    let mut loading = RepositoryRuntime::shown_diff_fixture(card);
    loading.source_surface = SourceSurface::Diff;
    loading.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::Loading {
            request: 1,
            cancellation: CancellationToken::new(),
        },
    );
    let mut noted = RepositoryRuntime::shown_diff_fixture(card);
    noted.source_surface = SourceSurface::Diff;
    noted.set_diff_ignore_whitespace(true);
    noted.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(unspaced_diff("a\nb\n", "  a\nc\n"))),
    );
    for width in [440.0, 1400.0] {
        let placed = [&loading, &noted].map(|runtime| {
            let mut header = diff_header(
                card,
                runtime,
                DiffReview {
                    stepper: None,
                    action: None,
                    files: [false; 2],
                },
                &crate::shortcut_hints::EditorChords::default(),
                std::convert::identity,
            );
            let mut tree = Tree::new(header.as_widget());
            let node = header.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(width, 400.0)),
            );
            let nodes = header.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            [
                "Compare",
                "Previous change",
                "Next change",
                "Side by side",
                "Ignore whitespace",
            ]
            .map(|name| {
                let bounds = nodes
                    .root()
                    .iter()
                    .chain(nodes.children())
                    .find(|node| node.node().label() == Some(name))
                    .and_then(|node| node.node().bounds())
                    .unwrap_or_else(|| panic!("no {name}"));
                (name, bounds.x0, bounds.x1)
            })
        });
        assert_eq!(placed[0], placed[1], "{width}");
    }
}

/// The diff header is one line of icons at normal widths, with words only for
/// what the file is compared against. Its toggles report their state, and a
/// pull request's diff, which has one comparison, offers no other.
#[test]
fn the_diff_header_is_one_line_of_icons_and_offers_a_pull_request_no_comparison() {
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Operation, widget::Tree};
    use cosmic::iced::{Rectangle, Size};
    use iced_accessibility::accesskit::{Role, Toggled};

    struct CollectText(Vec<String>);
    impl Operation for CollectText {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn text(&mut self, _id: Option<&widget::Id>, _bounds: Rectangle, text: &str) {
            self.0.push(text.to_owned());
        }
    }

    let card = CardId::new();
    let mut runtime = RepositoryRuntime::shown_diff_fixture(card);
    runtime.source_surface = SourceSurface::Diff;
    runtime.set_diff_ignore_whitespace(true);
    let renderer = headless_renderer();

    let mut header = diff_header(
        card,
        &runtime,
        DiffReview {
            stepper: None,
            action: None,
            files: [false; 2],
        },
        &crate::shortcut_hints::EditorChords::default(),
        std::convert::identity,
    );
    let mut tree = Tree::new(header.as_widget());
    let node = header.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(900.0, 400.0)),
    );
    let mut visitor = CollectText(Vec::new());
    header
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut visitor);
    let texts = visitor.0;
    assert!(node.bounds().height <= crate::design::HEADER_CONTENT_HEIGHT);
    for icon in ["Staged", "Unified", "Split", "Wrap", "Prev", "Next"] {
        assert!(!texts.iter().any(|text| text == icon), "{texts:?}");
    }
    let nodes =
        header
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let toggled = |label: &str| {
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .find(|node| node.node().role() == Role::Button && node.node().label() == Some(label))
            .and_then(|node| node.node().toggled())
    };
    assert_eq!(toggled("Ignore whitespace"), Some(Toggled::True));
    assert_eq!(toggled("Wrap long lines"), Some(Toggled::False));
    assert_eq!(toggled("Side by side"), Some(Toggled::False));
    let compared = |nodes: &iced_accessibility::A11yTree| {
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .find(|node| node.node().label() == Some("Compare"))
            .and_then(|node| node.node().value().map(str::to_owned))
    };
    assert_eq!(compared(&nodes).as_deref(), Some("Unstaged"));

    // Pull-request review diffs omit the comparison and fit on one line at
    // desktop widths while keeping Next change enabled across files.
    let mut pr_runtime = RepositoryRuntime::shown_diff_fixture(card);
    pr_runtime.source_surface = SourceSurface::Diff;
    pr_runtime.diff_basis = DiffBasis::PullRequest {
        number: 7,
        base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        head: fixture_oid(2),
        merge_base: fixture_oid(1),
    };
    pr_runtime.set_diff_state(
        pr_runtime.diff_basis.clone(),
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff(
            "old\n", "new\n",
        ))),
    );
    assert!(pr_runtime.reviews_pull_request());
    let one_line = super::view::diff_header_one_line(&pr_runtime, None, false);
    assert!(
        one_line <= 480.0,
        "PR diff header should fit on one line at desktop width, got {one_line}"
    );
    let mut pr_header = diff_header(
        card,
        &pr_runtime,
        DiffReview {
            stepper: None,
            action: None,
            files: [false, true],
        },
        &crate::shortcut_hints::EditorChords::default(),
        std::convert::identity,
    );
    let mut pr_tree = Tree::new(pr_header.as_widget());
    let pr_node = pr_header.as_widget_mut().layout(
        &mut pr_tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(one_line, 400.0)),
    );
    assert!(
        pr_node.bounds().height <= crate::design::HEADER_CONTENT_HEIGHT,
        "PR diff header should fit on one line at {one_line}px, got {}",
        pr_node.bounds().height
    );
    let mut pr_visitor = CollectText(Vec::new());
    pr_header.as_widget_mut().operate(
        &mut pr_tree,
        Layout::new(&pr_node),
        &renderer,
        &mut pr_visitor,
    );
    let pr_texts = pr_visitor.0;
    for icon in ["Unified", "Split", "Wrap", "Prev", "Next"] {
        assert!(!pr_texts.iter().any(|text| text == icon), "{pr_texts:?}");
    }
    let pr_nodes = pr_header.as_widget().a11y_nodes(
        Layout::new(&pr_node),
        &pr_tree,
        mouse::Cursor::Unavailable,
    );
    assert_eq!(compared(&pr_nodes), None);
    let pr_disabled = |label: &str| {
        pr_nodes
            .root()
            .iter()
            .chain(pr_nodes.children())
            .find(|node| node.node().role() == Role::Button && node.node().label() == Some(label))
            .map(|node| node.node().is_disabled())
    };
    assert_eq!(pr_disabled("Previous change"), Some(true));
    assert_eq!(pr_disabled("Next change"), Some(false));
}

/// Runs a measurement as the pane does, without a runtime to run its task.
fn wrap_diff_at(runtime: &mut RepositoryRuntime, card: CardId, available: f32) {
    assert!(runtime.needs_diff_wrap(available));
    drop(runtime.update(RepositoryAction::MeasureDiffWrap { card, available }));
    let measured = runtime.measured_diff_wrap().expect("a measurement");
    drop(runtime.update(RepositoryAction::DiffWrapMeasured {
        card,
        measured: Box::new(measured),
    }));
    assert!(!runtime.needs_diff_wrap(available));
}

#[test]
fn a_wrapped_comparison_draws_every_line_in_the_height_it_was_given() {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{layout, widget::Tree};
    let card = CardId::new();
    let long = "let answer = compute(first_argument, second_argument, third_argument); ".repeat(4);
    let unbroken = "x".repeat(300);
    let old = format!("short\n{long}\nkept\n");
    let new = format!("short\n{long}changed\n{unbroken}\n\u{6f22}\u{5b57}{long}\nkept\n");
    let mut runtime = RepositoryRuntime::shown_diff_fixture(card);
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(RenderedDiff::Text {
            model: crate::diff_view::build_diff(&old, &new).into(),
            old_label: "Index".into(),
            new_label: "Working tree".into(),
        }),
    );
    let renderer = headless_renderer();
    let typography = runtime.diff_typography();
    let palette = DiffPalette::new(&cosmic::theme::active());
    drop(runtime.update(RepositoryAction::ToggleDiffWrap { card }));
    for mode in [DiffMode::Inline, DiffMode::Split] {
        drop(runtime.update(RepositoryAction::ApplyDiffMode {
            card,
            split: mode == DiffMode::Split,
        }));
        wrap_diff_at(&mut runtime, card, 300.4);
        let layout = runtime.diff_layout().unwrap();
        let rows = layout.rows(mode);
        let model = runtime.diff_model().unwrap();
        let mut wrapped = 0;
        for row in 0..model.row_count(mode) {
            let mut lines = 1;
            for text in model.row_texts(mode, row).into_iter().flatten() {
                // The very text a row draws, free to take the height it needs.
                let mut code: Element<'_, RepositoryAction> =
                    crate::text_selection::rich(styled_line_spans::<()>(
                        text,
                        &[],
                        &[],
                        DiffRowKind::Context,
                        &palette,
                        Some(typography.font.family),
                    ))
                    .size(typography.size)
                    .font(typography.font)
                    .line_height(typography.line_box())
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .into();
                let mut tree = Tree::new(code.as_widget());
                let node = code.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(300.0, f32::INFINITY)),
                );
                lines = lines.max((node.bounds().height / typography.line_height).round() as u16);
            }
            assert_eq!(
                rows.lines(layout.folded(mode).display(row)),
                lines,
                "{mode:?} row {row}"
            );
            wrapped += usize::from(lines > 1);
        }
        assert!(wrapped >= 3, "{mode:?} wrapped {wrapped}");
    }
}

#[test]
fn wrapping_keeps_the_line_the_reader_is_on() {
    let card = CardId::new();
    let long = "word ".repeat(60);
    let old = "kept\n".repeat(3);
    let new: String = (0..60).map(|line| format!("{line} {long}\n")).collect();
    let state = |new: &str| {
        DiffState::ready(RenderedDiff::Text {
            model: crate::diff_view::build_diff(&old, new).into(),
            old_label: "Index".into(),
            new_label: "Working tree".into(),
        })
    };
    let mut runtime = RepositoryRuntime::shown_diff_fixture(card);
    runtime.set_diff_state(DiffBasis::IndexToWorktree, state(&new));
    runtime.pending_diff_anchor = None;
    runtime.diff_scroll_seen.set(None);
    let line_height = runtime.diff_typography().line_height;
    runtime.diff_viewport = ListViewport {
        offset: 30.0 * line_height,
        height: 200.0,
    };
    assert!(!runtime.needs_diff_wrap(300.0), "code is left unwrapped");

    drop(runtime.update(RepositoryAction::ToggleDiffWrap { card }));
    wrap_diff_at(&mut runtime, card, 300.0);
    let rows = |runtime: &RepositoryRuntime| {
        let rows = runtime.diff_rows().unwrap();
        (rows.offset(30), rows.total_height())
    };
    let (offset, wrapped) = rows(&runtime);
    assert!(offset > 60.0 * line_height, "the rows above it wrapped");
    assert_eq!(runtime.live_diff_viewport().offset, offset);

    // An edit elsewhere keeps the rows as tall until they are measured again.
    runtime.set_diff_state(DiffBasis::IndexToWorktree, state(&format!("{new}more\n")));
    assert_eq!(rows(&runtime), (offset, wrapped + line_height));
    assert!(runtime.needs_diff_wrap(300.0));

    drop(runtime.update(RepositoryAction::ToggleDiffWrap { card }));
    assert_eq!(runtime.live_diff_viewport().offset, 30.0 * line_height);
    assert!(!runtime.needs_diff_wrap(300.0));
}

/// A comparison opens on its first change, which stays on screen when the
/// lines above it turn out to wrap.
#[test]
fn a_comparison_opens_on_its_first_change_however_its_context_wraps() {
    let card = CardId::new();
    let long = "word ".repeat(200);
    let context: String = (0..40).map(|line| format!("{line} {long}\n")).collect();
    let mut runtime = RepositoryRuntime::shown_diff_fixture(card);
    runtime.diff_viewport_height.set(200.0);
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(RenderedDiff::Text {
            model: crate::diff_view::build_diff(&context, &format!("{context}added\n")).into(),
            old_label: "Index".into(),
            new_label: "Working tree".into(),
        }),
    );
    runtime.reset_diff_viewports();
    let shown = |runtime: &RepositoryRuntime| {
        let layout = runtime.diff_layout().unwrap();
        let model = runtime.diff_model().unwrap();
        let change = layout
            .folded(runtime.diff_mode)
            .display(model.change_starts(runtime.diff_mode)[0]);
        let top =
            layout.rows(runtime.diff_mode).offset(change) - runtime.live_diff_viewport().offset;
        (0.0..200.0).contains(&top)
    };
    assert!(shown(&runtime));
    drop(runtime.update(RepositoryAction::ToggleDiffWrap { card }));
    wrap_diff_at(&mut runtime, card, 300.0);
    assert!(shown(&runtime));
    wrap_diff_at(&mut runtime, card, 200.0);
    assert!(shown(&runtime));
}

/// Wrapping turned off and on again asks anew, and the answer to the first
/// question, which was given up, isn't taken for the second's.
#[test]
fn a_measurement_given_up_is_not_taken_for_the_one_after_it() {
    let card = CardId::new();
    let mut runtime = RepositoryRuntime::shown_diff_fixture(card);
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(RenderedDiff::Text {
            model: crate::diff_view::build_diff("", &"word ".repeat(200)).into(),
            old_label: "Index".into(),
            new_label: "Working tree".into(),
        }),
    );
    let ask = |runtime: &mut RepositoryRuntime| {
        drop(runtime.update(RepositoryAction::ToggleDiffWrap { card }));
        drop(runtime.update(RepositoryAction::MeasureDiffWrap {
            card,
            available: 300.0,
        }));
    };
    ask(&mut runtime);
    let given_up = runtime.measured_diff_wrap().unwrap();
    drop(runtime.update(RepositoryAction::ToggleDiffWrap { card }));
    ask(&mut runtime);
    drop(runtime.update(RepositoryAction::DiffWrapMeasured {
        card,
        measured: Box::new(given_up),
    }));
    let measured = runtime.measured_diff_wrap().expect("still on its way");
    drop(runtime.update(RepositoryAction::DiffWrapMeasured {
        card,
        measured: Box::new(measured),
    }));
    assert!(runtime.diff_rows().unwrap().lines(0) > 1);
}

/// #7795: a folder or scratch note without Git has no comparison to open
/// and no index to stage into, so its toolbar offers neither.
#[test]
fn a_folder_without_git_offers_no_diff_or_staging() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "text\n");
    assert!(
        toolbar_labels(card, &runtime)
            .iter()
            .any(|label| label == "View diff")
    );
    assert_eq!(staging_choices(&runtime).len(), 2);

    runtime.directory_only = true;
    let labels = toolbar_labels(card, &runtime);
    assert!(
        !labels.iter().any(|label| label == "View diff"),
        "{labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "Edit file"),
        "{labels:?}"
    );
    assert!(staging_choices(&runtime).is_empty());
}

fn markdown_fixture(card: CardId) -> RepositoryRuntime {
    let text = "# Notes\n\nfirst\n\nsecond\n";
    let (mut runtime, identity) = RepositoryRuntime::selection_fixture(card, "notes.md");
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity,
        result: Ok(LoadedFile {
            source: "notes.md".into(),
            content: FileContent::Editable {
                text: text.into(),
                content_hash: blake3::hash(text.as_bytes()),
                markdown: true,
            },
        }),
    }));
    runtime
}

/// #7795: switching to Preview gives the rendered document the keyboard, so
/// Page Down scrolls it rather than nothing; arriving at the pane or
/// finishing a load lands there too, and Edit hands it back to the buffer.
#[test]
fn the_preview_takes_the_keyboard_where_the_buffer_would() {
    use crate::ui_controls::focuses;
    let card = CardId::new();
    let mut runtime = markdown_fixture(card);
    assert_eq!(
        runtime.content_focus_target(card),
        Some(editor_focus_id(card))
    );
    assert_eq!(runtime.preview_focus_target(card), None);

    let task = runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    });
    assert!(focuses(task, &preview_focus_id(card)));
    assert_eq!(runtime.editor_focus_target(card), None);
    assert_eq!(
        runtime.content_focus_target(card),
        Some(preview_focus_id(card))
    );
    assert_eq!(
        runtime.loaded_focus_target(card),
        Some(preview_focus_id(card))
    );
    assert!(focuses(
        runtime.focus_content::<()>(card),
        &preview_focus_id(card)
    ));

    // A find strip over the preview keeps the keyboard, as over the buffer.
    runtime.find_open = true;
    assert_eq!(
        runtime.content_focus_target(card),
        Some(find_focus_id(card))
    );
    assert_eq!(runtime.loaded_focus_target(card), Some(find_focus_id(card)));
    runtime.find_open = false;

    // The preview, as mounted, answers to that id.
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("the fixture loads an editable Markdown buffer");
    };
    let mut ids = Vec::new();
    collect_focusable_ids(
        editable_document_view(card, &runtime, document, TabFocus::default()),
        &mut ids,
    );
    assert!(ids.contains(&preview_focus_id(card)), "{ids:?}");

    // The comparison surface draws no preview to focus.
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
    assert_eq!(runtime.preview_focus_target(card), None);
}

fn collect_focusable_ids(mut element: Element<'_, RepositoryAction>, ids: &mut Vec<widget::Id>) {
    use cosmic::iced::advanced::widget::{Operation, Tree, operation::Focusable};
    use cosmic::iced::advanced::{Layout, layout};
    use cosmic::iced::{Rectangle, Size};
    struct Ids<'a>(&'a mut Vec<widget::Id>);
    impl Operation for Ids<'_> {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(&mut self, id: Option<&widget::Id>, _: Rectangle, _: &mut dyn Focusable) {
            self.0.extend(id.cloned());
        }
    }
    let renderer = headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(800.0, 600.0)),
    );
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut Ids(ids));
}

/// #7795: a diagnostic clicked while Preview shows brings the buffer on
/// screen with its caret on the line, rather than moving a caret nobody can
/// see; a line the buffer no longer has changes nothing.
#[test]
fn revealing_a_position_from_the_preview_shows_the_buffer_there() {
    use crate::ui_controls::focuses;
    let card = CardId::new();
    let mut runtime = markdown_fixture(card);
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));

    assert_eq!(
        runtime.reveal_position(card, LspPosition::new(40, 0)).err(),
        Some(RevealRefusal::NotInBuffer)
    );
    assert_eq!(runtime.markdown_mode, MarkdownMode::Preview);

    let at = LspPosition::new(4, 2);
    let task = runtime
        .reveal_position(card, at)
        .expect("line 5 is in the buffer");
    assert!(runtime.editable_surface_visible());
    assert_eq!(runtime.cursor_position(), Some(at));
    assert!(focuses(task, &editor_focus_id(card)));

    // From Diff too.
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
    let at = LspPosition::new(2, 0);
    assert!(runtime.reveal_position(card, at).is_ok());
    assert_eq!(runtime.source_surface, SourceSurface::Editor);
    assert_eq!(runtime.markdown_mode, MarkdownMode::Edit);
    assert_eq!(runtime.cursor_position(), Some(at));
}

/// #7795: the symbol information beside the caret dismisses from its close
/// control's action, as from Escape.
#[test]
fn symbol_information_dismisses_from_its_close_action() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "main.rs", "fn main() {}\n");
    runtime.set_editor_hover(
        Some("`fn main()`\n\nThe entry point."),
        Some(LspPosition::new(0, 3)),
    );
    assert!(!runtime.language.hover_items().is_empty());
    assert!(runtime.language.hover_at.is_some());
    drop(runtime.update(RepositoryAction::Language {
        card,
        action: EditorLspAction::Dismiss,
    }));
    assert!(runtime.language.hover_items().is_empty());
    assert!(runtime.language.hover_at.is_none());
}

/// The first and last pixel rows of `element`, drawn `width` x `height` on
/// the dark palette, that carry ink in `columns`: pixels that differ from the
/// element's own background at its far right edge on the same row.
fn ink_rows(
    mut element: Element<'_, RepositoryAction>,
    (width, height): (u32, u32),
    columns: Range<u32>,
) -> (usize, usize) {
    use cosmic::iced::advanced::renderer::{Headless, Style};
    use cosmic::iced::{Color, Rectangle, Size};

    let mut renderer = headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let viewport = Rectangle::with_size(Size::new(width as f32, height as f32));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    element.as_widget().draw(
        &tree,
        &mut renderer,
        &cosmic::Theme::dark(),
        &Style::default(),
        Layout::new(&node),
        iced::mouse::Cursor::Unavailable,
        &viewport,
    );
    let pixels = renderer.screenshot(Size::new(width, height), 1.0, Color::BLACK);
    let pixel = |x: u32, y: u32| {
        let at = ((y * width + x) * 4) as usize;
        [pixels[at], pixels[at + 1], pixels[at + 2]]
    };
    let inked: Vec<usize> = (0..height)
        .filter(|&y| {
            let background = pixel(width - 1, y);
            columns.clone().any(|x| {
                pixel(x, y)
                    .iter()
                    .zip(background)
                    .any(|(ink, ground)| ink.abs_diff(ground) > 48)
            })
        })
        .map(|y| y as usize)
        .collect();
    (
        *inked.first().expect("something drew in those columns"),
        *inked.last().unwrap(),
    )
}

/// The row height, and the pixel rows a fold row's label inks, at
/// `font_size` and `line_height`.
fn fold_label_ink(font_size: f32, line_height: f32) -> (f32, (usize, usize)) {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    runtime.editor_font_size = font_size;
    runtime.line_height = line_height;
    load_fresh_diff(&mut runtime, card, two_change_model());
    let model = runtime.diff_model().expect("the fixture computed a diff");
    let DisplayRow::Fold { fold, rows } = runtime
        .diff_layout()
        .unwrap()
        .folded(DiffMode::Inline)
        .row(0)
    else {
        panic!("the fixture opens on a fold");
    };
    let row_height = runtime.diff_typography().line_height;
    let width = 600;
    let gutter = 44.0;
    let element = diff_fold_row(
        card,
        &runtime,
        model,
        DiffFold {
            fold,
            hidden: rows,
            discussions: 1,
            matches: 0,
        },
        gutter,
        width as f32,
    );
    // The label's columns, right of the gutter that holds the reveals.
    let label = (gutter + DIFF_MARKER_WIDTH + 2.0 * DIFF_ROW_PADDING).ceil() as u32;
    let ink = ink_rows(element, (width, row_height.ceil() as u32), label..width / 2);
    (row_height, ink)
}

/// A folded run's label sits on the middle of its row at every editor size
/// and line height, and none of it is cut off.
///
/// The label used to keep the body preset's 21px line box at 12px and add
/// 2px of padding above it, so in a row no taller than that it was squeezed
/// and drawn from the top: low, with its descenders clipped. Ink is not
/// symmetric about a font's em box, so the check is that its offset from the
/// row's middle is the same in short rows as in tall ones.
#[test]
fn a_folded_runs_label_is_centred_in_its_row() {
    let measured: Vec<_> = [
        (14.0, 1.5),
        (14.0, 1.2),
        (13.0, 1.4),
        (14.0, 2.0),
        (18.0, 2.0),
    ]
    .into_iter()
    .map(|(size, line_height)| {
        let (row, ink) = fold_label_ink(size, line_height);
        (size, line_height, row, ink)
    })
    .collect();
    for &(size, line_height, row, (first, last)) in &measured {
        assert!(
            first > 0 && (last as f32) < row.ceil() - 1.0,
            "at {size}px x {line_height} the label is cut off: ink {first}..={last} in a {row}px row; all: {measured:?}"
        );
    }
    let offsets: Vec<f32> = measured
        .iter()
        .map(|&(_, _, row, (first, last))| (first + last) as f32 / 2.0 - (row - 1.0) / 2.0)
        .collect();
    let (low, high) = offsets
        .iter()
        .fold((f32::MAX, f32::MIN), |(low, high), &offset| {
            (low.min(offset), high.max(offset))
        });
    assert!(
        high - low <= 1.5,
        "the label moves within its row as the row's height changes: {offsets:?} for {measured:?}"
    );
}

/// A diff row's line number sits on the middle of its row, as its code does,
/// at any editor size and line height, and where a plain row's does when
/// it can be pressed to comment.
///
/// It used to keep the caption's 17px line box at the top of the row, above
/// the code's centred line, and a comment target, being a button, lays its
/// content out from its top too.
#[test]
fn a_diff_rows_line_number_is_centred_in_its_row() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let model = two_change_model();
    let row = model
        .inline_rows
        .iter()
        .find(|row| row.old_line == Some(128))
        .expect("the fixture has line 128");
    let gutter = 44.0;
    let mut offsets = Vec::new();
    for (size, line_height) in [(14.0, 1.5), (14.0, 1.2), (14.0, 2.0), (18.0, 2.0)] {
        runtime.editor_font_size = size;
        runtime.line_height = line_height;
        let typography = runtime.diff_typography();
        let height = typography.line_height.ceil() as u32;
        let palette = DiffPalette::new(&cosmic::theme::active());
        let ink = |action: Option<RepositoryAction>| {
            ink_rows(
                inline_diff_row_with_review(
                    &model,
                    row,
                    None,
                    &palette,
                    gutter,
                    DrawnCode::one_line(200.0, 0.0),
                    action,
                    typography,
                ),
                (2 * gutter as u32 + 260, height),
                // The new side's number: a context row takes comments there.
                gutter as u32..2 * gutter as u32,
            )
        };
        let plain = ink(None);
        assert_eq!(
            ink(Some(RepositoryAction::NextChange { card })),
            plain,
            "at {size}px x {line_height} a commentable number moved"
        );
        assert!(
            plain.0 > 0 && plain.1 + 1 < height as usize,
            "at {size}px x {line_height} the number {plain:?} is cut off in {height}px"
        );
        offsets.push((plain.0 + plain.1) as f32 / 2.0 - (typography.line_height - 1.0) / 2.0);
    }
    let (low, high) = offsets
        .iter()
        .fold((f32::MAX, f32::MIN), |(low, high), &offset| {
            (low.min(offset), high.max(offset))
        });
    assert!(
        high - low <= 1.5,
        "the number moves within its row as the row's height changes: {offsets:?}"
    );
}

#[tokio::test]
async fn edit_surface_working_diff_runs_gutter_only_off_ui_thread_and_lazily_builds_full_diff() {
    use cosmic::iced::futures::StreamExt;

    let card = CardId::new();
    let baseline = "pub fn edit_fast_path_a() {}\npub fn edit_fast_path_b() {}\n";
    let (mut runtime, _) = working_diff_runtime(card, baseline, baseline);
    runtime.source_surface = SourceSurface::Editor;

    // Insert a line in Edit mode.
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Move(text_editor::Motion::DocumentStart),
    }));
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(
            "pub fn edit_fast_path_inserted() {}\n".into(),
        ))),
    }));

    // Verify `start_working_diff` does NOT materialize the text snapshot on the UI thread.
    drop(runtime.working_diff_task(card));
    let ticket = runtime.working_diff.timer.expect("gutter timer scheduled");
    runtime.working_diff.deadline = Some(Instant::now());
    let snapshot_before = match &runtime.document {
        DocumentState::Editable(document) => document.content.text_snapshot(),
        _ => panic!("editable document"),
    };
    assert!(!snapshot_before.is_materialized());
    let serializations_before = snapshot_before.serialization_count();

    let builds_before = crate::diff_view::baseline_highlight_build_count();
    let task = runtime.start_working_diff(card, ticket);
    assert!(
        !snapshot_before.is_materialized(),
        "start_working_diff must not serialize the buffer on the UI thread"
    );
    assert_eq!(
        snapshot_before.serialization_count(),
        serializations_before,
        "UI thread must not serialize TextSnapshot before spawn_blocking runs"
    );
    assert_eq!(
        runtime.working_diff.active.as_ref().unwrap().mode,
        WorkingDiffMode::GutterOnly
    );

    // Run the background worker to completion.
    let mut stream = iced::runtime::task::into_stream(task).unwrap();
    let completion = loop {
        match stream.next().await {
            Some(iced::runtime::Action::Output(action)) => break action,
            Some(_) => continue,
            None => panic!("working diff worker must return completion"),
        }
    };
    assert_eq!(
        crate::diff_view::baseline_highlight_build_count(),
        builds_before,
        "Edit-only gutter diff must not run syntax highlighting"
    );
    assert!(
        matches!(
            &completion,
            RepositoryAction::WorkingDiffLoaded {
                result: Ok(Some(WorkingDiffOutcome::Gutter(lines))),
                ..
            } if lines == &vec![0]
        ),
        "Edit surface worker must return Gutter outcome with added line 0, got {completion:?}"
    );

    drop(runtime.update(completion));
    assert!(runtime.working_annotations_current());
    assert!(!runtime.working_model_current());
    assert_eq!(runtime.working_diff.additions, vec![0]);
    assert!(
        runtime.working_diff.timer.is_none(),
        "Edit surface stays settled after gutter update"
    );

    // Changing syntax theme in Edit must not schedule a diff rebuild while Edit is active.
    runtime.set_syntax_theme(crate::settings::SyntaxTheme::Mocha);
    drop(runtime.refresh_diff_presentation(card));
    assert!(
        runtime.working_diff.timer.is_none(),
        "presentation change in Edit defers full diff rebuild until Diff is opened"
    );

    // Switching to Diff lazily schedules the full diff rebuild with zero debounce delay.
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
    let full_ticket = runtime
        .working_diff
        .timer
        .expect("entering Diff schedules full working diff");
    let full_task = runtime.start_working_diff(card, full_ticket);
    assert_eq!(
        runtime.working_diff.active.as_ref().unwrap().mode,
        WorkingDiffMode::Full
    );
    let mut full_stream = iced::runtime::task::into_stream(full_task).unwrap();
    let full_completion = loop {
        match full_stream.next().await {
            Some(iced::runtime::Action::Output(action)) => break action,
            Some(_) => continue,
            None => panic!("full working diff worker must return completion"),
        }
    };
    assert!(matches!(
        &full_completion,
        RepositoryAction::WorkingDiffLoaded {
            result: Ok(Some(WorkingDiffOutcome::Full(_))),
            ..
        }
    ));
    drop(runtime.update(full_completion));
    assert!(runtime.working_model_current());
    assert!(runtime.working_annotations_current());
    assert_eq!(runtime.diff_model().unwrap().additions, 1);
}

#[test]
fn switching_to_diff_mid_debounce_immediately_schedules_full_working_diff() {
    let card = CardId::new();
    let baseline = "pub fn debounce_switch_a() {}\npub fn debounce_switch_b() {}\n";
    let (mut runtime, _) = working_diff_runtime(card, baseline, baseline);
    runtime.source_surface = SourceSurface::Editor;

    // Type an edit in Editor mode so a 180ms gutter debounce timer is pending.
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Move(text_editor::Motion::DocumentStart),
    }));
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(
            "pub fn debounce_switch_new() {}\n".into(),
        ))),
    }));
    drop(runtime.working_diff_task(card));
    let edit_ticket = runtime
        .working_diff
        .timer
        .expect("edit mode schedules debounced working diff");
    assert!(
        runtime
            .working_diff
            .deadline
            .is_some_and(|d| d > Instant::now()),
        "edit debounce deadline should still be in the future"
    );

    // Switch to Diff while the 180ms timer is still pending: must replace the
    // pending timer with an immediate 0ms timer rather than waiting out the debounce.
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
    let diff_ticket = runtime
        .working_diff
        .timer
        .expect("entering Diff schedules an immediate full working diff");
    assert_ne!(
        diff_ticket, edit_ticket,
        "entering Diff mid-debounce must supersede the pending edit debounce timer"
    );
    assert!(
        runtime
            .working_diff
            .deadline
            .is_some_and(|d| d <= Instant::now()),
        "entering Diff must set an immediate deadline"
    );

    // The superseded edit timer firing later must be ignored.
    drop(runtime.start_working_diff(card, edit_ticket));
    assert!(runtime.working_diff.active.is_none());
    assert_eq!(runtime.working_diff.timer, Some(diff_ticket));

    // The immediate Diff ticket starts a Full diff job right away.
    drop(runtime.start_working_diff(card, diff_ticket));
    assert_eq!(
        runtime.working_diff.active.as_ref().unwrap().mode,
        WorkingDiffMode::Full
    );
}

#[test]
fn markdown_preview_tracks_wheel_and_keyboard_scroll_without_messages() {
    use cosmic::iced::{
        Event, Point, Rectangle, Size,
        advanced::{Layout, Shell, clipboard, layout, widget::Tree},
        keyboard::{Key, Modifiers, key::Named},
        mouse,
    };

    let card = CardId::new();
    let text = (0..120)
        .map(|i| format!("## Section {i}\n\nParagraph content for section {i}.\n\n"))
        .collect::<String>();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "guide.md", &text);
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.markdown = true;
    }
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert_eq!(runtime.markdown_mode, MarkdownMode::Preview);

    let renderer = headless_renderer();
    let bounds = Rectangle::new(Point::ORIGIN, Size::new(600.0, 260.0));
    let mut shown = Tree::new(editor_surface(card, &runtime, TabFocus::default()).as_widget());
    let mut kept = Tree::new(editor_surface(card, &runtime, TabFocus::default()).as_widget());
    let frame = |runtime: &RepositoryRuntime, tree: &mut Tree, event: &Event| {
        let mut element = editor_surface(card, runtime, TabFocus::default());
        tree.diff(element.as_widget_mut());
        let node = element.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, bounds.size()),
        );
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            tree,
            event,
            Layout::new(&node),
            mouse::Cursor::Available(bounds.center()),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &bounds,
        );
        messages
    };
    let redraw = Event::Window(cosmic::iced::window::Event::RedrawRequested(Instant::now()));
    assert!(frame(&runtime, &mut shown, &redraw).is_empty());
    assert!(frame(&runtime, &mut kept, &redraw).is_empty());

    // Pointer wheel scroll updates preview_scroll_seen with 0 emitted messages.
    let wheel = Event::Mouse(mouse::Event::WheelScrolled {
        delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -30.0 },
    });
    for step in 1..=6 {
        let messages = frame(&runtime, &mut shown, &wheel);
        assert!(messages.is_empty(), "wheel scroll must emit 0 messages");
        assert_eq!(runtime.preview_scroll_seen.get(), Some(step as f32 * 30.0));
    }
    let after_wheel = runtime.preview_scroll_seen.get().unwrap();
    assert_eq!(after_wheel, 180.0);

    // Focus the preview and page down via keyboard: still 0 emitted messages.
    let click = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    assert!(frame(&runtime, &mut shown, &click).is_empty());
    let page_down = Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed {
        key: Key::Named(Named::PageDown),
        modified_key: Key::Named(Named::PageDown),
        physical_key: cosmic::iced::keyboard::key::Physical::Unidentified(
            cosmic::iced::keyboard::key::NativeCode::Unidentified,
        ),
        location: cosmic::iced::keyboard::Location::Standard,
        modifiers: Modifiers::empty(),
        text: None,
        repeat: false,
    });
    assert!(
        frame(&runtime, &mut shown, &page_down).is_empty(),
        "keyboard scroll must emit 0 messages"
    );
    let after_key = runtime
        .preview_scroll_seen
        .get()
        .expect("keyboard scroll updates tracked preview offset");
    assert!(
        after_key > after_wheel,
        "PageDown must advance preview offset past {after_wheel}, got {after_key}"
    );

    // An older kept copy redrawing must not clobber preview_scroll_seen (#8003).
    assert!(frame(&runtime, &mut kept, &redraw).is_empty());
    assert_eq!(runtime.preview_scroll_seen.get(), Some(after_key));

    // Switch Preview -> Edit -> Preview: offset is preserved in viewports.preview.
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: false,
    }));
    assert_eq!(runtime.viewports.preview, after_key);
    assert_eq!(runtime.preview_scroll_seen.get(), None);

    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert_eq!(runtime.viewports.preview, after_key);

    // Mounting and redrawing a fresh preview surface BEFORE the async
    // `restore_visible_scroll()` task executes must NOT overwrite
    // `preview_scroll_seen` with `0.0` or clobber `viewports.preview`.
    let mut remounted = Tree::new(editor_surface(card, &runtime, TabFocus::default()).as_widget());
    assert!(frame(&runtime, &mut remounted, &redraw).is_empty());
    assert_eq!(
        runtime.preview_scroll_seen.get(),
        None,
        "initial 0.0 redraw before scroll_to must not clobber preview_scroll_seen"
    );
    assert_eq!(runtime.viewports.preview, after_key);
    // Switching back to Edit even before scroll_to runs preserves after_key.
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: false,
    }));
    assert_eq!(runtime.viewports.preview, after_key);
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert_eq!(runtime.viewports.preview, after_key);

    // Switch to another file and back to guide.md: retained viewport restores
    // the exact preview offset.
    runtime.preview_scroll_seen.set(Some(after_key));
    let FileListState::Ready(files) = &runtime.files else {
        panic!("fixture has files");
    };
    let files = files.clone();
    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    let identity = AsyncIdentity {
        card,
        worktree: runtime.descriptor.worktree.clone(),
        path: ".".into(),
        generation: runtime.file_list_generation,
    };
    drop(runtime.update(RepositoryAction::FilesLoaded {
        identity,
        result: Ok(files),
    }));
    drop(runtime.update(RepositoryAction::OpenFile {
        card,
        path: "other.txt".into(),
    }));
    assert_eq!(runtime.viewports.preview, 0.0);
    drop(runtime.update(RepositoryAction::OpenFile {
        card,
        path: "guide.md".into(),
    }));
    assert_eq!(runtime.viewports.preview, after_key);
}

#[test]
fn markdown_preview_scroll_survives_diff_transitions_and_non_matching_fragment() {
    let card = CardId::new();
    let text = "# Intro\n\nBody\n\n## Details\n\nMore text.\n";
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "guide.md", text);
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.markdown = true;
    }
    if let Some(selected) = &mut runtime.selected {
        selected.unstaged = true;
        selected.staged = true;
    }
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff("", text))),
    );
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));

    // 1. Non-matching fragment while already in Preview keeps live scroll offset.
    runtime.preview_scroll_seen.set(Some(320.0));
    drop(runtime.preview_fragment(card, "does-not-exist"));
    assert_eq!(runtime.viewports.preview, 320.0);
    assert_eq!(runtime.preview_scroll_seen.get(), Some(320.0));

    // 2. ApplyDiffBasis captures Preview scroll before switching to Diff.
    runtime.preview_scroll_seen.set(Some(410.0));
    drop(runtime.update(RepositoryAction::ApplyDiffBasis {
        card,
        basis: DiffBasis::IndexToWorktree,
    }));
    assert_eq!(runtime.source_surface, SourceSurface::Diff);
    assert_eq!(runtime.viewports.preview, 410.0);
    assert_eq!(runtime.preview_scroll_seen.get(), None);

    // 3. RevealDiffTop captures Preview scroll before switching to Diff.
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    runtime.preview_scroll_seen.set(Some(525.0));
    drop(runtime.update(RepositoryAction::RevealDiffTop { card }));
    assert_eq!(runtime.source_surface, SourceSurface::Diff);
    assert_eq!(runtime.viewports.preview, 525.0);
    assert_eq!(runtime.preview_scroll_seen.get(), None);

    // 4. SelectCommittedBasis captures Preview scroll before switching to Diff.
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    runtime.preview_scroll_seen.set(Some(640.0));
    drop(runtime.update(RepositoryAction::SelectCommittedBasis {
        card,
        choice: CommittedChoice::LastCommit,
    }));
    assert_eq!(runtime.source_surface, SourceSurface::Diff);
    assert_eq!(runtime.viewports.preview, 640.0);
    assert_eq!(runtime.preview_scroll_seen.get(), None);
}

#[test]
fn tall_screenshot_defaults_to_fit_width_and_supports_zoom_controls() {
    use crate::editor::{
        IMAGE_TILE_SIZE, ImageTile, ImageZoom, MAX_IMAGE_FILE_BYTES, OversizeKind,
    };
    use iced::advanced::renderer::Headless;
    use iced::{Rectangle, Size, advanced::widget::tree as widget_tree, mouse};

    let card = CardId::new();
    let (mut runtime, identity) = RepositoryRuntime::selection_fixture(card, "index1440.png");

    // 1440 × 6000 tiled full-page screenshot (3 GPU-safe tiles)
    let tiles = vec![
        ImageTile {
            x: 0,
            y: 0,
            width: 1440,
            height: IMAGE_TILE_SIZE,
            rgba: vec![200u8; 1440 * IMAGE_TILE_SIZE as usize * 4].into(),
        },
        ImageTile {
            x: 0,
            y: IMAGE_TILE_SIZE,
            width: 1440,
            height: IMAGE_TILE_SIZE,
            rgba: vec![180u8; 1440 * IMAGE_TILE_SIZE as usize * 4].into(),
        },
        ImageTile {
            x: 0,
            y: IMAGE_TILE_SIZE * 2,
            width: 1440,
            height: 6000 - IMAGE_TILE_SIZE * 2,
            rgba: vec![160u8; 1440 * (6000 - IMAGE_TILE_SIZE * 2) as usize * 4].into(),
        },
    ];
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity: identity.clone(),
        result: Ok(LoadedFile {
            source: "index1440.png".into(),
            content: FileContent::Image {
                width: 1440,
                height: 6000,
                file_bytes: 1_500_000,
                has_transparency: false,
                tiles,
            },
        }),
    }));

    assert!(matches!(
        runtime.document,
        DocumentState::Image {
            zoom: ImageZoom::FitWidth,
            file_bytes: 1_500_000,
            ref image,
            ..
        } if image.width == 1440 && image.height == 6000 && image.tiles.len() == 3
    ));

    // Switch through Fit, 100%, and stepped zoom levels and render each state
    // through the headless renderer to verify layout/draw stability.
    let mut renderer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(cosmic::Renderer::new(
            iced::Font::default(),
            iced::Pixels(14.0),
            Some("tiny-skia"),
        ))
        .unwrap();
    let viewport = Rectangle::new(iced::Point::ORIGIN, Size::new(1000.0, 720.0));
    let theme = cosmic::theme::Theme::dark();
    let style = renderer::Style::default();
    let mut tree = {
        let element = view(card, &runtime);
        widget_tree::Tree::new(element.as_widget())
    };

    for target_zoom in [
        ImageZoom::FitWidth,
        ImageZoom::Fit,
        ImageZoom::actual(),
        ImageZoom::actual().larger().unwrap(),
        ImageZoom::actual().smaller().unwrap(),
    ] {
        drop(runtime.update(RepositoryAction::ImageZoom {
            card,
            zoom: target_zoom,
        }));
        assert!(matches!(
            runtime.document,
            DocumentState::Image { zoom, .. } if zoom == target_zoom
        ));
        let mut element = view(card, &runtime);
        tree.diff(element.as_widget_mut());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &theme,
            &style,
            layout::Layout::new(&node),
            mouse::Cursor::Unavailable,
            &viewport,
        );
    }

    // Oversize images report their dedicated image limit, not the text limit.
    let detail = read_only_detail(
        Path::new("huge.png"),
        &ReadOnlyReason::Oversize {
            bytes: MAX_IMAGE_FILE_BYTES + 1,
            limit: MAX_IMAGE_FILE_BYTES,
            kind: OversizeKind::Image,
        },
    );
    assert!(
        detail.contains("images are limited to"),
        "unexpected oversize image detail: {detail}"
    );
}

/// Reload reads the file again, and used to bring the buffer back with the
/// caret on the first line, after showing a spinner in its place. The
/// buffer, clean or edited, now stays on screen while the file is read,
/// still taking the caret meanwhile, and takes the file as an edit that
/// Undo reverses; the reader's mode stays as it was.
#[test]
fn reload_keeps_the_readers_place_and_the_buffer_on_screen() {
    for (dirty, preview) in [(false, false), (true, false), (false, true)] {
        let card = CardId::new();
        let (directory, mut runtime, _) = reload_read_fixture(card);
        let place = text_editor::Cursor {
            position: caret(1, 6),
            selection: Some(caret(1, 0)),
        };
        if dirty {
            move_to_start(&mut runtime, card);
            drop(runtime.update(RepositoryAction::EditorAction {
                card,
                action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
            }));
        }
        let DocumentState::Editable(document) = &mut runtime.document else {
            unreachable!();
        };
        document.content.set_cursor(place);
        std::fs::write(
            directory.path().join("notes.txt"),
            "original line\nsecond line, changed\n",
        )
        .unwrap();
        let before = runtime.editor_text().unwrap();
        if preview {
            runtime.markdown_mode = MarkdownMode::Preview;
        }
        drop(runtime.update(RepositoryAction::Reload { card }));
        assert!(
            runtime.retains_reload_buffer(),
            "a kept buffer is what the reader sees while the file is read"
        );
        // The caret moves meanwhile.
        let place = if preview {
            place
        } else {
            drop(runtime.update(RepositoryAction::EditorAction {
                card,
                action: text_editor::Action::Move(text_editor::Motion::Home),
            }));
            text_editor::Cursor {
                position: caret(1, 0),
                selection: None,
            }
        };
        let current = runtime.current_identity(card, "notes.txt".into());
        finish_reload_read(&mut runtime, current);
        assert_eq!(
            runtime.editor_text().as_deref(),
            Some("original line\nsecond line, changed\n")
        );
        assert_eq!(
            runtime.markdown_mode,
            if preview {
                MarkdownMode::Preview
            } else {
                MarkdownMode::Edit
            }
        );
        let DocumentState::Editable(document) = &mut runtime.document else {
            panic!("the reload did not finish");
        };
        assert_eq!(document.content.cursor(), place, "dirty: {dirty}");
        assert!(document.history.can_undo(), "dirty: {dirty}");
        runtime.markdown_mode = MarkdownMode::Edit;
        drop(runtime.update(RepositoryAction::Undo { card }));
        assert_eq!(runtime.editor_text().unwrap(), before, "dirty: {dirty}");
    }
}

/// A pane with no file points to where its files are listed: the
/// application's inspector, or a standalone editor's sidebar, which has no
/// inspector.
#[test]
fn the_empty_file_hint_names_where_this_window_lists_files() {
    let (mut runtime, _) = RepositoryRuntime::selection_fixture(CardId::new(), "old.txt");
    assert_eq!(
        super::view::empty_file_hint(&runtime),
        "Choose a file in the inspector."
    );
    runtime.set_standalone(true);
    assert_eq!(
        super::view::empty_file_hint(&runtime),
        "Choose a file from the sidebar."
    );
}

/// An image in a folder without Git has no comparison, staging or editor to
/// list behind More, which used to open onto an empty popover and offered no
/// way to copy the picture, as from another device. Its own controls offer
/// Copy image now, and a file with nothing behind More has no More.
#[test]
fn an_image_offers_copy_image_and_no_empty_more() {
    use crate::editor::{ImageTile, ReadOnlyReason};
    let card = CardId::new();
    let (mut runtime, identity) = RepositoryRuntime::selection_fixture(card, "chart.png");
    runtime.directory_only = true;
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity,
        result: Ok(LoadedFile {
            source: "chart.png".into(),
            content: FileContent::Image {
                width: 2,
                height: 1,
                file_bytes: 70,
                has_transparency: false,
                tiles: vec![ImageTile {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 1,
                    rgba: vec![255u8; 8].into(),
                }],
            },
        }),
    }));
    assert!(runtime.shown_image().is_some());
    let labels = element_labels(view(card, &runtime));
    assert!(
        labels.iter().any(|label| label == "Copy image"),
        "{labels:?}"
    );
    assert!(
        !labels.iter().any(|label| label == "More file actions"),
        "{labels:?}"
    );
    // The application copies it; the pane has nothing of its own to do.
    drop(runtime.update(RepositoryAction::CopyImage { card }));

    // Over the image's diff, the picture shown is not this one.
    runtime.source_surface = SourceSurface::Diff;
    assert!(runtime.shown_image().is_none());

    let (mut binary, identity) = RepositoryRuntime::selection_fixture(card, "blob.bin");
    binary.directory_only = true;
    drop(binary.update(RepositoryAction::FileLoaded {
        identity,
        result: Ok(LoadedFile {
            source: "blob.bin".into(),
            content: FileContent::ReadOnly(ReadOnlyReason::Binary),
        }),
    }));
    assert!(binary.shown_image().is_none());
    let labels = toolbar_labels(card, &binary);
    assert!(
        !labels.iter().any(|label| label == "More file actions"),
        "{labels:?}"
    );
}

#[test]
fn markdown_edit_and_preview_align_by_source_line_and_keep_caret_on_screen() {
    use super::diff_viewport::{
        preview_block_at_offset, preview_block_for_source_line, source_line_for_preview_block,
    };

    // Pure mapping checks: headings, blank-line gaps, multi-line blocks, trailing lines.
    let ranges = [1..=1, 3..=6, 8..=8, 10..=15];
    assert_eq!(preview_block_for_source_line(&ranges, 1), Some((0, 0.0)));
    assert_eq!(preview_block_for_source_line(&ranges, 2), Some((1, 0.0)));
    assert_eq!(preview_block_for_source_line(&ranges, 3), Some((1, 0.0)));
    assert_eq!(preview_block_for_source_line(&ranges, 5), Some((1, 0.5)));
    assert_eq!(preview_block_for_source_line(&ranges, 8), Some((2, 0.0)));
    assert_eq!(preview_block_for_source_line(&ranges, 99), Some((3, 0.0)));
    assert_eq!(source_line_for_preview_block(&ranges, 1, 0.0), Some(3));
    assert_eq!(source_line_for_preview_block(&ranges, 1, 1.0), Some(6));
    assert_eq!(source_line_for_preview_block(&ranges, 2, 0.0), Some(8));
    assert_eq!(
        preview_block_at_offset(&[(24.0, 40.0), (80.0, 120.0), (220.0, 40.0)], 140.0),
        Some((1, 0.5))
    );

    // End-to-end RepositoryRuntime Edit -> Preview -> scroll -> Edit sync (#7819).
    let card = CardId::new();
    let mut text = String::new();
    for section in 1..=10 {
        text.push_str(&format!(
            "## Section {section}\n\nParagraph {section} line one.\nParagraph {section} line two.\n\n"
        ));
    }
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.md", &text);
    // Scroll editor down to Section 4 (each section is 5 lines: starts at line 16, 0-based 15).
    let section_4_line = 15usize;
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.markdown = true;
        document
            .content
            .restore_scroll_position(text_editor::ScrollPosition {
                line: section_4_line,
                vertical: 0.0,
                horizontal: 0.0,
            });
    }

    // Switch Edit -> Preview: parses item lines and aligns preview to Section 4's heading block.
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert_eq!(runtime.markdown_mode, MarkdownMode::Preview);
    let section_4_block = {
        let DocumentState::Editable(document) = &runtime.document else {
            panic!("editable document");
        };
        assert_eq!(
            document.markdown_items.len(),
            document.markdown_item_lines.len()
        );
        preview_block_for_source_line(&document.markdown_item_lines, (section_4_line + 1) as u32)
            .expect("Section 4 block")
            .0
    };
    assert_eq!(section_4_block, 6, "Section 4 heading is block index 6");

    // Lay out Preview so `track_child_y_bounds` populates `preview_block_bounds`.
    let renderer = headless_renderer();
    let mut tree = Tree::new(editor_surface(card, &runtime, TabFocus::default()).as_widget());
    {
        let mut element = editor_surface(card, &runtime, TabFocus::default());
        element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 240.0)),
        );
    }
    let section_7_top = {
        let bounds = runtime.preview_block_bounds.borrow();
        assert_eq!(bounds.len(), 20, "10 headings + 10 paragraphs");
        bounds[12].0 // Section 7 heading is block index 12 (line 31, 0-based 30)
    };
    runtime.preview_scroll_seen.set(Some(section_7_top + 1.0));

    // Switch Preview -> Edit: aligns editor viewport and caret to Section 7.
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: false,
    }));
    assert_eq!(runtime.markdown_mode, MarkdownMode::Edit);
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("editable document");
    };
    assert_eq!(
        document.content.scroll_position().line,
        30,
        "editor should scroll to Section 7's source line"
    );
    assert_eq!(
        runtime.cursor_position(),
        Some(LspPosition::new(30, 0)),
        "caret should land on screen at Section 7"
    );
}

/// #7841: the line under the editor saying how to leave it is for a reader
/// who reached the editor from the keyboard, and only while Tab indents;
/// while Tab moves focus, the toolbar says so instead, and turns it off.
#[test]
fn the_editor_says_how_the_keyboard_leaves_it() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "a.rs", "fn a() {}\n");
    let indents = TabFocus {
        moves: false,
        toggle: Some("Ctrl+Shift+M"),
    };
    let moves = TabFocus {
        moves: true,
        ..indents
    };
    let hinted = |runtime: &RepositoryRuntime, tab| {
        element_labels(view_with_review(card, runtime, None, tab))
            .iter()
            .any(|label| label == "leaves the editor")
    };
    let chip = |runtime: &RepositoryRuntime, tab| {
        element_labels(
            selected_file_toolbar_with(
                card,
                runtime,
                None,
                &crate::shortcut_hints::EditorChords::default(),
                tab,
            )
            .expect("a selected file has a toolbar"),
        )
        .iter()
        .any(|label| label == "Tab moves focus")
    };
    for (change, shown) in [
        (text_editor::FocusChange::Keyboard, true),
        (text_editor::FocusChange::Pointer, false),
        (text_editor::FocusChange::Keyboard, true),
        (text_editor::FocusChange::Lost, false),
    ] {
        drop(runtime.update(RepositoryAction::EditorFocus { card, change }));
        assert_eq!(hinted(&runtime, indents), shown, "{change:?}");
    }
    drop(runtime.update(RepositoryAction::EditorFocus {
        card,
        change: text_editor::FocusChange::Keyboard,
    }));
    assert!(!hinted(&runtime, moves), "Tab already leaves the editor");
    assert!(
        chip(&runtime, moves),
        "the mode stays in sight, out of the overflow"
    );
    assert!(!chip(&runtime, indents));
}

#[test]
fn preview_at_and_restore_find_preserve_scroll_and_caret_without_clobbering() {
    // 1. Markdown preview_at restores a non-zero preview scroll offset and
    // re-applies it when async Mermaid diagrams settle.
    let card = CardId::new();
    let md = "# Top\n\nneedle one\n\n```mermaid\ngraph TD\nA-->B\n```\n\n## Bottom\n\nneedle two\n";
    let (mut runtime, identity) = RepositoryRuntime::selection_fixture(card, "notes.md");
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity: identity.clone(),
        result: Ok(LoadedFile {
            source: identity.path.clone(),
            content: FileContent::Editable {
                text: md.into(),
                content_hash: blake3::hash(md.as_bytes()),
                markdown: true,
            },
        }),
    }));
    let task = runtime.preview_at(card, 420.0);
    assert!(task.units() > 0);
    assert!(runtime.preview_surface_visible());
    assert_eq!(runtime.preview_scroll(), Some(420.0));
    assert_eq!(runtime.pending_preview_scroll, Some(420.0));

    // Restoring Find in Preview mode populates matches without requesting a
    // scroll back to occurrence 0 or clobbering viewports.preview.
    let find_task = runtime.restore_find(card, "needle".into());
    assert_eq!(find_task.units(), 0);
    assert!(runtime.find_open);
    assert_eq!(runtime.find_query(), Some("needle"));
    assert_eq!(runtime.preview_find.total(), 2);
    assert_eq!(runtime.preview_find_reveal, preview_find::Reveal::Nothing);
    assert_eq!(runtime.preview_scroll(), Some(420.0));

    // When diagrams finish rendering, pending_preview_scroll re-issues scroll_to.
    let (revision, tone_generation, diagram_key) = match &runtime.document {
        DocumentState::Editable(doc) => {
            let key = preview::sources(&doc.path, &doc.preview_text, &doc.markdown_items)
                .into_iter()
                .next()
                .map(|src| blake3::hash(src.as_bytes()))
                .expect("expected mermaid diagram source");
            (doc.revision, doc.diagram_tone_generation, key)
        }
        _ => panic!("expected editable markdown document"),
    };
    let rendered = runtime.update(RepositoryAction::DiagramsRendered {
        identity,
        revision,
        tone_generation,
        result: vec![(diagram_key, preview::Diagram::Error("rendered".into()))],
    });
    assert!(
        rendered.units() > 0,
        "settling diagrams must re-apply scroll_to"
    );
    assert_eq!(runtime.pending_preview_scroll, None);
    assert_eq!(runtime.preview_scroll(), Some(420.0));

    // Live scroll tracker overrides viewports.preview when reading preview_scroll(),
    // including returning None when scrolled back to 0.0.
    runtime.preview_scroll_seen.set(Some(615.5));
    assert_eq!(runtime.preview_scroll(), Some(615.5));
    runtime.preview_scroll_seen.set(Some(0.0));
    assert_eq!(runtime.preview_scroll(), None);

    // Subsequent FindNext and query editing work cleanly in restored Preview.
    drop(runtime.update(RepositoryAction::FindNext { card }));
    assert_eq!(runtime.preview_find.current(), 1);
    drop(runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "two".into(),
    }));
    assert_eq!(runtime.preview_find.total(), 1);

    // User scrolling UP while Mermaid diagrams are still rendering prevents
    // DiagramsRendered from yanking the viewport back down to `target`.
    let card_up = CardId::new();
    let (mut rt_up, id_up) = RepositoryRuntime::selection_fixture(card_up, "up.md");
    drop(rt_up.update(RepositoryAction::FileLoaded {
        identity: id_up.clone(),
        result: Ok(LoadedFile {
            source: id_up.path.clone(),
            content: FileContent::Editable {
                text: md.into(),
                content_hash: blake3::hash(md.as_bytes()),
                markdown: true,
            },
        }),
    }));
    drop(rt_up.preview_at(card_up, 420.0));
    rt_up.preview_scroll_seen.set(Some(40.0));
    rt_up.preview_user_scrolled.set(true);
    let (rev_up, tone_up, key_up) = match &rt_up.document {
        DocumentState::Editable(doc) => {
            let key = preview::sources(&doc.path, &doc.preview_text, &doc.markdown_items)
                .into_iter()
                .next()
                .map(|src| blake3::hash(src.as_bytes()))
                .expect("expected mermaid diagram source");
            (doc.revision, doc.diagram_tone_generation, key)
        }
        _ => panic!("expected editable"),
    };
    let settled_after_user = rt_up.update(RepositoryAction::DiagramsRendered {
        identity: id_up,
        revision: rev_up,
        tone_generation: tone_up,
        result: vec![(key_up, preview::Diagram::Error("rendered".into()))],
    });
    assert_eq!(
        settled_after_user.units(),
        0,
        "must not yank back down after user scrolled"
    );
    assert_eq!(rt_up.preview_scroll(), Some(40.0));

    // Switching Preview (scrolled down) -> Edit at line 0 -> Preview aligned to
    // top clears stale `viewports.preview` so preview_scroll() does not report 520.0.
    let card_align = CardId::new();
    let (mut rt_align, id_align) = RepositoryRuntime::selection_fixture(card_align, "align.md");
    drop(rt_align.update(RepositoryAction::FileLoaded {
        identity: id_align.clone(),
        result: Ok(LoadedFile {
            source: id_align.path.clone(),
            content: FileContent::Editable {
                text: "# Heading\n\nbody\n".into(),
                content_hash: blake3::hash(b"# Heading\n\nbody\n"),
                markdown: true,
            },
        }),
    }));
    drop(rt_align.preview_at(card_align, 520.0));
    assert_eq!(rt_align.preview_scroll(), Some(520.0));
    drop(rt_align.update(RepositoryAction::ApplyMarkdownMode {
        card: card_align,
        preview: false,
    }));
    rt_align.move_cursor_to(LspPosition::new(0, 0));
    drop(rt_align.update(RepositoryAction::ApplyMarkdownMode {
        card: card_align,
        preview: true,
    }));
    assert_eq!(
        rt_align.preview_scroll(),
        None,
        "aligning Edit->Preview to top must not retain stale 520.0 offset"
    );

    // 2. Edit mode restore_find populates matches & index at caret (wrapping
    // past the last match) without moving caret, selection, or scroll, on both
    // synchronous and asynchronous (regex / FindLoaded) paths.
    let code_card = CardId::new();
    let code: String = (1..=80)
        .map(|line| format!("let needle_{line} = {line};\n"))
        .collect();
    let (mut code_runtime, _) = RepositoryRuntime::open_fixture(code_card, "lib.rs", &code);
    code_runtime.move_cursor_to(LspPosition::new(50, 4));
    let before_nav = code_runtime.navigation().and_then(|n| n.editor).unwrap();
    drop(code_runtime.restore_find(code_card, "needle".into()));
    let after_nav = code_runtime.navigation().and_then(|n| n.editor).unwrap();
    assert_eq!(after_nav.caret, before_nav.caret);
    assert_eq!(after_nav.selection, before_nav.selection);
    assert_eq!(code_runtime.find_query(), Some("needle"));
    assert_eq!(code_runtime.find_total, 80);
    assert_eq!(code_runtime.find_index, 50);

    // Async path (regex): FindLoaded populates index at caret without moving caret.
    code_runtime.find_options.regex = true;
    let async_task = code_runtime.restore_find(code_card, "needle_\\d+".into());
    assert!(async_task.units() > 0);
    let ticket = code_runtime.find_active.as_ref().unwrap().ticket;
    let matches = (0..80usize)
        .map(|line| {
            let start = text_editor::Position { line, column: 4 };
            let end = text_editor::Position { line, column: 12 };
            (start, end)
        })
        .collect();
    drop(code_runtime.update(RepositoryAction::FindLoaded {
        card: code_card,
        ticket,
        result: Ok(Some(matches)),
    }));
    assert_eq!(
        code_runtime
            .navigation()
            .and_then(|n| n.editor)
            .unwrap()
            .caret,
        before_nav.caret
    );
    assert_eq!(code_runtime.find_total, 80);
    assert_eq!(code_runtime.find_index, 50);
}

#[test]
fn preview_alignment_and_fragment_transitions_keep_scroll_state_consistent() {
    let card = CardId::new();
    let text = (0..60)
        .map(|i| format!("## Section {i}\n\nParagraph content for section {i}.\n\n"))
        .collect::<String>();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "guide.md", &text);
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.markdown = true;
    }
    if let Some(selected) = &mut runtime.selected {
        selected.unstaged = true;
    }
    runtime.set_diff_state(
        DiffBasis::IndexToWorktree,
        DiffState::ready(staged_text_diff(crate::diff_view::build_diff("", &text))),
    );

    // 1. Preview (520.0) -> Edit at line 0 -> Preview aligned to top clears
    //    viewports.preview so repeated Preview, Diff roundtrip, and
    //    restore_visible_scroll() all stay at 0.0.
    drop(runtime.preview_at(card, 520.0));
    assert_eq!(runtime.preview_scroll(), Some(520.0));
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: false,
    }));
    runtime.viewports.editor.line = 0;
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert_eq!(runtime.viewports.preview, 0.0);
    assert_eq!(runtime.preview_scroll(), None);

    // Repeated ApplyMarkdownMode { preview: true } keeps 0.0.
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert_eq!(runtime.viewports.preview, 0.0);
    assert_eq!(runtime.preview_scroll(), None);

    // Preview -> Diff -> Preview keeps 0.0.
    drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    }));
    assert_eq!(runtime.viewports.preview, 0.0);
    assert_eq!(runtime.preview_scroll(), None);

    // 2. Edit (lower line) -> Preview: executing programmatic scroll_to_item_fraction
    //    via operate() BEFORE the first TrackScroll::update immediately records
    //    preview_scroll_seen without setting preview_user_scrolled.
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: false,
    }));
    runtime.viewports.editor.line = 120;
    let align_task = runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: true,
    });
    assert!(align_task.units() > 0);
    let renderer = headless_renderer();
    let bounds = iced::Size::new(600.0, 260.0);
    let mut element = editor_surface(card, &runtime, TabFocus::default());
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, bounds),
    );
    use cosmic::iced::futures::Stream as _;
    let operation: Task<RepositoryAction> = iced::widget::scrollable::scroll_to(
        runtime.preview_scroll_id.clone(),
        iced::widget::scrollable::AbsoluteOffset {
            x: None,
            y: Some(360.0),
        },
    );
    // Execute programmatic scroll_to via TrackScroll::operate before any update().
    if let Some(mut stream) = iced::runtime::task::into_stream(operation) {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        while let std::task::Poll::Ready(Some(action)) =
            std::pin::Pin::new(&mut stream).poll_next(&mut cx)
        {
            if let iced::runtime::Action::Widget(mut op) = action {
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    op.as_mut(),
                );
            }
        }
    }
    assert_eq!(runtime.preview_scroll_seen.get(), Some(360.0));
    assert_eq!(runtime.preview_scroll(), Some(360.0));
    assert!(
        !runtime.preview_user_scrolled.get(),
        "programmatic operate() scroll must not mark preview_user_scrolled"
    );
    drop(element);

    // 3. Direct non-matching preview_fragment from Edit restores retained scroll
    //    so the UI and preview_scroll() stay synchronized.
    drop(runtime.update(RepositoryAction::ApplyMarkdownMode {
        card,
        preview: false,
    }));
    assert_eq!(runtime.viewports.preview, 360.0);
    let missing_task = runtime.preview_fragment(card, "no-such-heading");
    assert!(
        missing_task.units() > 0,
        "entering Preview from Edit on a non-matching fragment must restore retained scroll"
    );
    assert_eq!(runtime.preview_scroll(), Some(360.0));
}

#[test]
fn editor_context_menu_exposes_lsp_navigation_when_attached_and_tracks_right_click_position() {
    let card = CardId::new();
    let (mut runtime, _) =
        RepositoryRuntime::open_fixture(card, "lib.rs", "fn first() {}\nfn second() {}\n");
    assert_eq!(runtime.line_text(0).as_deref(), Some("fn first() {}"));
    assert_eq!(runtime.line_text(1).as_deref(), Some("fn second() {}"));
    assert_eq!(runtime.line_text(9), None);

    // Without an attached LSP document, only edit/clipboard commands appear.
    let DocumentState::Editable(doc) = &runtime.document else {
        panic!("expected editable document");
    };
    let without_lsp = view::editor_context_menu(card, doc, false, false, None);
    // Toggle comment follows the 6 commands, with 2 dividers.
    assert_eq!(without_lsp.len(), 9);

    // With an attached LSP document, Go to definition, Find references,
    // Rename symbol, Quick fix and Format file follow, targeting the recorded context-menu position.
    runtime.set_lsp_document(Some(LspDocumentId(1)));
    let clicked = LspPosition::new(1, 4);
    drop(runtime.update(RepositoryAction::ContextMenuAt {
        card,
        at: Some(clicked),
    }));
    assert_eq!(runtime.language.context_menu_at, Some(clicked));
    let DocumentState::Editable(doc) = &runtime.document else {
        panic!("expected editable document");
    };
    let with_lsp = view::editor_context_menu(
        card,
        doc,
        false,
        runtime.lsp_document().is_some(),
        runtime.language.context_menu_at,
    );
    assert_eq!(with_lsp.len(), 14);

    // Any normal editor action clears the stale right-click anchor.
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Move(text_editor::Motion::Right),
    }));
    assert_eq!(runtime.language.context_menu_at, None);

    // has_editor_results tracks hover/completions/diagnostics accurately.
    assert!(!runtime.has_editor_results());
    runtime.set_editor_hover(Some("`fn first()`"), Some(LspPosition::new(0, 3)));
    assert!(runtime.has_editor_results());
    // Replace field Escape dismisses editor results before closing Find.
    let escape_event = keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::Escape),
        modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    };
    assert!(matches!(
        super::replace_field_key(card, true, &escape_event),
        Some(RepositoryAction::Language {
            action: EditorLspAction::Dismiss,
            ..
        })
    ));
    assert!(matches!(
        super::replace_field_key(card, false, &escape_event),
        Some(RepositoryAction::CloseFind { .. })
    ));
    runtime.dismiss_editor_results();
    assert!(!runtime.has_editor_results());

    // Multi-edit Replace All records every replacement in take_buffer_edits(),
    // even when no LSP document is attached.
    let (mut rt, _) = RepositoryRuntime::open_fixture(card, "multi.txt", "foo\nfoo\nfoo\n");
    drop(rt.take_buffer_edits());
    drop(rt.update(RepositoryAction::OpenReplace { card }));
    drop(rt.update(RepositoryAction::FindQueryChanged {
        card,
        query: "foo".into(),
    }));
    drop(rt.update(RepositoryAction::ReplaceQueryChanged {
        card,
        query: "bar\nbaz".into(),
    }));
    drop(rt.update(RepositoryAction::ReplaceMatch { card, all: true }));
    let buffer_edits = rt
        .take_buffer_edits()
        .expect("Replace All records buffer edits without LSP");
    assert_eq!(
        buffer_edits.len(),
        3,
        "all three replacements must be captured, not only the first"
    );
}

/// The diff header reserves a 14×14 spinner slot so controls beside it never
/// jump, and must not show a "Refreshing diff" tooltip over that blank space
/// while the diff is idle.
#[test]
fn idle_diff_header_has_no_refreshing_diff_tooltip() {
    use cosmic::iced::advanced::widget::Tree;
    use cosmic::iced::advanced::{Layout, Shell, clipboard, layout};
    use cosmic::iced::{Event, Rectangle, Size, mouse, window};
    use std::time::{Duration, Instant};

    let open_on_hover = |refreshing: bool| {
        let card = CardId::new();
        let mut runtime = RepositoryRuntime::shown_diff_fixture(card);
        runtime.source_surface = SourceSurface::Diff;
        runtime.mutation_refresh_pending = refreshing;
        let mut slot = view::diff_review_controls(
            card,
            &runtime,
            &crate::shortcut_hints::EditorChords::default(),
            [false; 2],
        )
        .spinner;
        let renderer = headless_renderer();
        let mut tree = Tree::new(&slot);
        let viewport = Rectangle::with_size(Size::new(32.0, 32.0));
        let node = slot.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let at = node.bounds().center();
        let now = Instant::now();
        for event in [
            Event::Mouse(mouse::Event::CursorMoved { position: at }),
            Event::Window(window::Event::RedrawRequested(now)),
            Event::Window(window::Event::RedrawRequested(now + Duration::from_secs(2))),
        ] {
            slot.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(at),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
                &viewport,
            );
        }
        (
            crate::interaction::has_tooltip(&tree),
            crate::interaction::open_tooltips(&tree),
        )
    };

    assert_eq!(
        open_on_hover(false),
        (true, 0),
        "idle slot keeps tree shape with no tooltip"
    );
    assert_eq!(
        open_on_hover(true),
        (true, 1),
        "refreshing slot opens its tooltip"
    );
}
