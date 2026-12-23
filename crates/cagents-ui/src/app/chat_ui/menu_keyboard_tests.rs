//! What the keyboard opens takes it, and what closes gives it back: the
//! footer's pickers and the composer's `+` menu (#9080, #9081).
use super::tests::{chat_runtime, draft_chat_for_provider, live_chat_for_provider};
use super::*;
use crate::app::tests::{Keyboard, context_inspector_test_app};
use cosmic::iced::keyboard::key::Named;

/// A draft beside a second account, in a pane as wide as the window.
fn draft(provider: Provider) -> (Cagents, CardId) {
    let mut app = context_inspector_test_app(false);
    app.account_ui.add_managed_fixture(provider, 22);
    let card = draft_chat_for_provider(&mut app, provider);
    drop(app.workspace.resize_viewport(1600.0));
    (app, card)
}

/// Pressed with Enter, the account and permission controls put the keyboard
/// on a choice, as their shortcuts do, and Escape brings it back to them.
#[test]
fn a_footer_picker_opened_with_enter_takes_the_keyboard_and_gives_it_back() {
    let (mut app, card) = draft(Provider::Codex);
    let mut keyboard = Keyboard::new(&mut app);
    for control in [ACCOUNT_PICKER_CONTROL, PERMISSION_PICKER_CONTROL] {
        let opener = card_control_id(card, control);
        keyboard.focus(&opener);
        keyboard.press(Named::Enter);
        let runtime = chat_runtime(keyboard.app, card);
        let choice = if control == ACCOUNT_PICKER_CONTROL {
            assert!(runtime.account_picker);
            card_control_id(card, "chat-account-choice-0")
        } else {
            assert!(runtime.permission_picker);
            runtime.permission_controls(true)[runtime.picker_focus].clone()
        };
        assert_eq!(keyboard.focused(), Some(choice));
        assert!(
            keyboard.app.chat_picker_owns_keyboard(),
            "the arrows walk it"
        );
        keyboard.press(Named::Escape);
        assert!(!chat_runtime(keyboard.app, card).account_picker);
        assert!(!chat_runtime(keyboard.app, card).permission_picker);
        assert_eq!(keyboard.focused(), Some(opener));
    }
}

/// A click opens them without moving the keyboard to a choice.
#[test]
fn a_footer_picker_opened_with_a_click_leaves_the_keyboard_alone() {
    let (mut app, card) = draft(Provider::Codex);
    let mut keyboard = Keyboard::new(&mut app);
    for control in [ACCOUNT_PICKER_CONTROL, PERMISSION_PICKER_CONTROL] {
        keyboard.click(&card_control_id(card, control));
        let runtime = chat_runtime(keyboard.app, card);
        assert_eq!(runtime.account_picker, control == ACCOUNT_PICKER_CONTROL);
        assert_eq!(
            runtime.permission_picker,
            control == PERMISSION_PICKER_CONTROL
        );
        assert!(!runtime.picker_keyboard);
        assert!(keyboard.app.dismiss_chat_picker());
    }
}

/// A row that answers and closes the `+` menu returns the keyboard to the
/// message being written, though the row itself has gone.
#[test]
fn a_composer_menu_row_pressed_with_enter_returns_the_keyboard_to_the_draft() {
    let (mut app, card) = draft(Provider::Claude);
    let mut keyboard = Keyboard::new(&mut app);
    keyboard.focus(&card_control_id(card, "chat-actions"));
    keyboard.press(Named::Enter);
    assert!(chat_runtime(keyboard.app, card).composer_actions);
    keyboard.focus(&card_control_id(card, ComposerRow::Plan.id()));
    keyboard.press(Named::Enter);
    let runtime = chat_runtime(keyboard.app, card);
    assert!(!runtime.composer_actions, "the row closes the menu");
    assert_eq!(runtime.chosen_permission_mode(), Some(PLAN_MODE));
    assert_eq!(
        keyboard.focused(),
        Some(card_control_id(card, "chat-composer"))
    );
}

/// Fork's chooser takes the place of the row that opened it, and Back puts
/// the row in the chooser's place: each time the keyboard goes along.
#[test]
fn the_keyboard_follows_into_the_fork_chooser_and_back() {
    let mut app = context_inspector_test_app(false);
    let card = live_chat_for_provider(&mut app, Provider::Codex, Some("session"));
    drop(app.workspace.resize_viewport(1600.0));
    let target = chat_runtime(&app, card).target;
    {
        let snapshot = Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot);
        snapshot.ready = true;
        snapshot.capabilities.branch = true;
    }
    // Open on the chooser with no listing asked for, so that Fork can be
    // pressed as soon as the menu is back.
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.composer_actions = true;
    runtime.branch_picker = true;
    let fork = card_control_id(card, ComposerRow::Fork.id());
    let back = card_control_id(card, FORK_BACK_CONTROL);
    let mut keyboard = Keyboard::new(&mut app);
    keyboard.focus(&back);
    keyboard.press(Named::Enter);
    assert!(!chat_runtime(keyboard.app, card).branch_picker);
    assert_eq!(keyboard.focused(), Some(fork));
    keyboard.press(Named::Enter);
    assert!(chat_runtime(keyboard.app, card).branch_picker);
    assert_eq!(keyboard.focused(), Some(back));
}
