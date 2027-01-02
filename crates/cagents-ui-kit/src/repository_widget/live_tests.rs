//! Contract tests use the real native backend and actual asynchronous reader.
use super::*;
#[cfg(target_os = "linux")]
use crate::file_watch::{Target, paths::native_watch_count};
use iced::futures::StreamExt;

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
async fn opened(root: &Path, path: &str) -> (CardId, RepositoryRuntime) {
    let card = CardId::new();
    let mut runtime = RepositoryRuntime::new_directory(RepositoryView {
        project: crate::model::ProjectId::new(),
        repository: root.into(),
        worktree: root.into(),
        selected_file: Some(path.into()),
        reveal: None,
    });
    let task = runtime.open_file(card, path.into());
    settle(&mut runtime, task).await;
    let watch = runtime.document_watch.as_ref().expect("document watch");
    assert_eq!(
        watch.error(),
        None,
        "native watch must be active for {} at revision {}",
        root.join(path).display(),
        watch.revision()
    );
    (card, runtime)
}
async fn change(card: CardId, runtime: &mut RepositoryRuntime) {
    let watch = runtime.document_watch.as_ref().unwrap().clone();
    tokio::time::timeout(Duration::from_secs(5), watch.receiver().recv())
        .await
        .expect("native event timed out (no polling fallback)")
        .unwrap();
    let task = runtime.update(RepositoryAction::DocumentChanged {
        card,
        watch: watch.id(),
    });
    settle(runtime, task).await;
}
async fn text(card: CardId, runtime: &mut RepositoryRuntime, expected: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while runtime.editor_text().as_deref() != Some(expected) {
            change(card, runtime).await;
        }
    })
    .await
    .expect("native update failed to converge");
}
#[tokio::test]
async fn native_in_place_same_size_and_repeated_atomic_replacement() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "before\n").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    std::fs::write(&path, "after!\n").unwrap();
    text(card, &mut runtime, "after!\n").await;
    for marker in ["second\n", "third!\n", "fourth\n"] {
        std::fs::write(root.path().join("save.tmp"), marker).unwrap();
        std::fs::rename(root.path().join("save.tmp"), &path).unwrap();
        text(card, &mut runtime, marker).await;
    }
}
#[tokio::test]
async fn native_delete_recreate_and_replaced_nested_parent() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("nested/deep")).unwrap();
    let path = root.path().join("nested/deep/live.txt");
    std::fs::write(&path, "before").unwrap();
    let (card, mut runtime) = opened(root.path(), "nested/deep/live.txt").await;
    std::fs::remove_file(&path).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !runtime.has_save_conflict() {
            change(card, &mut runtime).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(runtime.editor_text().as_deref(), Some("before"));
    assert!(
        runtime
            .save_error()
            .unwrap()
            .contains("live.txt was deleted or moved")
    );
    std::fs::write(&path, "recreated").unwrap();
    text(card, &mut runtime, "recreated").await;
    std::fs::rename(root.path().join("nested"), root.path().join("moved")).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !runtime.has_save_conflict() {
            change(card, &mut runtime).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(runtime.editor_text().as_deref(), Some("recreated"));
    std::fs::create_dir_all(root.path().join("nested/deep")).unwrap();
    std::fs::write(&path, "new parent").unwrap();
    text(card, &mut runtime, "new parent").await;
    std::fs::write(&path, "still live").unwrap();
    text(card, &mut runtime, "still live").await;
}

#[tokio::test]
async fn unavailable_clean_buffer_retains_history_and_recovers_only_its_observation() {
    unavailable_clean_buffer_retention_contract("live.txt").await;
}

#[tokio::test]
async fn unavailable_symlink_target_retains_history_and_recovers_only_its_observation() {
    for selected in ["link.txt", "outer.txt"] {
        unavailable_clean_buffer_retention_contract(selected).await;
    }
}

async fn unavailable_clean_buffer_retention_contract(selected: &str) {
    for type_after_deletion in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let linked = selected != "live.txt";
        let source = if linked {
            "target/live.txt"
        } else {
            "live.txt"
        };
        if linked {
            std::fs::create_dir(root.path().join("target")).unwrap();
            std::os::unix::fs::symlink(source, root.path().join("link.txt")).unwrap();
            if selected == "outer.txt" {
                std::os::unix::fs::symlink("link.txt", root.path().join("outer.txt")).unwrap();
            }
        }
        let path = root.path().join(source);
        let baseline = "first line\nsecond line\nthird\n";
        std::fs::write(&path, baseline).unwrap();
        let (card, mut runtime) = opened(root.path(), selected).await;
        assert!(runtime.configure_save_recovery(Default::default(), vec![root.path().to_owned()]));
        runtime.set_auto_save(false);
        for action in [
            RepositoryAction::EditorAction {
                card,
                action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
            },
            RepositoryAction::Undo { card },
        ] {
            let task = runtime.update(action);
            settle(&mut runtime, task).await;
        }
        assert!(!runtime.is_dirty());
        let DocumentState::Editable(document) = &mut runtime.document else {
            panic!("actual read opened an editable document")
        };
        assert!(document.history.can_redo());
        document.content.set_cursor(text_editor::Cursor {
            position: text_editor::Position { line: 1, column: 3 },
            selection: Some(text_editor::Position { line: 0, column: 1 }),
        });
        let cursor = document.content.cursor();
        let buffer = document.content.text_snapshot().text();
        assert_eq!(document.source, Path::new(source));
        let source = document.source.clone();
        let saved_hash = document.disk_hash;
        let revision = document.revision;
        let lsp_version = document.lsp_version;
        let identity = runtime.current_identity(card, selected.into());
        let original = runtime.retained_editor_root().unwrap();
        let watch = runtime.document_watch.as_ref().unwrap().id();
        let descriptor = runtime.descriptor.clone();
        runtime.viewports.editor = text_editor::ScrollPosition {
            line: 1,
            vertical: 0.25,
            horizontal: 24.0,
        };
        let viewport = runtime.viewports.editor;
        runtime.set_auto_save(true);
        drop(runtime.take_restored_editor_focus(card));
        drop(runtime.take_lsp_intents());

        std::fs::remove_file(&path).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !runtime.has_save_conflict() {
                change(card, &mut runtime).await;
            }
        })
        .await
        .unwrap();
        let DocumentState::Editable(document) = &runtime.document else {
            panic!("a failed external read must retain the last readable buffer")
        };
        assert!(Arc::ptr_eq(
            &buffer,
            &document.content.text_snapshot().text()
        ));
        assert_eq!(document.content.cursor(), cursor);
        assert_eq!(document.source, source);
        assert_eq!(document.disk_hash, saved_hash);
        assert_eq!(document.saved_text, baseline);
        assert_eq!(document.revision, revision);
        assert_eq!(document.lsp_version, lsp_version);
        assert!(document.history.can_redo());
        assert_eq!(runtime.current_identity(card, selected.into()), identity);
        assert_eq!(runtime.document_watch.as_ref().unwrap().id(), watch);
        assert_eq!(runtime.descriptor, descriptor);
        assert_eq!(runtime.viewports.editor, viewport);
        assert!(Arc::ptr_eq(
            &original,
            &runtime.retained_editor_root().unwrap()
        ));
        assert!(runtime.original_read_attested);
        assert!(runtime.take_lsp_intents().is_empty());
        assert!(runtime.take_restored_editor_focus(card).is_none());
        assert!(
            runtime
                .save_error()
                .unwrap()
                .contains("Your text is kept here")
        );
        if linked {
            assert!(
                runtime
                    .save_error()
                    .unwrap()
                    .contains(&format!("{selected} no longer leads to this file"))
            );
            #[cfg(target_os = "linux")]
            assert_eq!(
                native_watch_count(&root.path().join("target")),
                1,
                "the missing physical source must stay watched for recreation"
            );
        }

        if type_after_deletion {
            let task = runtime.update(RepositoryAction::EditorAction {
                card,
                action: text_editor::Action::Edit(text_editor::Edit::Insert('y')),
            });
            settle(&mut runtime, task).await;
            assert!(runtime.is_dirty());
        } else {
            // Its text is nowhere else now, so it can be saved unedited.
            assert!(runtime.can_save());
        }
        drop(runtime.auto_save_task(card));
        assert!(runtime.auto_save_pending.is_none());
        assert!(!runtime.is_saving());
        assert!(!path.exists());
        let DocumentState::Editable(document) = &runtime.document else {
            panic!()
        };
        let retained = document.content.text_snapshot().text();
        let cursor = document.content.cursor();

        std::fs::write(&path, baseline).unwrap();
        // Text equality would pass before consuming the recovery event for
        // the clean case. Wait for the actual reader to clear its warning.
        tokio::time::timeout(Duration::from_secs(5), async {
            while runtime.has_save_conflict() || runtime.save_error().is_some() {
                change(card, &mut runtime).await;
            }
        })
        .await
        .unwrap();
        let DocumentState::Editable(document) = &runtime.document else {
            panic!()
        };
        assert!(Arc::ptr_eq(
            &retained,
            &document.content.text_snapshot().text()
        ));
        assert_eq!(document.content.cursor(), cursor);
        assert_eq!(document.source, source);
        assert_eq!(document.disk_hash, saved_hash);
        assert_eq!(runtime.current_identity(card, selected.into()), identity);
        assert_eq!(runtime.is_dirty(), type_after_deletion);
        assert!(runtime.original_read_attested);
        assert!(Arc::ptr_eq(
            &original,
            &runtime.retained_editor_root().unwrap()
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), baseline);
        if type_after_deletion {
            assert!(runtime.auto_save_revision().is_some());
            let task = runtime.update(RepositoryAction::Undo { card });
            settle(&mut runtime, task).await;
            assert_eq!(runtime.editor_text().as_deref(), Some(baseline));
        } else {
            assert!(document.history.can_redo());
        }
    }
}

#[tokio::test]
async fn unavailable_symlink_target_stays_watched_after_a_failed_explicit_reload() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("target")).unwrap();
    let path = root.path().join("target/live.txt");
    std::fs::write(&path, "saved text").unwrap();
    std::os::unix::fs::symlink("target/live.txt", root.path().join("link.txt")).unwrap();
    let (card, mut runtime) = opened(root.path(), "link.txt").await;
    let original = runtime.retained_editor_root().unwrap();
    std::fs::remove_file(&path).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !runtime.has_save_conflict() {
            change(card, &mut runtime).await;
        }
    })
    .await
    .unwrap();
    let DocumentState::Editable(document) = &mut runtime.document else {
        panic!("the missing target must retain its readable buffer")
    };
    document.content.set_cursor(text_editor::Cursor {
        position: text_editor::Position { line: 0, column: 5 },
        selection: Some(text_editor::Position { line: 0, column: 1 }),
    });
    let cursor = document.content.cursor();
    let buffer = document.content.text_snapshot().text();
    let task = runtime.update(RepositoryAction::Reload { card });
    assert!(runtime.retains_reload_buffer());
    settle(&mut runtime, task).await;
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("failed Reload must keep the same buffer")
    };
    assert!(Arc::ptr_eq(
        &buffer,
        &document.content.text_snapshot().text()
    ));
    assert_eq!(document.content.cursor(), cursor);
    assert_eq!(document.source, Path::new("target/live.txt"));
    assert!(!runtime.original_read_attested);
    assert!(
        runtime
            .save_error()
            .unwrap()
            .contains("link.txt no longer leads to this file")
    );
    #[cfg(target_os = "linux")]
    assert_eq!(
        native_watch_count(&root.path().join("target")),
        1,
        "failed Reload must not drop the retained physical source watch"
    );

    // Only a real nested target event can attest this recreated baseline;
    // no explicit watch rearm or injected read supplies its recovery.
    std::fs::write(&path, "saved text").unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !runtime.original_read_attested {
            change(card, &mut runtime).await;
        }
    })
    .await
    .unwrap();
    let DocumentState::Editable(document) = &runtime.document else {
        panic!()
    };
    assert!(Arc::ptr_eq(
        &buffer,
        &document.content.text_snapshot().text()
    ));
    assert_eq!(document.content.cursor(), cursor);
    assert!(Arc::ptr_eq(
        &original,
        &runtime.retained_editor_root().unwrap()
    ));
    // The file is back as it was, so nothing is left to say about it.
    assert!(runtime.save_error().is_none());
    let task = runtime.update(RepositoryAction::Reload { card });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.editor_text().as_deref(), Some("saved text"));
    assert_eq!(runtime.linked_source(), Some(Path::new("target/live.txt")));
    assert!(runtime.save_error().is_none());
    assert!(!runtime.has_save_conflict());
    assert!(runtime.original_read_attested);
}

async fn until_missing(card: CardId, runtime: &mut RepositoryRuntime) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !runtime.deleted_on_disk() {
            change(card, runtime).await;
        }
    })
    .await
    .unwrap();
}

/// #4340, #2877: the text of a deleted file, edited or not, is saved back
/// with the folders that went with it, also after a Retry that found nothing.
#[tokio::test]
async fn saving_a_deleted_file_creates_it_again() {
    if test_support::isolated_test(
        "repository_widget::live_tests::saving_a_deleted_file_creates_it_again",
    ) {
        return;
    }
    for (edited, retried) in [(false, false), (false, true), (true, false), (true, true)] {
        let root = retained_save_tests::Checkout::new();
        std::fs::create_dir_all(root.path().join("nested/deep")).unwrap();
        let path = root.path().join("nested/deep/live.txt");
        std::fs::write(&path, "mine").unwrap();
        std::fs::set_permissions(&path, mode(0o755)).unwrap();
        let (card, mut runtime) = opened(root.path(), "nested/deep/live.txt").await;
        assert!(runtime.configure_save_recovery(Default::default(), vec![root.path().to_owned()]));
        if edited {
            let task = runtime.update(RepositoryAction::EditorAction {
                card,
                action: text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(
                    "still ".into(),
                ))),
            });
            settle(&mut runtime, task).await;
        }
        std::fs::remove_dir_all(root.path().join("nested")).unwrap();
        until_missing(card, &mut runtime).await;
        assert_eq!(runtime.inspector_context().document, "Deleted on disk");
        assert!(runtime.auto_save_revision().is_none());
        if retried {
            let task = runtime.update(RepositoryAction::Reload { card });
            settle(&mut runtime, task).await;
            assert!(runtime.deleted_on_disk());
        }
        assert!(runtime.can_save());
        let task = runtime.update(RepositoryAction::Save {
            card,
            overwrite: false,
        });
        settle(&mut runtime, task).await;
        let text = if edited { "still mine" } else { "mine" };
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(runtime.save_error(), None);
        assert!(!runtime.has_save_conflict() && !runtime.is_dirty());
        assert!(!runtime.deleted_on_disk());
        assert_ne!(
            std::os::unix::fs::PermissionsExt::mode(&path.metadata().unwrap().permissions())
                & 0o100,
            0,
            "a script still runs"
        );

        // The next save is an ordinary one.
        let task = runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new("!".into()))),
        });
        settle(&mut runtime, task).await;
        let task = runtime.update(RepositoryAction::Save {
            card,
            overwrite: false,
        });
        settle(&mut runtime, task).await;
        assert_eq!(runtime.save_error(), None);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            runtime.editor_text().unwrap()
        );
    }
}

/// A link that stops leading to its file leaves the text with that file,
/// which a save writes and, if it is gone too, creates.
#[tokio::test]
async fn text_opened_through_a_link_is_saved_to_the_file_it_came_from() {
    if test_support::isolated_test(
        "repository_widget::live_tests::text_opened_through_a_link_is_saved_to_the_file_it_came_from",
    ) {
        return;
    }
    let edit = async |runtime: &mut RepositoryRuntime, card, text: char| {
        let task = runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert(text)),
        });
        settle(runtime, task).await;
    };
    for case in ["elsewhere", "discard", "link gone", "both gone", "changed"] {
        let root = retained_save_tests::Checkout::new();
        let (link, first, second) = (
            root.path().join("link.txt"),
            root.path().join("first.txt"),
            root.path().join("second.txt"),
        );
        std::fs::write(&first, "first").unwrap();
        std::fs::write(&second, "second").unwrap();
        std::os::unix::fs::symlink("first.txt", &link).unwrap();
        let (card, mut runtime) = opened(root.path(), "link.txt").await;
        assert!(runtime.configure_save_recovery(Default::default(), vec![root.path().to_owned()]));
        edit(&mut runtime, card, 'x').await;
        let mine = runtime.editor_text().unwrap();
        std::fs::remove_file(&link).unwrap();
        let opens = matches!(case, "elsewhere" | "discard");
        match case {
            "elsewhere" | "discard" => std::os::unix::fs::symlink("second.txt", &link).unwrap(),
            "both gone" => std::fs::remove_file(&first).unwrap(),
            "changed" => std::fs::write(&first, "theirs").unwrap(),
            _ => {}
        }
        // The read the watch makes, asked for here: what is tested is what
        // follows from it.
        let problem = |runtime: &RepositoryRuntime| match &runtime.document {
            DocumentState::Editable(document) => document.disk_problem.clone(),
            _ => None,
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while problem(&runtime) != Some(DiskProblem::Relinked { opens }) {
                let task = runtime.update(RepositoryAction::ReadAgain { card });
                settle(&mut runtime, task).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(runtime.editor_text(), Some(mine.clone()), "{case}");
        assert!(
            runtime.save_error().unwrap().contains("first.txt"),
            "the notice names where the text goes"
        );
        assert!(runtime.can_save() && !runtime.save_replaces_disk());

        if case == "discard" {
            let task = runtime.update(RepositoryAction::OpenInstead { card });
            settle(&mut runtime, task).await;
            assert_eq!(runtime.editor_text().as_deref(), Some("second"));
            assert!(runtime.save_error().is_none() && !runtime.is_dirty());
            assert_eq!(std::fs::read_to_string(&first).unwrap(), "first");
            continue;
        }
        let save = |overwrite| RepositoryAction::Save { card, overwrite };
        let task = runtime.update(save(false));
        settle(&mut runtime, task).await;
        if case == "changed" {
            assert_eq!(std::fs::read_to_string(&first).unwrap(), "theirs");
            assert!(runtime.is_dirty() && runtime.save_replaces_disk());
            let task = runtime.update(save(true));
            settle(&mut runtime, task).await;
        }
        assert_eq!(std::fs::read_to_string(&first).unwrap(), mine, "{case}");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "second");
        assert!(!runtime.is_dirty(), "{case}");
        if case == "elsewhere" {
            assert_eq!(runtime.editor_text().as_deref(), Some("second"));
        } else {
            // Nothing stands at the row, which is not news again, and
            // further edits still save, unasked as well.
            let task = runtime.update(RepositoryAction::ReadAgain { card });
            settle(&mut runtime, task).await;
            assert_eq!(runtime.save_error(), None, "{case}");
            assert!(!runtime.has_save_conflict(), "{case}");
            edit(&mut runtime, card, 'y').await;
            let more = runtime.editor_text().unwrap();
            let task = runtime.update(save(false));
            settle(&mut runtime, task).await;
            assert_eq!(std::fs::read_to_string(&first).unwrap(), more, "{case}");
        }
    }
}

