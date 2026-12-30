use super::*;
use crate::app::chat_ui::first_start_checkpoint_tests::{
    admit_new_channel, connect_registry, retire_failed_first_send,
};
use crate::app::chat_ui::new_chat_scope_tests::add_project;
use crate::app::chat_ui::tests::{
    answer_start, chat_runtime, chat_runtime_attempt, chat_runtime_mut, draft_chat_in,
    open_session_at, settle_first_start_checkpoint,
};
use crate::app::tests::{
    KeyPress, Keyboard as Window, context_inspector_test_app, editing_repository_app,
    live_codex_view_app,
};
use keyboard::key::Named;

const API: &str = "/workspace/acme-api";
const SHOP: &str = "/workspace/web-shop";

fn shortcut() -> keyboard::Event {
    KeyPress::character("a")
        .modified("A")
        .code(keyboard::key::Code::KeyA)
        .modifiers(keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT)
        .event()
}

fn typed(character: char) -> keyboard::Event {
    let mut event = KeyPress::character(&character.to_string()).event();
    if let keyboard::Event::KeyPressed { text, .. } = &mut event {
        *text = Some(character.to_string().into());
    }
    event
}

/// Presses each key in turn, with the window drawn again between them.
fn press(window: &mut Window<'_>, events: impl IntoIterator<Item = keyboard::Event>) {
    for event in events {
        let (messages, answered) = window.deliver_event(event);
        for message in messages {
            window.update(message);
        }
        window.update(answered);
    }
}

/// Presses every key before the window has answered the first of them.
fn press_at_once(window: &mut Window<'_>, events: impl IntoIterator<Item = keyboard::Event>) {
    let (messages, heard) = window.deliver_together(events.into_iter().collect());
    for message in messages.into_iter().chain(heard) {
        window.update(message);
    }
}

fn write(window: &mut Window<'_>, text: &str) {
    press(window, text.chars().map(typed));
}

fn named(key: Named) -> keyboard::Event {
    KeyPress::named(key).event()
}

/// The box's own chat, while it is open.
fn shown(app: &Cagents) -> &Runtime {
    chat_runtime(app, app.quick_chat.shown_card().expect("the box is open"))
}

fn text(app: &Cagents) -> String {
    shown(app).composer.text().trim_end().to_owned()
}

fn composer(app: &Cagents) -> widget::Id {
    card_control_id(shown(app).target.card, "chat-composer")
}

/// The chats of `project`'s channels.
fn chats_in(app: &Cagents, project: ProjectId) -> Vec<CardId> {
    app.durable
        .channels
        .iter()
        .filter(|channel| channel.project_id == project)
        .flat_map(|channel| channel.cards.iter().copied())
        .collect()
}

/// A window in the first of two projects, whose focused pane is a chat.
fn in_a_chat() -> (Cagents, [ProjectId; 2], CardId) {
    in_a_chat_with(Provider::Claude)
}

fn in_a_chat_with(provider: Provider) -> (Cagents, [ProjectId; 2], CardId) {
    let mut app = context_inspector_test_app(false);
    let api = add_project(&mut app, "acme-api", API);
    let shop = add_project(&mut app, "web-shop", SHOP);
    let card = draft_chat_in(&mut app, provider, Path::new(SHOP));
    drop(app.workspace.resize_viewport(1600.0));
    (app, [api, shop], card)
}

/// A window whose focused pane is a terminal.
fn in_a_terminal() -> (Cagents, CardId, tempfile::TempDir) {
    let (mut app, card, directory) = live_codex_view_app();
    drop(app.workspace.resize_viewport(1600.0));
    // A terminal has the keyboard only in a window that does.
    app.refresh_ui.focused = true;
    (app, card, directory)
}

/// Opens the box over whatever has the keyboard, closes it, and sends from
/// it, and says what had the keyboard before and after each.
fn opens_and_returns(mut app: Cagents, pane: CardId) {
    if app.sidebar_model.projects.is_empty() {
        add_project(&mut app, "acme-api", API);
    }
    let origin = app.card_keyboard_focus(pane);
    let order: Vec<_> = app.workspace.order().collect();
    let channel = app.durable.active_channel;
    let mut window = Window::new(&mut app);
    window.focus(&origin);

    press(&mut window, [shortcut()]);
    let composer = composer(window.app);
    assert_eq!(window.focused(), Some(composer.clone()));
    press(&mut window, [named(Named::Escape)]);
    assert!(!window.app.quick_chat.is_shown());
    assert_eq!(window.focused(), Some(origin.clone()));

    press(&mut window, [shortcut()]);
    write(&mut window, "hello");
    assert_eq!(text(window.app), "hello");
    press(&mut window, [named(Named::Enter)]);
    assert!(!window.app.quick_chat.is_shown(), "Enter closes the box");
    assert_eq!(window.focused(), Some(origin));
    assert_eq!(window.app.workspace.focused(), Some(pane));
    assert_eq!(window.app.workspace.order().collect::<Vec<_>>(), order);
    assert_eq!(window.app.durable.active_channel, channel);
}

#[test]
fn the_keyboard_returns_to_the_chat_it_came_from() {
    let (app, _, card) = in_a_chat();
    opens_and_returns(app, card);
}

#[test]
fn the_keyboard_returns_to_the_terminal_it_came_from() {
    let (app, card, _directory) = in_a_terminal();
    opens_and_returns(app, card);
}

