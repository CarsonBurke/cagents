use super::*;

pub(in crate::app) fn attach_writer(app: &mut Cagents, root: &Path) {
    let (writer, _) = SessionRuntime::open(
        root.join("window.sqlite3"),
        crate::model::BootId::new("window-close-save"),
    )
    .unwrap();
    writable_settings(app, root);
    app.session = Some(writer);
}

pub(in crate::app) async fn close_save_reply(task: Task<Message>) -> Message {
    let mut stream = iced::runtime::task::into_stream(task).expect("window save task");
    while let Some(action) = stream.next().await {
        if let iced::runtime::Action::Output(cosmic::Action::App(
            message @ Message::WindowCloseSaved { .. },
        )) = action
        {
            return message;
        }
    }
    panic!("window save did not answer");
}

pub(in crate::app) fn chat_window() -> (Cagents, window::Id, CardId, tempfile::TempDir) {
    let mut app = context_inspector_test_app(true);
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    let directory = tempfile::tempdir().unwrap();
    attach_writer(&mut app, directory.path());
    let card = app.workspace.focused().unwrap();
    let mut recipe = launch_recipe(directory.path().to_str().unwrap());
    recipe.program = "claude".into();
    app.card_state_mut(card).unwrap().kind = CardKind::Chat(crate::chat::Session {
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe,
            session_id: None,
            draft_model: None,
        },
        native_continuity: crate::chat::NativeContinuity::ReconnectOnly,
        proof: None,
        owned_codex_listener: None,
        terminal: None,
    });
    app.persist();
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    (app, window, card, directory)
}

fn set_composer(app: &mut Cagents, card: CardId, text: &str) {
    app.chat_ui = chat_ui::State::with_drafts(HashMap::from([(card, text.to_owned())]));
}

#[tokio::test]
async fn refused_window_save_keeps_the_draft_and_retry_saves_before_exit() {
    let (mut app, window, card, _directory) = chat_window();
    let (activation, receiver) = async_channel::unbounded();
    app.activation_rx = receiver;
    let CardKind::Chat(chat) = &mut app.card_state_mut(card).unwrap().kind else {
        panic!("chat card");
    };
    let original = std::mem::replace(&mut chat.id, TerminalId::new());
    let draft = "Keep this unsent draft";
    set_composer(&mut app, card, draft);

    let close = app.update(Message::WindowCloseRequested(window));
    let attempt = app.window_exit.window_close_attempt;
    drop(app.update(Message::WindowCloseRequested(window)));
    assert_eq!(app.window_exit.window_close_attempt, attempt);
    assert!(app.window_exit.exit.is_none());
    assert!(!activation.is_closed());

    let refusal = close_save_reply(close).await;
    assert!(
        matches!(&refusal, Message::WindowCloseSaved { result: Err(error), .. }
            if error.contains("changed conversation identity"))
    );
    drop(app.update(refusal));
    assert!(app.window_exit.window_close_save.is_none());
    assert!(app.window_exit.exit.is_none());
    assert_eq!(app.core.main_window_id(), Some(window));
    assert!(!activation.is_closed());
    assert_eq!(app.persistent_workspace().chat_drafts[&card], draft);
    let notice = app
        .notices
        .entries
        .iter()
        .find(|entry| entry.notice.key == Some(NoticeKey::WindowCloseSave))
        .unwrap();
    assert!(
        notice
            .notice
            .details
            .as_ref()
            .unwrap()
            .contains("Close the window again to retry")
    );

    // It asks whether to close all the same, and keeps the window otherwise.
    assert_eq!(app.dialogs.transient_work_close, Some(window));
    assert!(app.modal_view().is_some());
    drop(app.update(Message::CancelTransientWorkClose));
    assert!(app.dialogs.close_save_error.is_none());
    drop(app.update(Message::CloseWithoutSaving));
    assert!(app.window_exit.exit.is_none(), "nothing asks any more");

    let CardKind::Chat(chat) = &mut app.card_state_mut(card).unwrap().kind else {
        panic!("chat card");
    };
    chat.id = original;
    let retry = app.update(Message::WindowCloseRequested(window));
    drop(app.update(Message::WindowCloseSaved {
        attempt,
        result: Ok(()),
    }));
    assert!(
        app.window_exit.exit.is_none(),
        "the old attempt cannot authorize the retry"
    );
    assert_eq!(app.core.main_window_id(), Some(window));
    let reply = close_save_reply(retry).await;
    assert!(matches!(
        &reply,
        Message::WindowCloseSaved { result: Ok(()), .. }
    ));
    let store = app.session.as_ref().unwrap().operation_store();
    let stored = store.load_workspace(app.durable.id, None).unwrap().unwrap();
    assert_eq!(stored.chat_drafts[&card], draft);
    drop(app.update(reply));
    assert_eq!(app.window_exit.exit.unwrap().closing, Some(window));
    assert!(activation.is_closed());
}