fn mode(mode: u32) -> std::fs::Permissions {
    std::os::unix::fs::PermissionsExt::from_mode(mode)
}

async fn paste(runtime: &mut RepositoryRuntime, card: CardId, text: &str) {
    let task = runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(text.into()))),
    });
    settle(runtime, task).await;
}

/// A file moved away with a link to its new place left behind takes the
/// unsaved edits with it.
#[tokio::test]
async fn edits_follow_a_file_replaced_by_a_link_to_its_new_place() {
    if test_support::isolated_test(
        "repository_widget::live_tests::edits_follow_a_file_replaced_by_a_link_to_its_new_place",
    ) {
        return;
    }
    let root = retained_save_tests::Checkout::new();
    let (old, new) = (root.path().join("old.txt"), root.path().join("new.txt"));
    std::fs::write(&old, "text").unwrap();
    let (card, mut runtime) = opened(root.path(), "old.txt").await;
    assert!(runtime.configure_save_recovery(Default::default(), vec![root.path().to_owned()]));
    runtime.set_auto_save(true);
    paste(&mut runtime, card, "my ").await;
    std::fs::rename(&old, &new).unwrap();
    std::os::unix::fs::symlink("new.txt", &old).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while runtime.linked_source() != Some(Path::new("new.txt")) {
            change(card, &mut runtime).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(runtime.editor_text().as_deref(), Some("my text"));
    assert_eq!(runtime.save_error(), None);
    assert!(runtime.auto_save_revision().is_some());
    let task = runtime.update(RepositoryAction::Save {
        card,
        overwrite: false,
    });
    settle(&mut runtime, task).await;
    assert_eq!(std::fs::read_to_string(&new).unwrap(), "my text");
    assert!(old.symlink_metadata().unwrap().is_symlink());
}

/// Saving replaces a file whatever its permissions, so a read-only one is
/// asked about, once.
#[tokio::test]
async fn a_read_only_file_is_saved_only_when_the_reader_says_so() {
    if test_support::isolated_test(
        "repository_widget::live_tests::a_read_only_file_is_saved_only_when_the_reader_says_so",
    ) {
        return;
    }
    let root = retained_save_tests::Checkout::new();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "text").unwrap();
    std::fs::set_permissions(&path, mode(0o444)).unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    assert!(runtime.configure_save_recovery(Default::default(), vec![root.path().to_owned()]));
    runtime.set_auto_save(true);
    let save = |overwrite| RepositoryAction::Save { card, overwrite };
    paste(&mut runtime, card, "my ").await;
    let task = runtime.update(save(false));
    settle(&mut runtime, task).await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "text");
    assert!(runtime.save_error().unwrap().contains("read-only"));
    assert!(runtime.is_dirty() && runtime.auto_save_revision().is_none());

    // The reader answers about the permissions, not about newer text.
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, "theirs").unwrap();
    std::fs::set_permissions(&path, mode(0o444)).unwrap();
    let task = runtime.update(save(true));
    settle(&mut runtime, task).await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs");
    assert!(runtime.has_save_conflict());
    let task = runtime.update(save(true));
    settle(&mut runtime, task).await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "my text");
    assert!(path.metadata().unwrap().permissions().readonly());

    // And is not asked again.
    paste(&mut runtime, card, "own ").await;
    assert!(runtime.auto_save_revision().is_some());
    let task = runtime.update(save(false));
    settle(&mut runtime, task).await;
    assert_eq!(runtime.save_error(), None);
    assert!(!runtime.is_dirty());
}

/// A pane opened for one file follows a link out of that file's directory;
/// one browsing a checkout still refuses it.
#[tokio::test]
async fn a_pane_opened_for_one_linked_file_edits_what_the_link_leads_to() {
    if test_support::isolated_test(
        "repository_widget::live_tests::a_pane_opened_for_one_linked_file_edits_what_the_link_leads_to",
    ) {
        return;
    }
    let root = retained_save_tests::Checkout::new();
    let (home, kept) = (root.path().join("home"), root.path().join("kept"));
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(&kept).unwrap();
    std::fs::write(kept.join("notes.txt"), "one\ntwo\n").unwrap();
    std::os::unix::fs::symlink(kept.join("notes.txt"), home.join("link.txt")).unwrap();
    let (card, mut runtime) = opened(&home, "link.txt").await;
    let kept = kept.canonicalize().unwrap();
    assert!(runtime.configure_save_recovery(Default::default(), vec![root.path().to_owned()]));
    assert_eq!(runtime.descriptor.worktree, kept);
    assert_eq!(runtime.selected_path(), Some(Path::new("notes.txt")));
    paste(&mut runtime, card, "my ").await;
    let task = runtime.request_save(card, false);
    settle(&mut runtime, task).await;
    assert_eq!(runtime.save_error(), None);
    assert_eq!(
        std::fs::read_to_string(kept.join("notes.txt")).unwrap(),
        "my one\ntwo\n"
    );
    assert!(
        home.join("link.txt")
            .symlink_metadata()
            .unwrap()
            .is_symlink()
    );

    let mut browsing = RepositoryRuntime::new_directory(RepositoryView {
        selected_file: None,
        worktree: home.clone(),
        repository: home,
        ..runtime.descriptor.clone()
    });
    let task = browsing.open_file(card, "link.txt".into());
    settle(&mut browsing, task).await;
    assert!(matches!(browsing.document, DocumentState::ReadOnly { .. }));
}

fn on_this_computer(path: &Path) -> crate::editor::unsaved::Place {
    crate::editor::unsaved::Place::new(None, path.to_owned())
}

/// Edits a crash left behind come back with their file, unsaved as they were,
/// and wait for the reader only where the file is not as they were made to.
#[tokio::test]
async fn edits_a_crash_left_behind_come_back_with_their_file() {
    if test_support::isolated_test(
        "repository_widget::live_tests::edits_a_crash_left_behind_come_back_with_their_file",
    ) {
        return;
    }
    let copies = tempfile::tempdir().unwrap();
    crate::editor::unsaved::keep_in(copies.path().join("unsaved"));
    for (case, on_disk) in [
        ("saved", Some("text")),
        ("discarded", Some("text")),
        ("undone", Some("text")),
        ("already there", Some("my text")),
        ("gone", None),
        // An agent wrote the file since.
        ("kept over newer", Some("newer")),
        ("newer reloaded", Some("newer")),
        ("newer undone", Some("newer")),
    ] {
        let root = retained_save_tests::Checkout::new();
        let path = root.path().join("live.txt");
        crate::editor::unsaved::leave_for_test(
            &copies.path().join("unsaved"),
            &on_this_computer(&path),
            "text",
            "my text",
        );
        if let Some(text) = on_disk {
            std::fs::write(&path, text).unwrap();
        }
        let (card, mut runtime) = opened(root.path(), "live.txt").await;
        assert!(runtime.configure_save_recovery(Default::default(), vec![root.path().to_owned()]));
        runtime.set_auto_save(true);
        assert_eq!(runtime.editor_text().as_deref(), Some("my text"), "{case}");
        let left =
            || crate::editor::unsaved::find(&on_this_computer(&path)).map(|found| found.text);
        if case == "already there" {
            assert!(!runtime.is_dirty() && !runtime.has_save_conflict());
            assert_eq!(left(), None);
            continue;
        }
        let newer = on_disk == Some("newer");
        let asks = newer || case == "gone";
        assert!(runtime.is_dirty(), "{case}");
        assert_eq!(runtime.has_save_conflict(), asks, "{case}");
        assert_eq!(runtime.save_error().is_some(), case == "gone", "{case}");
        assert_eq!(runtime.auto_save_revision().is_none(), asks, "{case}");
        assert_eq!(left().as_deref(), Some("my text"), "{case}");
        // Closing it says that the file is newer only where it is.
        let closing = if newer {
            ClosingSave::Overwrite
        } else {
            ClosingSave::Save
        };
        assert_eq!(runtime.closing_save(), closing, "{case}");
        assert_eq!(runtime.newer_on_disk().is_some(), newer, "{case}");
        if newer {
            // A plain save is no answer to which text to keep.
            let task = runtime.request_save(card, false);
            settle(&mut runtime, task).await;
            assert_eq!(runtime.closing_save(), ClosingSave::Overwrite, "{case}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "newer", "{case}");
            assert!(runtime.is_dirty() && runtime.has_save_conflict(), "{case}");
            assert_eq!(left().as_deref(), Some("my text"), "{case}");
        }
        let action = match case {
            "gone" => {
                assert!(runtime.deleted_on_disk());
                RepositoryAction::Save {
                    card,
                    overwrite: false,
                }
            }
            "kept over newer" => RepositoryAction::KeepBufferVersion { card },
            "saved" => RepositoryAction::Save {
                card,
                overwrite: false,
            },
            "discarded" => RepositoryAction::DiscardEdits { card },
            "newer reloaded" => RepositoryAction::Reload { card },
            _ => RepositoryAction::Undo { card },
        };
        let task = runtime.update(action);
        settle(&mut runtime, task).await;
        assert!(!runtime.has_save_conflict(), "{case}");
        if case == "kept over newer" {
            assert!(runtime.auto_save_revision().is_some());
            let task = runtime.request_save(card, false);
            settle(&mut runtime, task).await;
        }
        let expected = if matches!(
            case,
            "discarded" | "undone" | "newer reloaded" | "newer undone"
        ) {
            on_disk.unwrap()
        } else {
            "my text"
        };
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected, "{case}");
        assert_eq!(runtime.editor_text().as_deref(), Some(expected), "{case}");
        assert!(!runtime.is_dirty(), "{case}");
        assert_eq!(left(), None, "{case}");
        if case == "newer undone" {
            // They are edits of an older file again, so a choice again.
            let task = runtime.update(RepositoryAction::Redo { card });
            settle(&mut runtime, task).await;
            assert_eq!(runtime.editor_text().as_deref(), Some("my text"));
            assert!(runtime.is_dirty() && runtime.has_save_conflict());
            assert!(runtime.auto_save_revision().is_none());
            let task = runtime.request_save(card, false);
            settle(&mut runtime, task).await;
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "newer");
            // Once chosen, stepping back and forth asks nothing.
            for action in [
                RepositoryAction::KeepBufferVersion { card },
                RepositoryAction::Undo { card },
                RepositoryAction::Redo { card },
            ] {
                let task = runtime.update(action);
                settle(&mut runtime, task).await;
            }
            assert!(runtime.is_dirty() && !runtime.has_save_conflict());
        }
    }
}

/// The caret, the selection and what is in view are places in the unsaved
/// text, which can be longer than the file.
#[tokio::test]
async fn unsaved_text_comes_back_with_the_readers_place_in_it() {
    if test_support::isolated_test(
        "repository_widget::live_tests::unsaved_text_comes_back_with_the_readers_place_in_it",
    ) {
        return;
    }
    let copies = tempfile::tempdir().unwrap();
    crate::editor::unsaved::keep_in(copies.path().join("unsaved"));
    let root = retained_save_tests::Checkout::new();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "first\nlast\n").unwrap();
    crate::editor::unsaved::leave_for_test(
        &copies.path().join("unsaved"),
        &on_this_computer(&path),
        "first\nlast\n",
        "first\nsecond\nthird, typed\nlast\n",
    );
    let position = |line, column| crate::model::EditorPosition { line, column };
    let place = crate::model::EditorNavigation {
        caret: position(2, 12),
        selection: Some(position(1, 3)),
        scroll_line: 1,
        scroll_vertical: 4.0,
        scroll_horizontal: 0.0,
    };
    let card = CardId::new();
    let opened_at = async |line: Option<usize>| {
        let mut runtime = RepositoryRuntime::new_directory(RepositoryView {
            project: crate::model::ProjectId::new(),
            repository: root.path().into(),
            worktree: root.path().into(),
            selected_file: Some("live.txt".into()),
            reveal: None,
        });
        let task = runtime.open_file(card, "live.txt".into());
        runtime.restore_opening_editor(place);
        if let Some(line) = line {
            runtime.go_to_line_on_open(line, None);
        }
        settle(&mut runtime, task).await;
        assert!(runtime.is_dirty() && !runtime.has_save_conflict());
        runtime.navigation().unwrap().editor.unwrap()
    };
    assert_eq!(opened_at(None).await, place);
    // A line of the file asked for meanwhile, the last here, is where that
    // line now is.
    assert_eq!(opened_at(Some(2)).await.caret, position(3, 0));
}

/// A power cut can undo a save the disk didn't confirm. Its text is then
/// offered again, but not over what anybody wrote since.
#[tokio::test]
async fn text_of_an_unconfirmed_save_is_kept() {
    if test_support::isolated_test(
        "repository_widget::live_tests::text_of_an_unconfirmed_save_is_kept",
    ) {
        return;
    }
    let copies = tempfile::tempdir().unwrap();
    crate::editor::unsaved::keep_in(copies.path().join("unsaved"));
    let root = retained_save_tests::Checkout::new();
    let path = root.path().join("live.txt");
    // Puts `text` there as written so many seconds from now.
    let write = |text: &str, from_now: i64| {
        let distance = Duration::from_secs(from_now.unsigned_abs());
        let now = std::time::SystemTime::now();
        std::fs::write(&path, text).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(if from_now < 0 {
                now - distance
            } else {
                now + distance
            })
            .unwrap();
    };
    let left = || crate::editor::unsaved::find(&on_this_computer(&path)).map(|found| found.text);
    for confirmed in [false, true] {
        write("text", -60);
        let (card, mut runtime) = opened(root.path(), "live.txt").await;
        assert!(runtime.configure_save_recovery(Default::default(), vec![root.path().to_owned()]));
        runtime.set_auto_save(false);
        type_text(card, &mut runtime, "mine").await;
        let task = runtime.request_save_with_sync_warning_for_test(card);
        settle(&mut runtime, task).await;
        assert!(runtime.has_durability_warning() && !runtime.is_dirty());
        let task = runtime.auto_save_task(card);
        // Only here: a native watch would time out at once.
        tokio::time::pause();
        settle(&mut runtime, task).await;
        tokio::time::resume();
        if confirmed {
            let task = runtime.request_save(card, false);
            settle(&mut runtime, task).await;
            assert!(!runtime.has_durability_warning());
        }
        drop(runtime);
        crate::editor::unsaved::end_for_test();
        assert_eq!(left().as_deref(), (!confirmed).then_some("mine"));

        // Another program wrote the file.
        write("theirs", 60);
        let (_, runtime) = opened(root.path(), "live.txt").await;
        assert_eq!(runtime.editor_text().as_deref(), Some("theirs"));
        assert!(!runtime.is_dirty() && !runtime.has_save_conflict());
        // It is gone, which a power cut can do as well.
        std::fs::remove_file(&path).unwrap();
        let read = crate::editor::read_file_at(
            root.path(),
            Path::new("live.txt"),
            crate::editor::PdfTone::Original,
            None,
        )
        .unwrap();
        assert_eq!(
            read.unsaved.map(|unsaved| unsaved.text).as_deref(),
            (!confirmed).then_some("mine")
        );

        // The disk came back as it was before the save.
        write("text", -60);
        let (_, runtime) = opened(root.path(), "live.txt").await;
        let expected = if confirmed { "text" } else { "mine" };
        assert_eq!(runtime.editor_text().as_deref(), Some(expected));
        assert_eq!(runtime.has_save_conflict(), !confirmed);
        // The file is the older one here, so nothing calls it newer.
        assert_eq!(
            runtime.newer_on_disk(),
            (!confirmed).then_some(OTHER_ON_DISK)
        );

        // The save lasted after all.
        write("mine", -60);
        let (_, runtime) = opened(root.path(), "live.txt").await;
        assert!(!runtime.is_dirty() && !runtime.has_save_conflict());
        assert_eq!(left(), None);
    }
}

/// Edits made to an older version of the file stay a choice while the file
/// goes away, changes and comes back, however it was before.
#[tokio::test]
async fn recovered_edits_of_an_older_file_stay_a_choice_when_it_comes_back() {
    if test_support::isolated_test(
        "repository_widget::live_tests::recovered_edits_of_an_older_file_stay_a_choice_when_it_comes_back",
    ) {
        return;
    }
    let copies = tempfile::tempdir().unwrap();
    crate::editor::unsaved::keep_in(copies.path().join("unsaved"));
    for between in [None, Some("third")] {
        let root = retained_save_tests::Checkout::new();
        let path = root.path().join("live.txt");
        crate::editor::unsaved::leave_for_test(
            &copies.path().join("unsaved"),
            &on_this_computer(&path),
            "first",
            "my text",
        );
        std::fs::write(&path, "second").unwrap();
        let (card, mut runtime) = opened(root.path(), "live.txt").await;
        assert!(runtime.configure_save_recovery(Default::default(), vec![root.path().to_owned()]));
        runtime.set_auto_save(true);
        let offers = |runtime: &RepositoryRuntime, text: &str| {
            matches!(&runtime.document, DocumentState::Editable(document)
                if document.disk_version.as_ref().is_some_and(|version| version.text == text))
        };
        assert!(offers(&runtime, "second"));
        if let Some(text) = between {
            write_atomically(&path, text);
            tokio::time::timeout(Duration::from_secs(5), async {
                while !offers(&runtime, text) {
                    change(card, &mut runtime).await;
                }
            })
            .await
            .unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
            until_missing(card, &mut runtime).await;
        }
        write_atomically(&path, "second");
        tokio::time::timeout(Duration::from_secs(5), async {
            while !offers(&runtime, "second") {
                change(card, &mut runtime).await;
            }
        })
        .await
        .expect("the choice was never offered again");
        assert!(
            runtime.is_dirty() && runtime.has_save_conflict(),
            "{between:?}"
        );
        assert!(runtime.auto_save_revision().is_none(), "{between:?}");
        let DocumentState::Editable(document) = &runtime.document else {
            panic!("text document lost");
        };
        assert_eq!(document.edited_version(), blake3::hash(b"first"));
        let task = runtime.request_save(card, false);
        settle(&mut runtime, task).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        // Chosen, they are saved.
        let task = runtime.update(RepositoryAction::KeepBufferVersion { card });
        settle(&mut runtime, task).await;
        let task = runtime.request_save(card, false);
        settle(&mut runtime, task).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "my text");
        assert!(!runtime.is_dirty() && !runtime.has_save_conflict());
    }
}

