use super::*;

const DISK_TEXT: &str = "baseline buffer\n";

struct CloneLspFixture {
    _directory: tempfile::TempDir,
    root: PathBuf,
}

impl CloneLspFixture {
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::write(root.join("main.rs"), DISK_TEXT).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"clone-lsp-fixture\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        for arguments in [
            vec!["init", "-q", "--template="],
            vec!["add", "main.rs", "Cargo.toml"],
        ] {
            // This guards against a stuck command and allows for slow startup
            // on a busy test host.
            let output = tokio::time::timeout(
                Duration::from_secs(60),
                tokio::process::Command::new("/usr/bin/git")
                    .env_clear()
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .current_dir(&root)
                    .args(["-c", "core.hooksPath=/dev/null"])
                    .args(arguments)
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .expect("private Git fixture command did not finish within 60 seconds")
            .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
        Self {
            _directory: directory,
            root,
        }
    }

    async fn app(&self, manager: LspManager, next_document: u64) -> (Cagents, CardId) {
        let mut app = context_inspector_test_app(true);
        app.settings.editor_auto_save = false;
        app.settings.language_servers = manager.servers().to_vec();
        app.lsp_ui.manager = manager;
        app.lsp_ui.next_document = next_document;
        app.active_workspace = Some(self.root.clone());
        let card = app.workspace.focused().unwrap();
        let view = RepositoryView {
            project: ProjectId::new(),
            repository: self.root.join(".git"),
            worktree: self.root.clone(),
            selected_file: None,
            reveal: None,
        };
        app.set_residency(card, Residency::Hot);
        let state = app.card_state_mut(card).unwrap();
        state.kind = CardKind::Repository(view.clone());
        let mut repository = RepositoryRuntime::new(view.clone());
        repository.set_auto_save(false);
        repository.restore_navigation(&crate::model::RepositoryNavigation {
            project: view.project,
            worktree: view.worktree,
            selected_file: Some("main.rs".into()),
            editor: None,
        });
        let load = repository_task(repository.initial_load(card));
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(repository)));
        settle_repository(&mut app, load).await;
        assert_eq!(
            repository_runtime(&app, card).editor_text().as_deref(),
            Some(DISK_TEXT)
        );
        wait_for_language_ready(&mut app, card).await;
        (app, card)
    }
}

async fn settle_repository(app: &mut Cagents, task: Task<Message>) {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut pending = std::collections::VecDeque::from([task]);
        let mut count = 0;
        while let Some(task) = pending.pop_front() {
            count += 1;
            assert!(count < 64, "repository callbacks must settle");
            let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                continue;
            };
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(
                    message @ Message::Repository(_),
                )) = action
                {
                    pending.push_back(app.update(message));
                }
            }
        }
    })
    .await
    .expect("actual repository workers and callbacks finish");
}

async fn wait_for_language_ready(app: &mut Cagents, card: CardId) {
    let events = app.lsp_ui.manager.events();
    tokio::time::timeout(Duration::from_secs(30), async {
        while app.lsp_context(card).unwrap().status != Some(LspStatus::Ready) {
            app.apply_lsp_event(events.recv().await.unwrap());
        }
    })
    .await
    .expect("real manager discovery and in-process server become ready");
}

fn prefix(app: &mut Cagents, card: CardId, text: &str) {
    let runtime = repository_runtime_mut(app, card);
    assert!(runtime.move_cursor_to(LspPosition::new(0, 0)));
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card,
            action: repository_widget::EditorAction::Edit(repository_widget::EditorEdit::Paste(
                Arc::new(text.into()),
            )),
        })),
    );
}

