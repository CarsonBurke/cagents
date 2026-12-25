use super::super::test_support::isolated_test;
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

/// Runs `task` and all it leads to, as the save that follows other files.
async fn finish(runtime: &mut RepositoryRuntime, task: Task<RepositoryAction>) {
    use iced::futures::StreamExt;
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
    finish(&mut runtime, task).await;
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
        Some(RefactorNotice::Said(said)) => (&said.heading, &said.detail),
        _ => panic!("nothing was said"),
    }
}

/// What stands beside the way back from the last change.
fn done(runtime: &RepositoryRuntime) -> (String, Option<&str>) {
    match runtime.refactor_notice() {
        Some(RefactorNotice::Done(Done { change, problem })) => {
            (change.purpose.done(change.files()), problem.as_deref())
        }
        _ => panic!("nothing was done"),
    }
}

fn asked_again(runtime: &mut RepositoryRuntime, about: &RefactorPurpose) -> bool {
    runtime.take_lsp_intents().iter().any(
        |intent| matches!(intent, LspIntent::ConfirmRefactor { purpose, .. } if purpose == about),
    )
}

/// Hands over the server's `edit`, whose files are read, and says whether the
/// server is to be asked again.
async fn answer(
    card: CardId,
    runtime: &mut RepositoryRuntime,
    edit: LspWorkspaceEdit,
    purpose: RefactorPurpose,
) -> bool {
    let task = runtime.apply_workspace_edit(card, edit, purpose.clone(), Vec::new());
    finish(runtime, task).await;
    asked_again(runtime, &purpose)
}

/// Makes `edit` as a server does that gives the same answer when asked again.
async fn confirmed(
    card: CardId,
    runtime: &mut RepositoryRuntime,
    edit: LspWorkspaceEdit,
    purpose: RefactorPurpose,
    unsaved: Vec<PathBuf>,
) {
    runtime.wait_for_refactor("Working", "Couldn't");
    assert!(answer(card, runtime, edit.clone(), purpose.clone()).await);
    let task = runtime.apply_workspace_edit(card, edit, purpose, unsaved);
    finish(runtime, task).await;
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

    confirmed(card, &mut runtime, everywhere(root), rename(), Vec::new()).await;
    let renamed = OPEN.replace("foo", "bar");
    assert_eq!(runtime.editor_text(), Some(renamed.clone()));
    assert_eq!(read(root, "uses.rs"), USES.replace("foo", "bar"));
    // Nothing was unsaved here, so this file is written like the rest.
    assert_eq!(read(root, "main.rs"), renamed);
    assert!(!runtime.is_dirty());
    let renamed_files = "Renamed \u{201c}foo\u{201d} to \u{201c}bar\u{201d} in 2 files.";
    assert_eq!(done(&runtime), (renamed_files.to_owned(), None));
    assert!(
        runtime
            .take_lsp_intents()
            .contains(&LspIntent::FilesChanged(vec![root.join("uses.rs")]))
    );

    let task = runtime.undo_workspace_edit(card, Vec::new());
    finish(&mut runtime, task).await;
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
    confirmed(card, &mut runtime, everywhere(root), rename(), Vec::new()).await;

    // An agent writes the other file.
    std::fs::write(root.join("uses.rs"), "theirs\n").unwrap();
    let task = runtime.undo_workspace_edit(card, Vec::new());
    finish(&mut runtime, task).await;
    let renamed = OPEN.replace("foo", "bar");
    assert_eq!(runtime.editor_text(), Some(renamed.clone()));
    assert_eq!(read(root, "main.rs"), renamed);
    assert_eq!(read(root, "uses.rs"), "theirs\n");
    assert_eq!(
        done(&runtime).1,
        Some("uses.rs has changed since. No other file was changed.")
    );
}