#[tokio::test]
async fn window_close_flushes_a_draft_edited_after_the_first_offer() {
    let (mut app, window, card, _directory) = chat_window();
    set_composer(&mut app, card, "First draft");
    let first = close_save_reply(app.update(Message::WindowCloseRequested(window))).await;
    let attempt = app.window_exit.window_close_attempt;
    set_composer(&mut app, card, "Edited while saving");
    let latest = app.update(first);
    assert_eq!(app.window_exit.window_close_attempt, attempt + 1);
    assert!(app.window_exit.exit.is_none());
    drop(app.update(close_save_reply(latest).await));
    assert_eq!(app.window_exit.exit.unwrap().closing, Some(window));
    let store = app.session.as_ref().unwrap().operation_store();
    let stored = store.load_workspace(app.durable.id, None).unwrap().unwrap();
    assert_eq!(stored.chat_drafts[&card], "Edited while saving");
}

#[tokio::test]
async fn final_save_replaces_an_intervening_offer_even_when_the_draft_matches_close() {
    let (mut app, window, card, directory) = chat_window();
    let original = "Save this final draft";
    set_composer(&mut app, card, original);
    let close = close_save_reply(app.update(Message::WindowCloseRequested(window))).await;
    drop(app.update(close));
    assert_eq!(app.window_exit.exit.unwrap().closing, Some(window));

    // Background work can finish while the app waits for teardown. Its
    // snapshot must not become the last save after the composer changes again.
    let intervening = "An intervening draft";
    set_composer(&mut app, card, intervening);
    app.persist();
    let writer = app.session.as_ref().unwrap();
    writer.flush(Duration::from_secs(5)).unwrap();
    let store = writer.operation_store();
    let workspace = app.durable.id;
    let stored = store.load_workspace(workspace, None).unwrap().unwrap();
    assert_eq!(stored.chat_drafts[&card], intervening);
    set_composer(&mut app, card, original);
    drop(app);

    let store = crate::persistence::StateStore::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("window-close-save"),
    )
    .unwrap();
    let stored = store.load_workspace(workspace, None).unwrap().unwrap();
    assert_eq!(stored.chat_drafts[&card], original);
}

#[test]
fn an_empty_window_can_close_when_startup_could_not_open_storage() {
    let mut app = context_inspector_test_app(false);
    app.save_health = Some(SaveHealthState::writer_unavailable(None));
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));

    drop(app.update(Message::WindowCloseRequested(window)));

    assert_eq!(app.window_exit.exit.unwrap().closing, Some(window));
    assert!(app.window_exit.verified_exit_snapshot.is_none());
}