/// Public coordinate conversion reads the manager's actual immutable source.
/// Distinct astral prefixes make a wrong buffer observable without adding a
/// test-only snapshot accessor or trusting App's stored refusal flag.
fn assert_manager_source(app: &Cagents, doc: LspDocumentId, text: &str) {
    let line = text.strip_suffix('\n').unwrap();
    let mut utf16 = 0;
    let mut scalar = 0;
    for character in line.chars() {
        assert_eq!(
            app.lsp_ui
                .manager
                .scalar_position(doc, LspPosition::new(0, utf16))
                .unwrap(),
            LspPosition::new(0, scalar)
        );
        utf16 += character.len_utf16() as u32;
        scalar += 1;
    }
    assert_eq!(
        app.lsp_ui
            .manager
            .scalar_position(doc, LspPosition::new(0, utf16))
            .unwrap(),
        LspPosition::new(0, scalar)
    );
    assert!(
        app.lsp_ui
            .manager
            .scalar_position(doc, LspPosition::new(0, utf16 + 1))
            .is_err()
    );
}

fn restart_action(app: &Cagents, card: CardId) -> InspectorAction {
    inspector::restart_action(card, app.lsp_context(card).unwrap())
        .expect("the Problems section exposes recovery")
}

fn assert_blocked(app: &Cagents, card: CardId, owner: CardId, doc: LspDocumentId) {
    assert!(app.lsp_document(card).is_none());
    assert!(repository_runtime(app, card).lsp_document().is_none());
    assert_eq!(app.lsp_document(owner), Some(doc));
    assert_eq!(repository_runtime(app, owner).lsp_document(), Some(doc));
    assert_eq!(app.lsp_ui.documents.get(&doc), Some(&owner));
    assert!(matches!(
        &app.lsp_context(card).unwrap().status,
        Some(LspStatus::Unavailable { reason }) if reason.contains("another pane")
    ));
    let _ = restart_action(app, card);
}

#[tokio::test]
async fn dirty_repository_clone_cannot_replace_original_language_source_on_load_edit_or_retry() {
    let fixture = CloneLspFixture::new().await;
    // This existing fixture supplies a finite in-process protocol transport;
    // the manager still performs real registration, discovery and versioning.
    let (manager, holder) = crate::lsp::test_support::progress_fixture().await;
    let (mut app, source) = fixture.app(manager, holder.doc.0 + 1).await;
    let original_runtime = repository_runtime(&app, source) as *const RepositoryRuntime;
    prefix(&mut app, source, "🌲🌲");
    let dirty = format!("🌲🌲{DISK_TEXT}");
    let doc = app.lsp_document(source).unwrap();
    let version = app.lsp_ui.manager.document_version(doc).unwrap();
    let next_document = app.lsp_ui.next_document;
    assert_eq!(
        repository_runtime(&app, source).editor_text().as_deref(),
        Some(dirty.as_str())
    );
    assert!(repository_runtime(&app, source).is_dirty());
    assert_manager_source(&app, doc, &dirty);

    let task = app.clone_focused_pane();
    let clone = app.workspace.focused().unwrap();
    assert_ne!(clone, source);
    settle_repository(&mut app, task).await;
    assert_eq!(
        repository_runtime(&app, clone).editor_text().as_deref(),
        Some(DISK_TEXT)
    );
    assert!(!repository_runtime(&app, clone).is_dirty());
    assert_blocked(&app, clone, source, doc);
    assert_eq!(app.lsp_ui.next_document, next_document);
    assert_eq!(app.lsp_ui.manager.document_version(doc), Some(version));
    assert_manager_source(&app, doc, &dirty);

    prefix(&mut app, clone, "🦀");
    let edited_clone = format!("🦀{DISK_TEXT}");
    for _ in 0..2 {
        let action = restart_action(&app, clone);
        drop(app.update(Message::ContextInspector(action)));
        assert_blocked(&app, clone, source, doc);
        assert_eq!(app.lsp_ui.next_document, next_document);
        assert_eq!(app.lsp_ui.manager.document_version(doc), Some(version));
        assert_manager_source(&app, doc, &dirty);
    }
    app.apply_lsp_event(LspEvent::Resources { doc });
    assert_blocked(&app, clone, source, doc);
    assert_eq!(
        repository_runtime(&app, source).editor_text().as_deref(),
        Some(dirty.as_str())
    );
    assert_eq!(
        repository_runtime(&app, clone).editor_text().as_deref(),
        Some(edited_clone.as_str())
    );
    assert_eq!(
        repository_runtime(&app, source) as *const RepositoryRuntime,
        original_runtime
    );
    assert!(
        repository_runtime(&app, source).is_dirty() && repository_runtime(&app, clone).is_dirty()
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("main.rs")).unwrap(),
        DISK_TEXT
    );
    app.lsp_ui.manager.begin_shutdown().await;
}

