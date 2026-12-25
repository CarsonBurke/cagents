//! A divider between panes only resizes: what is typed goes on where it went.
use super::chat_ui::tests::draft_chat;
use super::tests::{Keyboard, context_inspector_test_app};
use super::*;

/// Two chats side by side, the right one being typed in, and the divider of
/// the left one.
fn beside() -> (Cagents, [CardId; 2], widget::Id) {
    let mut app = context_inspector_test_app(false);
    let one = draft_chat(&mut app);
    let other = draft_chat(&mut app);
    drop(app.workspace.resize_viewport(1000.0));
    let shown: Vec<_> = app
        .workspace
        .order()
        .filter(|card| [one, other].contains(card))
        .collect();
    let [left, right] = shown[..] else {
        panic!("both chats are in the strip");
    };
    drop(app.update(Message::FocusCard(right)));
    let divider = card_control_id(left, "resize");
    (app, [left, right], divider)
}

fn type_letter(window: &mut Keyboard<'_>, letter: &str) {
    let (messages, heard) = window.deliver_letter(letter);
    for message in messages.into_iter().chain([heard]) {
        window.update(message);
    }
}

fn draft(window: &Keyboard<'_>, card: CardId) -> String {
    let text = window.app.chat_composer_text(card).expect("a chat");
    text.trim_end().to_owned()
}

/// Words typed while the divider of the chat beside is dragged, and after it,
/// went into that chat's message.
#[test]
fn dragging_a_divider_leaves_the_typing_in_its_pane() {
    let (mut app, [left, right], divider) = beside();
    let composer = app.card_keyboard_focus(right);
    let width = |app: &Cagents| app.workspace.geometry().card(left).unwrap().width();
    let before = width(&app);
    let mut window = Keyboard::new(&mut app);
    window.focus(&composer);
    type_letter(&mut window, "a");
    window.drag(&divider, 60.0, |window| {
        assert!(width(window.app) > before, "it resizes");
        assert_eq!(window.focused().as_ref(), Some(&composer));
        type_letter(window, "b");
    });
    type_letter(&mut window, "c");
    assert_eq!(window.app.workspace.focused(), Some(right));
    assert_eq!(window.focused(), Some(composer));
    assert_eq!(draft(&window, right), "abc");
    assert_eq!(draft(&window, left), "");
}

/// A double click gives the pane its default width and nothing else.
#[test]
fn a_double_click_on_a_divider_leaves_the_typing_in_its_pane() {
    let (mut app, [left, right], divider) = beside();
    let composer = app.card_keyboard_focus(right);
    let mut window = Keyboard::new(&mut app);
    window.focus(&composer);
    window.click(&divider);
    window.click(&divider);
    type_letter(&mut window, "a");
    assert_eq!(window.app.workspace.focused(), Some(right));
    assert_eq!(window.focused(), Some(composer));
    assert_eq!(draft(&window, right), "a");
    assert_eq!(draft(&window, left), "");
}
