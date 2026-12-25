//! Closes that wait for autosave to write what was just typed.
use super::*;
use crate::app::overlay_stack::ModalLayer;
use crate::repository_widget::{EditorAction, EditorEdit, test_support::isolated_test};

/// An app whose focused pane is an editor with autosave on, holding "typed"
/// where the file has "A".
fn just_typed() -> (Cagents, CardId, CloseSaveFixture) {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let fixture = CloseSaveFixture::install(&mut app, card);
    repository_runtime_mut(&mut app, card).set_auto_save(true);
    CloseSaveFixture::edit(&mut app, card, "typed\n");
    (app, card, fixture)
}

/// The first message of `task` that `wanted` picks.
fn message_of(
    executor: &tokio::runtime::Runtime,
    task: Task<Message>,
    wanted: fn(&Message) -> bool,
) -> Message {
    let mut stream = iced::runtime::task::into_stream(task).expect("a task with a message");
    executor.block_on(async move {
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action
                && wanted(&message)
            {
                return message;
            }
        }
        panic!("the task ended without the message");
    })
}

fn is_due(message: &Message) -> bool {
    matches!(
        message,
        Message::Repository(RepositoryAction::AutoSaveDue { .. })
    )
}

fn is_finished(message: &Message) -> bool {
    matches!(
        message,
        Message::Repository(RepositoryAction::RetainedSaveFinished { .. })
    )
}

fn type_text(app: &mut Cagents, card: CardId, text: &str) {
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card,
            action: EditorAction::Edit(EditorEdit::Paste(Arc::new(text.to_owned()))),
        })),
    );
}

/// Puts a second pane beside the first, without the focus.
fn add_pane(app: &mut Cagents) -> CardId {
    let state = terminal_card_state();
    let card = state.id;
    Arc::make_mut(&mut app.durable).cards.push(state.clone());
    app.workspace
        .add_card(
            WorkspaceCard::new(card, state.title, CardWidth::Fraction(state.width_fraction))
                .unwrap(),
            1,
            false,
        )
        .unwrap();
    card
}

fn asks(app: &Cagents) -> bool {
    app.top_modal() == Some(ModalLayer::DirtyRepositoryClose)
}

fn is_closing(app: &Cagents, card: CardId) -> bool {
    app.pane_close_owned(card)
        || app
            .card_state(card)
            .is_none_or(|state| !state.existence.is_open())
}

fn says(app: &Cagents, text: &str) -> bool {
    app.notices
        .recent()
        .any(|entry| entry.notice.message.contains(text))
}

#[test]
fn closing_just_after_typing_saves_the_text_and_closes_without_a_question() {
    if isolated_test(
        "app::tests::close_saves::closing_just_after_typing_saves_the_text_and_closes_without_a_question",
    ) {
        return;
    }
    let executor = current_thread_runtime();
    // A settled save reads the pane's diff again on the runtime.
    let _entered = executor.enter();
    let (mut app, card, fixture) = just_typed();

    let close = app.update(Message::CloseCard(card));
    assert!(!app.modal_is_open());
    // Asked for twice, it is still one close.
    drop(app.update(Message::CloseCard(card)));
    let due = message_of(&executor, close, is_due);
    let save = app.update(due);
    CloseSaveFixture::assert_saving(&app, card);
    assert!(!app.modal_is_open());

    // A quick save is over before it could be read about; a slow one is told.
    assert!(!says(&app, "has been saved"));
    let attempt = app.dialogs.close_saves;
    drop(app.update(Message::CloseSaveSlow(attempt)));
    assert!(says(&app, "closes once it has been saved."));

    let finished = message_of(&executor, save, is_finished);
    drop(app.update(finished));
    assert_eq!(std::fs::read_to_string(&fixture.path).unwrap(), "typed\n");
    assert!(!app.modal_is_open());
    assert!(app.dialogs.dirty_repository_close.is_none());
    assert!(is_closing(&app, card));
    assert!(!says(&app, "has been saved"));
}