#[test]
fn window_close_keeps_the_window_if_the_writer_is_unavailable() {
    let mut app = context_inspector_test_app(true);
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    drop(app.update(Message::WindowCloseRequested(window)));
    assert!(app.window_exit.exit.is_none());
    assert_eq!(app.core.main_window_id(), Some(window));
    assert!(
        app.notices
            .entries
            .iter()
            .any(|entry| { entry.notice.key == Some(NoticeKey::WindowCloseSave) })
    );

    // Trying again asks again, and the person can always leave.
    drop(app.update(Message::WindowCloseRequested(window)));
    assert!(app.window_exit.exit.is_none());
    assert!(app.dialogs.close_save_error.is_some());

    // What was typed since the save began is asked about by itself.
    app.automation_ui.update(crate::automation_ui::Action::New);
    app.automation_ui
        .update(crate::automation_ui::Action::Field(
            crate::automation_ui::Field::Name,
            "Typed while saving".into(),
        ));
    drop(app.update(Message::CloseWithoutSaving));
    assert!(app.window_exit.exit.is_none());
    assert_eq!(app.dialogs.transient_work_close, Some(window));
    assert!(app.dialogs.close_save_error.is_none());
    assert!(app.automation_ui.discard_draft_before_close());

    drop(app.update(Message::WindowCloseRequested(window)));
    drop(app.update(Message::CloseWithoutSaving));
    assert_eq!(app.window_exit.exit.unwrap().closing, Some(window));
}

#[tokio::test]
async fn a_repeated_window_close_save_failure_clears_on_retry_and_announces_again() {
    use cosmic::iced::advanced::renderer::Headless;
    use cosmic::iced::{Font, Pixels};
    use iced_accessibility::accesskit::{Live, Role};

    let (mut app, window, card, _directory) = chat_window();
    app.settings.show_status_bar = true;
    app.notices.clear();
    let renderer = cosmic::Renderer::new(Font::default(), Pixels(14.0), Some("tiny-skia"))
        .await
        .expect("a headless renderer");
    let status_announcements = |app: &Cagents| -> Vec<(String, Option<Live>)> {
        accessible_nodes(
            &mut app.notice_row(),
            &renderer,
            iced::Size::new(900.0, 20.0),
        )
        .iter()
        .map(iced_accessibility::A11yNode::node)
        .filter(|node| node.role() == Role::Status)
        .filter_map(|node| Some((node.label()?.to_owned(), node.live())))
        .collect()
    };

    let CardKind::Chat(chat) = &mut app.card_state_mut(card).unwrap().kind else {
        panic!("chat card");
    };
    chat.id = TerminalId::new();

    let expected_message = "The window stayed open because its panes and drafts couldn't be saved.";

    // First failure announces in the status bar's assertive live region.
    let first = app.update(Message::WindowCloseRequested(window));
    let first_refusal = close_save_reply(first).await;
    drop(app.update(first_refusal));
    let first_entry = app
        .notices
        .entries
        .iter()
        .find(|entry| entry.notice.key == Some(NoticeKey::WindowCloseSave))
        .expect("first close save failure notice");
    let first_id = first_entry.id;
    assert_eq!(first_entry.repeats, 1);
    assert_eq!(
        status_announcements(&app),
        vec![(expected_message.to_owned(), Some(Live::Assertive))]
    );

    // Cancelling the dialog keeps the standing notice until a retry begins.
    drop(app.update(Message::CancelTransientWorkClose));
    assert_eq!(
        status_announcements(&app),
        vec![(expected_message.to_owned(), Some(Live::Assertive))]
    );

    // Retrying the close resolves the first notice as the retry starts,
    // clearing the status bar's live region before the second answer lands.
    let second = app.update(Message::WindowCloseRequested(window));
    assert!(
        !app.notices
            .entries
            .iter()
            .any(|entry| entry.notice.key == Some(NoticeKey::WindowCloseSave))
    );
    assert_eq!(app.notice_row_says(), None);
    assert!(status_announcements(&app).is_empty());

    // An identical second failure produces a fresh notice and repopulates the
    // live region so a screen reader announces it again.
    let second_refusal = close_save_reply(second).await;
    drop(app.update(second_refusal));
    let second_entry = app
        .notices
        .entries
        .iter()
        .find(|entry| entry.notice.key == Some(NoticeKey::WindowCloseSave))
        .expect("second close save failure notice");
    assert_ne!(second_entry.id, first_id);
    assert_eq!(second_entry.repeats, 1);
    assert_eq!(
        status_announcements(&app),
        vec![(expected_message.to_owned(), Some(Live::Assertive))]
    );
}