/// What happens to an open file in [`text_older_than_the_file_is_always_asked_about`].
#[derive(Debug, Clone, Copy)]
enum Step {
    /// The whole text is typed over.
    Type(&'static str),
    /// An agent writes the file.
    Agent(&'static str),
    Undo,
    Redo,
    Reload,
    Discard,
    Keep,
    /// A plain save, which writes the text.
    Save,
    /// A plain save, which is refused.
    Refused,
    /// A plain save, with this many steps undone before it lands.
    SaveThenUndo(usize),
    /// The file goes, and is saved again.
    Recreate,
}

/// Text older than the file is never written over it before the reader
/// chooses it, whichever way the buffer comes to it, and is not asked about
/// where they have chosen it or wrote it themselves.
///
/// Each step names the text the buffer then holds, and whether the reader is
/// asked.
#[tokio::test]
async fn text_older_than_the_file_is_always_asked_about() {
    if test_support::isolated_test(
        "repository_widget::live_tests::text_older_than_the_file_is_always_asked_about",
    ) {
        return;
    }
    use Step::*;
    const ASKS: bool = true;
    const QUIET: bool = false;
    type Steps = &'static [(Step, &'static str, bool)];
    // The file starts as "v1".
    const OPENED: &[Steps] = &[
        // Two versions an agent wrote are each older than the next.
        &[
            (Agent("v2"), "v2", QUIET),
            (Agent("v3"), "v3", QUIET),
            (Undo, "v2", ASKS),
            (Keep, "v2", QUIET),
            (Undo, "v1", ASKS),
            (Redo, "v2", QUIET),
            (Redo, "v3", QUIET),
        ],
        &[
            (Agent("v2"), "v2", QUIET),
            (Agent("v3"), "v3", QUIET),
            (Undo, "v2", ASKS),
            (Save, "v2", QUIET),
            (Undo, "v1", ASKS),
            (Redo, "v2", QUIET),
            (Undo, "v1", ASKS),
            (Save, "v1", QUIET),
        ],
        // Saving one's own edits of a version makes it no older.
        &[
            (Agent("v2"), "v2", QUIET),
            (Type("own"), "own", QUIET),
            (Save, "own", QUIET),
            (Undo, "v2", QUIET),
            (Undo, "v1", ASKS),
            (Redo, "v2", QUIET),
            (Save, "v2", QUIET),
            (Undo, "v1", ASKS),
            (Keep, "v1", QUIET),
        ],
        &[
            (Agent("v2"), "v2", QUIET),
            (Type("own"), "own", QUIET),
            (SaveThenUndo(1), "v2", QUIET),
            (Undo, "v1", ASKS),
        ],
        &[
            (Agent("v2"), "v2", QUIET),
            (Type("own"), "own", QUIET),
            (SaveThenUndo(2), "v1", ASKS),
            (Redo, "v2", QUIET),
        ],
        &[
            (Type("own"), "own", QUIET),
            (Save, "own", QUIET),
            (Type("more"), "more", QUIET),
            (Undo, "own", QUIET),
            (Undo, "v1", QUIET),
            (Redo, "own", QUIET),
        ],
        // An undone reload, and the file changing and changing back.
        &[
            (Type("own"), "own", QUIET),
            (Agent("v2"), "own", ASKS),
            (Reload, "v2", QUIET),
            (Undo, "own", ASKS),
            (Agent("v3"), "own", ASKS),
            (Agent("v2"), "own", ASKS),
            (Undo, "v1", ASKS),
            (Redo, "own", ASKS),
            (Redo, "v2", QUIET),
            (Undo, "own", ASKS),
            (Keep, "own", QUIET),
            (Save, "own", QUIET),
        ],
        &[
            (Type("own"), "own", QUIET),
            (Agent("v2"), "own", ASKS),
            (Discard, "v2", QUIET),
            (Undo, "own", ASKS),
        ],
        // An agent puts back the text on screen, which makes the redone one
        // older.
        &[
            (Agent("v2"), "v2", QUIET),
            (Agent("v3"), "v3", QUIET),
            (Undo, "v2", ASKS),
            (Agent("v2"), "v2", QUIET),
            (Redo, "v3", ASKS),
            (Undo, "v2", QUIET),
            (Undo, "v1", ASKS),
        ],
        // Choosing one version chooses none in between.
        &[
            (Agent("v2"), "v2", QUIET),
            (Agent("v3"), "v3", QUIET),
            (Undo, "v2", ASKS),
            (Undo, "v1", ASKS),
            (Keep, "v1", QUIET),
            (Redo, "v2", ASKS),
            (Redo, "v3", QUIET),
            (Undo, "v2", ASKS),
            (Undo, "v1", QUIET),
        ],
        // A choice lasts until the file changes again.
        &[
            (Agent("v2"), "v2", QUIET),
            (Undo, "v1", ASKS),
            (Save, "v1", QUIET),
            (Redo, "v2", QUIET),
            (Save, "v2", QUIET),
            (Undo, "v1", QUIET),
            (Save, "v1", QUIET),
            (Agent("v3"), "v3", QUIET),
            (Undo, "v1", ASKS),
        ],
        // Edits dropped while the file stayed the same are no older than it.
        &[
            (Type("own"), "own", QUIET),
            (Discard, "v1", QUIET),
            (Undo, "own", QUIET),
            (Reload, "v1", QUIET),
            (Undo, "own", QUIET),
        ],
        // Nothing is asked about edits the reader kept from the start.
        &[
            (Type("own"), "own", QUIET),
            (Agent("v2"), "own", ASKS),
            (Keep, "own", QUIET),
            (Undo, "v1", QUIET),
            (Redo, "own", QUIET),
            (Save, "own", QUIET),
        ],
    ];
    // A window left "mine" behind, made from "v0".
    const RECOVERED: &[Steps] = &[
        &[
            (Refused, "mine", ASKS),
            (Undo, "v1", QUIET),
            (Redo, "mine", ASKS),
            (Refused, "mine", ASKS),
            (Keep, "mine", QUIET),
            (Undo, "v1", QUIET),
            (Redo, "mine", QUIET),
            (Save, "mine", QUIET),
            // Chosen, it is the reader's like any other text.
            (Agent("v2"), "v2", QUIET),
            (Undo, "mine", ASKS),
            (Save, "mine", QUIET),
        ],
        &[
            (Reload, "v1", QUIET),
            (Undo, "mine", ASKS),
            (Refused, "mine", ASKS),
            (Agent("v2"), "mine", ASKS),
            (Agent("v1"), "mine", ASKS),
            (Refused, "mine", ASKS),
        ],
        &[
            (Type("more"), "more", ASKS),
            (Reload, "v1", QUIET),
            (Undo, "more", ASKS),
            (Undo, "mine", ASKS),
            (Undo, "v1", QUIET),
            (Redo, "mine", ASKS),
            (Agent("v2"), "mine", ASKS),
            (Reload, "v2", QUIET),
            (Undo, "mine", ASKS),
        ],
        &[
            (Agent("v2"), "mine", ASKS),
            (Undo, "v1", ASKS),
            (Redo, "mine", ASKS),
            (Agent("v1"), "mine", ASKS),
        ],
        &[(Discard, "v1", QUIET), (Undo, "mine", ASKS)],
        &[
            (Undo, "v1", QUIET),
            (Recreate, "v1", QUIET),
            (Redo, "mine", ASKS),
            (Refused, "mine", ASKS),
        ],
        &[
            (Reload, "v1", QUIET),
            (Type("own"), "own", QUIET),
            (Save, "own", QUIET),
            (Undo, "v1", QUIET),
            (Undo, "mine", ASKS),
        ],
        &[
            (Reload, "v1", QUIET),
            (Undo, "mine", ASKS),
            (Undo, "v1", QUIET),
            (Type("own"), "own", QUIET),
            (Type("more"), "more", QUIET),
            (Undo, "own", QUIET),
            (Undo, "v1", QUIET),
        ],
        // Typed back to the file's text by hand.
        &[
            (Undo, "v1", QUIET),
            (Redo, "mine", ASKS),
            (Type("v1"), "v1", QUIET),
            (Undo, "mine", ASKS),
            (Refused, "mine", ASKS),
        ],
    ];
    let copies = tempfile::tempdir().unwrap();
    crate::editor::unsaved::keep_in(copies.path().join("unsaved"));
    let opened_or_recovered = OPENED
        .iter()
        .map(|steps| (false, *steps))
        .chain(RECOVERED.iter().map(|steps| (true, *steps)));
    for (recovered, steps) in opened_or_recovered {
        let root = retained_save_tests::Checkout::new();
        let path = root.path().join("live.txt");
        std::fs::write(&path, "v1").unwrap();
        if recovered {
            let directory = copies.path().join("unsaved");
            crate::editor::unsaved::leave_for_test(
                &directory,
                &on_this_computer(&path),
                "v0",
                "mine",
            );
        }
        let (card, mut runtime) = opened(root.path(), "live.txt").await;
        assert!(runtime.configure_save_recovery(Default::default(), vec![root.path().to_owned()]));
        runtime.set_auto_save(true);
        assert_eq!(runtime.has_save_conflict(), recovered);
        let mut on_disk = "v1";
        for (at, &(step, text, asks)) in steps.iter().enumerate() {
            let place = format!("step {at}, {step:?}, of {steps:?}");
            let save = RepositoryAction::Save {
                card,
                overwrite: false,
            };
            let action = match step {
                Type(text) => {
                    type_text(card, &mut runtime, text).await;
                    None
                }
                Agent(text) => {
                    write_atomically(&path, text);
                    on_disk = text;
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while !matches!(&runtime.document, DocumentState::Editable(document)
                        if match &document.disk_version {
                            Some(version) => version.text == text,
                            None => document.saved_text == text,
                        }) {
                            change(card, &mut runtime).await;
                        }
                    })
                    .await
                    .unwrap_or_else(|_| panic!("the file was not read: {place}"));
                    None
                }
                Undo => Some(RepositoryAction::Undo { card }),
                Redo => Some(RepositoryAction::Redo { card }),
                Reload => Some(RepositoryAction::Reload { card }),
                Discard => Some(RepositoryAction::DiscardEdits { card }),
                Keep => Some(RepositoryAction::KeepBufferVersion { card }),
                Save => {
                    on_disk = text;
                    Some(save)
                }
                Refused => Some(save),
                SaveThenUndo(steps) => {
                    on_disk = "own";
                    let saving = runtime.update(save);
                    for _ in 0..steps {
                        let task = runtime.update(RepositoryAction::Undo { card });
                        settle(&mut runtime, task).await;
                    }
                    settle(&mut runtime, saving).await;
                    None
                }
                Recreate => {
                    std::fs::remove_file(&path).unwrap();
                    until_missing(card, &mut runtime).await;
                    Some(RepositoryAction::Save {
                        card,
                        overwrite: true,
                    })
                }
            };
            if let Some(action) = action {
                let task = runtime.update(action);
                settle(&mut runtime, task).await;
            }
            assert_eq!(runtime.editor_text().as_deref(), Some(text), "{place}");
            assert_eq!(runtime.has_save_conflict(), asks, "{place}");
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                on_disk,
                "written by {place}"
            );
            // Unsaved text is saved by itself exactly while nothing is asked.
            assert_eq!(
                runtime.auto_save_revision().is_some(),
                !asks && text != on_disk,
                "{place}"
            );
        }
    }
}

/// A file that stopped being text can be written over with the text, or
/// opened in its place, and trying to read it again takes neither away.
#[tokio::test]
async fn a_file_that_is_no_longer_text_offers_two_ways_on() {
    if test_support::isolated_test(
        "repository_widget::live_tests::a_file_that_is_no_longer_text_offers_two_ways_on",
    ) {
        return;
    }
    for discard in [false, true] {
        let root = retained_save_tests::Checkout::new();
        let path = root.path().join("live.txt");
        std::fs::write(&path, "text").unwrap();
        let (card, mut runtime) = opened(root.path(), "live.txt").await;
        assert!(runtime.configure_save_recovery(Default::default(), vec![root.path().to_owned()]));
        let task = runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
        });
        settle(&mut runtime, task).await;
        let mine = runtime.editor_text().unwrap();
        std::fs::write(&path, b"whole\0binary").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !runtime.has_save_conflict() {
                change(card, &mut runtime).await;
            }
        })
        .await
        .unwrap();
        let task = runtime.update(RepositoryAction::ReadAgain { card });
        settle(&mut runtime, task).await;
        assert_eq!(runtime.editor_text(), Some(mine.clone()));
        if discard {
            let task = runtime.update(RepositoryAction::OpenInstead { card });
            settle(&mut runtime, task).await;
            assert!(matches!(runtime.document, DocumentState::ReadOnly { .. }));
            assert_eq!(std::fs::read(&path).unwrap(), b"whole\0binary");
        } else {
            let task = runtime.update(RepositoryAction::Save {
                card,
                overwrite: true,
            });
            settle(&mut runtime, task).await;
            assert_eq!(std::fs::read_to_string(&path).unwrap(), mine);
            assert!(!runtime.is_dirty() && runtime.save_error().is_none());
        }
    }
}

/// A file that came back with other text before the save lands is a choice,
/// never replaced.
#[tokio::test]
async fn saving_a_deleted_file_never_replaces_one_that_came_back() {
    if test_support::isolated_test(
        "repository_widget::live_tests::saving_a_deleted_file_never_replaces_one_that_came_back",
    ) {
        return;
    }
    let root = retained_save_tests::Checkout::new();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "mine").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    assert!(runtime.configure_save_recovery(Default::default(), vec![root.path().to_owned()]));
    std::fs::remove_file(&path).unwrap();
    until_missing(card, &mut runtime).await;
    let task = runtime.update(RepositoryAction::Save {
        card,
        overwrite: true,
    });
    std::fs::write(&path, "theirs").unwrap();
    settle(&mut runtime, task).await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs");
}

/// A save that finds the file gone says so and asks, rather than creating it
/// again unasked or reporting a bare system error.
#[tokio::test]
async fn a_save_that_finds_the_file_gone_offers_to_create_it() {
    if test_support::isolated_test(
        "repository_widget::live_tests::a_save_that_finds_the_file_gone_offers_to_create_it",
    ) {
        return;
    }
    let root = retained_save_tests::Checkout::new();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "mine").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    assert!(runtime.configure_save_recovery(Default::default(), vec![root.path().to_owned()]));
    let task = runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new("still ".into()))),
    });
    settle(&mut runtime, task).await;
    std::fs::remove_file(&path).unwrap();
    let task = runtime.update(RepositoryAction::Save {
        card,
        overwrite: false,
    });
    settle(&mut runtime, task).await;
    assert!(!path.exists());
    assert!(runtime.deleted_on_disk() && runtime.can_save());
    assert!(runtime.is_dirty());
    let task = runtime.update(RepositoryAction::Save {
        card,
        overwrite: false,
    });
    settle(&mut runtime, task).await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "still mine");
}

#[tokio::test]
async fn unavailable_read_and_same_baseline_recovery_keep_a_newer_save_failure() {
    if test_support::isolated_test(
        "repository_widget::live_tests::unavailable_read_and_same_baseline_recovery_keep_a_newer_save_failure",
    ) {
        return;
    }
    let root = retained_save_tests::Checkout::new();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "disk").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    assert!(runtime.configure_save_recovery(Default::default(), vec![root.path().to_owned()]));
    std::fs::remove_file(&path).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !runtime.has_save_conflict() {
            change(card, &mut runtime).await;
        }
    })
    .await
    .unwrap();
    for action in [
        text_editor::Action::SelectAll,
        text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new("my edits".into()))),
    ] {
        let task = runtime.update(RepositoryAction::EditorAction { card, action });
        settle(&mut runtime, task).await;
    }
    let save = runtime.request_save(card, false);
    let DocumentState::Editable(document) = &runtime.document else {
        panic!()
    };
    let ticket = document.active_save.clone().expect("actual Save ticket");
    // Supply a failed completion for the actual queued ticket. The lazy
    // filesystem writer is deliberately not executed by this result fixture.
    drop(save);
    let task = runtime.update(RepositoryAction::SaveFinished {
        identity: ticket.identity,
        ticket: ticket.id,
        revision: ticket.revision,
        saved_text: ticket.snapshot,
        result: Err(FileIoError::Io(
            "fixture Save failure before publication".into(),
        )),
    });
    settle(&mut runtime, task).await;
    assert!(!path.exists());
    let failure = runtime.save_error().unwrap().to_owned();
    assert!(failure.contains("fixture Save failure"));
    assert!(runtime.has_save_conflict());

    std::fs::write(&path, "disk").unwrap();
    change(card, &mut runtime).await;
    assert_eq!(runtime.save_error(), Some(failure.as_str()));
    assert!(runtime.has_save_conflict());
    assert_eq!(runtime.editor_text().as_deref(), Some("my edits"));
    assert!(runtime.original_read_attested);
    std::fs::remove_file(&path).unwrap();
    change(card, &mut runtime).await;
    assert_eq!(runtime.save_error(), Some(failure.as_str()));
    assert!(runtime.has_save_conflict());
    drop(runtime.auto_save_task(card));
    assert!(runtime.auto_save_pending.is_none());
    assert!(!runtime.is_saving());
    assert_eq!(runtime.editor_text().as_deref(), Some("my edits"));
}