/// The person may be typing in any pane by the time the save has failed, so
/// they are told rather than asked. Closing it again asks at once.
#[test]
fn a_pane_stays_open_when_the_save_its_close_waits_for_fails() {
    if isolated_test(
        "app::tests::close_saves::a_pane_stays_open_when_the_save_its_close_waits_for_fails",
    ) {
        return;
    }
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    let (mut app, card, fixture) = just_typed();
    let close = app.update(Message::CloseCard(card));
    let due = message_of(&executor, close, is_due);
    let save = app.update(due);
    std::fs::remove_file(&fixture.path).unwrap();
    let finished = message_of(&executor, save, is_finished);
    drop(app.update(finished));

    assert!(!app.modal_is_open());
    assert!(app.dialogs.dirty_repository_close.is_none());
    assert!(says(&app, "stays open because it couldn't be saved."));
    let runtime = repository_runtime(&app, card);
    assert!(runtime.is_dirty() && runtime.save_error().is_some());
    assert_eq!(runtime.editor_text().as_deref(), Some("typed\n"));
    assert!(app.card_state(card).unwrap().existence.is_open());

    drop(app.update(Message::CloseCard(card)));
    assert!(asks(&app));
}

/// The file changed since it was read, so the save is refused rather than
/// written over it.
#[test]
fn a_pane_stays_open_when_its_file_changed_under_the_close() {
    if isolated_test(
        "app::tests::close_saves::a_pane_stays_open_when_its_file_changed_under_the_close",
    ) {
        return;
    }
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    let (mut app, card, fixture) = just_typed();
    std::fs::write(&fixture.path, "someone else\n").unwrap();
    let close = app.update(Message::CloseCard(card));
    let due = message_of(&executor, close, is_due);
    let save = app.update(due);
    let finished = message_of(&executor, save, is_finished);
    drop(app.update(finished));

    assert!(!app.modal_is_open());
    assert!(says(&app, "stays open because it couldn't be saved."));
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert_eq!(
        std::fs::read_to_string(&fixture.path).unwrap(),
        "someone else\n"
    );
    assert_eq!(
        repository_runtime(&app, card).editor_text().as_deref(),
        Some("typed\n")
    );
}

/// A save that never begins ends the wait with a notice. Closing again would
/// only wait in vain once more, so it asks, until there is new text to save.
#[test]
fn a_close_whose_save_never_began_asks_the_next_time() {
    if isolated_test("app::tests::close_saves::a_close_whose_save_never_began_asks_the_next_time") {
        return;
    }
    let (mut app, card, _fixture) = just_typed();
    // The save is asked for and never arrives.
    drop(app.update(Message::CloseCard(card)));
    assert!(app.dialogs.close_saving_first().is_some());
    let attempt = app.dialogs.close_saves;
    drop(app.update(Message::CloseSaveSlow(attempt)));
    assert!(!app.modal_is_open());
    assert!(app.dialogs.dirty_repository_close.is_none());
    assert!(says(&app, "stays open because it has unsaved edits."));
    assert!(app.card_state(card).unwrap().existence.is_open());

    drop(app.update(Message::CloseCard(card)));
    assert!(asks(&app));
    drop(app.update(Message::CancelRepositoryClose));
    assert!(!asks(&app));

    type_text(&mut app, card, "more\n");
    drop(app.update(Message::CloseCard(card)));
    assert!(!asks(&app));
    assert!(app.dialogs.close_saving_first().is_some());
}

/// The save the close waited for has only the text of when it was asked for.
/// The person went on working in the pane, so it stays, and no question opens
/// under their fingers.
#[test]
fn typing_on_after_closing_keeps_the_pane_open_without_a_question() {
    if isolated_test(
        "app::tests::close_saves::typing_on_after_closing_keeps_the_pane_open_without_a_question",
    ) {
        return;
    }
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    let (mut app, card, fixture) = just_typed();
    let close = app.update(Message::CloseCard(card));
    let due = message_of(&executor, close, is_due);
    let save = app.update(due);
    type_text(&mut app, card, "more\n");
    let text = repository_runtime(&app, card).editor_text().unwrap();
    assert!(text.contains("typed") && text.contains("more"), "{text:?}");
    let finished = message_of(&executor, save, is_finished);
    drop(app.update(finished));
    assert!(!app.modal_is_open());
    assert!(app.dialogs.dirty_repository_close.is_none());
    assert!(!is_closing(&app, card));
    assert!(says(&app, "stays open because you went on typing."));
    assert_eq!(
        repository_runtime(&app, card).editor_text().as_deref(),
        Some(text.as_str())
    );

    let later = repository_task(repository_runtime_mut(&mut app, card).auto_save_now(card));
    let due = message_of(&executor, later, is_due);
    let save = app.update(due);
    let finished = message_of(&executor, save, is_finished);
    drop(app.update(finished));
    assert_eq!(std::fs::read_to_string(&fixture.path).unwrap(), text);
    assert!(!is_closing(&app, card));
}