#[tokio::test]
async fn clean_clones_diverge_without_sharing_language_edits_and_retry_after_owner_release() {
    let fixture = CloneLspFixture::new().await;
    let (manager, holder) = crate::lsp::test_support::progress_fixture().await;
    let (mut app, source) = fixture.app(manager, holder.doc.0 + 1).await;
    let doc = app.lsp_document(source).unwrap();
    let initial_version = app.lsp_ui.manager.document_version(doc).unwrap();
    let task = app.clone_focused_pane();
    let clone = app.workspace.focused().unwrap();
    settle_repository(&mut app, task).await;
    assert_blocked(&app, clone, source, doc);
    assert_eq!(
        app.lsp_ui.manager.document_version(doc),
        Some(initial_version)
    );
    assert_manager_source(&app, doc, DISK_TEXT);

    prefix(&mut app, source, "🌲");
    let source_text = format!("🌲{DISK_TEXT}");
    let source_version = app.lsp_ui.manager.document_version(doc).unwrap();
    assert!(source_version > initial_version);
    assert_manager_source(&app, doc, &source_text);
    prefix(&mut app, clone, "🦀🦀");
    let clone_text = format!("🦀🦀{DISK_TEXT}");
    assert_eq!(
        app.lsp_ui.manager.document_version(doc),
        Some(source_version)
    );
    assert_manager_source(&app, doc, &source_text);
    assert_eq!(
        repository_runtime(&app, source).editor_text().as_deref(),
        Some(source_text.as_str())
    );
    assert_eq!(
        repository_runtime(&app, clone).editor_text().as_deref(),
        Some(clone_text.as_str())
    );

    // This is the actual App release hook used when a buffer closes or
    // navigates away. Releasing LSP ownership need not discard its local text.
    app.close_lsp_document(source);
    assert!(app.lsp_ui.manager.document_version(doc).is_none());
    assert!(!app.lsp_ui.documents.contains_key(&doc));
    let action = restart_action(&app, clone);
    drop(app.update(Message::ContextInspector(action)));
    let admitted = app
        .lsp_document(clone)
        .expect("ordinary Restart admits the current buffer");
    assert_ne!(admitted, doc);
    assert_eq!(
        repository_runtime(&app, clone).lsp_document(),
        Some(admitted)
    );
    assert_eq!(app.lsp_ui.documents.get(&admitted), Some(&clone));
    wait_for_language_ready(&mut app, clone).await;
    assert_manager_source(&app, admitted, &clone_text);
    let admitted_version = app.lsp_ui.manager.document_version(admitted).unwrap();
    prefix(&mut app, clone, "🌳");
    let latest = format!("🌳{clone_text}");
    assert!(app.lsp_ui.manager.document_version(admitted).unwrap() > admitted_version);
    assert_manager_source(&app, admitted, &latest);
    assert_eq!(
        repository_runtime(&app, source).editor_text().as_deref(),
        Some(source_text.as_str())
    );

    let next_document = app.lsp_ui.next_document;
    let task = app.clone_focused_pane();
    let third = app.workspace.focused().unwrap();
    assert_ne!(third, clone);
    settle_repository(&mut app, task).await;
    assert_blocked(&app, third, clone, admitted);
    assert_eq!(app.lsp_ui.next_document, next_document);
    assert_eq!(
        repository_runtime(&app, third).editor_text().as_deref(),
        Some(DISK_TEXT)
    );
    assert_eq!(
        repository_runtime(&app, clone).editor_text().as_deref(),
        Some(latest.as_str())
    );
    assert_manager_source(&app, admitted, &latest);
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("main.rs")).unwrap(),
        DISK_TEXT
    );
    app.lsp_ui.manager.begin_shutdown().await;
}