#[tokio::test]
async fn retained_read_failure_requires_a_current_editable_original_root_to_reattest() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "disk").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    let departed = runtime.current_identity(card, "live.txt".into());
    let original = runtime.retained_editor_root().unwrap();
    std::fs::remove_file(&path).unwrap();
    let task = runtime.update(RepositoryAction::Reload { card });
    settle(&mut runtime, task).await;
    // A foreground Reload retains a buffer only after an observed conflict.
    // Establish that public path first, rather than injecting its predecessor.
    assert!(matches!(runtime.document, DocumentState::Failed { .. }));
    std::fs::write(&path, "disk").unwrap();
    text(card, &mut runtime, "disk").await;
    std::fs::remove_file(&path).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !runtime.has_save_conflict() {
            change(card, &mut runtime).await;
        }
    })
    .await
    .unwrap();
    let task = runtime.update(RepositoryAction::Reload { card });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.editor_text().as_deref(), Some("disk"));
    assert!(!runtime.original_read_attested);
    let identity = runtime.current_identity(card, "live.txt".into());

    let other = tempfile::tempdir().unwrap();
    std::fs::write(other.path().join("live.txt"), "foreign").unwrap();
    let read = crate::editor::read_file_at(
        other.path(),
        Path::new("live.txt"),
        crate::editor::PdfTone::Original,
        None,
    );
    let task = runtime.update(RepositoryAction::FileLoadedAt {
        identity: identity.clone(),
        result: read.map(Box::new),
    });
    settle(&mut runtime, task).await;
    assert!(!runtime.original_read_attested);
    assert_eq!(runtime.editor_text().as_deref(), Some("disk"));
    assert!(Arc::ptr_eq(
        &original,
        &runtime.retained_editor_root().unwrap()
    ));

    std::fs::write(&path, "disk").unwrap();
    // Matching path and bytes do not replace the retained physical read root.
    // This is a real read through a separately opened Root, not a forged result.
    let fresh_root = crate::editor::read_file_at(
        root.path(),
        Path::new("live.txt"),
        crate::editor::PdfTone::Original,
        None,
    );
    assert_eq!(
        fresh_root.as_ref().unwrap().source(),
        Some(Path::new("live.txt"))
    );
    let task = runtime.update(RepositoryAction::FileLoadedAt {
        identity: identity.clone(),
        result: fresh_root.map(Box::new),
    });
    settle(&mut runtime, task).await;
    assert!(!runtime.original_read_attested);
    assert_eq!(runtime.editor_text().as_deref(), Some("disk"));
    assert!(Arc::ptr_eq(
        &original,
        &runtime.retained_editor_root().unwrap()
    ));

    let stale = crate::editor::read_file_at(
        root.path(),
        Path::new("live.txt"),
        crate::editor::PdfTone::Original,
        Some(original.clone()),
    );
    drop(runtime.update(RepositoryAction::FileLoadedAt {
        identity: departed,
        result: stale.map(Box::new),
    }));
    assert!(!runtime.original_read_attested);
    std::fs::write(&path, b"binary\0data").unwrap();
    change(card, &mut runtime).await;
    assert!(!runtime.original_read_attested);
    assert_eq!(runtime.editor_text().as_deref(), Some("disk"));
    std::fs::write(&path, "disk").unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !runtime.original_read_attested {
            change(card, &mut runtime).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(runtime.current_identity(card, "live.txt".into()), identity);
    assert_eq!(runtime.editor_text().as_deref(), Some("disk"));
    // The file is back as it was, so there is nothing left to decide.
    assert!(!runtime.has_save_conflict() && runtime.save_error().is_none());
    assert!(Arc::ptr_eq(
        &original,
        &runtime.retained_editor_root().unwrap()
    ));
}
#[tokio::test]
async fn native_background_tabs_symlink_target_and_close_reopen() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("target")).unwrap();
    std::fs::write(root.path().join("target/a.txt"), "A").unwrap();
    std::fs::write(root.path().join("b.txt"), "B").unwrap();
    std::os::unix::fs::symlink("target/a.txt", root.path().join("link.txt")).unwrap();
    let (a, mut first) = opened(root.path(), "link.txt").await;
    let (b, mut second) = opened(root.path(), "b.txt").await;
    std::fs::write(root.path().join("target/a.txt"), "AA").unwrap();
    std::fs::write(root.path().join("b.txt"), "BB").unwrap();
    text(a, &mut first, "AA").await;
    text(b, &mut second, "BB").await;
    let departed = first.document_watch.as_ref().unwrap().id();
    drop(first);
    let (a, mut first) = opened(root.path(), "link.txt").await;
    assert_ne!(departed, first.document_watch.as_ref().unwrap().id());
    let ignored = first.update(RepositoryAction::DocumentChanged {
        card: a,
        watch: departed,
    });
    assert!(!first.document_reading);
    assert!(!first.document_reload_pending);
    settle(&mut first, ignored).await;
    assert_eq!(first.editor_text().as_deref(), Some("AA"));
    std::fs::write(root.path().join("target/a.txt"), "AAA").unwrap();
    text(a, &mut first, "AAA").await;
}
#[tokio::test]
async fn dirty_buffer_survives_change_deletion_and_explicit_reload() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "disk").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    for action in [
        RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::SelectAll,
        },
        RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(
                "my unsaved edits".into(),
            ))),
        },
        RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::SelectAll,
        },
        RepositoryAction::OpenFind { card },
        RepositoryAction::FindQueryChanged {
            card,
            query: "unsaved".into(),
        },
        RepositoryAction::FindSelectionChanged {
            card,
            enabled: true,
        },
        RepositoryAction::FindInputFocus {
            card,
            focused: true,
        },
    ] {
        let task = runtime.update(action);
        settle(&mut runtime, task).await;
    }
    assert_eq!(runtime.find_total, 1);
    let scope = runtime.find_selection;
    let candidate = runtime.find_selection_candidate;
    let cursor = runtime.cursor_position();

    std::fs::write(&path, "external").unwrap();
    while !runtime.has_save_conflict() {
        change(card, &mut runtime).await;
    }
    assert_eq!(runtime.editor_text().as_deref(), Some("my unsaved edits"));
    std::fs::remove_file(&path).unwrap();
    change(card, &mut runtime).await;
    assert_eq!(runtime.editor_text().as_deref(), Some("my unsaved edits"));
    assert!(runtime.has_save_conflict());
    // The actual asynchronous read fails while the same native watch remains
    // responsible for later recreation. Reload is a proposed replacement.
    let task = runtime.update(RepositoryAction::Reload { card });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.editor_text().as_deref(), Some("my unsaved edits"));
    assert!(runtime.is_dirty() && runtime.blocks_navigation());
    assert!(
        runtime
            .save_error()
            .unwrap()
            .contains("Your text is kept here")
    );
    assert_eq!(runtime.cursor_position(), cursor);
    assert_eq!(runtime.find_query, "unsaved");
    assert_eq!(runtime.find_selection, scope);
    assert_eq!(runtime.find_selection_candidate, candidate);
    assert_eq!(runtime.find_total, 1);
    assert!(runtime.find_error.is_none());
    assert_eq!(runtime.loaded_focus_target(card), Some(find_focus_id(card)));
    assert_eq!(
        runtime.take_restored_editor_focus(card),
        Some(find_focus_id(card))
    );
    let task = runtime.update(RepositoryAction::Undo { card });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.editor_text().as_deref(), Some("disk"));
    let task = runtime.update(RepositoryAction::Redo { card });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.editor_text().as_deref(), Some("my unsaved edits"));
    std::fs::write(&path, "replacement").unwrap();
    let task = runtime.update(RepositoryAction::Reload { card });
    assert!(runtime.retains_reload_buffer());
    let mut stream = iced::runtime::task::into_stream(task).unwrap();
    let mut completed_read = None;
    while let Some(action) = stream.next().await {
        if let iced::runtime::Action::Output(action) = action {
            // The read's label delay is the Reload's other output.
            if matches!(action, RepositoryAction::ReadingDue { .. }) {
                continue;
            }
            assert!(matches!(action, RepositoryAction::FileLoadedAt { .. }));
            assert!(completed_read.replace(action).is_none());
        }
    }
    // Remove the file after the armed read completes but before its result is
    // delivered. The obsolete watched result cannot release the predecessor.
    let completed_read = completed_read.unwrap();
    let RepositoryAction::FileLoadedAt { result, .. } = &completed_read else {
        unreachable!()
    };
    let stamped_revision = result.as_ref().unwrap().watch_revision.unwrap();
    std::fs::remove_file(&path).unwrap();
    let watch = runtime.document_watch.as_ref().unwrap().clone();
    tokio::time::timeout(Duration::from_secs(5), async {
        while watch.revision() == stamped_revision {
            watch.receiver().recv().await.unwrap();
        }
    })
    .await
    .unwrap();
    let task = runtime.update(completed_read);
    assert!(matches!(&runtime.document,
        DocumentState::Loading { predecessor: Some(document) }
            if document.content.text() == "my unsaved edits"));
    settle(&mut runtime, task).await;
    assert_eq!(runtime.editor_text().as_deref(), Some("my unsaved edits"));
    assert!(!runtime.original_read_attested);
    assert!(!runtime.retains_reload_buffer());
    assert!(
        runtime
            .save_error()
            .unwrap()
            .contains("Your text is kept here")
    );
    assert!(
        watch.error().is_none(),
        "native registration survives rollback"
    );
    std::fs::write(&path, "replacement").unwrap();
    let task = runtime.update(RepositoryAction::Reload { card });
    settle(&mut runtime, task).await;
    text(card, &mut runtime, "replacement").await;
    assert!(!runtime.is_dirty());
    assert!(!runtime.has_save_conflict());
    std::fs::write(&path, "live after recovery").unwrap();
    text(card, &mut runtime, "live after recovery").await;
}
/// The read let through after others were dropped must not be one that began
/// before the reader's own save.
#[tokio::test]
async fn a_read_from_before_a_save_never_replaces_what_was_saved() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("a.txt"), "before").unwrap();
    let (card, mut runtime) = opened(root.path(), "a.txt").await;
    assert!(runtime.configure_save_recovery(Default::default(), vec![root.path().to_owned()]));
    let identity = runtime.current_identity(card, "a.txt".into());
    let read = crate::editor::read_file_at(
        root.path(),
        Path::new("a.txt"),
        crate::editor::PdfTone::Original,
        runtime.original_editor_root.clone(),
    )
    .unwrap();
    let stale = |runtime: &mut RepositoryRuntime| {
        let mut read = read.clone();
        let watch = runtime.document_watch.as_ref().unwrap();
        read.watch_revision = Some(watch.revision().wrapping_sub(1));
        drop(runtime.update(RepositoryAction::FileLoadedAt {
            identity: identity.clone(),
            result: Ok(Box::new(read)),
        }));
    };
    for _ in 0..3 {
        stale(&mut runtime);
    }
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.replace_text("mine");
    }
    drop(runtime.update(RepositoryAction::Save {
        card,
        overwrite: false,
    }));
    let saved = runtime.durable_active_save_completion();
    drop(runtime.update(saved));
    assert!(!runtime.is_dirty());
    stale(&mut runtime);
    assert_eq!(runtime.editor_text().as_deref(), Some("mine"));
}
/// A file written faster than it is read is still shown, a little behind.
#[tokio::test]
async fn a_file_that_never_stops_changing_is_read_all_the_same() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("a.txt"), "first").unwrap();
    let (card, mut runtime) = opened(root.path(), "a.txt").await;
    std::fs::write(root.path().join("a.txt"), "later").unwrap();
    let identity = runtime.current_identity(card, "a.txt".into());
    let read = crate::editor::read_file_at(
        root.path(),
        Path::new("a.txt"),
        crate::editor::PdfTone::Original,
        runtime.original_editor_root.clone(),
    )
    .unwrap();
    for shown in ["first", "first", "first", "later"] {
        let mut read = read.clone();
        let watch = runtime.document_watch.as_ref().unwrap();
        read.watch_revision = Some(watch.revision().wrapping_sub(1));
        drop(runtime.update(RepositoryAction::FileLoadedAt {
            identity: identity.clone(),
            result: Ok(Box::new(read)),
        }));
        assert_eq!(runtime.editor_text().as_deref(), Some(shown));
    }
}
#[tokio::test]
async fn background_read_cannot_overwrite_edits_or_newer_selection() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("a.txt"), "disk A").unwrap();
    std::fs::write(root.path().join("b.txt"), "disk B").unwrap();
    let (card, mut runtime) = opened(root.path(), "a.txt").await;
    std::fs::write(root.path().join("a.txt"), "new A").unwrap();
    let identity = runtime.current_identity(card, "a.txt".into());
    let mut read = crate::editor::read_file_at(
        root.path(),
        Path::new("a.txt"),
        crate::editor::PdfTone::Original,
        runtime.original_editor_root.clone(),
    )
    .unwrap();
    // Model a delayed completion after a newer native event, independent of
    // when this write's callback reaches the coordinator on the test host.
    read.watch_revision = Some(
        runtime
            .document_watch
            .as_ref()
            .unwrap()
            .revision()
            .wrapping_sub(1),
    );
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.replace_text("typed while loading");
    }
    let task = runtime.update(RepositoryAction::FileLoadedAt {
        identity: identity.clone(),
        result: Ok(Box::new(read)),
    });
    assert_eq!(
        runtime.editor_text().as_deref(),
        Some("typed while loading")
    );
    assert!(
        runtime.document_reading,
        "stale completion schedules a retry"
    );
    // A native event can advance the watch revision before this completion.
    // The stale read must preserve edits immediately, then its real retry
    // must finish before the latest disk state can establish a conflict.
    settle(&mut runtime, task).await;
    assert_eq!(
        runtime.editor_text().as_deref(),
        Some("typed while loading")
    );
    assert!(runtime.has_save_conflict());
    let task = runtime.open_file(card, "b.txt".into());
    settle(&mut runtime, task).await;
    let old = crate::editor::read_file_at(
        root.path(),
        Path::new("a.txt"),
        crate::editor::PdfTone::Original,
        None,
    )
    .unwrap();
    drop(runtime.update(RepositoryAction::FileLoadedAt {
        identity,
        result: Ok(Box::new(old)),
    }));
    assert_eq!(runtime.editor_text().as_deref(), Some("disk B"));
}
#[tokio::test]
async fn clean_reload_retains_caret_scroll_and_preview_mode() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.md");
    std::fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.md").await;
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.content.set_cursor(text_editor::Cursor {
            position: text_editor::Position { line: 2, column: 3 },
            selection: None,
        });
    }
    runtime.markdown_mode = MarkdownMode::Preview;
    std::fs::write(&path, "ONE\nTWO\nTHREE\nFOUR\n").unwrap();
    text(card, &mut runtime, "ONE\nTWO\nTHREE\nFOUR\n").await;
    assert_eq!(runtime.markdown_mode, MarkdownMode::Preview);
    assert!(
        runtime.take_restored_editor_focus(card).is_none(),
        "external changes must not steal keyboard focus"
    );
    if let DocumentState::Editable(document) = &runtime.document {
        assert!(
            !document.markdown_items.is_empty(),
            "selected preview must be reparsed"
        );
        assert!(document.preview_text.contains("THREE"));
        assert_eq!(
            document.content.cursor().position,
            text_editor::Position { line: 2, column: 3 }
        );
    } else {
        panic!("text document lost");
    }
}