/// The pane tells of the failure, and still nothing opens over the typing.
#[test]
fn typing_on_while_the_save_fails_keeps_the_pane_and_its_text() {
    if isolated_test(
        "app::tests::close_saves::typing_on_while_the_save_fails_keeps_the_pane_and_its_text",
    ) {
        return;
    }
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    let (mut app, card, fixture) = just_typed();
    let close = app.update(Message::CloseCard(card));
    let due = message_of(&executor, close, is_due);
    let save = app.update(due);
    type_text(&mut app, card, "more\n");
    std::fs::remove_file(&fixture.path).unwrap();
    let finished = message_of(&executor, save, is_finished);
    drop(app.update(finished));
    assert!(!app.modal_is_open());
    assert!(!is_closing(&app, card));
    let runtime = repository_runtime(&app, card);
    assert!(runtime.is_dirty() && runtime.save_error().is_some());
    assert!(runtime.editor_text().unwrap().contains("more"));
}

/// A pane with nothing unsaved is reserved at once and removed a moment
/// later. What was typed in between is settled before it goes.
#[test]
fn text_typed_before_a_close_is_committed_is_not_lost() {
    if isolated_test("app::tests::close_saves::text_typed_before_a_close_is_committed_is_not_lost")
    {
        return;
    }
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let _fixture = CloseSaveFixture::install(&mut app, card);
    drop(app.update(Message::CloseCard(card)));
    assert_eq!(
        app.workspace
            .pending_close()
            .map(|pending| pending.unmounting),
        Some(card)
    );
    CloseSaveFixture::edit(&mut app, card, "typed\n");
    drop(app.update(Message::CommitClose(card)));

    // Autosave is off here, so it is asked about.
    assert!(asks(&app));
    assert!(app.workspace.pending_close().is_none());
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert_eq!(
        repository_runtime(&app, card).editor_text().as_deref(),
        Some("typed\n")
    );
}

#[test]
fn typing_back_what_the_file_has_keeps_the_pane_open() {
    if isolated_test("app::tests::close_saves::typing_back_what_the_file_has_keeps_the_pane_open") {
        return;
    }
    let (mut app, card, _fixture) = just_typed();
    drop(app.update(Message::CloseCard(card)));
    assert!(app.dialogs.close_saving_first().is_some());
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card,
            action: EditorAction::SelectAll,
        })),
    );
    type_text(&mut app, card, "A\n");
    assert!(!repository_runtime(&app, card).blocks_navigation());
    assert!(app.dialogs.dirty_repository_close.is_none());
    assert!(!is_closing(&app, card));
}

/// Autosave settles neither of these, so the question comes at once.
#[test]
fn a_rename_in_progress_or_autosave_off_asks_at_once() {
    if isolated_test("app::tests::close_saves::a_rename_in_progress_or_autosave_off_asks_at_once") {
        return;
    }
    let (mut app, card, fixture) = just_typed();
    repository_runtime_mut(&mut app, card).set_auto_save(false);
    drop(app.update(Message::CloseCard(card)));
    assert!(asks(&app));
    drop(app.update(Message::CancelRepositoryClose));
    assert!(!asks(&app));

    let runtime = repository_runtime_mut(&mut app, card);
    runtime.set_auto_save(true);
    runtime.write_files_for_test(fixture.path.parent().unwrap());
    drop(app.update(Message::CloseCard(card)));
    assert!(asks(&app));
}

/// A save already running when the text went on doesn't have all of it.
#[test]
fn a_running_save_without_the_newest_text_asks_at_once() {
    if isolated_test("app::tests::close_saves::a_running_save_without_the_newest_text_asks_at_once")
    {
        return;
    }
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    let (mut app, card, _fixture) = just_typed();
    let owed = repository_task(repository_runtime_mut(&mut app, card).auto_save_now(card));
    let due = message_of(&executor, owed, is_due);
    let save = app.update(due);
    type_text(&mut app, card, "more\n");
    drop(app.update(Message::CloseCard(card)));
    assert!(asks(&app));
    let finished = message_of(&executor, save, is_finished);
    drop(app.update(finished));
    assert!(asks(&app));
}