/// What `event` asks the chats for in `window`, without it being done.
fn asks_for(window: &mut Window<'_>, event: keyboard::Event) -> Vec<&'static str> {
    let (messages, _) = window.deliver_event(event);
    messages
        .iter()
        .filter_map(|message| match message {
            Message::ChatUi(action) => Some(action.name()),
            _ => None,
        })
        .collect()
}

/// Enter sends from the box and Escape closes it. Pressed twice, neither sends
/// the draft in the chat the keyboard went back to, nor stops its turn.
#[test]
fn a_key_that_closed_the_box_does_nothing_in_the_chat_pressed_again() {
    for key in [Named::Enter, Named::Escape] {
        let (mut app, _, card) = in_a_chat();
        app.settings.chat_enter_sends = true;
        chat_runtime_mut(&mut app, card)
            .replace_draft(text_editor::Content::with_text("Half a message"));
        let pane = card_control_id(card, "chat-composer");
        let mut window = Window::new(&mut app);
        window.focus(&pane);
        press(&mut window, [shortcut()]);
        write(&mut window, "hello");
        press(&mut window, [named(key)]);
        assert!(!window.app.quick_chat.is_shown());
        assert_eq!(window.focused().as_ref(), Some(&pane));

        let again = asks_for(&mut window, named(key));
        assert!(again.contains(&"RequestKeyIgnored"), "{key:?}: {again:?}");
        assert!(!again.contains(&"Submit"), "{key:?}: {again:?}");

        chat_runtime(window.app, card).composer_rests.set(None);
        let later = asks_for(&mut window, named(Named::Enter));
        assert!(later.contains(&"Submit"), "{key:?}: {later:?}");
    }
}

/// The Escape that closed the box, pressed twice or held down, isn't for the
/// program in the terminal behind it. Any other key is, and the next Escape.
#[test]
fn an_escape_that_closed_the_box_reaches_no_terminal_pressed_again() {
    let (mut app, card, _directory) = in_a_terminal();
    add_project(&mut app, "acme-api", API);
    let terminal = app.card_keyboard_focus(card);
    let mut window = Window::new(&mut app);
    window.focus(&terminal);
    press(&mut window, [shortcut(), named(Named::Escape)]);
    assert!(!window.app.quick_chat.is_shown());
    assert_eq!(window.focused(), Some(terminal));
    for repeat in [true, false] {
        let escape = KeyPress::named(Named::Escape).repeat(repeat).event();
        let again = asks_for(&mut window, escape);
        assert!(again.contains(&"RequestKeyIgnored"), "{repeat}: {again:?}");
    }

    for key in [typed('x'), named(Named::Escape)] {
        let taken = asks_for(&mut window, key.clone());
        assert!(!taken.contains(&"RequestKeyIgnored"), "{key:?}: {taken:?}");
    }
}

#[test]
fn the_keyboard_returns_to_the_editor_it_came_from() {
    let (mut app, card) = editing_repository_app();
    drop(app.workspace.resize_viewport(1600.0));
    opens_and_returns(app, card);
}

/// Letters pressed with the shortcut, before the window has drawn the box,
/// are the message's and reach nothing else.
#[test]
fn typing_right_after_the_shortcut_is_kept_in_order() {
    let (mut app, _, card) = in_a_chat();
    let origin = app.card_keyboard_focus(card);
    let mut window = Window::new(&mut app);
    window.focus(&origin);

    press_at_once(
        &mut window,
        [shortcut(), typed('f'), typed('i'), typed('x')],
    );
    assert_eq!(text(window.app), "fix");
    write(&mut window, " it");
    assert_eq!(text(window.app), "fix it");
    assert!(
        chat_runtime(window.app, card)
            .composer
            .text()
            .trim()
            .is_empty()
    );
}

#[test]
fn a_message_typed_and_sent_before_the_box_is_drawn_starts_its_chat() {
    let storage = tempfile::tempdir().unwrap();
    let (mut app, [_, shop], card) = in_a_chat();
    open_session_at(&mut app, storage.path().join("box.sqlite3"), "box-test");
    let origin = app.card_keyboard_focus(card);
    let mut window = Window::new(&mut app);
    window.focus(&origin);
    let before = chats_in(window.app, shop).len();

    press_at_once(
        &mut window,
        [shortcut(), typed('g'), typed('o'), named(Named::Enter)],
    );
    // The clipboard was still being read.
    settle_clipboard(window.app, None);
    assert!(!window.app.quick_chat.is_shown());
    assert_eq!(chats_in(window.app, shop).len(), before + 1);
    assert_eq!(window.focused(), Some(origin));
    assert!(
        chat_runtime(window.app, card)
            .composer
            .text()
            .trim()
            .is_empty()
    );
}

#[test]
fn escape_keeps_the_message_for_the_next_time() {
    let (mut app, [api, _], card) = in_a_chat();
    let origin = app.card_keyboard_focus(card);
    let mut window = Window::new(&mut app);
    window.focus(&origin);
    press(&mut window, [shortcut()]);
    write(&mut window, "Fix the checkout");
    let target = shown(window.app).target;
    window.update(Message::ChatUi(Action::ChooseProject(target, api)));
    assert_eq!(text(window.app), "Fix the checkout");
    // The Escape is a press of its own, not the one that chose, again.
    shown(window.app).composer_rests.set(None);
    press(&mut window, [named(Named::Escape)]);
    assert!(!window.app.quick_chat.is_shown());

    press(&mut window, [shortcut()]);
    assert_eq!(text(window.app), "Fix the checkout");
    let chosen = &shown(window.app).session.launch.recipe.working_directory;
    assert_eq!(chosen, Path::new(API), "and the project chosen for it");

    // The shortcut again, while the box is open, loses nothing either.
    press(&mut window, [shortcut()]);
    assert_eq!(text(window.app), "Fix the checkout");
    let composer = composer(window.app);
    assert_eq!(window.focused(), Some(composer));

    // Nor does closing the window.
    let mut unsent = window.app.unsent_text();
    assert!(!unsent.is_empty());
    let (mut next, ..) = in_a_chat();
    next.restore_quick_chat(&mut unsent);
    drop(next.open_quick_chat());
    assert_eq!(text(&next), "Fix the checkout");
}

/// A clicked desktop notification opens its chat, whatever small thing is open
/// over the window, and takes nothing the person wrote.
#[test]
fn a_clicked_notification_opens_its_chat_in_the_boxs_place() {
    use crate::app::chrome_ui;
    let clicked = |app: &Cagents, card| {
        let session = crate::app::notification_ui::card_session(app.card_state(card).unwrap());
        Message::NotificationUi(crate::app::notification_ui::Action::Activated(
            crate::notifications::Target::Session(session.unwrap()),
        ))
    };
    let (mut app, _, other) = in_a_chat();
    let card = draft_chat_in(&mut app, Provider::Claude, Path::new(API));
    drop(app.workspace.resize_viewport(1600.0));
    let origin = app.card_keyboard_focus(card);
    let mut window = Window::new(&mut app);
    window.focus(&origin);
    press(&mut window, [shortcut()]);
    write(&mut window, "Fix the checkout");
    let click = clicked(window.app, other);
    window.update(click);
    assert!(!window.app.quick_chat.is_shown());
    assert_eq!(window.app.workspace.focused(), Some(other));
    assert_ne!(window.focused(), Some(origin), "the keyboard went along");

    // Its own chat is in front already, so only the box closes.
    let origin = window.app.card_keyboard_focus(other);
    window.focus(&origin);
    press(&mut window, [shortcut()]);
    assert_eq!(text(window.app), "Fix the checkout");
    let click = clicked(window.app, other);
    window.update(click);
    assert!(!window.app.quick_chat.is_shown());
    assert_eq!(window.focused(), Some(origin));

    // A menu makes way as well.
    drop(window.app.update_chrome(chrome_ui::Action::ToggleNewTab));
    assert!(window.app.chrome_ui.is_open());
    let click = clicked(window.app, card);
    window.update(click);
    assert!(!window.app.chrome_ui.is_open());
    assert_eq!(window.app.workspace.focused(), Some(card));

    // A rename is something being written: the chat waits, and the click is
    // answered.
    drop(window.app.update_chrome(chrome_ui::Action::Rename(card)));
    assert!(window.app.chrome_ui.is_renaming());
    let click = clicked(window.app, other);
    window.update(click);
    assert!(window.app.chrome_ui.is_renaming());
    assert_eq!(window.app.workspace.focused(), Some(card));
    assert_eq!(
        window.app.notices.recent().next().unwrap().notice.message,
        "Finish what is open in this window, and what you clicked opens."
    );
}

#[test]
fn enter_twice_starts_one_chat() {
    let storage = tempfile::tempdir().unwrap();
    let (mut app, [_, shop], card) = in_a_chat();
    open_session_at(&mut app, storage.path().join("box.sqlite3"), "box-test");
    let origin = app.card_keyboard_focus(card);
    let mut window = Window::new(&mut app);
    window.focus(&origin);
    let before = chats_in(window.app, shop).len();
    press(&mut window, [shortcut()]);
    settle_clipboard(window.app, None);
    write(&mut window, "Fix the checkout");
    press_at_once(&mut window, [named(Named::Enter), named(Named::Enter)]);
    assert_eq!(chats_in(window.app, shop).len(), before + 1);

    // It works again at once, for another chat.
    press(&mut window, [shortcut()]);
    settle_clipboard(window.app, None);
    assert_eq!(text(window.app), "");
    write(&mut window, "Another");
    press(&mut window, [named(Named::Enter)]);
    assert_eq!(chats_in(window.app, shop).len(), before + 2);
}

#[test]
fn the_box_opens_in_the_project_the_person_is_in() {
    let folder = |app: &mut Cagents| {
        drop(app.open_quick_chat());
        let folder = shown(app).session.launch.recipe.working_directory.clone();
        drop(app.close_quick_chat());
        folder
    };
    let (mut app, ..) = in_a_chat();
    assert_eq!(folder(&mut app), Path::new(SHOP));
    // An empty message has no project of its own to keep.
    let _ = draft_chat_in(&mut app, Provider::Claude, Path::new(API));
    assert_eq!(folder(&mut app), Path::new(API));

    // In a pane of no project, the last one a chat was open in.
    let (mut app, _, _directory) = in_a_terminal();
    let _ = add_project(&mut app, "acme-api", API);
    let _ = add_project(&mut app, "web-shop", SHOP);
    let terminal = app.workspace.focused().unwrap();
    let _ = draft_chat_in(&mut app, Provider::Claude, Path::new(SHOP));
    drop(app.workspace.focus(terminal));
    assert_eq!(folder(&mut app), Path::new(SHOP));
}

fn picture(content: &str) -> Ready {
    Ready::new(Picture {
        bytes: chat::attachment_assets::fixture_bytes(content),
        mime: "image/png".into(),
    })
    .expect("a picture")
}

/// Answers the read the box is waiting for.
fn settle_clipboard(app: &mut Cagents, picture: Option<Ready>) {
    if let Some(read) = app.quick_chat.reading.as_ref().map(|reading| reading.id) {
        drop(app.update(Message::QuickChat(BoxAction::Clipboard(read, picture))));
    }
}

#[test]
fn a_clipboard_picture_is_put_in_once() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|_| {
        let (mut app, ..) = in_a_chat();
        let pictures = |app: &Cagents| shown(app).attachment_inserts.count();
        drop(app.open_quick_chat());
        settle_clipboard(&mut app, Some(picture("first")));
        assert_eq!(pictures(&app), 1);
        drop(app.close_quick_chat());

        drop(app.open_quick_chat());
        settle_clipboard(&mut app, Some(picture("first")));
        assert_eq!(pictures(&app), 1, "it is there already");
        settle_clipboard(&mut app, Some(picture("first")));
        assert_eq!(pictures(&app), 1);
        drop(app.close_quick_chat());

        // A new window remembers the last one put in.
        let mut unsent = app.unsent_text();
        unsent.chat = None;
        let (mut next, ..) = in_a_chat();
        next.restore_quick_chat(&mut unsent);
        drop(next.open_quick_chat());
        settle_clipboard(&mut next, Some(picture("first")));
        assert_eq!(pictures(&next), 0);
        drop(next.close_quick_chat());
        drop(next.open_quick_chat());
        settle_clipboard(&mut next, Some(picture("second")));
        assert_eq!(pictures(&next), 1);
    });
}