async fn repository_message(task: Task<Message>) -> Message {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut stream = iced::runtime::task::into_stream(task).expect("repository worker task");
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(cosmic::Action::App(
                message @ Message::Repository(_),
            )) = action
            {
                return message;
            }
        }
        panic!("actual repository worker must answer");
    })
    .await
    .expect("repository answer is bounded")
}

/// Drive the original worker stream and its widget operations together: a
/// widget operation can own the producer that lets that same stream settle.
/// Keep its resulting focus in one actual App tree rather than replaying it.
fn settle_navigation(
    executor: &tokio::runtime::Runtime,
    app: &mut Cagents,
    task: Task<Message>,
) -> Option<widget::Id> {
    use cosmic::iced::advanced::layout;
    use cosmic::iced::advanced::widget::{Operation, Tree, operation};
    use cosmic::iced::{Size, advanced::Layout};

    // Like the existing focus reader, headless renderer setup runs outside
    // Tokio and outside the worker/callback clock. That clock never renews.
    let renderer = headless_renderer();
    let mut tree = {
        let mut element = cosmic::Application::view(&*app);
        Tree::new(element.as_widget_mut())
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut pending = std::collections::VecDeque::from([task]);
    let mut count = 0;
    while let Some(task) = pending.pop_front() {
        count += 1;
        assert!(count < 64, "navigation callbacks must settle");
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            continue;
        };
        loop {
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .expect("actual navigation workers and callbacks finish");
            let Some(action) = executor
                .block_on(async { tokio::time::timeout(remaining, stream.next()).await })
                .expect("actual navigation workers and callbacks finish")
            else {
                break;
            };
            match action {
                iced::runtime::Action::Output(cosmic::Action::App(
                    message @ Message::Repository(_),
                )) => {
                    let callback = {
                        // LSP admission observes the original runtime, but
                        // this entry ends before any widget work below.
                        let _runtime_entry = executor.enter();
                        app.update(message)
                    };
                    pending.push_back(callback);
                }
                iced::runtime::Action::Widget(mut operation) => {
                    let mut element = cosmic::Application::view(&*app);
                    tree.diff(element.as_widget_mut());
                    let node = element.as_widget_mut().layout(
                        &mut tree,
                        &renderer,
                        &layout::Limits::new(Size::ZERO, Size::new(1600.0, 1200.0)),
                    );
                    loop {
                        assert!(
                            std::time::Instant::now() <= deadline,
                            "actual navigation workers and callbacks finish"
                        );
                        element.as_widget_mut().operate(
                            &mut tree,
                            Layout::new(&node),
                            &renderer,
                            &mut operation,
                        );
                        match operation.finish() {
                            operation::Outcome::Chain(next) => operation = next,
                            _ => break,
                        }
                    }
                    drop(operation);
                }
                _ => {}
            }
            assert!(
                std::time::Instant::now() <= deadline,
                "actual navigation workers and callbacks finish"
            );
        }
    }

    let mut element = cosmic::Application::view(&*app);
    tree.diff(element.as_widget_mut());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(1600.0, 1200.0)),
    );
    let found: Arc<std::sync::Mutex<Option<widget::Id>>> = Default::default();
    let sink = Arc::clone(&found);
    let mut probe = operation::map(operation::focusable::find_focused(), move |id| {
        *sink.lock().expect("the probe is not shared across a panic") = Some(id);
    });
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut probe);
    let _ = probe.finish();

    found.lock().expect("the probe survived").clone()
}