#[tokio::test]
async fn undoing_this_file_by_hand_leaves_the_way_to_undo_the_others() {
    if isolated_test(
        "repository_widget::refactor::tests::undoing_this_file_by_hand_leaves_the_way_to_undo_the_others",
    ) {
        return;
    }
    let (directory, card, mut runtime) = opened(&[("main.rs", OPEN), ("uses.rs", USES)]).await;
    let root = directory.path();
    confirmed(card, &mut runtime, everywhere(root), rename(), Vec::new()).await;

    let task = runtime.update(RepositoryAction::Undo { card });
    finish(&mut runtime, task).await;
    assert_eq!(runtime.editor_text().as_deref(), Some(OPEN));
    assert!(done(&runtime).1.unwrap().starts_with("Only this file"));

    // Another change that fails keeps the way back from this one.
    runtime.move_cursor_to(LspPosition::new(0, 10));
    drop(runtime.start_rename(card, None));
    assert_eq!(said(&runtime).0, "Nothing to rename here");
    runtime.move_cursor_to(LspPosition::new(1, 0));
    assert!(done(&runtime).1.is_some());

    let task = runtime.undo_workspace_edit(card, Vec::new());
    finish(&mut runtime, task).await;
    assert_eq!(read(root, "main.rs"), OPEN);
    assert_eq!(read(root, "uses.rs"), USES);
    assert!(!runtime.is_dirty());
}