/// A message sent while an earlier one still waits for the clipboard leaves
/// that one its picture, and its start.
#[test]
fn a_second_message_leaves_the_first_its_wait_for_the_clipboard() {
    let _admission = attachment_draft::test_admission();
    let storage = tempfile::tempdir().unwrap();
    chat::attachment_assets::with_test_image(|_| {
        let (mut app, [_, shop], _) = in_a_chat();
        open_session_at(&mut app, storage.path().join("box.sqlite3"), "box-test");
        let before = chats_in(&app, shop).len();
        let [first, second] = ["Fix the checkout", "Another"].map(|words| {
            drop(app.open_quick_chat());
            let target = shown(&app).target;
            chat_runtime_mut(&mut app, target.card)
                .replace_draft(text_editor::Content::with_text(words));
            drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
            assert!(!app.quick_chat.is_shown());
            target
        });
        assert_eq!(chats_in(&app, shop).len(), before + 2);
        let waiting = app.quick_chat.reading.as_ref().unwrap();
        let waiting = waiting.send.as_ref().unwrap().submission_target();
        assert_eq!(waiting, Some(first), "the second went at once");

        settle_clipboard(&mut app, Some(picture("first")));
        assert!(app.quick_chat.reading.is_none());
        let pictures = |card| chat_runtime(&app, card).attachment_inserts.count();
        assert_eq!((pictures(first.card), pictures(second.card)), (1, 0));
    });
}

fn staged_picture() -> Attachment {
    numbered_picture(1)
}

fn numbered_picture(number: u64) -> Attachment {
    Attachment {
        path: format!("/pictures/checkout-{number}.png").into(),
        reference: Some(chat::ImageReference {
            id: uuid::Uuid::from_u128(number.into()),
            number,
            device: uuid::Uuid::from_u128(1000),
            name: "checkout.png".into(),
            sha256: "a".repeat(64),
            extension: "png".into(),
        }),
    }
}