#[tokio::test]
async fn native_alias_parent_deduplicates_and_survives_other_owner_close() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("real/checkout")).unwrap();
    std::os::unix::fs::symlink("real", root.path().join("alias")).unwrap();
    let real = root.path().join("real/checkout");
    let alias = root.path().join("alias/checkout");
    std::fs::write(real.join("live.txt"), "first").unwrap();
    let (a, mut first) = opened(&real, "live.txt").await;
    let (b, mut second) = opened(&alias, "live.txt").await;
    #[cfg(target_os = "linux")]
    assert_eq!(
        native_watch_count(&real),
        1,
        "two aliases must share one active native watch"
    );
    std::fs::write(real.join("live.txt"), "both updated").unwrap();
    text(a, &mut first, "both updated").await;
    text(b, &mut second, "both updated").await;
    drop(second);
    // An empty registration acknowledges preceding removals without
    // rearming either owner's watch.
    let barrier = FileWatch::here();
    barrier.arm(Vec::new());
    #[cfg(target_os = "linux")]
    assert_eq!(
        native_watch_count(&real),
        1,
        "closing one alias must keep the shared native watch"
    );
    std::fs::write(real.join("live.txt"), "still watched").unwrap();
    text(a, &mut first, "still watched").await;
    drop(first);
    barrier.arm(Vec::new());
    #[cfg(target_os = "linux")]
    assert_eq!(
        native_watch_count(&real),
        0,
        "last document close must release its native watch"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn native_watch_count_observes_acknowledged_removal() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.txt");
    let watch = FileWatch::here();
    watch.arm(vec![Target::File(path)]);
    assert_eq!(native_watch_count(root.path()), 1);
    drop(watch);
    // The coordinator can briefly own the last reference during another
    // registration. Its next acknowledgment prunes that expired entry.
    let barrier = FileWatch::here();
    barrier.arm(Vec::new());
    assert_eq!(native_watch_count(root.path()), 0);
}
#[cfg(target_os = "linux")]
#[tokio::test]
async fn losing_a_native_descendant_watch_keeps_a_sibling_document_armed() {
    use notify::{Config, ErrorKind, EventKindMask, RecursiveMode, Watcher};

    if test_support::isolated_test(
        "repository_widget::live_tests::losing_a_native_descendant_watch_keeps_a_sibling_document_armed",
    ) {
        return;
    }

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let outer = root.join("moved");
    let nested = outer.join("nested");
    let sibling = root.join("sibling");
    for directory in [&nested, &sibling] {
        std::fs::create_dir_all(directory).unwrap();
        std::fs::write(directory.join("live.txt"), "before").unwrap();
    }

    let affected = FileWatch::here();
    affected.arm(vec![Target::File(nested.join("live.txt"))]);
    assert_eq!(affected.error(), None);
    let healthy = FileWatch::here();
    let healthy_file = sibling.join("live.txt");
    healthy.arm(vec![Target::File(healthy_file.clone())]);
    let healthy_revision = healthy.revision();
    assert_eq!(healthy.error(), None);
    assert_eq!(native_watch_count(&sibling), 1);

    // Both subscriptions use the same native path service. The document
    // callback queues the fault before the later observer sees that same loss.
    let (receipt, observed) = async_channel::bounded(1);
    let lost = nested.clone();
    let mut observer = cagents::path_watch::PathWatcher::new(
        move |notification: notify::Result<notify::Event>| {
            if let Err(error) = notification
                && matches!(error.kind, ErrorKind::WatchNotFound)
                && error.paths.as_slice() == std::slice::from_ref(&lost)
            {
                let _ = receipt.try_send(());
            }
        },
        Config::default().with_event_kinds(EventKindMask::CORE),
    )
    .unwrap();
    observer
        .watch(&nested, RecursiveMode::NonRecursive)
        .unwrap();

    std::fs::rename(&outer, root.join("renamed")).unwrap();
    tokio::time::timeout(Duration::from_secs(5), observed.recv())
        .await
        .expect("native watcher did not report the descendant loss")
        .unwrap();

    // Inspection waits for the queued loss without rearming either document.
    assert_eq!(native_watch_count(&sibling), 1);
    affected
        .receiver()
        .try_recv()
        .expect("the affected document must reconcile");
    assert_eq!(healthy.error(), None);
    assert_eq!(healthy.revision(), healthy_revision);
    assert!(healthy.receiver().try_recv().is_err());

    std::fs::write(&healthy_file, "after").unwrap();
    tokio::time::timeout(Duration::from_secs(5), healthy.receiver().recv())
        .await
        .expect("the sibling's real watch stopped delivering after the move")
        .unwrap();
}

#[tokio::test]
async fn native_rapid_parent_recreation_and_atomic_write_bursts_converge() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("nested/deep")).unwrap();
    let path = root.path().join("nested/deep/live.txt");
    std::fs::write(&path, "first").unwrap();
    let (card, mut runtime) = opened(root.path(), "nested/deep/live.txt").await;
    std::fs::rename(root.path().join("nested"), root.path().join("moved")).unwrap();
    std::fs::create_dir_all(root.path().join("nested/deep")).unwrap();
    std::fs::write(&path, "immediate").unwrap();
    text(card, &mut runtime, "immediate").await;
    for n in 0..64 {
        std::fs::write(path.with_extension("tmp"), format!("marker {n:02}")).unwrap();
        std::fs::rename(path.with_extension("tmp"), &path).unwrap();
    }
    text(card, &mut runtime, "marker 63").await;
    std::fs::write(&path, "independent later write").unwrap();
    text(card, &mut runtime, "independent later write").await;
}
#[tokio::test]
async fn clean_reload_invalidates_revision_zero_find_cache() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "needle needle").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    let task = runtime.update(RepositoryAction::OpenFind { card });
    settle(&mut runtime, task).await;
    let task = runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "needle".into(),
    });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.find_total, 2);
    let old_key = runtime.find_cache.clone();
    std::fs::write(&path, "needle erased").unwrap();
    text(card, &mut runtime, "needle erased").await;
    assert!(old_key != runtime.find_cache);
    assert!(runtime.find_is_open());
    assert_eq!(runtime.find_query, "needle");
    assert_eq!(runtime.find_total, 1);
    assert!(runtime.take_restored_editor_focus(card).is_none());

    let task = runtime.update(RepositoryAction::CloseFind { card });
    settle(&mut runtime, task).await;
    let task = runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::SelectAll,
    });
    settle(&mut runtime, task).await;
    let task = runtime.update(RepositoryAction::OpenFind { card });
    settle(&mut runtime, task).await;
    let task = runtime.update(RepositoryAction::FindQueryChanged {
        card,
        query: "needle".into(),
    });
    settle(&mut runtime, task).await;
    let task = runtime.update(RepositoryAction::FindSelectionChanged {
        card,
        enabled: true,
    });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.find_total, 1);
    assert!(runtime.find_selection_candidate.is_some());
    std::fs::write(&path, "erased needle").unwrap();
    text(card, &mut runtime, "erased needle").await;
    assert_eq!(runtime.find_total, 0);
    assert!(runtime.find_selection_candidate.is_none());
    assert!(runtime.find_selection.is_some());
    assert!(
        runtime
            .find_error
            .as_deref()
            .unwrap()
            .contains("captured selection changed")
    );
    let task = runtime.update(RepositoryAction::ReplaceQueryChanged {
        card,
        query: "changed".into(),
    });
    settle(&mut runtime, task).await;
    let task = runtime.update(RepositoryAction::ReplaceMatch { card, all: true });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.editor_text().as_deref(), Some("erased needle"));
    let task = runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::SelectAll,
    });
    settle(&mut runtime, task).await;
    for enabled in [false, true] {
        let task = runtime.update(RepositoryAction::FindSelectionChanged { card, enabled });
        settle(&mut runtime, task).await;
    }
    assert_eq!(runtime.find_total, 1);
    assert!(runtime.find_error.is_none());
}

// A Linux registration fails cleanly at FD exhaustion. CoreServices can
// fail the process itself before FSEvents reports this error on Darwin.
#[cfg(target_os = "linux")]
#[test]
fn native_registration_failure_is_visible_and_explicit_retry_restores_delivery() {
    if test_support::isolated_test(
        "repository_widget::live_tests::native_registration_failure_is_visible_and_explicit_retry_restores_delivery",
    ) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "before").unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let watch = FileWatch::here();
    // Only this disposable child changes its own limit. Exhaust real native
    // descriptors, then release them and explicitly rearm the same watch.
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
        0
    );
    limit.rlim_cur = limit.rlim_cur.min(64);
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    let mut held = Vec::new();
    while let Ok(file) = std::fs::File::open("/dev/null") {
        held.push(file);
    }
    watch.arm(vec![Target::File(path.clone())]);
    assert!(
        watch.error().is_some(),
        "native registration failure was hidden"
    );
    drop(held);
    watch.arm(vec![Target::File(path.clone())]);
    assert!(
        watch.error().is_none(),
        "explicit native rearm failed: {:?}",
        watch.error()
    );
    #[cfg(target_os = "linux")]
    assert_eq!(
        native_watch_count(root.path()),
        1,
        "recovery must install a real native watch"
    );
    while watch.receiver().try_recv().is_ok() {}
    std::fs::write(&path, "after!").unwrap();
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), watch.receiver().recv())
            .await
            .expect("recovered real native watch did not deliver")
            .unwrap();
    });
}

async fn type_text(card: CardId, runtime: &mut RepositoryRuntime, text: &str) {
    for action in [
        text_editor::Action::SelectAll,
        text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(text.into()))),
    ] {
        let task = runtime.update(RepositoryAction::EditorAction { card, action });
        settle(runtime, task).await;
    }
}

async fn changed_underneath(card: CardId, runtime: &mut RepositoryRuntime) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !matches!(&runtime.document, DocumentState::Editable(document) if document.disk_version.is_some())
        {
            change(card, runtime).await;
        }
    })
    .await
    .expect("the newer file was never offered");
}

/// Writes the file the way editors and agents do, so a watcher never reads
/// it half written.
fn write_atomically(path: &Path, text: &str) {
    let staged = path.with_extension("staged");
    std::fs::write(&staged, text).unwrap();
    std::fs::rename(&staged, path).unwrap();
}

fn caret(runtime: &RepositoryRuntime) -> text_editor::Cursor {
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("text document lost");
    };
    document.content.cursor()
}

#[tokio::test]
async fn clean_reload_is_one_undo_step_of_the_same_document() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.rs");
    std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.rs").await;
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.content.set_cursor(text_editor::Cursor {
            position: text_editor::Position { line: 2, column: 2 },
            selection: Some(text_editor::Position { line: 2, column: 0 }),
        });
    }
    runtime.set_auto_save(true);
    runtime.set_lsp_document(Some(LspDocumentId(0)));
    let identity = runtime.current_identity(card, "live.rs".into());
    let _ = runtime.take_lsp_intents();

    write_atomically(&path, "zero\none\ntwo\nthree\n");
    text(card, &mut runtime, "zero\none\ntwo\nthree\n").await;
    assert!(!runtime.is_dirty());
    assert!(!runtime.has_save_conflict());
    // The same document took the new text as an edit: no close and reopen
    // for the language server, and a caret still on the line it was on.
    assert_eq!(runtime.current_identity(card, "live.rs".into()), identity);
    let intents = runtime.take_lsp_intents();
    assert!(
        !intents.is_empty()
            && intents
                .iter()
                .all(|intent| matches!(intent, LspIntent::Change { .. })),
        "{intents:?}"
    );
    assert_eq!(
        caret(&runtime),
        text_editor::Cursor {
            position: text_editor::Position { line: 3, column: 2 },
            selection: Some(text_editor::Position { line: 3, column: 0 }),
        }
    );

    let task = runtime.update(RepositoryAction::Undo { card });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.editor_text().as_deref(), Some("one\ntwo\nthree\n"));
    assert!(runtime.is_dirty(), "the undone reload differs from disk");
    // Undoing a change made outside the editor is not a reason to write the
    // old text back over it unasked.
    assert!(runtime.has_save_conflict());
    assert_eq!(runtime.auto_save_revision(), None);
    let task = runtime.update(RepositoryAction::Redo { card });
    settle(&mut runtime, task).await;
    assert_eq!(
        runtime.editor_text().as_deref(),
        Some("zero\none\ntwo\nthree\n")
    );
    assert!(!runtime.is_dirty() && !runtime.has_save_conflict());
}

#[tokio::test]
async fn changed_dirty_buffer_reloads_as_an_undoable_choice() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "disk").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    runtime.set_auto_save(true);
    type_text(card, &mut runtime, "my edits").await;
    write_atomically(&path, "agent edits");
    changed_underneath(card, &mut runtime).await;
    assert!(runtime.has_save_conflict());
    assert_eq!(runtime.editor_text().as_deref(), Some("my edits"));
    assert_eq!(
        runtime.auto_save_revision(),
        None,
        "autosave waits for a choice"
    );

    let task = runtime.update(RepositoryAction::CompareWithDisk { card });
    settle(&mut runtime, task).await;
    assert!(runtime.current_disk_comparison().is_some());
    let task = runtime.update(RepositoryAction::Reload { card });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.editor_text().as_deref(), Some("agent edits"));
    assert!(!runtime.is_dirty() && !runtime.has_save_conflict());
    assert!(runtime.disk_comparison.is_none(), "nothing left to compare");
    assert!(runtime.auto_save_revision().is_none(), "nothing to save");

    // Undo brings the edits back, and the choice with them.
    let task = runtime.update(RepositoryAction::Undo { card });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.editor_text().as_deref(), Some("my edits"));
    assert!(runtime.is_dirty() && runtime.has_save_conflict());
    assert_eq!(runtime.auto_save_revision(), None);
    let task = runtime.update(RepositoryAction::KeepBufferVersion { card });
    settle(&mut runtime, task).await;
    assert!(!runtime.has_save_conflict());
    assert!(runtime.auto_save_revision().is_some(), "autosave resumes");
}

#[tokio::test]
async fn keep_mine_saves_the_buffer_over_the_newer_file() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "disk").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    assert!(runtime.configure_save_recovery(
        Default::default(),
        vec![root.path().canonicalize().unwrap()]
    ));
    runtime.set_auto_save(true);
    type_text(card, &mut runtime, "my edits").await;
    write_atomically(&path, "agent edits");
    changed_underneath(card, &mut runtime).await;
    let task = runtime.update(RepositoryAction::CompareWithDisk { card });
    settle(&mut runtime, task).await;

    let task = runtime.update(RepositoryAction::KeepBufferVersion { card });
    settle(&mut runtime, task).await;
    assert!(!runtime.has_save_conflict());
    assert!(runtime.disk_comparison.is_none(), "the choice is made");
    assert!(runtime.is_dirty());
    assert_eq!(runtime.editor_text().as_deref(), Some("my edits"));
    assert!(runtime.auto_save_revision().is_some(), "autosave resumes");
    // The version on disk is the baseline now: typing it back is clean.
    type_text(card, &mut runtime, "agent edits").await;
    assert!(!runtime.is_dirty());
    type_text(card, &mut runtime, "my edits").await;
    let task = runtime.update(RepositoryAction::Save {
        card,
        overwrite: false,
    });
    settle(&mut runtime, task).await;
    assert!(!runtime.has_save_conflict(), "{:?}", runtime.save_error());
    assert!(!runtime.is_dirty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "my edits");
}

#[tokio::test]
async fn compare_shows_the_buffer_against_the_newer_file() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "shared\ndisk\n").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    type_text(card, &mut runtime, "shared\nmine\n").await;
    write_atomically(&path, "shared\nagent\n");
    changed_underneath(card, &mut runtime).await;

    let task = runtime.update(RepositoryAction::CompareWithDisk { card });
    settle(&mut runtime, task).await;
    let comparison = runtime.current_disk_comparison().expect("comparison shown");
    let DiffState::Ready(RenderedDiff::Text { model, .. }, _) = &comparison.state else {
        panic!("comparison did not finish");
    };
    assert_eq!((model.additions, model.deletions), (1, 1));
    assert_eq!(&*model.before, "shared\nagent\n");

    // Another write to the file is what the reader now compares against.
    write_atomically(&path, "shared\nagent again\n");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !matches!(&runtime.document, DocumentState::Editable(document)
            if document.disk_version.as_ref().is_some_and(|version| version.text.contains("again")))
        {
            change(card, &mut runtime).await;
        }
    })
    .await
    .unwrap();
    let comparison = runtime
        .current_disk_comparison()
        .expect("comparison follows");
    assert!(matches!(&comparison.state,
        DiffState::Ready(RenderedDiff::Text { model, .. }, _) if model.before.contains("again")));

    let task = runtime.update(RepositoryAction::CompareWithDisk { card });
    settle(&mut runtime, task).await;
    assert!(runtime.current_disk_comparison().is_none());
    assert!(runtime.has_save_conflict(), "hiding it decides nothing");
}

#[tokio::test]
async fn a_buffer_already_holding_the_new_file_needs_no_choice() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "disk").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    type_text(card, &mut runtime, "same edit").await;
    write_atomically(&path, "same edit");
    tokio::time::timeout(Duration::from_secs(5), async {
        while runtime.is_dirty() {
            change(card, &mut runtime).await;
        }
    })
    .await
    .unwrap();
    assert!(!runtime.has_save_conflict());
    assert_eq!(runtime.editor_text().as_deref(), Some("same edit"));
}

#[tokio::test]
async fn an_undone_reload_stays_a_choice_when_the_file_is_read_again() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "disk").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    runtime.set_auto_save(true);
    type_text(card, &mut runtime, "my edits").await;
    write_atomically(&path, "agent edits");
    changed_underneath(card, &mut runtime).await;
    let task = runtime.update(RepositoryAction::Reload { card });
    settle(&mut runtime, task).await;
    let task = runtime.update(RepositoryAction::Undo { card });
    settle(&mut runtime, task).await;
    assert!(runtime.has_save_conflict());

    // The same bytes again: nothing changed on disk, and nothing was chosen.
    write_atomically(&path, "agent edits");
    tokio::time::timeout(Duration::from_secs(2), change(card, &mut runtime))
        .await
        .ok();
    assert!(runtime.has_save_conflict());
    assert_eq!(runtime.auto_save_revision(), None);
    assert!(
        matches!(&runtime.document, DocumentState::Editable(document)
        if document.disk_version.as_ref().is_some_and(|version| version.origin == DiskVersionOrigin::Undone))
    );
}

#[tokio::test]
async fn discarding_edits_under_a_newer_file_takes_that_file() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "disk").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    type_text(card, &mut runtime, "my edits").await;
    write_atomically(&path, "agent edits");
    changed_underneath(card, &mut runtime).await;

    let task = runtime.update(RepositoryAction::DiscardEdits { card });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.editor_text().as_deref(), Some("agent edits"));
    assert!(!runtime.is_dirty() && !runtime.has_save_conflict());
}

#[tokio::test]
async fn a_reload_that_changes_nothing_leaves_undo_alone() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "disk").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    runtime.set_auto_save(true);
    type_text(card, &mut runtime, "my edits").await;
    write_atomically(&path, "agent edits");
    changed_underneath(card, &mut runtime).await;
    // Typed to the newer text by hand: Reload has nothing left to replace.
    type_text(card, &mut runtime, "agent edits").await;
    let task = runtime.update(RepositoryAction::Reload { card });
    settle(&mut runtime, task).await;
    assert!(!runtime.is_dirty() && !runtime.has_save_conflict());

    type_text(card, &mut runtime, "more").await;
    let task = runtime.update(RepositoryAction::Undo { card });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.editor_text().as_deref(), Some("agent edits"));
    assert!(!runtime.has_save_conflict(), "no reload was undone");
}

#[test]
fn a_place_keeps_pointing_at_its_text_through_a_replacement() {
    let at = |line, column| text_editor::Position { line, column };
    // "a\nb\nc\nd": line 1 ("b") replaced by "x\ny\nz", ending at (3, 1).
    let (start, removed_end, inserted_end) = (at(1, 0), at(1, 1), at(3, 1));
    let map = |position| map_through_replacement(position, start, removed_end, inserted_end);
    assert_eq!(map(at(0, 1)), at(0, 1), "before it");
    assert_eq!(map(at(2, 1)), at(4, 1), "lines after it move down");
    assert_eq!(map(at(1, 1)), at(3, 1), "its end follows the new end");
    assert_eq!(map(at(1, 0)), at(1, 0), "inside it keeps its place");
    // Three lines become one: what follows moves up.
    let map = |position| map_through_replacement(position, at(1, 0), at(4, 0), at(2, 0));
    assert_eq!(map(at(6, 3)), at(4, 3));
    assert_eq!(
        map(at(3, 5)),
        at(2, 0),
        "inside past the new end clamps to it"
    );
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().into()
}