#[tokio::test]
async fn an_answer_about_an_older_file_is_asked_for_again() {
    if isolated_test(
        "repository_widget::refactor::tests::an_answer_about_an_older_file_is_asked_for_again",
    ) {
        return;
    }
    // An agent put a line above the use, and the server hasn't noticed.
    let moved = format!("// theirs\r\n{USES}");
    let (directory, card, mut runtime) = opened(&[("main.rs", OPEN), ("uses.rs", &moved)]).await;
    let root = directory.path();
    let fix = RefactorPurpose::Fix {
        title: "Import".into(),
    };
    let mut fresh = everywhere(root);
    fresh.files[1].edits[0].range = at(2, 9, 12);

    runtime.wait_for_refactor("Working", "Couldn't");
    assert!(answer(card, &mut runtime, everywhere(root), fix.clone()).await);
    // Told of the file, the server answers with other places: those are held
    // to the same test.
    assert!(answer(card, &mut runtime, fresh.clone(), fix.clone()).await);
    assert_eq!(read(root, "uses.rs"), moved);
    assert_eq!(runtime.editor_text().as_deref(), Some(OPEN));

    // An agent writes between the reading and the second answer.
    let theirs = format!("{moved}// more\r\n");
    std::fs::write(root.join("uses.rs"), &theirs).unwrap();
    assert!(!answer(card, &mut runtime, fresh.clone(), fix.clone()).await);
    assert_eq!(
        said(&runtime).1,
        "uses.rs has changed since. No other file was changed."
    );
    assert_eq!(read(root, "uses.rs"), theirs);
    assert_eq!(read(root, "main.rs"), OPEN);
    assert_eq!(runtime.editor_text().as_deref(), Some(OPEN));

    confirmed(card, &mut runtime, fresh, fix, Vec::new()).await;
    assert_eq!(read(root, "uses.rs"), theirs.replace("foo", "bar"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_file_that_cant_be_saved_stops_the_change_before_any_is_written() {
    use std::os::unix::fs::PermissionsExt;
    if isolated_test(
        "repository_widget::refactor::tests::a_file_that_cant_be_saved_stops_the_change_before_any_is_written",
    ) {
        return;
    }
    let (directory, card, mut runtime) = opened(&[("main.rs", OPEN), ("uses.rs", USES)]).await;
    let root = directory.path();
    let mode = |name: &str, mode| {
        std::fs::set_permissions(root.join(name), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    for name in ["uses.rs", "main.rs"] {
        mode(name, 0o444);
        confirmed(card, &mut runtime, everywhere(root), rename(), Vec::new()).await;
        assert!(
            said(&runtime)
                .1
                .starts_with(&format!("{name} is read-only."))
        );
        mode(name, 0o644);
        assert_eq!(read(root, "uses.rs"), USES);
        assert_eq!(runtime.editor_text().as_deref(), Some(OPEN));
    }

    // An agent wrote the open file, and the editor hasn't heard yet.
    std::fs::write(root.join("main.rs"), "theirs\n").unwrap();
    runtime.wait_for_refactor("Working", "Couldn't");
    assert!(answer(card, &mut runtime, everywhere(root), rename()).await);
    let task = runtime.apply_workspace_edit(card, everywhere(root), rename(), Vec::new());
    assert!(runtime.is_saving() && runtime.blocks_navigation());
    finish(&mut runtime, task).await;
    assert!(said(&runtime).1.starts_with("main.rs has changed since."));
    assert!(!runtime.is_saving());
    assert_eq!(read(root, "main.rs"), "theirs\n");
    assert_eq!(read(root, "uses.rs"), USES);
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
    confirmed(card, &mut runtime, everywhere(root), rename(), Vec::new()).await;
    assert_eq!(said(&runtime).0, "Couldn't rename \u{201c}foo\u{201d}");
    assert!(said(&runtime).1.contains("older version of uses.rs"));
    assert_eq!(runtime.editor_text().as_deref(), Some(OPEN));
    assert!(!runtime.is_dirty());
    assert_eq!(read(root, "uses.rs"), moved);

    // Another pane holds edits of the file it would write.
    std::fs::write(root.join("uses.rs"), USES).unwrap();
    let unsaved = vec![root.join("uses.rs")];
    confirmed(card, &mut runtime, everywhere(root), rename(), unsaved).await;
    assert!(said(&runtime).1.contains("unsaved edits in another pane"));
    assert_eq!(runtime.editor_text().as_deref(), Some(OPEN));
    assert_eq!(read(root, "uses.rs"), USES);
}

#[tokio::test]
async fn an_answer_the_reader_stopped_waiting_for_is_not_taken_up_again() {
    if isolated_test(
        "repository_widget::refactor::tests::an_answer_the_reader_stopped_waiting_for_is_not_taken_up_again",
    ) {
        return;
    }
    let (directory, card, mut runtime) = opened(&[("main.rs", OPEN), ("uses.rs", USES)]).await;
    let root = directory.path();
    let fix = RefactorPurpose::Fix {
        title: "Import".into(),
    };
    runtime.wait_for_refactor("Applying", "Couldn't");
    let reading = runtime.apply_workspace_edit(card, everywhere(root), fix.clone(), Vec::new());
    // Fixes are asked for again before the files were read.
    assert!(runtime.fix_request(None).is_some());
    runtime.wait_for_refactor("Looking for fixes", "Couldn't look");
    finish(&mut runtime, reading).await;
    assert!(!asked_again(&mut runtime, &fix));
    assert!(runtime.has_editor_results(), "the list is still awaited");

    // The open file changing under the wait ends it, and says so.
    let reading = runtime.apply_workspace_edit(card, everywhere(root), fix.clone(), Vec::new());
    drop(runtime.reload_in_place(card, format!("{OPEN}// theirs\n"), blake3::hash(b"")));
    finish(&mut runtime, reading).await;
    assert!(!asked_again(&mut runtime, &fix));
    assert!(!runtime.has_editor_results());
    assert_eq!(
        said(&runtime),
        (
            "Couldn't look",
            "This file changed on disk meanwhile. Try again."
        )
    );
}

#[tokio::test]
async fn while_files_are_written_this_one_cant_be_discarded_and_may_be_undone() {
    if isolated_test(
        "repository_widget::refactor::tests::while_files_are_written_this_one_cant_be_discarded_and_may_be_undone",
    ) {
        return;
    }
    let (directory, card, mut runtime) = opened(&[("main.rs", OPEN), ("uses.rs", USES)]).await;
    let root = directory.path();
    let renamed = USES.replace("foo", "bar");
    runtime.wait_for_refactor("Working", "Couldn't");
    assert!(answer(card, &mut runtime, everywhere(root), rename()).await);
    let writing = runtime.apply_workspace_edit(card, everywhere(root), rename(), Vec::new());
    assert!(runtime.is_dirty() && !runtime.can_abandon_unsaved_changes());
    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(runtime.editor_text().as_deref(), Some(OPEN));
    finish(&mut runtime, writing).await;
    assert_eq!(read(root, "uses.rs"), renamed);
    assert_eq!(read(root, "main.rs"), OPEN);
    assert!(done(&runtime).1.unwrap().starts_with("Only this file"));

    let undo = runtime.undo_workspace_edit(card, Vec::new());
    finish(&mut runtime, undo).await;
    assert_eq!(read(root, "uses.rs"), USES);

    // Undone by hand while the others couldn't be written: nothing is left.
    runtime.wait_for_refactor("Working", "Couldn't");
    assert!(answer(card, &mut runtime, everywhere(root), rename()).await);
    std::fs::write(root.join("uses.rs"), "theirs\n").unwrap();
    let writing = runtime.apply_workspace_edit(card, everywhere(root), rename(), Vec::new());
    drop(runtime.update(RepositoryAction::Undo { card }));
    finish(&mut runtime, writing).await;
    assert_eq!(
        said(&runtime).1,
        "uses.rs has changed since. No other file was changed."
    );
    assert_eq!(runtime.editor_text().as_deref(), Some(OPEN));
}

#[tokio::test]
async fn undoing_while_this_file_is_saved_waits_for_its_save() {
    if isolated_test(
        "repository_widget::refactor::tests::undoing_while_this_file_is_saved_waits_for_its_save",
    ) {
        return;
    }
    let (directory, card, mut runtime) = opened(&[("main.rs", OPEN), ("uses.rs", USES)]).await;
    let root = directory.path();
    let renamed = OPEN.replace("foo", "bar");
    confirmed(card, &mut runtime, everywhere(root), rename(), Vec::new()).await;
    let task = runtime.update(RepositoryAction::Undo { card });
    finish(&mut runtime, task).await;
    let task = runtime.request_save(card, false);
    finish(&mut runtime, task).await;
    drop(runtime.update(RepositoryAction::Redo { card }));
    assert_eq!(runtime.editor_text(), Some(renamed.clone()));
    let saving = runtime.request_save(card, false);
    assert!(runtime.is_saving());

    // Going on would put the other files back and leave this one renamed.
    drop(runtime.undo_workspace_edit(card, Vec::new()));
    assert!(done(&runtime).1.unwrap().contains("still being saved"));
    finish(&mut runtime, saving).await;
    assert_eq!(read(root, "main.rs"), renamed);

    let undo = runtime.undo_workspace_edit(card, Vec::new());
    finish(&mut runtime, undo).await;
    assert_eq!(read(root, "main.rs"), OPEN);
    assert_eq!(read(root, "uses.rs"), USES);
}

#[tokio::test]
async fn a_save_in_another_pane_follows_the_files_being_written() {
    if isolated_test(
        "repository_widget::refactor::tests::a_save_in_another_pane_follows_the_files_being_written",
    ) {
        return;
    }
    let (directory, card, mut runtime) = opened(&[
        ("main.rs", OPEN),
        ("uses.rs", USES),
        ("notes.md", "notes\n"),
    ])
    .await;
    let root = directory.path();
    let window = runtime.save_recovery_window.clone().unwrap();
    let other = CardId::new();
    let mut notes = RepositoryRuntime::new_directory(runtime.descriptor.clone());
    let task = notes.open_file(other, "notes.md".into());
    finish(&mut notes, task).await;
    assert!(notes.configure_save_recovery(window, vec![root.to_owned()]));

    runtime.wait_for_refactor("Working", "Couldn't");
    assert!(answer(card, &mut runtime, everywhere(root), rename()).await);
    let writing = runtime.apply_workspace_edit(card, everywhere(root), rename(), Vec::new());
    drop(notes.update(RepositoryAction::EditorAction {
        card: other,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    }));
    let saving = notes.request_save(other, false);
    assert!(matches!(
        runtime.refactor_notice(),
        Some(RefactorNotice::Writing(doing)) if doing == "Changing 2 files\u{2026}"
    ));
    assert!(notes.is_saving() && notes.save_error().is_none());
    tokio::join!(finish(&mut notes, saving), finish(&mut runtime, writing));
    assert_eq!(read(root, "uses.rs"), USES.replace("foo", "bar"));
    assert_eq!(read(root, "main.rs"), OPEN.replace("foo", "bar"));
    assert_eq!(read(root, "notes.md"), notes.editor_text().unwrap());
    assert!(read(root, "notes.md").contains('!'));
    assert!(!notes.is_dirty() && notes.save_error().is_none());
}

/// Changes each of `paths` beneath `root` from "one" to "two".
fn writer<'a>(root: &Path, paths: impl IntoIterator<Item = &'a str>) -> Writer {
    Writer {
        files: OtherFiles {
            root: Arc::new(crate::editor::open_read_root(root).unwrap()),
            changes: paths
                .into_iter()
                .map(|path| FileChange {
                    path: path.into(),
                    before: "one".into(),
                    after: "two".into(),
                })
                .collect(),
        },
        own: None,
        window: Default::default(),
        scope: root.to_owned(),
        known: vec![root.to_owned()],
    }
}

fn entries(path: &Path) -> usize {
    std::fs::read_dir(path).unwrap().count()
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
    // One whose folder is gone has no room, which isn't the reason here.
    for paths in [["a", "b"].as_slice(), &["gone/c", "a", "b"]] {
        assert_eq!(
            writer(root, paths.iter().copied()).write(false),
            Err("b has changed since. No other file was changed.".into())
        );
        assert_eq!(read(root, "a"), "one");
        assert_eq!(read(root, "b"), "changed since");
    }
}

/// Replacing one name of a file changes it under a save of another name.
#[test]
fn names_of_one_file_are_written_one_by_one() {
    if isolated_test("repository_widget::refactor::tests::names_of_one_file_are_written_one_by_one")
    {
        return;
    }
    let outside = tempfile::tempdir().unwrap();
    let root = &outside.path().join("project");
    std::fs::create_dir(root).unwrap();
    std::fs::write(root.join("a"), "one").unwrap();
    std::fs::hard_link(root.join("a"), root.join("b")).unwrap();
    std::fs::write(root.join("c"), "changed since").unwrap();
    let names = ["a", "b", "c"];
    let writer = writer(root, names);
    let all_hold = |text: &str| {
        for name in names {
            assert_eq!(read(root, name), text, "{name}");
        }
    };
    let linked = || retained_save::hard_linked(&writer.files.root, Path::new("a"));

    // They come after the others, so a refusal among those leaves them be.
    assert_eq!(
        writer.write(false),
        Err("c has changed since. No other file was changed.".into())
    );
    assert!(linked());
    std::fs::write(root.join("c"), "one").unwrap();
    all_hold("one");

    assert_eq!(writer.write(false), Ok(()));
    all_hold("two");
    assert!(!linked());
    assert_eq!(writer.write(true), Ok(()));
    all_hold("one");
    assert!(!crate::operation_recovery::is_pending_shared(
        &writer.window
    ));
    assert_eq!((entries(outside.path()), entries(root)), (1, 3));
}

/// Many files are written several at a time, in shared folders and apart, and
/// still all of them or none, with nothing left beside them.
#[test]
fn many_files_are_written_together_or_not_at_all() {
    if isolated_test(
        "repository_widget::refactor::tests::many_files_are_written_together_or_not_at_all",
    ) {
        return;
    }
    let outside = tempfile::tempdir().unwrap();
    let root = &outside.path().join("project");
    let names: Vec<String> = (0..60).map(|n| format!("d{}/f{n}", n % 4)).collect();
    for name in &names {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "one").unwrap();
    }
    let writer = writer(root, names.iter().map(String::as_str));
    let all_hold = |text: &str| {
        for name in &names {
            assert_eq!(read(root, name), text, "{name}");
        }
    };
    assert_eq!(writer.write(false), Ok(()));
    all_hold("two");
    assert_eq!(writer.write(true), Ok(()));
    all_hold("one");

    std::fs::write(root.join(&names[40]), "changed since").unwrap();
    assert_eq!(
        writer.write(false),
        Err(format!(
            "{} has changed since. No other file was changed.",
            names[40]
        ))
    );
    assert_eq!(read(root, &names[40]), "changed since");
    std::fs::write(root.join(&names[40]), "one").unwrap();
    all_hold("one");

    assert_eq!(entries(outside.path()), 1);
    assert_eq!(entries(root), 4);
    for folder in 0..4 {
        assert_eq!(entries(&root.join(format!("d{folder}"))), 15);
    }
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
    // So may one who sees the server give up.
    runtime.refactor_failed(String::new(), &LspError::Cancelled);
    assert!(matches!(
        &runtime.language.refactor,
        Some(RefactorPopup::Naming {
            asked: false,
            problem: Some(_),
            ..
        })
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