/// Attaches `pictures` to the draft in `card`, as a paste does once they are
/// saved.
fn attach(app: &mut Cagents, card: CardId, pictures: Vec<Attachment>) {
    let runtime = chat_runtime_mut(app, card);
    let job = runtime.begin_attachment_insert();
    assert!(runtime.finish_attachment_insert(&job, "", pictures));
}

/// Whether the keyboard reaches `control` in what the window shows.
fn reaches(app: &Cagents, control: &widget::Id) -> bool {
    crate::app::tests::focused(app, iced::widget::operation::focus(control.clone())).as_ref()
        == Some(control)
}

#[test]
fn pictures_stand_above_the_message_in_the_box_and_in_it_in_a_pane() {
    let storage = tempfile::tempdir().unwrap();
    let (mut app, _, card) = in_a_chat();
    open_session_at(&mut app, storage.path().join("box.sqlite3"), "box-test");
    chat_runtime_mut(&mut app, card).replace_draft(text_editor::Content::with_text("In the pane"));
    attach(&mut app, card, vec![numbered_picture(1)]);
    let pane = chat_runtime(&app, card);
    assert!(pane.composer.text().contains("[Image 1]"));
    assert_eq!(pane.inline_chips(pane.target, false).len(), 1);
    assert!(!reaches(&app, &view::attachment_tile_id(card, 0)));
    assert!(reaches(&app, &view::inline_chip_id(card, 1, 0)));

    drop(app.open_quick_chat());
    settle_clipboard(&mut app, None);
    let target = shown(&app).target;
    chat_runtime_mut(&mut app, target.card)
        .replace_draft(text_editor::Content::with_text("In the box"));
    attach(
        &mut app,
        target.card,
        vec![numbered_picture(1), numbered_picture(2)],
    );
    assert_eq!(text(&app), "In the box", "the message names none of them");
    assert!(shown(&app).inline_chips(target, false).is_empty());
    let pictures = [0, 1].map(|index| view::attachment_tile_id(target.card, index));
    assert!(pictures.iter().all(|picture| reaches(&app, picture)));

    // Its × takes one off, and only the other is sent.
    drop(app.update(Message::ChatUi(Action::RemoveAttachment(
        target,
        0,
        Removal::Pointer,
    ))));
    assert_eq!(shown(&app).attachments, [numbered_picture(2)]);
    assert!(!reaches(&app, &pictures[1]));
    let sent = app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send)));
    assert!(!app.quick_chat.is_shown());
    settle_first_start_checkpoint(&mut app, target.card, sent);
    let queued = chat_runtime(&app, target.card).queued.as_ref();
    let prompt = &queued.expect("the message waits for its start").prompt;
    assert_eq!(prompt.attachments, [numbered_picture(2)]);
    // An agent is sent only the images its message names.
    assert_eq!(prompt.text().trim_end(), "[Image 2]\nIn the box");
}

/// The key that closed a dialog over the box, pressed twice, sends nothing
/// from it.
#[test]
fn a_key_that_closes_a_dialog_over_the_box_twice_sends_no_draft() {
    let storage = tempfile::tempdir().unwrap();
    let (mut app, _, card) = in_a_chat();
    open_session_at(&mut app, storage.path().join("box.sqlite3"), "box-test");
    let origin = app.card_keyboard_focus(card);
    let mut window = Window::new(&mut app);
    window.focus(&origin);
    press(&mut window, [shortcut()]);
    settle_clipboard(window.app, None);
    write(&mut window, "Half a message");
    let back = window.app.focus_after_dialog();
    window.run(back);
    assert_eq!(window.focused(), Some(composer(window.app)));
    press(&mut window, [named(Named::Enter)]);
    assert_eq!(text(window.app), "Half a message");

    shown(window.app).composer_rests.set(None);
    press(&mut window, [named(Named::Enter)]);
    assert!(!window.app.quick_chat.is_shown(), "it is sent");
}

#[test]
fn a_picture_opened_in_the_box_closes_with_it() {
    let (mut app, ..) = in_a_chat();
    drop(app.open_quick_chat());
    settle_clipboard(&mut app, None);
    let target = shown(&app).target;
    attach(&mut app, target.card, vec![staged_picture()]);
    let runtime = chat_runtime_mut(&mut app, target.card);
    let gallery = images::Gallery::attachment(
        None,
        staged_picture(),
        iced::widget::image::Handle::from_rgba(1, 1, vec![255; 4]),
    );
    runtime.show_image(gallery, None);
    // Another is still being read when the box closes.
    runtime.opening_attachment = Some(OpeningAttachment {
        request: uuid::Uuid::from_u128(7),
        attachment: staged_picture(),
        opener: None,
    });

    drop(app.close_quick_chat());
    drop(app.open_quick_chat());
    let runtime = shown(&app);
    assert!(runtime.image_viewer.is_none());
    assert!(runtime.opening_attachment.is_none());
    assert_eq!(runtime.attachments, [staged_picture()]);
}

#[test]
fn a_command_sent_from_the_box_stays_first() {
    let storage = tempfile::tempdir().unwrap();
    let (mut app, ..) = in_a_chat();
    open_session_at(&mut app, storage.path().join("box.sqlite3"), "box-test");
    drop(app.open_quick_chat());
    settle_clipboard(&mut app, None);
    let target = shown(&app).target;
    chat_runtime_mut(&mut app, target.card)
        .replace_draft(text_editor::Content::with_text("/review the checkout"));
    attach(
        &mut app,
        target.card,
        vec![numbered_picture(1), numbered_picture(2)],
    );
    let sent = app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send)));
    settle_first_start_checkpoint(&mut app, target.card, sent);
    let queued = chat_runtime(&app, target.card).queued.as_ref();
    assert_eq!(
        queued
            .expect("the message waits for its start")
            .prompt
            .text()
            .trim_end(),
        "/review the checkout [Image 1] [Image 2]"
    );
}