/// Runs a Git command that is meant to fail, as one that ends in a conflict.
fn git_fails(root: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(!output.status.success(), "git {args:?}: {output:?}");
}

fn commit(root: &Path, text: &str) -> crate::repository::Oid {
    std::fs::write(root.join("notes.md"), text).unwrap();
    git(root, &["commit", "-qam", text.trim()]);
    crate::repository::Oid::parse(git(root, &["rev-parse", "HEAD"])).unwrap()
}

/// Last commit and Branch name the commits `HEAD` was at when chosen; each
/// commit made since moves them along, including one made while they could
/// not be named again, while a commit opened by name from History stays put.
#[tokio::test]
async fn a_commit_moves_the_chosen_committed_comparison_along() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "Fixture"]);
    git(root, &["config", "user.email", "fixture@example.invalid"]);
    std::fs::write(root.join("notes.md"), "one\n").unwrap();
    git(root, &["add", "notes.md"]);
    git(root, &["commit", "-qm", "one"]);
    git(root, &["branch", "base"]);
    let base = crate::repository::Oid::parse(git(root, &["rev-parse", "HEAD"])).unwrap();
    let two = commit(root, "two\n");

    let card = CardId::new();
    let mut runtime = RepositoryRuntime::new(RepositoryView {
        project: crate::model::ProjectId::new(),
        repository: root.join(".git"),
        worktree: root.into(),
        selected_file: None,
        reveal: None,
    });
    let task = runtime.refresh_visible(card);
    settle(&mut runtime, task).await;
    let task = runtime.open_file(card, "notes.md".into());
    settle(&mut runtime, task).await;
    let task = runtime.update(RepositoryAction::SelectCommittedBasis {
        card,
        choice: CommittedChoice::LastCommit,
    });
    settle(&mut runtime, task).await;
    let second = DiffBasis::CommitToParent {
        oid: two.clone(),
        parent: Some(base.clone()),
    };
    assert_eq!(runtime.diff_basis, second);
    assert_eq!(runtime.opened_commit_label(), None, "it is the last one");

    let three = commit(root, "three\n");
    let task = runtime.refresh_visible(card);
    settle(&mut runtime, task).await;
    let moved = DiffBasis::CommitToParent {
        oid: three.clone(),
        parent: Some(two),
    };
    assert_eq!(runtime.diff_basis, moved, "Last commit follows HEAD");
    assert!(
        matches!(runtime.diff_state(&moved), Some(DiffState::Ready(..))),
        "and is read again"
    );

    // A move seen while another choice was in progress is caught on a later
    // read, even one that finds nothing else changed.
    let four = commit(root, "four\n");
    runtime.basis_resolution = Some(BasisResolution::Resolving(CommittedChoice::Branch));
    let task = runtime.refresh_visible(card);
    settle(&mut runtime, task).await;
    assert_eq!(runtime.diff_basis, moved, "not replaced mid-choice");
    runtime.basis_resolution = None;
    let task = runtime.refresh_visible(card);
    settle(&mut runtime, task).await;
    assert_eq!(
        runtime.diff_basis,
        DiffBasis::CommitToParent {
            oid: four.clone(),
            parent: Some(three),
        },
        "the skipped move is caught"
    );

    // Branch keeps the base the reader chose.
    let base_ref = ValidatedRefName::parse("refs/heads/base").unwrap();
    let task = runtime.update(RepositoryAction::ApplyDiffBasis {
        card,
        basis: DiffBasis::MergeBaseToHead {
            base_ref: base_ref.clone(),
            head: four,
            merge_base: base.clone(),
        },
    });
    settle(&mut runtime, task).await;
    let five = commit(root, "five\n");
    let task = runtime.refresh_visible(card);
    settle(&mut runtime, task).await;
    assert_eq!(
        runtime.diff_basis,
        DiffBasis::MergeBaseToHead {
            base_ref,
            head: five.clone(),
            merge_base: base.clone(),
        },
        "Branch follows HEAD from the same base"
    );

    // An older commit opened beside the file's open buffer is the one meant.
    let task = runtime.update(RepositoryAction::ApplyDiffBasis {
        card,
        basis: second.clone(),
    });
    settle(&mut runtime, task).await;
    let task = runtime.refresh_visible(card);
    settle(&mut runtime, task).await;
    assert_eq!(runtime.diff_basis, second, "not taken for Last commit");

    // So is one opened from History in the buffer's place, even the commit that
    // Last commit means as it is opened.
    let task = runtime.update(RepositoryAction::SelectCommittedBasis {
        card,
        choice: CommittedChoice::LastCommit,
    });
    settle(&mut runtime, task).await;
    let opened = runtime.diff_basis.clone();
    assert!(matches!(&opened, DiffBasis::CommitToParent { oid, .. } if *oid == five));
    let task = runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: crate::repository::RepoPath::parse("notes.md").unwrap(),
        old_path: None,
        basis: opened.clone(),
    });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.opened_commit_label(), None, "`HEAD` is at it");
    commit(root, "six\n");
    let task = runtime.refresh_visible(card);
    settle(&mut runtime, task).await;
    assert_eq!(runtime.diff_basis, opened, "an opened commit stays put");
    let DiffBasis::CommitToParent { oid, .. } = &opened else {
        unreachable!()
    };
    assert_eq!(
        runtime.opened_commit_label(),
        Some(format!("Commit {}", oid.short())),
        "and is no longer the last one"
    );
}

/// Opening `HEAD` from History and later switching back to Last commit (via
/// Unstaged or directly) clears the pinned selection so Last commit follows
/// `HEAD` again.
#[tokio::test]
async fn last_commit_follows_head_after_opening_head_from_history() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "Fixture"]);
    git(root, &["config", "user.email", "fixture@example.invalid"]);
    std::fs::write(root.join("notes.md"), "one\n").unwrap();
    git(root, &["add", "notes.md"]);
    git(root, &["commit", "-qm", "one"]);
    let one = crate::repository::Oid::parse(git(root, &["rev-parse", "HEAD"])).unwrap();
    let two = commit(root, "two\n");

    let card = CardId::new();
    let mut runtime = RepositoryRuntime::new(RepositoryView {
        project: crate::model::ProjectId::new(),
        repository: root.join(".git"),
        worktree: root.into(),
        selected_file: None,
        reveal: None,
    });
    let task = runtime.refresh_visible(card);
    settle(&mut runtime, task).await;

    let head_basis = DiffBasis::CommitToParent {
        oid: two.clone(),
        parent: Some(one),
    };
    let task = runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: crate::repository::RepoPath::parse("notes.md").unwrap(),
        old_path: None,
        basis: head_basis.clone(),
    });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.diff_basis, head_basis);

    std::fs::write(root.join("notes.md"), "two\nuncommitted\n").unwrap();
    let task = runtime.refresh_visible(card);
    settle(&mut runtime, task).await;
    let task = runtime.update(RepositoryAction::ApplyDiffBasis {
        card,
        basis: DiffBasis::IndexToWorktree,
    });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.diff_basis, DiffBasis::IndexToWorktree);

    let task = runtime.update(RepositoryAction::SelectCommittedBasis {
        card,
        choice: CommittedChoice::LastCommit,
    });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.diff_basis, head_basis);
    assert_eq!(runtime.opened_commit_label(), None);

    let three = commit(root, "three\n");
    let task = runtime.refresh_visible(card);
    settle(&mut runtime, task).await;
    let moved_three = DiffBasis::CommitToParent {
        oid: three.clone(),
        parent: Some(two),
    };
    assert_eq!(
        runtime.diff_basis, moved_three,
        "Last commit follows HEAD after Unstaged -> Last commit"
    );
    assert_eq!(runtime.opened_commit_label(), None);

    // Switching directly from an opened `HEAD` commit to Last commit also
    // clears the pinned selection.
    let task = runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: crate::repository::RepoPath::parse("notes.md").unwrap(),
        old_path: None,
        basis: moved_three.clone(),
    });
    settle(&mut runtime, task).await;
    let task = runtime.update(RepositoryAction::SelectCommittedBasis {
        card,
        choice: CommittedChoice::LastCommit,
    });
    settle(&mut runtime, task).await;
    let four = commit(root, "four\n");
    let task = runtime.refresh_visible(card);
    settle(&mut runtime, task).await;
    assert_eq!(
        runtime.diff_basis,
        DiffBasis::CommitToParent {
            oid: four,
            parent: Some(three),
        },
        "Last commit follows HEAD after direct selection"
    );
}

/// The file an agent goes on working on while its change is read: line 120 of
/// `notes.md`, which the change is around, is the first on screen.
async fn reading_change(root: &Path, staged: bool) -> (CardId, RepositoryRuntime) {
    let new = tests::numbered(1..=200);
    let old = [90, 120, 160].iter().fold(new.clone(), |old, line| {
        old.replace(&format!("line {line}\n"), &format!("was {line}\n"))
    });
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "Fixture"]);
    git(root, &["config", "user.email", "fixture@example.invalid"]);
    std::fs::write(root.join("notes.md"), old).unwrap();
    std::fs::write(root.join("other.md"), "other\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "one"]);
    std::fs::write(root.join("notes.md"), &new).unwrap();
    if staged {
        git(root, &["add", "notes.md"]);
        std::fs::write(root.join("notes.md"), format!("{new}more\n")).unwrap();
    }

    let card = CardId::new();
    let mut runtime = RepositoryRuntime::new(RepositoryView {
        project: crate::model::ProjectId::new(),
        repository: root.join(".git"),
        worktree: root.into(),
        selected_file: None,
        reveal: None,
    });
    refresh(&mut runtime, card).await;
    let file = runtime.file(Path::new("notes.md")).unwrap().clone();
    let basis = if staged {
        DiffBasis::HeadToIndex
    } else {
        DiffBasis::IndexToWorktree
    };
    let task = runtime.update(RepositoryAction::OpenWorkingDiff { card, file, basis });
    settle(&mut runtime, task).await;
    test_support::read_line(&mut runtime, card, 120);
    assert_eq!(tests::top_text(&runtime), "line 120");
    (card, runtime)
}

/// The pane's own read of the worktree, as it does every few seconds.
async fn refresh(runtime: &mut RepositoryRuntime, card: CardId) {
    let task = runtime.refresh_visible(card);
    settle(runtime, task).await;
}

fn assert_reading(runtime: &RepositoryRuntime, basis: &DiffBasis) {
    assert!(runtime.shows_diff(), "the diff stays on screen");
    assert_eq!(runtime.diff_basis, *basis);
    assert!(
        matches!(runtime.diff_state(basis), Some(DiffState::Ready(..))),
        "{basis:?} was read"
    );
    assert_eq!(tests::top_text(runtime), "line 120");
}

fn head_change(root: &Path, revision: &str) -> DiffBasis {
    let parents = git(root, &["rev-list", "--parents", "-n1", revision]);
    let mut parents = parents
        .split(' ')
        .map(|oid| crate::repository::Oid::parse(oid).unwrap());
    DiffBasis::CommitToParent {
        oid: parents.next().unwrap(),
        parent: parents.next(),
    }
}

/// An agent stages, then commits, the change being read. The pane goes where
/// the change went, on the same line, and stays there.
#[tokio::test]
async fn staging_and_committing_the_change_being_read_keeps_the_line() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (card, mut runtime) = reading_change(root, false).await;

    git(root, &["add", "notes.md"]);
    refresh(&mut runtime, card).await;
    assert_reading(&runtime, &DiffBasis::HeadToIndex);
    assert_eq!(runtime.reviewed_basis(), &DiffBasis::IndexToWorktree);
    assert!(
        runtime.selected_staging_selection(true).is_none(),
        "there is nothing left to stage"
    );
    assert!(
        !runtime.can_stage_hunks(),
        "a press meant to stage a change must not unstage it"
    );

    git(root, &["commit", "-qm", "two"]);
    refresh(&mut runtime, card).await;
    let committed = head_change(root, "HEAD");
    assert_reading(&runtime, &committed);
    assert_eq!(runtime.reviewed_basis(), &DiffBasis::IndexToWorktree);

    git(root, &["commit", "-qm", "three", "--allow-empty"]);
    refresh(&mut runtime, card).await;
    assert_reading(&runtime, &committed);

    let task = runtime.update(RepositoryAction::OpenFile {
        card,
        path: "other.md".into(),
    });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.selected_path(), Some(Path::new("other.md")));
    let task = runtime.update(RepositoryAction::Travel {
        card,
        travel: Travel::Back,
    });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.selected_path(), Some(Path::new("notes.md")));
    assert!(runtime.shows_diff(), "Back goes to the diff");
    assert_eq!(runtime.diff_basis, committed);
    assert_eq!(
        runtime.reviewed_basis(),
        &DiffBasis::IndexToWorktree,
        "and to the list it was opened from"
    );

    // From there it is followed on, too.
    git(root, &["reset", "-q", "--soft", "HEAD~1"]);
    git(root, &["commit", "-qm", "two again", "--amend"]);
    refresh(&mut runtime, card).await;
    assert_eq!(runtime.diff_basis, head_change(root, "HEAD"));
    assert_eq!(runtime.reviewed_basis(), &DiffBasis::IndexToWorktree);

    // Rewritten behind another file, it is the new one that Back goes to.
    let task = runtime.update(RepositoryAction::OpenFile {
        card,
        path: "other.md".into(),
    });
    settle(&mut runtime, task).await;
    git(root, &["commit", "-qm", "two at last", "--amend"]);
    refresh(&mut runtime, card).await;
    let task = runtime.update(RepositoryAction::Travel {
        card,
        travel: Travel::Back,
    });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.diff_basis, head_change(root, "HEAD"));
    assert_eq!(runtime.reviewed_basis(), &DiffBasis::IndexToWorktree);
}

/// The change is committed after Git listed the file and before its texts were
/// read, which then are the same. It is still found in the commit, and one
/// that was discarded is not.
#[tokio::test]
async fn a_change_committed_before_its_texts_are_read_is_found() {
    for commits in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let (card, mut runtime) = reading_change(root, false).await;
        if commits {
            git(root, &["commit", "-qam", "two"]);
        } else {
            git(root, &["checkout", "-q", "--", "notes.md"]);
        }
        runtime.retain_displayed_diff();
        runtime.drop_mutable_diffs();
        let task = runtime.ensure_current_diff(card);
        settle(&mut runtime, task).await;
        assert_eq!(runtime.diff_basis, DiffBasis::IndexToWorktree);
        if commits {
            assert!(runtime.diff_model().unwrap().sides_match());
        }

        refresh(&mut runtime, card).await;
        assert_eq!(runtime.lost_change(), !commits);
        if commits {
            assert_eq!(runtime.diff_basis, head_change(root, "HEAD"));
        }
    }
}

/// Going back to a change an agent staged goes to it as it was left: staged,
/// in the list it was opened from.
#[tokio::test]
async fn back_to_a_change_an_agent_staged_keeps_the_list_it_was_opened_from() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (card, mut runtime) = reading_change(root, false).await;
    git(root, &["add", "notes.md"]);
    refresh(&mut runtime, card).await;
    for action in [
        RepositoryAction::OpenFile {
            card,
            path: "other.md".into(),
        },
        RepositoryAction::Travel {
            card,
            travel: Travel::Back,
        },
    ] {
        let task = runtime.update(action);
        settle(&mut runtime, task).await;
    }
    assert_eq!(runtime.selected_path(), Some(Path::new("notes.md")));
    assert!(runtime.shows_diff());
    assert_eq!(runtime.diff_basis, DiffBasis::HeadToIndex);
    assert_eq!(runtime.reviewed_basis(), &DiffBasis::IndexToWorktree);
    assert!(!runtime.can_stage_hunks());
}

/// The commit being read is rewritten or undone. The pane goes on to what
/// holds the change then, on the same line.
#[tokio::test]
async fn a_commit_being_read_is_followed_when_it_is_rewritten_or_undone() {
    let commands: [(&[&str], Option<DiffBasis>); 4] = [
        (&["commit", "-qm", "reworded", "--amend"], None),
        // Onto a commit that changed another part of the file.
        (&["rebase", "-q", "upstream"], None),
        (
            &["reset", "-q", "--soft", "HEAD~1"],
            Some(DiffBasis::HeadToIndex),
        ),
        (&["reset", "-q", "HEAD~1"], Some(DiffBasis::IndexToWorktree)),
    ];
    for (command, expected) in commands {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let (card, mut runtime) = reading_change(root, false).await;
        git(root, &["commit", "-qam", "two"]);
        git(root, &["checkout", "-q", "-b", "upstream", "HEAD~1"]);
        let text = std::fs::read_to_string(root.join("notes.md")).unwrap();
        let text = text.replace("line 5\n", "upstream 5\n");
        std::fs::write(root.join("notes.md"), text).unwrap();
        git(root, &["commit", "-qam", "upstream"]);
        git(root, &["checkout", "-q", "main"]);
        refresh(&mut runtime, card).await;
        assert_reading(&runtime, &head_change(root, "HEAD"));

        git(root, command);
        refresh(&mut runtime, card).await;
        let expected = expected.unwrap_or_else(|| head_change(root, "HEAD"));
        assert_reading(&runtime, &expected);
        assert_eq!(runtime.reviewed_basis(), &DiffBasis::IndexToWorktree);
        assert!(!runtime.finds_change(), "{command:?}");
    }
}