#[test]
fn cross_file_jump_uses_loaded_clone_buffer_without_taking_its_language_owner() {
    const TARGET_TEXT: &str = "header\nx🦀target\nlast\n";
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let fixture = executor.block_on(CloneLspFixture::new());
    std::fs::write(fixture.root.join("other.rs"), TARGET_TEXT).unwrap();
    let (manager, holder) = executor.block_on(crate::lsp::test_support::progress_fixture());
    let (mut app, source) = executor.block_on(fixture.app(manager, holder.doc.0 + 1));
    let task = app.clone_focused_pane();
    let owner = app.workspace.focused().unwrap();
    executor.block_on(settle_repository(&mut app, task));
    assert_ne!(owner, source);
    let task = app.update(Message::Repository(RepositoryAction::OpenFile {
        card: owner,
        path: "other.rs".into(),
    }));
    executor.block_on(settle_repository(&mut app, task));
    executor.block_on(wait_for_language_ready(&mut app, owner));
    let doc = app.lsp_document(owner).unwrap();
    // Make the owning pane's current snapshot observably different from the
    // disk text A is about to load: the same UTF-16 coordinate means (1,3)
    // there, but (1,2) in A after its astral character is counted correctly.
    prefix(&mut app, owner, "🌳\n");
    let owner_text = format!("🌳\n{TARGET_TEXT}");
    let owner_version = app.lsp_ui.manager.document_version(doc).unwrap();
    assert_eq!(
        app.lsp_ui
            .manager
            .scalar_position(doc, LspPosition::new(1, 3))
            .unwrap(),
        LspPosition::new(1, 3)
    );
    let next_document = app.lsp_ui.next_document;
    drop(app.update(Message::FocusCard(source)));
    app.workspace.resize_viewport(1200.0);
    let _ = app.workspace.take_widget_focus_request();
    assert!(repository_runtime(&app, source).can_open_file(Path::new("other.rs")));
    let task = app.update(Message::ContextInspector(
        InspectorAction::JumpToLspLocation {
            card: source,
            path: fixture.root.join("other.rs"),
            at: LspPosition::new(1, 3),
            coordinates: LspCoordinates::Utf16,
        },
    ));
    assert!(app.lsp_ui.pending_jumps.contains_key(&source));
    let focus = settle_navigation(&executor, &mut app, task);
    assert_eq!(
        repository_runtime(&app, source).selected_path(),
        Some(Path::new("other.rs"))
    );
    assert_eq!(
        repository_runtime(&app, source).editor_text().as_deref(),
        Some(TARGET_TEXT)
    );
    assert_eq!(
        repository_runtime(&app, source).cursor_position(),
        Some(LspPosition::new(1, 2))
    );
    assert!(!app.lsp_ui.pending_jumps.contains_key(&source));
    assert_blocked(&app, source, owner, doc);
    assert_eq!(focus, Some(repository_widget::editor_focus_id(source)));
    assert_eq!(app.lsp_ui.next_document, next_document);

    // An ordinary later open has no parked position to replay. Opening the
    // same refused file through Files must not revive the earlier jump.
    let task = app.update(Message::Repository(RepositoryAction::OpenFile {
        card: source,
        path: "main.rs".into(),
    }));
    executor.block_on(settle_repository(&mut app, task));
    let task = app.update(Message::Repository(RepositoryAction::OpenFile {
        card: source,
        path: "other.rs".into(),
    }));
    executor.block_on(settle_repository(&mut app, task));
    assert_eq!(
        repository_runtime(&app, source).cursor_position(),
        Some(LspPosition::new(0, 0))
    );
    assert!(!app.lsp_ui.pending_jumps.contains_key(&source));

    // Retain an actual earlier read, start a newer jump/open, then deliver
    // the obsolete callback. Its rejected generation must not consume the
    // newer parked jump or publish an Open from the wrong read.
    let task = app.update(Message::Repository(RepositoryAction::OpenFile {
        card: source,
        path: "main.rs".into(),
    }));
    executor.block_on(settle_repository(&mut app, task));
    let task = app.update(Message::Repository(RepositoryAction::OpenFile {
        card: source,
        path: "other.rs".into(),
    }));
    let obsolete_read = executor.block_on(repository_message(task));
    assert!(matches!(
        &obsolete_read,
        Message::Repository(RepositoryAction::FileLoadedAt { .. })
    ));
    let task = app.update(Message::ContextInspector(
        InspectorAction::JumpToLspLocation {
            card: source,
            path: fixture.root.join("other.rs"),
            at: LspPosition::new(1, 3),
            coordinates: LspCoordinates::Utf16,
        },
    ));
    let open = executor.block_on(repository_message(task));
    assert!(
        matches!(&open, Message::Repository(RepositoryAction::OpenFile { card, path })
        if *card == source && path == Path::new("other.rs"))
    );
    let current_read = app.update(open);
    drop(app.update(obsolete_read));
    assert!(repository_runtime(&app, source).editor_text().is_none());
    assert_eq!(
        app.lsp_ui.pending_jumps[&source].path,
        fixture.root.join("other.rs")
    );
    assert_eq!(app.lsp_ui.pending_jumps[&source].at, LspPosition::new(1, 3));
    let focus = settle_navigation(&executor, &mut app, current_read);
    assert_eq!(
        repository_runtime(&app, source).cursor_position(),
        Some(LspPosition::new(1, 2))
    );
    assert!(!app.lsp_ui.pending_jumps.contains_key(&source));
    assert_eq!(focus, Some(repository_widget::editor_focus_id(source)));
    assert_blocked(&app, source, owner, doc);
    assert_eq!(
        app.lsp_ui.manager.document_version(doc),
        Some(owner_version)
    );
    assert_eq!(
        repository_runtime(&app, owner).editor_text().as_deref(),
        Some(owner_text.as_str())
    );
    assert!(repository_runtime(&app, owner).is_dirty());
    assert!(!repository_runtime(&app, source).is_dirty());
    assert_eq!(
        app.lsp_ui
            .manager
            .scalar_position(doc, LspPosition::new(1, 3))
            .unwrap(),
        LspPosition::new(1, 3)
    );
    assert_eq!(
        app.lsp_ui
            .manager
            .scalar_position(doc, LspPosition::new(2, 3))
            .unwrap(),
        LspPosition::new(2, 2)
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("other.rs")).unwrap(),
        TARGET_TEXT
    );
    executor.block_on(app.lsp_ui.manager.begin_shutdown());
}

#[test]
fn loaded_jump_coordinates_reject_surrogate_splits_and_invalid_lines() {
    let native: repository_widget::text_editor::Content<cosmic::Renderer> =
        repository_widget::text_editor::Content::with_text("header\r\nx🦀target\r\n");
    let snapshot = native.text_snapshot();
    for source in [
        repository_widget::LspChangeText::Text("header\r\nx🦀target\r\n".into()),
        repository_widget::LspChangeText::Snapshot(snapshot),
    ] {
        assert_eq!(
            Cagents::loaded_lsp_scalar_position(&source, LspPosition::new(1, 3)),
            Ok(LspPosition::new(1, 2))
        );
        assert!(
            Cagents::loaded_lsp_scalar_position(&source, LspPosition::new(1, 2))
                .unwrap_err()
                .contains("splits a surrogate pair")
        );
        assert!(Cagents::loaded_lsp_scalar_position(&source, LspPosition::new(1, 100)).is_err());
        assert!(Cagents::loaded_lsp_scalar_position(&source, LspPosition::new(99, 0)).is_err());
        assert_eq!(
            Cagents::loaded_lsp_scalar_position(&source, LspPosition::new(2, 0)),
            Ok(LspPosition::new(2, 0))
        );
    }
}