#[test]
fn a_picture_still_loading_when_its_message_is_sent_is_named_in_it() {
    let storage = tempfile::tempdir().unwrap();
    for (words, sent) in [
        ("In the box", "[Image 1] [Image 2]\nIn the box"),
        (
            "/review the checkout",
            "/review the checkout [Image 1] [Image 2]",
        ),
    ] {
        let (mut app, ..) = in_a_chat();
        open_session_at(&mut app, storage.path().join("box.sqlite3"), "box-test");
        drop(app.open_quick_chat());
        settle_clipboard(&mut app, None);
        let target = shown(&app).target;
        let runtime = chat_runtime_mut(&mut app, target.card);
        runtime.replace_draft(text_editor::Content::with_text(words));
        attach(&mut app, target.card, vec![numbered_picture(1)]);
        let loading = chat_runtime_mut(&mut app, target.card).begin_attachment_insert();
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
        assert!(!app.quick_chat.is_shown());
        assert!(chat_runtime(&app, target.card).queued.is_none());
        let started = app.update(Message::ChatUi(Action::AttachmentsPrepared(
            loading,
            Ok(vec![numbered_picture(2)]),
        )));
        settle_first_start_checkpoint(&mut app, target.card, started);
        let queued = chat_runtime(&app, target.card).queued.as_ref();
        let prompt = &queued.expect("the message waits for its start").prompt;
        assert_eq!(prompt.text().trim_end(), sent);
        assert_eq!(prompt.attachments.len(), 2);
    }
}

#[test]
fn references_leave_the_message_as_it_was_written() {
    let images = [numbered_picture(1), numbered_picture(2)];
    for (named, written) in [
        ("[Image 1] [Image 2]\nIn the box", "In the box"),
        ("/review it [Image 1] [Image 2]", "/review it"),
        ("[Image 1] [Image 2]", ""),
        ("Beside [Image 1] and [Image 3]", "Beside and [Image 3]"),
    ] {
        assert_eq!(
            attachment_inserts::without_references(named, &images),
            written
        );
    }
}

/// Where the pictures scroll, how far they have, and each control's place
/// before that.
#[derive(Default)]
struct Pictures {
    scroll: Option<(iced::Rectangle, iced::Rectangle, iced::Vector)>,
    controls: HashMap<String, iced::Rectangle>,
}

struct FindPictures(widget::Id, Arc<std::sync::Mutex<Pictures>>);

impl iced::advanced::widget::Operation for FindPictures {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
        visit(self);
    }

    fn scrollable(
        &mut self,
        id: Option<&widget::Id>,
        bounds: iced::Rectangle,
        content: iced::Rectangle,
        translation: iced::Vector,
        _: &mut dyn iced::advanced::widget::operation::Scrollable,
    ) {
        if id == Some(&self.0) {
            self.1.lock().unwrap().scroll = Some((bounds, content, translation));
        }
    }

    fn focusable(
        &mut self,
        id: Option<&widget::Id>,
        bounds: iced::Rectangle,
        _: &mut dyn iced::advanced::widget::operation::Focusable,
    ) {
        if let Some(id) = id {
            self.1
                .lock()
                .unwrap()
                .controls
                .insert(id.to_string(), bounds);
        }
    }
}

/// Whether the whole of the box's `index`th picture is in view.
fn picture_in_view(window: &mut Window<'_>, index: usize) -> bool {
    let card = shown(window.app).target.card;
    let found: Arc<std::sync::Mutex<Pictures>> = Arc::default();
    window.run(
        iced::advanced::widget::operate::<()>(FindPictures(view::pictures_id(card), found.clone()))
            .discard(),
    );
    let found = found.lock().unwrap();
    let (bounds, content, translation) = found.scroll.expect("the pictures are drawn");
    assert!(content.height > bounds.height, "more than fit");
    let picture = found.controls[&view::attachment_tile_id(card, index).to_string()] - translation;
    picture.y >= bounds.y && picture.y + picture.height <= bounds.y + bounds.height
}

#[test]
fn the_newest_picture_comes_into_view() {
    const PICTURES: usize = 60;
    let (mut app, ..) = in_a_chat();
    let mut window = Window::new(&mut app);
    press(&mut window, [shortcut()]);
    let card = shown(window.app).target.card;
    attach(
        window.app,
        card,
        (1..=PICTURES as u64).map(numbered_picture).collect(),
    );
    assert!(picture_in_view(&mut window, PICTURES - 1));
    assert!(!picture_in_view(&mut window, 0));

    // Also when the person had scrolled back to the first.
    window.run(
        iced::widget::scrollable::scroll_to(
            view::pictures_id(card),
            iced::widget::scrollable::AbsoluteOffset {
                x: None,
                y: Some(10_000.0),
            },
        )
        .map(cosmic::Action::App),
    );
    assert!(picture_in_view(&mut window, 0));
    let loading = chat_runtime_mut(window.app, card).begin_attachment_insert();
    window.update(Message::ChatUi(Action::AttachmentsPrepared(
        loading,
        Ok(vec![numbered_picture(PICTURES as u64 + 1)]),
    )));
    assert!(picture_in_view(&mut window, PICTURES));
}

#[test]
fn delete_takes_a_focused_picture_out_of_the_box() {
    let (mut app, _, card) = in_a_chat();
    let origin = app.card_keyboard_focus(card);
    let mut window = Window::new(&mut app);
    window.focus(&origin);
    press(&mut window, [shortcut()]);
    let card = shown(window.app).target.card;
    attach(
        window.app,
        card,
        vec![numbered_picture(1), numbered_picture(2)],
    );
    let first = view::attachment_tile_id(card, 0);
    window.focus(&first);
    press(&mut window, [named(Named::Delete)]);
    assert_eq!(shown(window.app).attachments, [numbered_picture(2)]);
    assert_eq!(window.focused(), Some(first), "on to the next picture");
}

/// Sends "Fix the checkout" and a picture from the box and returns its card,
/// off screen.
fn send(app: &mut Cagents) -> (CardId, Task<Message>) {
    drop(app.open_quick_chat());
    settle_clipboard(app, None);
    let target = shown(app).target;
    let runtime = chat_runtime_mut(app, target.card);
    runtime.replace_draft(text_editor::Content::with_text("Fix the checkout"));
    runtime.attachments.push(staged_picture());
    let started = app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send)));
    assert!(!app.quick_chat.is_shown());
    assert!(app.card_index(target.card).is_some());
    (target.card, started)
}

/// The sidebar marks the refused chat failed, and the box has the message
/// again, with why.
fn comes_back(app: &mut Cagents, card: CardId, reason: &str) {
    let refused = app.refused_start_reason(card).unwrap_or_default();
    assert!(refused.contains(reason), "{refused}");
    assert!(
        app.window_facts().contains_key(&card),
        "its row says the chat could not start"
    );
    assert_eq!(app.sidebar_state.failed_cards().collect::<Vec<_>>(), [card]);
    drop(app.update(Message::QuickChat(BoxAction::Pressed)));
    assert_eq!(text(app), "Fix the checkout");
    assert_eq!(shown(app).attachments, [staged_picture()]);
    let note = shown(app).composer_note().unwrap_or_default();
    assert!(note.contains(reason), "{note}");
    assert!(
        app.card_state(card)
            .is_none_or(|closed| !closed.existence.is_open()),
        "and not in two places"
    );
    assert!(app.window_facts().is_empty());
}

