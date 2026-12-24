use super::super::test_support::{finish, isolated_test};
use super::*;
use crate::lsp::LspFileEdits;

const OPEN: &str = "fn foo() {}\nfn other() { foo() }\n";
/// Written on Windows, with a character of two UTF-16 units before the name.
const USES: &str = "// uses\r\n/* \u{1f600} */ foo();\r\n";

fn at(line: u32, start: u32, end: u32) -> LspRange {
    LspRange::new(LspPosition::new(line, start), LspPosition::new(line, end))
}

fn edit(range: LspRange, new_text: &str) -> LspTextEdit {
    LspTextEdit {
        range,
        new_text: new_text.into(),
    }
}

fn rename() -> RefactorPurpose {
    RefactorPurpose::Rename {
        old: "foo".into(),
        new: "bar".into(),
    }
}

/// A folder of `files`, with the first of them open.
async fn opened(files: &[(&str, &str)]) -> (tempfile::TempDir, CardId, RepositoryRuntime) {
    let directory = tempfile::tempdir().unwrap();
    for (name, text) in files {
        std::fs::write(directory.path().join(name), text).unwrap();
    }
    let root = directory.path().to_owned();
    let card = CardId::new();
    let mut runtime = RepositoryRuntime::new_directory(RepositoryView {
        project: crate::model::ProjectId::new(),
        repository: root.clone(),
        worktree: root.clone(),
        selected_file: Some(files[0].0.into()),
        reveal: None,
    });
    let task = runtime.open_file(card, files[0].0.into());
    drop(finish(&mut runtime, task).await);
    assert_eq!(runtime.editor_text().as_deref(), Some(files[0].1));
    assert!(runtime.configure_save_recovery(Default::default(), vec![root]));
    (directory, card, runtime)
}

/// The server's answer to renaming `foo` in [`OPEN`] and [`USES`].
fn everywhere(root: &Path) -> LspWorkspaceEdit {
    LspWorkspaceEdit {
        files: vec![
            LspFileEdits {
                path: root.join("main.rs"),
                edits: vec![edit(at(0, 3, 6), "bar"), edit(at(1, 13, 16), "bar")],
                coordinates: LspCoordinates::Scalar,
            },
            LspFileEdits {
                path: root.join("uses.rs"),
                edits: vec![edit(at(1, 9, 12), "bar")],
                coordinates: LspCoordinates::Utf16,
            },
        ],
    }
}

fn read(root: &Path, name: &str) -> String {
    std::fs::read_to_string(root.join(name)).unwrap()
}

fn said(runtime: &RepositoryRuntime) -> (&str, &str) {
    match runtime.refactor_notice() {
        Some(RefactorNotice::Said {
            heading, detail, ..
        }) => (heading, detail),
        _ => panic!("nothing was said"),
    }
}

#[tokio::test]
async fn a_rename_changes_every_file_and_undo_puts_them_all_back() {
    if isolated_test(
        "repository_widget::refactor::tests::a_rename_changes_every_file_and_undo_puts_them_all_back",
    ) {
        return;
    }
    let (directory, card, mut runtime) = opened(&[("main.rs", OPEN), ("uses.rs", USES)]).await;
    let root = directory.path();

    let task = runtime.apply_workspace_edit(card, everywhere(root), rename(), Vec::new());
    drop(finish(&mut runtime, task).await);
    let renamed = OPEN.replace("foo", "bar");
    assert_eq!(runtime.editor_text(), Some(renamed.clone()));
    assert_eq!(read(root, "uses.rs"), USES.replace("foo", "bar"));
    // Nothing was unsaved here, so this file is written like the rest.
    assert_eq!(read(root, "main.rs"), renamed);
    assert!(!runtime.is_dirty());
    let Some(RefactorNotice::Done { change, .. }) = runtime.refactor_notice() else {
        panic!("the reader is told what changed");
    };
    assert_eq!(
        change.purpose.done(change.files()),
        "Renamed \u{201c}foo\u{201d} to \u{201c}bar\u{201d} in 2 files."
    );
    assert!(
        runtime
            .take_lsp_intents()
            .contains(&LspIntent::FilesChanged(vec![root.join("uses.rs")]))
    );

    let task = runtime.undo_workspace_edit(card, Vec::new());
    drop(finish(&mut runtime, task).await);
    assert_eq!(runtime.editor_text().as_deref(), Some(OPEN));
    assert_eq!(read(root, "main.rs"), OPEN);
    assert_eq!(read(root, "uses.rs"), USES);
    assert_eq!(said(&runtime).0, "Undone in 2 files");
}

#[tokio::test]
async fn an_undo_that_would_drop_later_edits_changes_nothing_and_stays_offered() {
    if isolated_test(
        "repository_widget::refactor::tests::an_undo_that_would_drop_later_edits_changes_nothing_and_stays_offered",
    ) {
        return;
    }
    let (directory, card, mut runtime) = opened(&[("main.rs", OPEN), ("uses.rs", USES)]).await;
    let root = directory.path();
    let task = runtime.apply_workspace_edit(card, everywhere(root), rename(), Vec::new());
    drop(finish(&mut runtime, task).await);

    // An agent writes the other file.
    std::fs::write(root.join("uses.rs"), "theirs\n").unwrap();
    let task = runtime.undo_workspace_edit(card, Vec::new());
    drop(finish(&mut runtime, task).await);
    let renamed = OPEN.replace("foo", "bar");
    assert_eq!(runtime.editor_text(), Some(renamed.clone()));
    assert_eq!(read(root, "main.rs"), renamed);
    assert_eq!(read(root, "uses.rs"), "theirs\n");
    assert!(matches!(
        runtime.refactor_notice(),
        Some(RefactorNotice::Done { problem: Some(problem), .. })
            if problem == "uses.rs has changed since. No other file was changed."
    ));
}