/// A commit that `HEAD` has left, as in the middle of a rebase, isn't called
/// committed. Its rows stay, and it is one again once `HEAD` is back.
#[tokio::test]
async fn a_commit_being_read_that_head_leaves_stays_on_screen() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (card, mut runtime) = reading_change(root, false).await;
    git(root, &["commit", "-qam", "two"]);
    refresh(&mut runtime, card).await;
    let committed = head_change(root, "HEAD");
    assert!(!runtime.followed_commit_is_gone());

    git(root, &["checkout", "-q", "--detach", "HEAD~1"]);
    refresh(&mut runtime, card).await;
    assert_reading(&runtime, &committed);
    assert!(runtime.followed_commit_is_gone());

    git(root, &["checkout", "-q", "main"]);
    refresh(&mut runtime, card).await;
    assert_reading(&runtime, &committed);
    assert!(!runtime.followed_commit_is_gone());
}

/// A rebase stops at the commit being read, on a conflict in its file. The rows
/// stay, and go on to what the commit becomes, also if the resolved file, which
/// isn't the change being read, is seen staged before that.
#[tokio::test]
async fn a_commit_being_read_that_conflicts_in_a_rebase_is_followed_through_it() {
    for sees_staged in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let (card, mut runtime) = reading_change(root, false).await;
        let old = git(root, &["show", "HEAD:notes.md"]) + "\n";
        let new = tests::numbered(1..=200);
        git(root, &["commit", "-qam", "two"]);
        git(root, &["checkout", "-q", "-b", "upstream", "HEAD~1"]);
        commit(root, &old.replace("was 160\n", "upstream 160\n"));
        git(root, &["checkout", "-q", "main"]);
        refresh(&mut runtime, card).await;
        let committed = head_change(root, "HEAD");
        assert_reading(&runtime, &committed);
        commit(root, &new.replace("line 5\n", "later 5\n"));
        refresh(&mut runtime, card).await;
        assert_reading(&runtime, &committed);

        git_fails(root, &["rebase", "-q", "upstream"]);
        for _ in 0..2 {
            refresh(&mut runtime, card).await;
            assert_reading(&runtime, &committed);
            assert!(runtime.followed_commit_is_gone());
        }

        let resolved = new.replace("line 160\n", "both 160\n");
        std::fs::write(root.join("notes.md"), resolved).unwrap();
        git(root, &["add", "notes.md"]);
        if sees_staged {
            refresh(&mut runtime, card).await;
            assert_reading(&runtime, &committed);
            assert!(runtime.followed_commit_is_gone());
        }
        git(root, &["-c", "core.editor=true", "rebase", "--continue"]);
        refresh(&mut runtime, card).await;
        assert_reading(&runtime, &head_change(root, "HEAD~1"));
        assert!(!runtime.followed_commit_is_gone());
        assert_eq!(runtime.reviewed_basis(), &DiffBasis::IndexToWorktree);
    }
}

/// The conflict is in an earlier commit to the file. What that one is resolved
/// to isn't the change being read.
#[tokio::test]
async fn a_commit_being_read_is_not_taken_for_an_earlier_ones_resolution() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (card, mut runtime) = reading_change(root, false).await;
    let old = git(root, &["show", "HEAD:notes.md"]) + "\n";
    git(root, &["stash", "-q"]);
    commit(root, &old.replace("line 5\n", "earlier 5\n"));
    git(root, &["stash", "pop", "-q"]);
    refresh(&mut runtime, card).await;
    git(root, &["commit", "-qam", "two"]);
    refresh(&mut runtime, card).await;
    let committed = head_change(root, "HEAD");
    assert_reading(&runtime, &committed);
    git(root, &["checkout", "-q", "-b", "upstream", "HEAD~2"]);
    commit(root, &old.replace("line 5\n", "upstream 5\n"));
    git(root, &["checkout", "-q", "main"]);

    git_fails(root, &["rebase", "-q", "upstream"]);
    refresh(&mut runtime, card).await;
    assert_reading(&runtime, &committed);
    std::fs::write(root.join("notes.md"), old.replace("line 5\n", "both 5\n")).unwrap();
    git(root, &["add", "notes.md"]);
    refresh(&mut runtime, card).await;
    assert_reading(&runtime, &committed);
    assert!(runtime.followed_commit_is_gone());
    git(root, &["-c", "core.editor=true", "rebase", "--continue"]);
    refresh(&mut runtime, card).await;
    assert_reading(&runtime, &head_change(root, "HEAD"));
    assert!(!runtime.followed_commit_is_gone());
}

/// The commit is gone, and the file is edited since. Only the change itself is
/// shown as the one being read.
#[tokio::test]
async fn a_gone_commit_goes_on_to_its_own_change_and_not_to_another_edit() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (card, mut runtime) = reading_change(root, false).await;
    git(root, &["commit", "-qam", "two"]);
    refresh(&mut runtime, card).await;
    let committed = head_change(root, "HEAD");
    let oid = git(root, &["rev-parse", "HEAD"]);
    git(root, &["reset", "-q", "--hard", "HEAD~1"]);
    let old = std::fs::read_to_string(root.join("notes.md")).unwrap();
    std::fs::write(
        root.join("notes.md"),
        old.replace("was 120\n", "another 120\n"),
    )
    .unwrap();
    for staged in [false, true] {
        if staged {
            git(root, &["add", "notes.md"]);
        }
        refresh(&mut runtime, card).await;
        assert_reading(&runtime, &committed);
        assert!(runtime.followed_commit_is_gone());
    }

    git(root, &["checkout", "-q", &oid, "--", "notes.md"]);
    refresh(&mut runtime, card).await;
    assert_reading(&runtime, &DiffBasis::HeadToIndex);
    assert_eq!(runtime.reviewed_basis(), &DiffBasis::IndexToWorktree);
}

/// An amend of both the message and the text is found by what is on disk, also
/// before the open buffer has read that.
#[tokio::test]
async fn a_commit_being_read_is_followed_when_its_message_and_text_are_amended() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (card, mut runtime) = reading_change(root, false).await;
    git(root, &["commit", "-qam", "two"]);
    refresh(&mut runtime, card).await;
    let text = tests::numbered(1..=200).replace("line 160\n", "amended 160\n");
    std::fs::write(root.join("notes.md"), text).unwrap();
    git(root, &["commit", "-qam", "reworded", "--amend"]);
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("an editable document");
    };
    assert!(!document.saved_text.contains("amended 160"));
    refresh(&mut runtime, card).await;
    assert_reading(&runtime, &head_change(root, "HEAD"));
}

/// Git failing to read the old commit's history isn't the commit being pruned.
/// The rows stay as they were, and the next list asks again.
#[tokio::test]
async fn an_unreadable_history_does_not_make_the_commit_being_read_a_gone_one() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (card, mut runtime) = reading_change(root, false).await;
    git(root, &["commit", "-qm", "before", "--allow-empty"]);
    let before = git(root, &["rev-parse", "HEAD"]);
    git(root, &["commit", "-qam", "two"]);
    refresh(&mut runtime, card).await;
    let committed = head_change(root, "HEAD");
    git(root, &["checkout", "-q", "-b", "upstream", "HEAD~2"]);
    let old = std::fs::read_to_string(root.join("notes.md")).unwrap();
    commit(root, &old.replace("line 5\n", "upstream 5\n"));
    git(root, &["checkout", "-q", "main"]);
    git(root, &["rebase", "-q", "--onto", "upstream", "HEAD~1"]);

    let object = root
        .join(".git/objects")
        .join(&before[..2])
        .join(&before[2..]);
    let aside = root.join(".git/aside");
    std::fs::rename(&object, &aside).unwrap();
    refresh(&mut runtime, card).await;
    assert_reading(&runtime, &committed);
    assert!(!runtime.followed_commit_is_gone());

    std::fs::rename(&aside, &object).unwrap();
    refresh(&mut runtime, card).await;
    assert_reading(&runtime, &head_change(root, "HEAD"));
}

/// The index has no version of a file in conflict, so a staged change that comes
/// into one shows the conflict, not a deleted file.
#[tokio::test]
async fn a_staged_change_being_read_that_comes_into_conflict_shows_the_conflict() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (card, mut runtime) = reading_change(root, false).await;
    git(root, &["add", "notes.md"]);
    refresh(&mut runtime, card).await;
    assert_reading(&runtime, &DiffBasis::HeadToIndex);
    git(root, &["stash", "-q"]);
    let old = std::fs::read_to_string(root.join("notes.md")).unwrap();
    commit(root, &old.replace("was 120\n", "theirs\n"));
    git_fails(root, &["stash", "pop", "-q"]);
    refresh(&mut runtime, card).await;
    assert!(runtime.shows_diff());
    assert_eq!(runtime.diff_basis, DiffBasis::IndexToWorktree);
    assert!(matches!(
        runtime.displayed_diff_state(),
        Some(DiffState::Ready(
            RenderedDiff::NoText(DiffContent::Unmerged { .. }),
            _
        ))
    ));
}

/// Another branch's own change to the file isn't the one being read, though it
/// starts from the same text.
#[tokio::test]
async fn a_commit_being_read_is_not_taken_for_another_branchs() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (card, mut runtime) = reading_change(root, false).await;
    git(root, &["commit", "-qam", "two"]);
    refresh(&mut runtime, card).await;
    let committed = head_change(root, "HEAD");
    git(root, &["checkout", "-q", "-b", "topic", "HEAD~1"]);
    let text = std::fs::read_to_string(root.join("notes.md")).unwrap();
    std::fs::write(root.join("notes.md"), text.replace("was 120\n", "theirs\n")).unwrap();
    git(
        root,
        &["commit", "-qam", "theirs", "--date=1000000000 +0000"],
    );
    for _ in 0..2 {
        refresh(&mut runtime, card).await;
        assert_reading(&runtime, &committed);
        assert!(runtime.followed_commit_is_gone());
    }
}

/// Once Git has pruned the commit being read, its text still tells what it was
/// amended to.
#[tokio::test]
async fn a_pruned_commit_being_read_is_found_by_its_text() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (card, mut runtime) = reading_change(root, false).await;
    git(root, &["commit", "-qam", "two"]);
    refresh(&mut runtime, card).await;
    let pruned = git(root, &["rev-parse", "HEAD"]);
    git(root, &["commit", "-qm", "reworded", "--amend"]);
    git(root, &["reflog", "expire", "--expire=now", "--all"]);
    git(root, &["prune", "--expire=now"]);
    git_fails(root, &["cat-file", "-e", &pruned]);
    refresh(&mut runtime, card).await;
    assert_reading(&runtime, &head_change(root, "HEAD"));
}

/// A commit missing from a full page of history may be further back, unless it
/// is newer than what the page ends with.
#[test]
fn a_commit_may_be_past_a_full_page_of_history() {
    let commit = |timestamp| {
        let identity = crate::repository::CommitIdentity {
            name: "Fixture".into(),
            email: "fixture@example.invalid".into(),
            timestamp,
            offset_minutes: 0,
        };
        CommitSummary {
            oid: crate::repository::Oid::parse("1".repeat(40)).unwrap(),
            parents: Vec::new(),
            author: identity.clone(),
            committer: identity,
            subject: "a change".into(),
            body: String::new(),
        }
    };
    let page = (0..i64::from(HISTORY_PAGE_SIZE))
        .map(|age| commit(1_000 - age))
        .collect::<Vec<_>>();
    assert!(may_be_past(&page, &commit(500)));
    assert!(!may_be_past(&page, &commit(900)));
    assert!(!may_be_past(&page[1..], &commit(500)));
}

/// The commit has what is on disk, whatever is typed over it.
#[tokio::test]
async fn a_staged_change_with_unsaved_edits_is_found_in_its_commit() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (card, mut runtime) = reading_change(root, true).await;
    let task = runtime.update(RepositoryAction::ApplySourceSurface { card, diff: false });
    settle(&mut runtime, task).await;
    type_text(card, &mut runtime, "mine\n").await;
    let task = runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.diff_basis, DiffBasis::HeadToIndex);
    git(root, &["commit", "-qam", "two"]);
    refresh(&mut runtime, card).await;
    assert!(runtime.shows_diff() && runtime.is_dirty());
    assert_eq!(runtime.diff_basis, head_change(root, "HEAD"));
}

/// The pane's own read while Git is still looking for where the change went.
/// Returns the answers it will give.
async fn refresh_searching(runtime: &mut RepositoryRuntime, card: CardId) -> Vec<RepositoryAction> {
    let mut tasks = vec![runtime.refresh_visible(card)];
    let mut answers = Vec::new();
    while let Some(task) = tasks.pop() {
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            continue;
        };
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(action) = action {
                if matches!(action, RepositoryAction::DiffBasisRefreshed { .. }) {
                    answers.push(action);
                } else {
                    tasks.push(runtime.update(action));
                }
            }
        }
    }
    answers
}

/// The pane's own read while Git doesn't say where the change went. Returns how
/// often it was asked.
async fn refresh_unanswered(runtime: &mut RepositoryRuntime, card: CardId) -> usize {
    let answers = refresh_searching(runtime, card).await;
    let asked = answers.len();
    for mut answer in answers {
        if let RepositoryAction::DiffBasisRefreshed { result, .. } = &mut answer {
            *result = Err("Git didn't answer".into());
        }
        let task = runtime.update(answer);
        settle(runtime, task).await;
    }
    asked
}

/// Git failing to say where the change went doesn't make it a discarded one.
/// The rows stay, the pane says so, and it is asked again once a commit lands or
/// after a while.
#[tokio::test]
async fn a_failed_search_for_the_change_being_read_is_tried_again() {
    for commits in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let (card, mut runtime) = reading_change(root, false).await;
        git(root, &["commit", "-qam", "two"]);
        for asked in [1, 0] {
            assert_eq!(refresh_unanswered(&mut runtime, card).await, asked);
            assert!(runtime.search_failed() && !runtime.lost_change());
            assert_eq!(tests::top_text(&runtime), "line 120");
        }
        let change = if commits {
            git(root, &["commit", "-qm", "three", "--allow-empty"]);
            head_change(root, "HEAD~1")
        } else {
            runtime.departed.as_mut().unwrap().search = Search::Failed {
                retry_at: Instant::now(),
            };
            head_change(root, "HEAD")
        };
        refresh(&mut runtime, card).await;
        assert_reading(&runtime, &change);
    }
}

/// A commit is on screen as it was. When Git fails to say what became of it, it
/// is searched for with the next lists. Then the pane says so, and asks again
/// after a while or once `HEAD` moves.
#[tokio::test]
async fn a_failed_search_for_the_commit_being_read_is_tried_again() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (card, mut runtime) = reading_change(root, false).await;
    git(root, &["commit", "-qam", "two"]);
    refresh(&mut runtime, card).await;
    let committed = head_change(root, "HEAD");
    assert_reading(&runtime, &committed);

    git(root, &["commit", "-qm", "reworded", "--amend"]);
    for asked in [1, 1, 1, 0, 0] {
        assert_eq!(refresh_unanswered(&mut runtime, card).await, asked);
    }
    assert_reading(&runtime, &committed);
    assert!(runtime.search_failed());
    assert!(runtime.search_wait().unwrap() > SEARCH_RETRY / 2);
    runtime.departed.as_mut().unwrap().search = Search::Failed {
        retry_at: Instant::now(),
    };
    for asked in [1, 0] {
        assert_eq!(refresh_unanswered(&mut runtime, card).await, asked);
        assert!(runtime.search_failed());
    }
    git(root, &["commit", "-qm", "reworded again", "--amend"]);
    refresh(&mut runtime, card).await;
    assert_reading(&runtime, &head_change(root, "HEAD"));
    assert!(!runtime.search_failed());
}

/// `HEAD` moves on while it is searched for the change being read. What it has
/// then is searched once that ends, with no other list read.
#[tokio::test]
async fn a_head_that_moves_during_a_search_is_searched_after_it() {
    for committed in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let (card, mut runtime) = reading_change(root, false).await;
        if committed {
            git(root, &["commit", "-qam", "two"]);
            refresh(&mut runtime, card).await;
            git(root, &["commit", "-qm", "three", "--allow-empty"]);
        } else {
            git(root, &["stash", "-q"]);
        }
        let answers = refresh_searching(&mut runtime, card).await;
        assert_eq!(answers.len(), 1);

        if committed {
            git(root, &["reset", "-q", "--soft", "HEAD~1"]);
            git(root, &["commit", "-qm", "two again", "--amend"]);
        } else {
            git(root, &["stash", "pop", "-q"]);
            git(root, &["commit", "-qam", "two"]);
        }
        assert!(refresh_searching(&mut runtime, card).await.is_empty());
        assert!(runtime.finds_change());
        for answer in answers {
            let task = runtime.update(answer);
            settle(&mut runtime, task).await;
        }
        assert_reading(&runtime, &head_change(root, "HEAD"));
    }
}

/// A device whose checkout is a folder here.
#[derive(Debug, Clone, Default)]
struct CheckoutDevice {
    /// What it answers instead of whether `HEAD` has a commit.
    refusal: Option<String>,
    /// The questions about history it was asked.
    asked: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl DeviceFiles for CheckoutDevice {
    fn connect(&self) -> Result<Box<dyn crate::device_folders::DeviceSession>, String> {
        Ok(Box::new(self.clone()))
    }

    fn save(
        &self,
        request: crate::repository::editor_file::FileWriteRequest,
    ) -> Result<
        crate::repository::editor_file::FileWriteOutcome,
        crate::device_service::FileSaveFailure,
    > {
        panic!("nothing is saved to {}", request.path.display());
    }
}

impl crate::device_folders::DeviceSession for CheckoutDevice {
    fn entries(
        &mut self,
        path: &Path,
    ) -> Result<(PathBuf, Vec<crate::device_service::Entry>), String> {
        Err(format!("{} isn't listed", path.display()))
    }

    fn repository(
        &mut self,
        request: crate::repository::RepositoryRequest,
    ) -> Result<crate::repository::RepositoryReply, String> {
        use crate::repository::RepositoryRequest;

        let question = match &request {
            RepositoryRequest::InHistory { .. } => Some("whether HEAD has it"),
            RepositoryRequest::History(_) => Some("a page"),
            _ => None,
        };
        self.asked.lock().unwrap().extend(question);
        if let Some(refusal) = &self.refusal
            && matches!(request, RepositoryRequest::InHistory { .. })
        {
            return Err(refusal.clone());
        }
        cagents_source_control::answer_repository(request, &CancellationToken::new())
    }