#[test]
fn a_chat_refused_for_want_of_an_account_comes_back_to_the_box() {
    let storage = tempfile::tempdir().unwrap();
    let (mut app, ..) = in_a_chat_with(Provider::Codex);
    let _ = app.account_ui.add_managed_fixture(Provider::Codex, 105);
    open_session_at(&mut app, storage.path().join("box.sqlite3"), "box-test");
    drop(app.open_quick_chat());
    let target = shown(&app).target;
    drop(app.update(Message::ChatUi(Action::PermissionMode(
        target,
        "readOnly".into(),
        true,
    ))));
    assert!(shown(&app).draft_mode_chosen);
    let (card, _) = send(&mut app);
    let target = chat_runtime(&app, card).target;
    let receipt = app.chat_ui.capacity_routes[&target].receipt.clone();
    drop(app.update(Message::ChatUi(Action::CapacityRouted(
        target,
        receipt,
        CapacityRouteOutcome::Refused {
            refusal: SendRefusal::AccountUnavailable,
            note: "No account has usage left.".into(),
        },
    ))));
    comes_back(&mut app, card, "No account has usage left.");
    assert!(
        shown(&app).draft_mode_chosen,
        "with the permissions picked for it"
    );
}

#[test]
fn a_chat_whose_start_failed_comes_back_to_the_box() {
    let storage = tempfile::tempdir().unwrap();
    let (mut app, ..) = in_a_chat();
    open_session_at(&mut app, storage.path().join("box.sqlite3"), "box-test");
    let requests = connect_registry(&mut app);
    let (card, started) = send(&mut app);
    let channel = app
        .durable
        .channels
        .iter()
        .find(|channel| channel.cards.contains(&card))
        .expect("it has a channel")
        .id;
    admit_new_channel(&mut app, &requests, channel, card);
    settle_first_start_checkpoint(&mut app, card, started);
    let attempt = chat_runtime_attempt(&app, card);
    answer_start(
        &mut app,
        attempt,
        Err(chat::StartFailure::retry("The agent is not installed.")),
    );
    retire_failed_first_send(&mut app, card);
    comes_back(&mut app, card, "The agent is not installed.");
    // Sent again, it names its picture once more, and only once.
    let target = shown(&app).target;
    drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
    let runtime = chat_runtime(&app, target.card);
    let sent = match &runtime.queued {
        Some(queued) => queued.prompt.text().to_owned(),
        None => runtime.composer.text(),
    };
    assert_eq!(sent.trim_end(), "[Image 1]\nFix the checkout");
}

/// Every enabled keyboard focus stop in `element`, in traversal order:
/// its total count (matching `focus_next` / `focus_previous`) and the IDs of
/// its named stops.
fn focus_stops(element: Element<'_, Message>) -> (usize, Vec<widget::Id>) {
    use iced::advanced::widget::{Operation, operation};
    use iced::runtime::user_interface::{Cache, UserInterface};

    #[derive(Default)]
    struct Stops {
        total: usize,
        ids: Vec<widget::Id>,
    }
    impl Operation for Stops {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focus_stop() || state.is_focused() {
                self.total += 1;
                if let Some(id) = id {
                    self.ids.push(id.clone());
                }
            }
        }
    }

    let mut renderer = crate::app::tests::headless_renderer();
    let mut ui = UserInterface::build(
        element,
        iced::Size::new(1600.0, 1200.0),
        Cache::default(),
        &mut renderer,
    );
    let mut stops = Stops::default();
    ui.operate(&renderer, &mut stops);
    (stops.total, stops.ids)
}

/// Every currently focused widget in `window` (including overlays), so tests
/// catch dual focus as well as where focus landed.
fn all_focused(window: &mut Window<'_>) -> Vec<Option<widget::Id>> {
    use iced::advanced::widget::{Operation, operation};

    struct Focused(Arc<std::sync::Mutex<Vec<Option<widget::Id>>>>);
    impl Operation for Focused {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused() {
                self.0.lock().unwrap().push(id.cloned());
            }
        }
    }

    let found: Arc<std::sync::Mutex<Vec<Option<widget::Id>>>> = Arc::default();
    window.run(iced::advanced::widget::operate::<()>(Focused(found.clone())).discard());
    found.lock().unwrap().clone()
}

fn tab(shift: bool) -> keyboard::Event {
    KeyPress::named(Named::Tab)
        .code(keyboard::key::Code::Tab)
        .shift(shift)
        .event()
}

/// Simulates a real Tab / Shift+Tab press through the full window, including
/// libcosmic's `keyboard_nav` subscription (`focus_next` / `focus_previous` +
/// `on_focus_step`) when the event is uncaptured and `core.keyboard_nav()` is
/// enabled, followed by `Message::KeyEvent`.
fn press_tab(window: &mut Window<'_>, shift: bool) -> (Vec<Message>, bool) {
    let (messages, heard) = window.deliver_event(tab(shift));
    let captured = matches!(heard, Message::KeyEvent { captured: true, .. });
    for message in &messages {
        window.update(message.clone());
    }
    if !captured && window.app.core.keyboard_nav() {
        let step: Task<Message> = if shift {
            iced::widget::operation::focus_previous::<Message>()
        } else {
            iced::widget::operation::focus_next::<Message>()
        }
        .map(cosmic::Action::App);
        let reveal = cosmic::Application::on_focus_step(window.app);
        window.run(step.chain(reveal));
    }
    window.update(heard);
    (messages, captured)
}