#[tokio::test]
async fn a_change_that_cant_be_made_everywhere_is_made_nowhere() {
    if isolated_test(
        "repository_widget::refactor::tests::a_change_that_cant_be_made_everywhere_is_made_nowhere",
    ) {
        return;
    }
    // Someone changed the file since the server read it, so the place it
    // names holds something else.
    let moved = "// uses\r\nlet x = 1; foo();\r\n";
    let (directory, card, mut runtime) = opened(&[("main.rs", OPEN), ("uses.rs", moved)]).await;
    let root = directory.path();
    let task = runtime.apply_workspace_edit(card, everywhere(root), rename(), Vec::new());
    drop(finish(&mut runtime, task).await);
    assert_eq!(said(&runtime).0, "Couldn't rename \u{201c}foo\u{201d}");
    assert!(said(&runtime).1.contains("older version of uses.rs"));
    assert_eq!(runtime.editor_text().as_deref(), Some(OPEN));
    assert!(!runtime.is_dirty());
    assert_eq!(read(root, "uses.rs"), moved);

    // Another pane holds edits of the file it would write.
    std::fs::write(root.join("uses.rs"), USES).unwrap();
    let task =
        runtime.apply_workspace_edit(card, everywhere(root), rename(), vec![root.join("uses.rs")]);
    drop(finish(&mut runtime, task).await);
    assert!(said(&runtime).1.contains("unsaved edits in another pane"));
    assert_eq!(runtime.editor_text().as_deref(), Some(OPEN));
    assert_eq!(read(root, "uses.rs"), USES);
}

#[test]
fn files_already_written_are_put_back_when_a_later_one_refuses() {
    if isolated_test(
        "repository_widget::refactor::tests::files_already_written_are_put_back_when_a_later_one_refuses",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("a"), "one").unwrap();
    std::fs::write(root.join("b"), "changed since").unwrap();
    let change = |path: &str| FileChange {
        path: path.into(),
        before: "one".into(),
        after: "two".into(),
    };
    assert_eq!(
        write_changes(root, &[change("a"), change("b")], false),
        Err("b has changed since. No other file was changed.".into())
    );
    assert_eq!(read(root, "a"), "one");
    assert_eq!(read(root, "b"), "changed since");
}

#[test]
fn an_edit_of_this_file_alone_is_one_undo_step_and_unsaved() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "main.rs", OPEN);
    let mut answer = everywhere(Path::new("/elsewhere"));
    answer.files.truncate(1);
    drop(runtime.apply_workspace_edit(card, answer, rename(), Vec::new()));
    assert_eq!(runtime.editor_text(), Some(OPEN.replace("foo", "bar")));
    assert!(runtime.is_dirty());
    assert!(runtime.refactor_notice().is_none());
    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(runtime.editor_text().as_deref(), Some(OPEN));
}

#[test]
fn the_rename_field_outlives_the_editor_losing_the_keyboard_and_not_the_caret_moving() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "main.rs", OPEN);
    drop(runtime.start_rename(card, Some(LspPosition::new(0, 5))));
    assert!(runtime.rename_is_unchanged());
    assert_eq!(runtime.take_rename_request(), None);
    // The editor clears its selection as the field takes the keyboard.
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::ClearSelection,
    }));
    runtime.set_rename_input(" bar ".into());
    assert_eq!(
        runtime.take_rename_request(),
        Some((LspPosition::new(0, 5), "foo".into(), "bar".into()))
    );
    assert_eq!(runtime.take_rename_request(), None, "it was asked");
    // A refusal is said in the field, and the reader may try another name.
    runtime.refactor_failed(String::new(), &LspError::Protocol("bar is taken".into()));
    assert!(matches!(
        &runtime.language.refactor,
        Some(RefactorPopup::Naming { problem: Some(problem), .. }) if problem == "bar is taken"
    ));
    assert!(runtime.take_rename_request().is_some());

    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Move(text_editor::Motion::Right),
    }));
    assert!(!runtime.has_editor_results());

    // Between the braces there is no name.
    drop(runtime.start_rename(card, Some(LspPosition::new(0, 10))));
    assert!(!runtime.has_editor_results());
    assert_eq!(said(&runtime).0, "Nothing to rename here");
}

#[test]
fn a_caret_beside_a_problem_asks_about_the_problem() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "main.rs", OPEN);
    let problem = LspDiagnostic::new(
        at(1, 13, 16),
        crate::lsp::LspSeverity::Error,
        "unknown".into(),
        None,
        None,
    );
    runtime.set_editor_diagnostics(vec![problem]);
    for (caret, asked, problems) in [
        (LspPosition::new(1, 0), at(1, 13, 16), 1),
        (LspPosition::new(1, 14), at(1, 14, 14), 1),
        (LspPosition::new(0, 4), at(0, 4, 4), 0),
    ] {
        let (range, about) = runtime.fix_request(Some(caret)).unwrap();
        assert_eq!((range, about.len()), (asked, problems), "{caret:?}");
    }
}