/// Whether autosave has still to write the text or is writing it, quitting
/// waits for it rather than asking, and the window then saves itself.
#[test]
fn quitting_just_after_typing_saves_the_text_first() {
    if isolated_test("app::tests::close_saves::quitting_just_after_typing_saves_the_text_first") {
        return;
    }
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    for running in [false, true] {
        let (mut app, card, fixture) = just_typed();
        let storage = tempfile::tempdir().unwrap();
        window_close::attach_writer(&mut app, storage.path());
        let window = window::Id::unique();
        app.core.set_main_window_id(Some(window));
        let save = if running {
            let owed = repository_task(repository_runtime_mut(&mut app, card).auto_save_now(card));
            let due = message_of(&executor, owed, is_due);
            let save = app.update(due);
            drop(app.update(Message::WindowCloseRequested(window)));
            save
        } else {
            let close = app.update(Message::WindowCloseRequested(window));
            let due = message_of(&executor, close, is_due);
            app.update(due)
        };
        CloseSaveFixture::assert_saving(&app, card);
        assert!(!app.modal_is_open(), "already running: {running}");
        assert!(app.window_exit.window_close_save.is_none());
        // Pressed again, it goes on as it was, and says what it waits for
        // each time, also once that was put away.
        for _ in 0..2 {
            drop(app.update(Message::WindowCloseRequested(window)));
            assert!(!app.modal_is_open(), "already running: {running}");
            let told = app
                .notices
                .answers()
                .find(|entry| entry.notice.message.contains("The window closes once"))
                .map(|entry| entry.id);
            app.notices
                .put_away(told.expect("the wait is told on each press"));
        }

        let finished = message_of(&executor, save, is_finished);
        drop(app.update(finished));
        assert_eq!(std::fs::read_to_string(&fixture.path).unwrap(), "typed\n");
        assert!(!app.modal_is_open(), "already running: {running}");
        assert!(
            app.window_exit.window_close_save.is_some(),
            "already running: {running}"
        );
    }
}

/// The window goes on while a group's first editor is saved, so one that had
/// nothing unsaved when the group was closed may have by then. The person is
/// typing there, so the group stays and no question opens.
#[test]
fn a_group_stays_for_text_typed_while_another_of_its_panes_was_saved() {
    if isolated_test(
        "app::tests::close_saves::a_group_stays_for_text_typed_while_another_of_its_panes_was_saved",
    ) {
        return;
    }
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    let (mut app, first, _fixture) = just_typed();
    let second = add_pane(&mut app);
    app.chrome_ui.closing_group = vec![first, second];
    let close = app.begin_dirty_close(DirtyCloseIntent::PaneGroup, VecDeque::from([first]));
    let due = message_of(&executor, close, is_due);
    let save = app.update(due);
    insert_dirty_repository(&mut app, second);
    let finished = message_of(&executor, save, is_finished);
    drop(app.update(finished));

    assert!(!app.modal_is_open());
    assert!(app.dialogs.dirty_repository_close.is_none());
    assert!(app.chrome_ui.closing_group.is_empty());
    assert!(says(&app, "stays open because you went on typing."));
    assert!(!is_closing(&app, first) && !is_closing(&app, second));
}

/// Autosave can't write the second editor, which only shows once the first is
/// saved. The window went on meanwhile, so no question opens then either; the
/// next close asks about it at once.
#[test]
fn a_second_unsaved_editor_keeps_the_window_open_without_a_question() {
    if isolated_test(
        "app::tests::close_saves::a_second_unsaved_editor_keeps_the_window_open_without_a_question",
    ) {
        return;
    }
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    let (mut app, first, fixture) = just_typed();
    let second = add_pane(&mut app);
    insert_dirty_repository(&mut app, second);
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    let close = app.begin_dirty_close(
        DirtyCloseIntent::Application(window),
        VecDeque::from([first, second]),
    );
    let due = message_of(&executor, close, is_due);
    let save = app.update(due);
    let finished = message_of(&executor, save, is_finished);
    drop(app.update(finished));

    assert_eq!(std::fs::read_to_string(&fixture.path).unwrap(), "typed\n");
    assert!(!app.modal_is_open());
    assert!(app.dialogs.dirty_repository_close.is_none());
    assert!(app.window_exit.window_close_save.is_none());
    assert!(says(&app, "The window stays open because"));
    assert!(says(&app, "has unsaved edits."));
    assert!(repository_runtime(&app, second).is_dirty());

    drop(app.begin_dirty_close(
        DirtyCloseIntent::Application(window),
        VecDeque::from([second]),
    ));
    assert!(asks(&app));
}