/// Tab past the box's last control wraps to its first, and Shift+Tab before
/// its first wraps to its last, without reaching the background chat or
/// sidebar Settings. Composer Tab completion still claims Tab first, and
/// closing still returns focus to the control behind the box.
#[test]
fn tab_wraps_inside_the_box_and_never_reaches_the_window_behind_it() {
    let (mut app, _, background_card) = in_a_chat();
    app.core.set_keyboard_nav(true);
    let background_composer = app.card_keyboard_focus(background_card);
    let settings = widget::Id::new("sidebar.settings");
    let (_, before_stops) = focus_stops(cosmic::Application::view(&app));
    assert!(
        before_stops.contains(&settings) && before_stops.contains(&background_composer),
        "Settings and the background chat are in the window before the box opens"
    );

    let mut window = Window::new(&mut app);
    window.focus(&background_composer);
    press(&mut window, [shortcut()]);
    assert!(window.app.quick_chat.holds_keyboard());
    assert_eq!(all_focused(&mut window), [Some(composer(window.app))]);

    let (box_total, box_stops) =
        focus_stops(window.app.quick_chat_surface().expect("the box is open"));
    let (window_total, window_stops) = focus_stops(cosmic::Application::view(window.app));
    assert_eq!(
        (window_total, &window_stops),
        (box_total, &box_stops),
        "window traversal exposes only the box's controls while it holds the keyboard"
    );
    assert!(!window_stops.contains(&settings));
    assert!(!window_stops.contains(&background_composer));
    let (first, last) = match box_stops.as_slice() {
        [first, .., last] => (first.clone(), last.clone()),
        ids => panic!("the box has at least two focus stops: {ids:?}"),
    };

    // Tab from the last control wraps to the first via real keyboard_nav
    // traversal, with no dual focus and no escape to Settings or the pane.
    window.focus(&last);
    let (_, captured) = press_tab(&mut window, false);
    assert!(!captured);
    assert_eq!(
        all_focused(&mut window),
        [Some(first.clone())],
        "Tab past the last control wraps to the first"
    );

    // Shift+Tab from the first control wraps back to the last.
    let (_, captured) = press_tab(&mut window, true);
    assert!(!captured);
    assert_eq!(
        all_focused(&mut window),
        [Some(last)],
        "Shift+Tab before the first control wraps to the last"
    );

    // Walking a full forward lap stays strictly inside the box's own stops.
    for expected in &box_stops {
        let (_, captured) = press_tab(&mut window, false);
        assert!(!captured);
        let focused = all_focused(&mut window);
        assert_eq!(focused, [Some(expected.clone())]);
        assert_ne!(focused[0].as_ref(), Some(&settings));
        assert_ne!(focused[0].as_ref(), Some(&background_composer));
    }

    // Composer Tab completion still claims Tab ahead of keyboard_nav when a
    // completion list is open.
    let box_card = shown(window.app).target.card;
    Arc::make_mut(&mut chat_runtime_mut(window.app, box_card).snapshot).commands =
        vec![chat::SlashCommand {
            name: "/review".into(),
            description: "Review changes".into(),
        }];
    let box_composer = composer(window.app);
    window.focus(&box_composer);
    write(&mut window, "/rev");
    assert!(shown(window.app).completion().is_some());
    let (messages, captured) = press_tab(&mut window, false);
    assert!(captured, "composer completion captures Tab");
    assert!(
        messages
            .iter()
            .any(|message| matches!(message, Message::ChatUi(Action::Complete(..)))),
        "composer completion publishes Complete"
    );
    assert_eq!(text(window.app), "/review");
    assert_eq!(
        all_focused(&mut window),
        [Some(box_composer)],
        "completion leaves focus in the composer"
    );

    // Closing the box still restores focus to the control behind it, proving
    // Keyboard::Asking read CameFrom before exclusivity activated.
    press(&mut window, [named(Named::Escape)]);
    assert!(!window.app.quick_chat.is_shown());
    assert_eq!(all_focused(&mut window), [Some(background_composer)]);
}

/// Keyboard-opened and click-opened Account, Project (`scope_picker`) and
/// Permissions pickers inside the box keep Tab traversal inside the box and
/// its open picker, with zero dual focus and zero escape to background controls.
#[test]
fn tab_walks_keyboard_and_click_opened_pickers_inside_the_box() {
    let (mut app, _, background_card) = in_a_chat_with(Provider::Codex);
    let _ = app.account_ui.add_managed_fixture(Provider::Codex, 22);
    app.core.set_keyboard_nav(true);
    let background_composer = app.card_keyboard_focus(background_card);
    let settings = widget::Id::new("sidebar.settings");
    let mut window = Window::new(&mut app);
    press(&mut window, [shortcut()]);
    let box_card = shown(window.app).target.card;
    let box_composer = composer(window.app);

    // 1. Keyboard-opened account picker: chat_picker_owns_keyboard() == true,
    // core.keyboard_nav() == false, and chat_picker_key steps through the ring.
    let account_opener = card_control_id(box_card, ACCOUNT_PICKER_CONTROL);
    window.focus(&account_opener);
    press(&mut window, [named(Named::Enter)]);
    assert!(shown(window.app).account_picker);
    assert!(window.app.chat_picker_owns_keyboard());
    assert!(!window.app.core.keyboard_nav());
    let first_choice = card_control_id(box_card, "chat-account-choice-0");
    let second_choice = card_control_id(box_card, "chat-account-choice-1");
    assert_eq!(all_focused(&mut window), [Some(first_choice.clone())]);

    let (_, captured) = press_tab(&mut window, false);
    assert!(!captured);
    assert_eq!(
        all_focused(&mut window),
        [Some(second_choice)],
        "Tab advances through the keyboard-opened account picker"
    );

    let (_, captured) = press_tab(&mut window, true);
    assert!(!captured);
    assert_eq!(
        all_focused(&mut window),
        [Some(first_choice.clone())],
        "Shift+Tab steps back through the keyboard-opened account picker"
    );

    press(&mut window, [named(Named::Escape)]);
    assert!(!shown(window.app).account_picker);
    assert!(!window.app.chat_picker_owns_keyboard());
    assert!(window.app.core.keyboard_nav());
    assert_eq!(all_focused(&mut window), [Some(account_opener.clone())]);

    // 2. Click-opened Project, Account (<=3 accounts) and Permissions pickers:
    // picker_keyboard == false so keyboard_nav stays enabled; Tab walks into
    // each open picker overlay without dual focus and never escapes to
    // background controls.
    let click_cases = [
        (
            "project",
            card_control_id(box_card, new_chat_scope::PROJECT_CONTROL),
            new_chat_scope::scope_row_control(box_card, 0),
        ),
        ("account", account_opener, first_choice),
        (
            "permissions",
            card_control_id(box_card, PERMISSION_PICKER_CONTROL),
            card_control_id(box_card, "chat-permission-close"),
        ),
    ];
    for (name, opener, overlay_control) in click_cases {
        window.focus(&box_composer);
        window.click(&opener);
        assert!(
            !window.app.chat_picker_owns_keyboard(),
            "{name}: click-opened picker leaves picker_keyboard false"
        );
        assert!(window.app.core.keyboard_nav());
        assert_eq!(all_focused(&mut window), [Some(box_composer.clone())]);

        let (total, ring) = focus_stops(cosmic::Application::view(window.app));
        assert!(
            ring.contains(&overlay_control),
            "{name}: open picker overlay control is reachable via traversal"
        );
        assert!(!ring.contains(&settings));
        assert!(!ring.contains(&background_composer));

        let mut reached_overlay = false;
        for _ in 0..total {
            let (_, captured) = press_tab(&mut window, false);
            assert!(!captured, "{name}: Tab uses traversal");
            let focused = all_focused(&mut window);
            assert_eq!(focused.len(), 1, "{name}: never creates dual focus");
            let current = focused[0].as_ref().expect("a named control is focused");
            assert!(ring.contains(current), "{name}: stays inside box + picker");
            assert_ne!(current, &settings);
            assert_ne!(current, &background_composer);
            reached_overlay |= current == &overlay_control;
        }
        assert!(
            reached_overlay,
            "{name}: Tab reached the click-opened picker"
        );
        assert_eq!(
            all_focused(&mut window),
            [Some(box_composer.clone())],
            "{name}: full lap wraps cleanly back to the composer"
        );

        press(&mut window, [named(Named::Escape)]);
        assert!(!window.app.chat_picker_is_open());
        assert!(window.app.quick_chat.is_shown());
    }
}