    fn lost(&self) -> bool {
        false
    }
}

/// A commit made on top of the one being read costs a device one question. One
/// from before that question still answers from its history, but one that can't
/// answer isn't asked for it as well.
#[tokio::test]
async fn a_device_pages_no_history_for_a_commit_head_still_has() {
    let outdated = format!(
        "{}: unknown variant `InHistory`",
        crate::repository::UNREADABLE_REQUEST
    );
    for (refusal, asked, answered) in [
        (None, &["whether HEAD has it"][..], true),
        (Some(outdated), &["whether HEAD has it", "a page"][..], true),
        (
            Some("git timed out".to_owned()),
            &["whether HEAD has it"][..],
            false,
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let (card, mut runtime) = reading_change(root, false).await;
        let device = CheckoutDevice {
            refusal,
            ..CheckoutDevice::default()
        };
        runtime.set_file_host(FileHost::Device(Arc::new(device.clone())));
        git(root, &["commit", "-qam", "two"]);
        refresh(&mut runtime, card).await;
        let committed = head_change(root, "HEAD");
        assert_reading(&runtime, &committed);

        device.asked.lock().unwrap().clear();
        git(root, &["commit", "-qm", "three", "--allow-empty"]);
        refresh(&mut runtime, card).await;
        assert_reading(&runtime, &committed);
        assert_eq!(*device.asked.lock().unwrap(), asked);
        assert_eq!(runtime.search_wait().is_none(), answered);
        if !answered {
            continue;
        }

        git(root, &["reset", "-q", "--soft", "HEAD~1"]);
        git(root, &["commit", "-qm", "two again", "--amend"]);
        refresh(&mut runtime, card).await;
        assert_reading(&runtime, &head_change(root, "HEAD"));
    }
}

/// A staged change that was edited again before all of it was committed.
#[tokio::test]
async fn a_staged_change_being_read_is_found_in_a_commit_with_later_edits() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (card, mut runtime) = reading_change(root, true).await;
    assert!(runtime.can_stage_hunks(), "the person opened it as staged");
    git(root, &["commit", "-qam", "two"]);
    refresh(&mut runtime, card).await;
    assert_reading(&runtime, &head_change(root, "HEAD"));
    assert_eq!(runtime.reviewed_basis(), &DiffBasis::HeadToIndex);
}

/// A file being read that comes into conflict shows the conflict, and what it
/// was resolved to once that is staged. One resolved to what `HEAD` has leaves
/// no change, and no conflict on screen either.
#[tokio::test]
async fn a_conflict_in_the_file_being_read_is_shown_until_it_is_resolved() {
    for keeps_head in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let (card, mut runtime) = reading_change(root, false).await;
        let ours = tests::numbered(1..=200);
        git(root, &["commit", "-qam", "ours"]);
        git(root, &["checkout", "-q", "-b", "topic", "HEAD~1"]);
        commit(root, &ours.replace("line 120\n", "theirs\n"));
        git(root, &["checkout", "-q", "main"]);
        git_fails(root, &["merge", "-q", "topic"]);
        refresh(&mut runtime, card).await;
        assert!(runtime.shows_diff());
        assert_eq!(runtime.diff_basis, DiffBasis::IndexToWorktree);
        assert!(matches!(
            runtime.displayed_diff_state(),
            Some(DiffState::Ready(
                RenderedDiff::NoText(DiffContent::Unmerged { .. }),
                _
            ))
        ));

        let resolved = if keeps_head {
            ours
        } else {
            ours.replace("line 120\n", "both\n")
        };
        std::fs::write(root.join("notes.md"), resolved).unwrap();
        git(root, &["add", "notes.md"]);
        refresh(&mut runtime, card).await;
        assert!(runtime.shows_diff());
        assert_eq!(runtime.lost_change(), keeps_head);
        if keeps_head {
            assert!(runtime.displayed_diff_state().is_none());
        } else {
            assert_eq!(runtime.diff_basis, DiffBasis::HeadToIndex);
            assert!(matches!(
                runtime.displayed_diff_state(),
                Some(DiffState::Ready(RenderedDiff::Text { .. }, _))
            ));
        }
    }
}

#[tokio::test]
async fn the_change_being_read_is_found_in_the_commit_it_went_into() {
    // Several commits since the last read, and an amended one.
    let commands: [&[&[&str]]; 2] = [
        &[
            &["commit", "-qam", "two"],
            &["commit", "-qm", "three", "--allow-empty"],
        ],
        &[
            &["commit", "-qam", "two", "--amend"],
            &["commit", "-qm", "three", "--allow-empty"],
        ],
    ];
    for commands in commands {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let (card, mut runtime) = reading_change(root, false).await;
        for command in commands {
            git(root, command);
        }
        refresh(&mut runtime, card).await;
        assert_reading(&runtime, &head_change(root, "HEAD~1"));
    }
}

/// A discarded change, and one another branch doesn't have, are nowhere to be
/// shown. The pane says so instead of showing them as if they still were, or
/// opening the file to edit.
#[tokio::test]
async fn a_change_that_is_gone_is_not_shown_as_current() {
    let commands: [&[&[&str]]; 3] = [
        &[&["checkout", "-q", "--", "notes.md"]],
        &[&["reset", "-q", "--hard"]],
        &[
            &["checkout", "-q", "-b", "topic"],
            &["commit", "-qam", "two"],
            &["checkout", "-q", "main"],
        ],
    ];
    for commands in commands {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let (card, mut runtime) = reading_change(root, false).await;
        for command in commands {
            git(root, command);
        }
        refresh(&mut runtime, card).await;
        assert!(runtime.shows_diff(), "{commands:?}");
        assert!(runtime.lost_change(), "{commands:?}");
        assert!(runtime.displayed_diff_state().is_none(), "{commands:?}");
        assert!(!runtime.shows_comparison(), "{commands:?}");

        // Another change to the file is shown once there is one.
        std::fs::write(root.join("notes.md"), "again\n").unwrap();
        refresh(&mut runtime, card).await;
        assert!(!runtime.lost_change());
        assert_eq!(runtime.diff_basis, DiffBasis::IndexToWorktree);
        assert!(runtime.displayed_diff_state().is_some());
    }
}

/// Undo brings back a change reverted in its diff, also once the file was
/// saved without it and Git lists no change any more.
#[tokio::test]
async fn undo_brings_back_a_change_reverted_in_its_diff() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (card, mut runtime) = reading_change(root, false).await;
    assert!(
        runtime.configure_save_recovery(Default::default(), vec![root.canonicalize().unwrap()])
    );
    runtime.set_auto_save(false);
    let changed = runtime.editor_text().unwrap();
    let task = runtime.working_diff_task(card);
    settle(&mut runtime, task).await;

    let task = runtime.diff_text_command(card, DiffTextCommand::SelectAll);
    settle(&mut runtime, task).await;
    let delete = keyboard::Key::Named(keyboard::key::Named::Delete);
    let revert = runtime.diff_text_key(card, &delete).unwrap();
    let task = runtime.update(revert);
    settle(&mut runtime, task).await;
    assert_ne!(runtime.editor_text().unwrap(), changed);
    let save = || RepositoryAction::Save {
        card,
        overwrite: false,
    };
    let task = runtime.update(save());
    settle(&mut runtime, task).await;
    assert_eq!(runtime.save_error(), None);
    refresh(&mut runtime, card).await;
    assert_eq!(runtime.diff_basis, DiffBasis::IndexToWorktree);
    assert!(runtime.shows_diff());
    assert!(runtime.lost_change());
    assert!(runtime.displayed_diff_state().is_none());

    assert!(runtime.steps_history_in_diff(false));
    let task = runtime.update(RepositoryAction::Undo { card });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.editor_text().unwrap(), changed);
    for saved in [false, true] {
        if saved {
            let task = runtime.update(save());
            settle(&mut runtime, task).await;
            assert_eq!(runtime.save_error(), None);
            refresh(&mut runtime, card).await;
            assert_eq!(
                std::fs::read_to_string(root.join("notes.md")).unwrap(),
                changed
            );
        }
        assert!(runtime.shows_diff() && !runtime.lost_change());
        assert_eq!(runtime.diff_basis, DiffBasis::IndexToWorktree);
        assert_eq!(runtime.diff_model().unwrap().hunks.len(), 3);
        assert!(runtime.steps_history_in_diff(true));
    }
}

/// What is staged of a file with other changes too goes into a commit, or
/// back to the worktree.
#[tokio::test]
async fn a_staged_change_being_read_is_followed_when_the_file_has_others() {
    for commits in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let (card, mut runtime) = reading_change(root, true).await;
        let expected = if commits {
            git(root, &["commit", "-qm", "two"]);
            head_change(root, "HEAD")
        } else {
            git(root, &["reset", "-q"]);
            DiffBasis::IndexToWorktree
        };
        refresh(&mut runtime, card).await;
        assert_reading(&runtime, &expected);
        assert_eq!(runtime.reviewed_basis(), &DiffBasis::HeadToIndex);
    }
}

#[tokio::test]
async fn a_change_with_unsaved_edits_is_not_left_when_its_file_is_committed() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (card, mut runtime) = reading_change(root, false).await;
    let task = runtime.update(RepositoryAction::ApplySourceSurface { card, diff: false });
    settle(&mut runtime, task).await;
    type_text(card, &mut runtime, "mine\n").await;
    let task = runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true });
    settle(&mut runtime, task).await;
    git(root, &["commit", "-qam", "two"]);
    refresh(&mut runtime, card).await;
    assert!(runtime.shows_diff() && runtime.is_dirty());
    assert_eq!(runtime.diff_basis, DiffBasis::IndexToWorktree);
    assert!(!runtime.lost_change());
}

/// What the person stages themselves leaves the pane on the comparison it was
/// staged from, and a commit after that doesn't open the file to edit.
#[tokio::test]
async fn staging_the_change_oneself_still_keeps_its_comparison() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (card, mut runtime) = reading_change(root, false).await;
    runtime.keep_comparison();
    git(root, &["add", "notes.md"]);
    let task = runtime.refresh_after_mutation(card);
    settle(&mut runtime, task).await;
    assert!(runtime.shows_diff() && !runtime.lost_change());
    assert_eq!(runtime.diff_basis, DiffBasis::IndexToWorktree);
    assert!(runtime.displayed_diff_state().is_none());

    git(root, &["commit", "-qm", "two"]);
    refresh(&mut runtime, card).await;
    assert!(runtime.shows_diff() && runtime.lost_change());
}

/// A Git action in a file pane's folder, or a save through a symbolic link,
/// asks the pane to refresh after a mutation. A file pane reads no file
/// list, so that refresh used to stay pending and reopen the file after
/// every later save: the buffer flashed to a spinner and came back with the
/// caret on the first line and no undo history.
#[tokio::test]
async fn mutation_refresh_and_later_saves_keep_a_file_panes_place() {
    for selected in ["live.txt", "link.txt"] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("live.txt");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        std::os::unix::fs::symlink("live.txt", root.path().join("link.txt")).unwrap();
        let (card, mut runtime) = opened(root.path(), selected).await;
        assert!(runtime.configure_save_recovery(
            Default::default(),
            vec![root.path().canonicalize().unwrap()]
        ));
        let at = text_editor::Cursor {
            position: text_editor::Position { line: 2, column: 3 },
            selection: None,
        };
        if let DocumentState::Editable(document) = &mut runtime.document {
            document.content.set_cursor(at);
        }
        let task = runtime.refresh_after_mutation(card);
        settle(&mut runtime, task).await;
        assert!(!runtime.mutation_refresh_pending, "{selected}");
        assert_eq!(caret(&runtime), at, "{selected}");
        for (round, expected) in [(1, "thrXee"), (2, "thrXXee")] {
            let task = runtime.update(RepositoryAction::EditorAction {
                card,
                action: text_editor::Action::Edit(text_editor::Edit::Insert('X')),
            });
            settle(&mut runtime, task).await;
            let task = runtime.update(RepositoryAction::Save {
                card,
                overwrite: false,
            });
            settle(&mut runtime, task).await;
            assert!(!runtime.is_dirty(), "{selected} save {round}");
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                format!("one\ntwo\n{expected}\n"),
                "{selected} save {round}"
            );
            let DocumentState::Editable(document) = &runtime.document else {
                panic!("{selected} save {round} reopened the file");
            };
            assert!(document.history.can_undo(), "{selected} save {round}");
            assert_eq!(
                caret(&runtime).position,
                text_editor::Position {
                    line: 2,
                    column: 3 + round,
                },
                "{selected} save {round}"
            );
        }
    }
}

/// A formatter or an agent usually changes the file in several places at
/// once. Taken in as one replacement spanning all of them, a caret between
/// two changes kept its line number and so landed on a different line of
/// text; each changed run of lines is now its own edit, and the caret, its
/// selection and Undo follow the text they were on.
#[tokio::test]
async fn external_changes_on_both_sides_of_the_caret_keep_it_on_its_text() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.rs");
    let lines = |lines: &[&str]| {
        lines
            .iter()
            .map(|line| format!("{line}\n"))
            .collect::<String>()
    };
    let original = lines(&["fn a() {", "  one();", "}", "", "fn b() {", "  two();", "}"]);
    std::fs::write(&path, &original).unwrap();
    let (card, mut runtime) = opened(root.path(), "live.rs").await;
    runtime.set_lsp_document(Some(LspDocumentId(0)));
    let _ = runtime.take_lsp_intents();
    // `two` selected, on the sixth line.
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.content.set_cursor(text_editor::Cursor {
            position: text_editor::Position { line: 5, column: 5 },
            selection: Some(text_editor::Position { line: 5, column: 2 }),
        });
    }
    // Reformatted: a line added above, the caret's own line untouched, and
    // the last lines rewritten below it.
    let formatted = lines(&[
        "use std::io;",
        "fn a() {",
        "    one();",
        "}",
        "",
        "fn b() {",
        "  two();",
        "    three();",
        "}",
    ]);
    write_atomically(&path, &formatted);
    text(card, &mut runtime, &formatted).await;
    assert_eq!(
        caret(&runtime),
        text_editor::Cursor {
            position: text_editor::Position { line: 6, column: 5 },
            selection: Some(text_editor::Position { line: 6, column: 2 }),
        }
    );
    // The server hears the changed lines, not a rewritten document.
    let intents = runtime.take_lsp_intents();
    assert!(
        intents
            .iter()
            .all(|intent| matches!(intent, LspIntent::Change { .. })),
        "{intents:?}"
    );
    let task = runtime.update(RepositoryAction::Undo { card });
    settle(&mut runtime, task).await;
    assert_eq!(runtime.editor_text().as_deref(), Some(original.as_str()));
    assert_eq!(
        caret(&runtime),
        text_editor::Cursor {
            position: text_editor::Position { line: 5, column: 5 },
            selection: Some(text_editor::Position { line: 5, column: 2 }),
        }
    );
}

/// A change only below the caret leaves it alone; a change only above it
/// moves it by the lines added or removed, keeping its column.
#[tokio::test]
async fn external_changes_above_or_below_the_caret_move_it_only_with_its_text() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "a\nb\nc\nd\ne").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    let at = |line, column| text_editor::Cursor {
        position: text_editor::Position { line, column },
        selection: None,
    };
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.content.set_cursor(at(2, 1));
    }
    // Below: the last line, which has no line break, and one more after it.
    write_atomically(&path, "a\nb\nc\nd\nE\nf\n");
    text(card, &mut runtime, "a\nb\nc\nd\nE\nf\n").await;
    assert_eq!(caret(&runtime), at(2, 1));
    // Above: two lines removed.
    write_atomically(&path, "c\nd\nE\nf\n");
    text(card, &mut runtime, "c\nd\nE\nf\n").await;
    assert_eq!(caret(&runtime), at(0, 1));
}

/// Lines the change leaves alone at either end are skipped before the diff,
/// and the lines between them still keep the caret on its text: a change
/// that shares the end of its line with the text after it, in a file with
/// CRLF breaks, moves neither the caret nor the break it sits before.
#[tokio::test]
async fn changes_between_shared_lines_keep_the_caret_in_crlf_text() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "head\r\nxbc\r\nkeep\r\nybc\r\ntail").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    let at = |line, column| text_editor::Cursor {
        position: text_editor::Position { line, column },
        selection: None,
    };
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.content.set_cursor(at(2, 4));
    }
    let changed = "head\r\nXbc\r\nkeep\r\nYbc\r\ntail";
    write_atomically(&path, changed);
    text(card, &mut runtime, changed).await;
    assert_eq!(caret(&runtime), at(2, 4));
    // A line added above, whose ending matches the line it joins.
    let changed = "head\r\nnew bc\r\nXbc\r\nkeep\r\nYbc\r\ntail";
    write_atomically(&path, changed);
    text(card, &mut runtime, changed).await;
    assert_eq!(caret(&runtime), at(3, 4));
}

/// The lines both texts share are found on bytes, and a shared run of bytes
/// can end inside a character: `é` and `è` share their first byte, `中` and
/// `席` their last two, `é` and `©` their last one. None of them may split a
/// character, and the caret stays on its text through each.
#[tokio::test]
async fn changes_inside_multibyte_characters_reload_in_place() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("live.txt");
    std::fs::write(&path, "café\nx\n中").unwrap();
    let (card, mut runtime) = opened(root.path(), "live.txt").await;
    let at = text_editor::Cursor {
        position: text_editor::Position { line: 1, column: 1 },
        selection: None,
    };
    if let DocumentState::Editable(document) = &mut runtime.document {
        document.content.set_cursor(at);
    }
    for changed in [
        // Differs after a shared first byte, at the start.
        "cafè\nx\n中",
        // Differs before shared last bytes, at the end.
        "cafè\nx\n席",
        "cafè\nx\né",
        "cafè\nx\n©",
        // Both, around the caret's line.
        "cafe\u{301}\nx\n©\n",
    ] {
        write_atomically(&path, changed);
        text(card, &mut runtime, changed).await;
        assert_eq!(caret(&runtime), at, "{changed:?}");
    }
}