#[test]
fn adding_a_provider_uncovers_accounts_and_keeps_the_quick_chat_draft() {
    let (mut app, _, _) = in_a_chat_with(Provider::Claude);
    drop(app.workspace.resize_viewport(1600.0));
    let mut window = Window::new(&mut app);
    press(&mut window, [shortcut()]);
    write(&mut window, "keep this draft");
    let card = shown(window.app).target.card;
    window.focus(&card_control_id(card, MODEL_PICKER_CONTROL));
    press(&mut window, [named(Named::Enter)]);
    window.focus(&card_control_id(card, "chat-add-provider"));
    press(&mut window, [named(Named::Enter)]);
    assert!(!window.app.quick_chat.is_shown());
    assert!(window.app.accounts_pane_on_screen());
    assert_eq!(
        chat_runtime(window.app, card).composer.text().trim_end(),
        "keep this draft"
    );
}

/// With the Model Picker or `+` Actions Menu open inside the box, Tab and
/// Shift+Tab walk the open overlay controls and wrap cleanly inside the box
/// without dual focus and without ever leaking to Settings or panes behind it.
#[test]
fn tab_walks_model_picker_and_composer_menu_without_leaving_the_box() {
    let (mut app, _, background_card) = in_a_chat_with(Provider::Claude);
    app.core.set_keyboard_nav(true);
    let background_composer = app.card_keyboard_focus(background_card);
    let settings = widget::Id::new("sidebar.settings");
    let mut window = Window::new(&mut app);
    press(&mut window, [shortcut()]);
    let box_card = shown(window.app).target.card;

    let (base_total, _) = focus_stops(window.app.quick_chat_surface().expect("the box is open"));

    // 1. Model Picker (`model_picker`): opens with focus in `chat-model-search`.
    let model_opener = card_control_id(box_card, MODEL_PICKER_CONTROL);
    window.focus(&model_opener);
    press(&mut window, [named(Named::Enter)]);
    assert!(shown(window.app).model_picker.is_some());
    assert!(!window.app.chat_picker_owns_keyboard());
    assert!(window.app.core.keyboard_nav());
    let model_search = card_control_id(box_card, "chat-model-search");
    assert_eq!(all_focused(&mut window), [Some(model_search.clone())]);

    let (model_total, model_ring) = focus_stops(cosmic::Application::view(window.app));
    assert!(
        model_total > base_total && model_ring.contains(&model_search),
        "model picker overlay controls join traversal"
    );
    assert!(!model_ring.contains(&settings));
    assert!(!model_ring.contains(&background_composer));

    let mut visited_model = Vec::new();
    for _ in 0..model_total {
        let (_, captured) = press_tab(&mut window, false);
        assert!(!captured);
        let focused = all_focused(&mut window);
        assert_eq!(focused.len(), 1, "model picker never creates dual focus");
        let current = focused[0].clone().expect("a named control is focused");
        assert!(model_ring.contains(&current));
        assert_ne!(current, settings);
        assert_ne!(current, background_composer);
        visited_model.push(current);
    }
    assert_eq!(
        visited_model.last(),
        Some(&model_search),
        "full Tab lap wraps back to model search"
    );

    let (_, captured) = press_tab(&mut window, true);
    assert!(!captured);
    let back = all_focused(&mut window);
    assert_eq!(back.len(), 1);
    assert!(model_ring.contains(back[0].as_ref().unwrap()));

    press(&mut window, [named(Named::Escape)]);
    assert!(shown(window.app).model_picker.is_none());
    assert!(window.app.quick_chat.is_shown());

    // 2. `+` Actions Menu (`composer_actions`): opens with focus in its search.
    let actions_opener = card_control_id(box_card, "chat-actions");
    window.focus(&actions_opener);
    press(&mut window, [named(Named::Enter)]);
    assert!(shown(window.app).composer_actions);
    assert!(!window.app.chat_picker_owns_keyboard());
    assert!(window.app.core.keyboard_nav());
    let actions_search = card_control_id(box_card, COMPOSER_SEARCH);
    let attach_row = card_control_id(box_card, ComposerRow::Attach.id());
    assert_eq!(all_focused(&mut window), [Some(actions_search.clone())]);

    let (menu_total, menu_ring) = focus_stops(cosmic::Application::view(window.app));
    assert!(menu_ring.contains(&actions_search));
    assert!(menu_ring.contains(&attach_row));
    assert!(!menu_ring.contains(&settings));
    assert!(!menu_ring.contains(&background_composer));

    let mut reached_attach = false;
    for _ in 0..menu_total {
        let (_, captured) = press_tab(&mut window, false);
        assert!(!captured);
        let focused = all_focused(&mut window);
        assert_eq!(focused.len(), 1, "actions menu never creates dual focus");
        let current = focused[0].as_ref().expect("a named control is focused");
        assert!(menu_ring.contains(current));
        assert_ne!(current, &settings);
        assert_ne!(current, &background_composer);
        reached_attach |= current == &attach_row;
    }
    assert!(reached_attach, "Tab walks from search into menu rows");
    assert_eq!(
        all_focused(&mut window),
        [Some(actions_search)],
        "full Tab lap wraps back to actions search"
    );

    let (_, captured) = press_tab(&mut window, true);
    assert!(!captured);
    let back = all_focused(&mut window);
    assert_eq!(back.len(), 1);
    assert!(menu_ring.contains(back[0].as_ref().unwrap()));
}
