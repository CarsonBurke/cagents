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
            permissions::mode_control_id(card, "readOnly")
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
        let runtime = chat_runtime(keyboard.app, card);
        assert!(
            runtime.composer_keys_rest(),
            "Escape pressed twice stops nothing"
        );
        runtime.composer_rests.set(None);
    }
}

/// The permission menu keeps the arrows and Tab to itself, so they reach its
/// Make default too, between the last mode and Close, and Enter presses it.
/// During a turn, which only takes a mode that allows less, the menu opens on
/// that one.
#[test]
fn the_arrows_reach_make_default_in_the_permission_menu() {
    for busy in [false, true] {
        let mut app = context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Codex, Some("session"));
        drop(app.workspace.resize_viewport(1600.0));
        let snapshot = Arc::make_mut(&mut super::tests::chat_runtime_mut(&mut app, card).snapshot);
        snapshot.ready = true;
        snapshot.busy = busy;
        snapshot.capabilities.permission_modes = vec!["readOnly".into(), "workspaceWrite".into()];
        snapshot.permission_mode = Some("workspaceWrite".into());
        let make_default = card_control_id(card, "chat-make-default");
        let close = card_control_id(card, "chat-permission-close");

        let mut keyboard = Keyboard::new(&mut app);
        keyboard.focus(&card_control_id(card, PERMISSION_PICKER_CONTROL));
        keyboard.press(Named::Enter);
        let entered =
            permissions::mode_control_id(card, if busy { "readOnly" } else { "workspaceWrite" });
        assert_eq!(keyboard.focused(), Some(entered), "busy: {busy}");
        keyboard.press(Named::ArrowDown);
        assert_eq!(keyboard.focused(), Some(make_default.clone()));
        let (pressed, _) = keyboard.deliver(Named::Enter);
        assert!(
            matches!(
                pressed.as_slice(),
                [Message::ChatUi(Action::MakeDefault(
                    _,
                    DefaultPart::PermissionMode
                ))]
            ),
            "{} messages",
            pressed.len()
        );
        keyboard.press(Named::ArrowDown);
        assert_eq!(keyboard.focused(), Some(close));
        keyboard.press(Named::ArrowUp);
        assert_eq!(keyboard.focused(), Some(make_default));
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

/// The keyboard stays in the message after that click, so the next Enter is
/// pressed there: it goes to the list, and sends nothing from under it.
#[test]
fn an_enter_after_a_click_opened_a_footer_picker_sends_no_draft() {
    use crate::app::tests::KeyPress;
    let (mut app, card) = draft(Provider::Codex);
    app.settings.chat_enter_sends = true;
    super::tests::chat_runtime_mut(&mut app, card)
        .replace_draft(text_editor::Content::with_text("Half a message"));
    let composer = card_control_id(card, "chat-composer");
    let mut window = Keyboard::new(&mut app);
    for control in [ACCOUNT_PICKER_CONTROL, PERMISSION_PICKER_CONTROL] {
        for modifiers in [
            keyboard::Modifiers::empty(),
            keyboard::Modifiers::CTRL | keyboard::Modifiers::COMMAND,
        ] {
            window.focus(&composer);
            window.click(&card_control_id(card, control));
            assert_eq!(window.focused(), Some(composer.clone()));
            window.press_key(KeyPress::named(Named::Enter).modifiers(modifiers));
            let runtime = chat_runtime(window.app, card);
            assert_eq!(runtime.composer.text().trim_end(), "Half a message");
            assert!(runtime.queued.is_none() && !window.app.chat_start_pending(card));
            assert!(runtime.account_picker || runtime.permission_picker);
            assert!(window.app.chat_picker_owns_keyboard());
            assert_ne!(window.focused(), Some(composer.clone()));

            window.press(Named::Escape);
            assert!(!window.app.chat_picker_is_open());
            assert_eq!(window.focused(), Some(composer.clone()));
            chat_runtime(window.app, card).composer_rests.set(None);
        }
    }
}

/// Nor from under a menu whose own search had the keyboard, once the message
/// has it back.
#[test]
fn an_enter_under_an_open_menu_goes_to_the_menu() {
    let (mut app, card) = draft(Provider::Claude);
    app.settings.chat_enter_sends = true;
    let runtime = super::tests::chat_runtime_mut(&mut app, card);
    runtime.replace_draft(text_editor::Content::with_text("Half a message"));
    let target = runtime.target;
    let composer = card_control_id(card, "chat-composer");
    let mut window = Keyboard::new(&mut app);
    for (menu, search) in [
        (
            Action::ComposerActions as fn(Target, bool) -> Action,
            COMPOSER_SEARCH,
        ),
        (Action::ModelPicker, SearchPicker::Model.search_control()),
    ] {
        window.update(Message::ChatUi(menu(target, true)));
        window.focus(&composer);
        window.press(Named::Enter);
        let runtime = chat_runtime(window.app, card);
        assert!(runtime.has_open_menu());
        assert!(runtime.queued.is_none() && !window.app.chat_start_pending(card));
        assert_eq!(window.focused(), Some(card_control_id(card, search)));
        assert!(window.app.dismiss_chat_picker());
    }
}

/// A pairing's popover doesn't open by itself over a picker the pointer
/// opened, which holds no keyboard but is what the reader is choosing in.
#[test]
fn a_popover_that_would_open_itself_waits_for_a_picker_the_pointer_opened() {
    let (mut app, card) = draft(Provider::Codex);
    app.settings.show_status_bar = true;
    let mut keyboard = Keyboard::new(&mut app);
    keyboard.click(&card_control_id(card, PERMISSION_PICKER_CONTROL));
    assert!(!app.chat_picker_owns_keyboard());
    assert!(app.chat_picker_is_open());
    assert!(!app.open_chrome_popup_by_itself(crate::app::chrome_ui::Popup::Phone));
    assert!(app.dismiss_chat_picker());
    assert!(app.open_chrome_popup_by_itself(crate::app::chrome_ui::Popup::Phone));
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

/// Down in the menu's search marks the next row that can be pressed, which
/// Enter then takes and a screen reader is told of. The keyboard stays in the
/// search, and what is typed there starts from the first match again.
#[test]
fn the_arrows_in_the_composer_menu_choose_what_enter_takes() {
    let (mut app, card) = draft(Provider::Claude);
    let actions = card_control_id(card, "chat-actions");
    let search = card_control_id(card, COMPOSER_SEARCH);
    let mut keyboard = Keyboard::new(&mut app);
    let marked = |app: &Cagents| {
        let runtime = chat_runtime(app, card);
        let entries = runtime.composer_menu(false, false);
        let controls = runtime.composer_menu_controls(&entries);
        controls[runtime.composer_menu_choice(&entries, &controls).unwrap()].clone()
    };
    let [first, second, last] = {
        let runtime = chat_runtime(keyboard.app, card);
        let entries = runtime.composer_menu(false, false);
        let mut rows = runtime
            .composer_menu_controls(&entries)
            .into_iter()
            .zip(&entries)
            .filter_map(|(control, (_, enabled))| enabled.then_some(control));
        [
            rows.next().unwrap(),
            rows.next().unwrap(),
            rows.next_back().unwrap(),
        ]
    };
    assert_eq!(first, card_control_id(card, ComposerRow::Attach.id()));
    assert_eq!(second, card_control_id(card, ComposerRow::Plan.id()));

    keyboard.click(&actions);
    assert_eq!(keyboard.focused(), Some(search.clone()));
    assert_eq!(marked(keyboard.app), first);
    keyboard.press(Named::ArrowUp);
    assert_eq!(marked(keyboard.app), last, "around the end");
    keyboard.press(Named::ArrowDown);
    keyboard.press(Named::ArrowDown);
    assert_eq!(marked(keyboard.app), second);
    let target = chat_runtime(keyboard.app, card).target;
    keyboard.update(Message::ChatUi(Action::ComposerActionsQuery(
        target,
        String::new(),
    )));
    assert_eq!(marked(keyboard.app), first);
    keyboard.press(Named::ArrowDown);
    assert_eq!(keyboard.focused(), Some(search));

    keyboard.press(Named::Enter);
    let runtime = chat_runtime(keyboard.app, card);
    assert!(!runtime.composer_actions);
    assert_eq!(runtime.chosen_permission_mode(), Some(PLAN_MODE));
    assert_eq!(
        keyboard.focused(),
        Some(card_control_id(card, "chat-composer"))
    );
}

/// How far the `+` menu's list is scrolled in the window.
fn composer_rows_scrolled(keyboard: &mut Keyboard<'_>, card: CardId) -> f32 {
    use cosmic::iced::advanced::widget::{Operation, operation};
    struct Scrolled {
        id: widget::Id,
        to: Arc<std::sync::Mutex<Option<f32>>>,
    }
    impl<T: Send + 'static> Operation<T> for Scrolled {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            _content_bounds: iced::Rectangle,
            translation: iced::Vector,
            _state: &mut dyn operation::Scrollable,
        ) {
            if id == Some(&self.id) {
                *self.to.lock().expect("one thread reads it") = Some(translation.y);
            }
        }
    }
    let to = Arc::default();
    keyboard.run(cosmic::iced::advanced::widget::operate(Scrolled {
        id: card_control_id(card, COMPOSER_ROWS),
        to: Arc::clone(&to),
    }));
    let scrolled = *to.lock().expect("one thread reads it");
    scrolled.expect("the menu's list is in the window")
}

/// What is typed in the menu's search marks its first match, and Enter takes
/// it. The list goes back up to it from the row the arrows had left it at.
#[test]
fn a_search_in_the_composer_menu_shows_the_row_enter_takes() {
    let mut app = context_inspector_test_app(false);
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some("session"));
    drop(app.workspace.resize_viewport(1600.0));
    let target = chat_runtime(&app, card).target;
    let snapshot = Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot);
    snapshot.ready = true;
    // More than the list has room for, before the search and after it.
    snapshot.commands = (0..80)
        .map(|index| chat::SlashCommand {
            name: format!("/walk-{index:02}"),
            description: String::new(),
        })
        .collect();
    let mut keyboard = Keyboard::new(&mut app);
    keyboard.click(&card_control_id(card, "chat-actions"));
    assert_eq!(composer_rows_scrolled(&mut keyboard, card), 0.0);
    keyboard.press(Named::ArrowUp);
    assert!(composer_rows_scrolled(&mut keyboard, card) > 0.0);

    let query = Action::ComposerActionsQuery(target, "walk".into());
    keyboard.update(Message::ChatUi(query));
    let marked = chat_runtime(keyboard.app, card).composer_menu_marked(false, false);
    assert_eq!(marked, Some(0));
    assert_eq!(composer_rows_scrolled(&mut keyboard, card), 0.0);
}

/// While the projects load, Fork is drawn as one that can't be pressed, and
/// the arrows pass it by.
#[test]
fn the_arrows_in_the_composer_menu_pass_fork_by_while_projects_load() {
    let mut app = context_inspector_test_app(false);
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some("session"));
    drop(app.workspace.resize_viewport(1600.0));
    let target = chat_runtime(&app, card).target;
    let snapshot = Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot);
    snapshot.ready = true;
    snapshot.capabilities.branch = true;
    let fork = card_control_id(card, ComposerRow::Fork.id());
    // Whether the arrows come to Fork on their way around the menu.
    let reached = |app: &mut Cagents| {
        drop(app.handle_chat_ui(Action::ComposerActions(target, true)));
        let rows = chat_runtime(app, card).composer_menu(false, false).len();
        (0..rows).any(|_| {
            drop(app.handle_chat_ui(Action::ComposerActionsStep(target, false)));
            chat_runtime(app, card).composer_marked.as_ref() == Some(&fork)
        })
    };
    assert!(reached(&mut app));
    app.set_workspace_reopening(Some(
        crate::app::shared_views::WorkspaceReopening::Unverified,
    ));
    assert!(!reached(&mut app));
    let marked = &chat_runtime(&app, card).composer_marked;
    assert!(marked.is_some(), "the other rows are still walked");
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

/// The Enter that chose from a menu, pressed twice, sends no draft from the
/// message box the keyboard returned to. A click there is no such key.
#[test]
fn an_enter_pressed_twice_on_a_menu_row_sends_no_draft() {
    let (mut app, card) = draft(Provider::Claude);
    app.settings.chat_enter_sends = true;
    let target = chat_runtime(&app, card).target;
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::with_text("Half a message"));
    let mut keyboard = Keyboard::new(&mut app);
    keyboard.focus(&card_control_id(card, "chat-actions"));
    keyboard.press(Named::Enter);
    keyboard.focus(&card_control_id(card, ComposerRow::Plan.id()));
    keyboard.press(Named::Enter);
    let composer = card_control_id(card, "chat-composer");
    assert_eq!(keyboard.focused(), Some(composer));
    keyboard.press(Named::Enter);
    let runtime = chat_runtime(keyboard.app, card);
    assert_eq!(runtime.composer.text().trim_end(), "Half a message");
    assert!(runtime.queued.is_none());
    assert!(runtime.composer_keys_rest());

    runtime.composer_rests.set(None);
    keyboard.click(&card_control_id(card, "chat-actions"));
    let runtime = chat_runtime(keyboard.app, card);
    runtime.rest_composer_keys();
    assert!(!runtime.composer_keys_rest(), "the next key is its own");
}

/// Find's Try again goes while it searches, and the next Enter is the
/// field's rather than the message box's.
#[test]
fn searching_again_leaves_the_keyboard_in_the_find_field() {
    for again in [
        Action::FindRetry as fn(Target) -> Action,
        Action::FindTryAgain,
    ] {
        let mut app = context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("session"));
        let target = chat_runtime(&app, card).target;
        app.chat_runtime_mut(target).unwrap().find = Some("needle".into());
        let searched = app.handle_chat_ui(again(target));
        let field = card_control_id(card, "chat-find");
        assert!(crate::app::tests::task_focuses(searched, &field).0);
    }
}

/// A choice in a footer picker gives the keyboard to the message, where the
/// key that made it, pressed twice, sends nothing. A click makes the next key
/// one of its own.
#[test]
fn a_key_that_chooses_in_a_footer_picker_twice_sends_no_draft() {
    for clicked in [false, true] {
        for picker in [
            Action::AccountPicker as fn(Target, bool) -> Action,
            Action::PermissionPicker,
            Action::ModelPicker,
        ] {
            let (mut app, card) = draft(Provider::Codex);
            let runtime = super::tests::chat_runtime_mut(&mut app, card);
            runtime.replace_draft(text_editor::Content::with_text("Half a message"));
            let target = runtime.target;
            let composer = card_control_id(card, "chat-composer");
            let mut window = Keyboard::new(&mut app);
            if clicked {
                window.click(&composer);
            } else {
                window.press(Named::Shift);
            }
            window.update(Message::ChatUi(picker(target, true)));
            let runtime = chat_runtime(window.app, card);
            let modes = &runtime.snapshot.capabilities.permission_modes;
            let choice = if runtime.account_picker {
                let account = crate::account::Account::system(Provider::Codex).id();
                Action::ChooseAccount(target, account)
            } else if runtime.permission_picker {
                Action::PermissionMode(target, modes[0].clone(), true)
            } else {
                assert!(runtime.model_picker.is_some());
                Action::DraftModel(target, Provider::Codex, None)
            };
            // A picker the pointer opened gives back a keyboard it was given.
            super::tests::chat_runtime_mut(window.app, card).picker_keyboard = true;
            window.update(Message::ChatUi(choice));
            assert_eq!(window.focused(), Some(composer));
            assert_eq!(
                chat_runtime(window.app, card).composer_keys_rest(),
                !clicked
            );
            if clicked {
                continue;
            }

            window.press(Named::Enter);
            let runtime = chat_runtime(window.app, card);
            assert_eq!(runtime.composer.text().trim_end(), "Half a message");
            assert!(runtime.queued.is_none() && !window.app.chat_start_pending(card));
        }
    }
}

/// "Allow edits" is gone once pressed and the keyboard is in the message, for
/// which the same key, pressed again, is not meant.
#[test]
fn an_enter_pressed_twice_on_allow_edits_sends_nothing() {
    for live in [false, true] {
        let (mut app, card) = if live {
            let mut app = context_inspector_test_app(false);
            let card = live_chat_for_provider(&mut app, Provider::Codex, Some("session"));
            drop(app.workspace.resize_viewport(1600.0));
            (app, card)
        } else {
            draft(Provider::Codex)
        };
        app.settings.chat_enter_sends = true;
        let target = chat_runtime(&app, card).target;
        if live {
            let runtime = super::tests::chat_runtime_mut(&mut app, card);
            let snapshot = Arc::make_mut(&mut runtime.snapshot);
            snapshot.ready = true;
            snapshot.capabilities.permission_modes = draft_permission_modes(Provider::Codex);
            snapshot.permission_mode = Some("readOnly".into());
        } else {
            let read_only = Action::PermissionMode(target, "readOnly".into(), true);
            drop(app.update(Message::ChatUi(read_only)));
        }
        super::tests::chat_runtime_mut(&mut app, card)
            .replace_draft(text_editor::Content::with_text("Half a message"));
        let mut window = Keyboard::new(&mut app);
        window.focus(&card_control_id(card, ALLOW_EDITS_CONTROL));
        window.press(Named::Enter);
        assert_eq!(
            window.focused(),
            Some(card_control_id(card, "chat-composer"))
        );
        let runtime = chat_runtime(window.app, card);
        assert_eq!(runtime.chosen_permission_mode(), Some(EDITING_MODE));

        window.press(Named::Enter);
        let runtime = chat_runtime(window.app, card);
        assert_eq!(runtime.composer.text().trim_end(), "Half a message");
        assert!(runtime.queued.is_none() && !window.app.chat_start_pending(card));
    }
}

/// An effort leaves the picker open, unless the model it was for has changed:
/// the picker then closes, and its keyboard goes to the message.
#[test]
fn an_effort_chosen_by_key_twice_sends_no_draft() {
    let (mut app, card) = draft(Provider::Codex);
    let runtime = super::tests::chat_runtime_mut(&mut app, card);
    runtime.replace_draft(text_editor::Content::with_text("Half a message"));
    let target = runtime.target;
    let mut window = Keyboard::new(&mut app);
    window.press(Named::Shift);
    window.update(Message::ChatUi(Action::ModelPicker(target, true)));
    window.update(Message::ChatUi(Action::Reasoning(
        target,
        "a-model-that-went".into(),
        Some("high".into()),
    )));
    assert!(chat_runtime(window.app, card).model_picker.is_none());
    let composer = card_control_id(card, "chat-composer");
    assert_eq!(window.focused(), Some(composer));
    assert!(chat_runtime(window.app, card).composer_keys_rest());

    window.press(Named::Enter);
    let runtime = chat_runtime(window.app, card);
    assert_eq!(runtime.composer.text().trim_end(), "Half a message");
    assert!(runtime.queued.is_none() && !window.app.chat_start_pending(card));
}

/// Its own transcript opens over the same message box, and going back from it
/// is a key's work too.
#[test]
fn a_key_that_chooses_a_subagent_or_goes_back_twice_sends_nothing() {
    let (mut app, card, target) =
        super::tests::live_app_for(Provider::Codex, Some("subagent-keys"));
    drop(app.workspace.resize_viewport(1600.0));
    let mut window = Keyboard::new(&mut app);
    window.press(Named::Shift);
    let runtime = super::tests::chat_runtime_mut(window.app, card);
    runtime.replace_draft(text_editor::Content::with_text("Half a message"));
    Arc::make_mut(&mut runtime.snapshot).subagents = vec![super::tests::subagent(
        "child",
        chat::ToolStatus::Running,
        Vec::new(),
    )];
    runtime.picker_keyboard = true;
    let composer = card_control_id(card, "chat-composer");
    for chosen in [Some("child".to_owned()), None] {
        window.update(Message::ChatUi(Action::SelectSubagent(
            target,
            chosen.clone(),
        )));
        window.focus(&composer);
        assert_eq!(chat_runtime(window.app, card).selected_subagent, chosen);
        assert!(chat_runtime(window.app, card).composer_keys_rest());

        window.press(Named::Enter);
        let runtime = chat_runtime(window.app, card);
        assert_eq!(runtime.composer.text().trim_end(), "Half a message");
        assert!(runtime.commands.is_idle() && runtime.queued.is_none());
        runtime.composer_rests.set(None);
    }
}

/// The list of projects takes the keyboard only from someone on it.
#[test]
fn a_project_list_opened_with_a_click_rings_no_choice() {
    let (mut app, card) = draft(Provider::Codex);
    let target = chat_runtime(&app, card).target;
    let open = Message::ChatUi(Action::ScopePicker(target, ScopeKind::Project, true));
    let mut keyboard = Keyboard::new(&mut app);
    keyboard.click(&card_control_id(card, "chat-composer"));
    keyboard.update(open.clone());
    let runtime = chat_runtime(keyboard.app, card);
    assert!(runtime.scope_picker.is_some());
    assert!(!runtime.picker_keyboard);

    keyboard.press(Named::Shift);
    assert!(keyboard.app.dismiss_chat_picker());
    keyboard.update(open);
    assert!(chat_runtime(keyboard.app, card).picker_keyboard);
}

/// The pane given the keyboard last keeps it, in whichever order the tasks of
/// one update run.
#[test]
fn the_pane_given_the_keyboard_last_keeps_it() {
    let mut app = context_inspector_test_app(false);
    let left = live_chat_for_provider(&mut app, Provider::Claude, Some("left"));
    let right = live_chat_for_provider(&mut app, Provider::Codex, Some("right"));
    drop(app.workspace.resize_viewport(1600.0));
    let mut window = Keyboard::new(&mut app);
    for (first, last) in [(left, right), (right, left)] {
        let _ = window.app.workspace.focus(last);
        let earlier = window.app.focus_pane_keyboard(first);
        let later = window.app.focus_pane_keyboard(last);
        window.run(Task::batch([later, earlier]));
        assert_eq!(
            window.focused(),
            Some(card_control_id(last, "chat-composer"))
        );
    }
}

/// With one account, its shortcut shows it in the bar's popup, and Escape
/// there goes back to the message rather than to the bar.
#[test]
fn escape_in_the_accounts_popup_a_chat_opened_returns_to_the_message() {
    use crate::workspace_widget::GlobalShortcut;
    let mut app = context_inspector_test_app(false);
    let system = crate::account::Account::system(Provider::Codex).id();
    app.account_ui.set_session_usage_fixture(&system, Some(0.4));
    let card = draft_chat_for_provider(&mut app, Provider::Codex);
    drop(app.workspace.resize_viewport(1600.0));
    let composer = card_control_id(card, "chat-composer");
    let mut window = Keyboard::new(&mut app);
    for to_list in [false, true] {
        window.focus(&composer);
        window.update(Message::RunCommand(GlobalShortcut::ChatAccount));
        // Going to the list stays in the popup the shortcut opened.
        if to_list {
            let scope = window.app.accounts_popup_scope().expect("open");
            window.update(Message::AccountUi(
                crate::app::account_ui::Action::AccountList(scope),
            ));
        }
        assert!(window.app.accounts_popup_is_open());
        window.press(Named::Escape);
        assert!(!window.app.accounts_popup_is_open());
        assert_eq!(window.focused(), Some(composer.clone()));
    }
}

/// What `key` asks the chats for in `window`, without it being done.
fn asks_for(window: &mut Keyboard<'_>, key: Named) -> Vec<&'static str> {
    let (messages, _) = window.deliver(key);
    messages
        .iter()
        .filter_map(|message| match message {
            Message::ChatUi(action) => Some(action.name()),
            _ => None,
        })
        .collect()
}

/// Deleting the channel on screen shows the next one. The Enter that agreed to
/// it, pressed twice, doesn't send the draft waiting there.
#[test]
fn an_enter_that_deleted_a_channel_sends_no_draft_in_the_next() {
    use crate::app::{
        DurableChange,
        channel_ui::{Action as Channel, tests::channel_with_a_conversation},
    };
    let (mut app, doomed, survivor, _) = channel_with_a_conversation();
    app.settings.chat_enter_sends = true;
    drop(app.workspace.resize_viewport(1600.0));
    drop(app.show_channel(survivor, DurableChange::Navigation));
    let card = draft_chat_for_provider(&mut app, Provider::Claude);
    super::tests::chat_runtime_mut(&mut app, card)
        .replace_draft(text_editor::Content::with_text("Half a message"));
    drop(app.show_channel(doomed, DurableChange::Navigation));
    assert_eq!(app.durable.active_channel, Some(doomed));

    let mut window = Keyboard::new(&mut app);
    let question = window.app.handle_channel_ui(Channel::Delete(doomed));
    window.run(question);
    window.focus(&widget::Id::new("dialog.channel.confirm"));
    // What it asks the daemon for isn't run, and so nor is the focus that
    // moves with it.
    let (messages, heard) = window.deliver(Named::Enter);
    for message in messages.into_iter().chain([heard]) {
        drop(window.app.update(message));
    }
    assert_eq!(window.app.durable.active_channel, Some(survivor));
    assert_eq!(window.app.workspace.focused(), Some(card));
    window.focus(&card_control_id(card, "chat-composer"));

    let again = asks_for(&mut window, Named::Enter);
    assert!(again.contains(&"RequestKeyIgnored"), "{again:?}");
    assert!(!again.contains(&"Submit"), "{again:?}");

    chat_runtime(window.app, card).composer_rests.set(None);
    let later = asks_for(&mut window, Named::Enter);
    assert!(later.contains(&"Submit"), "{later:?}");
}

/// Only a key that answers or closes something rests the pane it leads to.
/// After a step between panes the next key is one of its own.
#[test]
fn a_step_between_panes_rests_no_key() {
    let mut app = context_inspector_test_app(false);
    live_chat_for_provider(&mut app, Provider::Claude, Some("left"));
    let right = live_chat_for_provider(&mut app, Provider::Codex, Some("right"));
    drop(app.workspace.resize_viewport(1600.0));
    let mut window = Keyboard::new(&mut app);
    for (key, rests) in [
        (Named::Tab, false),
        (Named::Enter, true),
        (Named::ArrowRight, false),
        (Named::Escape, true),
    ] {
        drop(window.deliver(key));
        let shown = window.app.focus_pane_keyboard(right);
        window.run(shown);
        let runtime = chat_runtime(window.app, right);
        assert_eq!(runtime.composer_keys_rest(), rests, "{key:?}");
        runtime.composer_rests.set(None);
    }
}

/// Escape closes the sidebar's search from the sidebar's own controls. Pressed
/// in a chat it is the chat's, and the search stays as it was.
#[test]
fn an_escape_pressed_in_a_chat_leaves_the_sidebars_search_open() {
    use crate::app::sidebar;
    let (mut app, card) = draft(Provider::Codex);
    super::new_chat_scope_tests::add_project(&mut app, "acme-api", "/workspace/acme-api");
    let toggle = sidebar::search_toggle_focus_id();
    let mut window = Keyboard::new(&mut app);
    window.update(Message::FocusProjectSearch);
    assert_eq!(window.focused(), Some(sidebar::search_focus_id()));

    let control = card_control_id(card, PERMISSION_PICKER_CONTROL);
    window.focus(&control);
    window.press(Named::Escape);
    assert!(window.app.sidebar_state.controls_expanded());
    assert_eq!(window.focused(), Some(control));

    window.focus(&toggle);
    window.press(Named::Escape);
    assert!(!window.app.sidebar_state.controls_expanded());
    assert_eq!(window.focused(), Some(toggle));
}

/// Opening the permission picker with its shortcut lands on the active
/// permission mode, or the first permission option when none is active yet,
/// rather than on Close. Tab, Shift+Tab and the arrows still reach every
/// option and Close, Enter chooses the focused option, and Escape closes and
/// returns focus to the composer.
#[test]
fn opening_permissions_with_shortcut_focuses_the_first_option_and_reaches_close() {
    use crate::app::tests::KeyPress;
    use crate::workspace_widget::GlobalShortcut;

    for (provider, first_mode) in [
        (Provider::Codex, "readOnly"),
        (Provider::Claude, "manual"),
        // A draft that already reports its mode opens on that mode.
        (Provider::Antigravity, "default"),
        (Provider::Muse, "auto"),
    ] {
        let mut app = context_inspector_test_app(false);
        let card = draft_chat_for_provider(&mut app, provider);
        drop(app.workspace.resize_viewport(1600.0));
        let composer = card_control_id(card, "chat-composer");
        let close = card_control_id(card, "chat-permission-close");
        let first = permissions::mode_control_id(card, first_mode);

        let mut window = Keyboard::new(&mut app);
        window.focus(&composer);
        window.update(Message::RunCommand(GlobalShortcut::ChatPermissions));
        assert!(chat_runtime(window.app, card).permission_picker);
        assert!(window.app.chat_picker_owns_keyboard());
        assert_eq!(window.focused(), Some(first.clone()), "{provider:?}");
        assert_ne!(window.focused(), Some(close.clone()), "{provider:?}");

        let ring = window
            .app
            .permission_picker_controls(chat_runtime(window.app, card));
        let start = ring
            .iter()
            .position(|id| *id == first)
            .expect("the first mode is in the ring");
        assert_eq!(ring.first(), Some(&close), "Close heads the traversal ring");

        let mut visited_tab = Vec::with_capacity(ring.len());
        for _ in 0..ring.len() {
            window.press(Named::Tab);
            visited_tab.push(window.focused().expect("a ring control keeps focus"));
        }
        let expected_forward: Vec<widget::Id> = ring[start + 1..]
            .iter()
            .chain(&ring[..=start])
            .cloned()
            .collect();
        assert_eq!(visited_tab, expected_forward, "Tab ({provider:?})");

        let shift_tab = KeyPress::named(Named::Tab).modifiers(keyboard::Modifiers::SHIFT);
        let mut visited_back = Vec::with_capacity(ring.len());
        for _ in 0..ring.len() {
            window.press_key(shift_tab.clone());
            visited_back.push(window.focused().expect("a ring control keeps focus"));
        }
        let expected_backward: Vec<widget::Id> = ring[..start]
            .iter()
            .rev()
            .chain(ring[start..].iter().rev())
            .cloned()
            .collect();
        assert_eq!(visited_back, expected_backward, "Shift+Tab ({provider:?})");

        for _ in 0..start {
            window.press(Named::ArrowUp);
        }
        assert_eq!(window.focused(), Some(close.clone()), "{provider:?}");
        window.press(Named::ArrowDown);
        assert_eq!(window.focused(), Some(ring[1].clone()), "{provider:?}");

        window.press(Named::Escape);
        assert!(!chat_runtime(window.app, card).permission_picker);
        assert_eq!(window.focused(), Some(composer.clone()), "{provider:?}");
        chat_runtime(window.app, card).composer_rests.set(None);

        // Reopening with the shortcut and pressing Enter selects the focused
        // permission option instead of closing the popover without choosing.
        window.update(Message::RunCommand(GlobalShortcut::ChatPermissions));
        assert_eq!(window.focused(), Some(first), "{provider:?}");
        window.press(Named::Enter);
        let runtime = chat_runtime(window.app, card);
        assert!(!runtime.permission_picker);
        assert_eq!(
            runtime.chosen_permission_mode(),
            Some(first_mode),
            "{provider:?}"
        );
        assert_eq!(window.focused(), Some(composer), "{provider:?}");
    }
}

/// Live chats with tabs, unlisted modes, mid-turn approvals, or a pointer-opened
/// permission popover also focus a meaningful permission control rather than
/// Close, while keeping Close and the page tabs reachable.
#[test]
fn opening_permissions_skips_close_across_tabs_approvals_unlisted_modes_and_clicks() {
    use crate::app::tests::KeyPress;
    use crate::workspace_widget::GlobalShortcut;

    // 1. Live Claude chat with page tabs and no reported mode yet focuses the
    // first mode, not Close or a page tab, and Shift+Tab still reaches both.
    {
        let mut app = context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("session"));
        drop(app.workspace.resize_viewport(1600.0));
        let snapshot = Arc::make_mut(&mut super::tests::chat_runtime_mut(&mut app, card).snapshot);
        snapshot.ready = true;
        snapshot.capabilities.permission_modes =
            vec!["default".into(), "acceptEdits".into(), "plan".into()];
        snapshot.permission_mode = None;

        let composer = card_control_id(card, "chat-composer");
        let close = card_control_id(card, "chat-permission-close");
        let first_mode = permissions::mode_control_id(card, "default");
        let shift_tab = KeyPress::named(Named::Tab).modifiers(keyboard::Modifiers::SHIFT);

        let mut window = Keyboard::new(&mut app);
        window.focus(&composer);
        window.update(Message::RunCommand(GlobalShortcut::ChatPermissions));
        assert_eq!(window.focused(), Some(first_mode));

        for expected in [
            permissions::page_control_id(card, permissions::Page::Environment),
            permissions::page_control_id(card, permissions::Page::Rules),
            permissions::page_control_id(card, permissions::Page::Blocked),
            close,
        ] {
            window.press_key(shift_tab.clone());
            assert_eq!(window.focused(), Some(expected));
        }

        window.press(Named::Escape);
        assert!(!chat_runtime(window.app, card).permission_picker);
        assert_eq!(window.focused(), Some(composer));
    }

    // 2. Live Codex chat running in a custom approval/sandbox pair not listed
    // among the quick modes focuses the first mode, not Close.
    {
        let mut app = context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Codex, Some("session"));
        drop(app.workspace.resize_viewport(1600.0));
        let snapshot = Arc::make_mut(&mut super::tests::chat_runtime_mut(&mut app, card).snapshot);
        snapshot.ready = true;
        snapshot.capabilities.permission_modes =
            vec!["readOnly".into(), "workspaceWrite".into(), "yolo".into()];
        snapshot.permission_mode = Some("never/workspace-write".into());

        let mut window = Keyboard::new(&mut app);
        window.focus(&card_control_id(card, "chat-composer"));
        window.update(Message::RunCommand(GlobalShortcut::ChatPermissions));
        assert_eq!(
            window.focused(),
            Some(permissions::mode_control_id(card, "readOnly"))
        );
    }

    // 3. During a Codex turn when modes wait for the turn to end, a pending
    // approval still takes initial focus ahead of Close.
    {
        let mut app = context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Codex, Some("session"));
        drop(app.workspace.resize_viewport(1600.0));
        let target = chat_runtime(&app, card).target;
        let allow = chat::Choice {
            id: "allow".into(),
            label: "Allow".into(),
            description: String::new(),
        };
        let deny = chat::Choice {
            id: "deny".into(),
            label: "Deny".into(),
            description: String::new(),
        };
        {
            let snapshot =
                Arc::make_mut(&mut super::tests::chat_runtime_mut(&mut app, card).snapshot);
            snapshot.ready = true;
            snapshot.busy = true;
            snapshot.capabilities.permission_modes =
                vec!["readOnly".into(), "workspaceWrite".into()];
            snapshot.permission_mode = Some("workspaceWrite".into());
            snapshot.requests = vec![chat::Request {
                kind: chat::RequestKind::Approval,
                id: "approval".into(),
                title: "Allow Bash?".into(),
                description: String::new(),
                fields: vec![],
                actions: vec![allow.clone(), deny],
                subject: None,
            }];
        }

        let composer = card_control_id(card, "chat-composer");
        let close = card_control_id(card, "chat-permission-close");
        let first_answer = view::answer_control_id(target, None, &allow);
        let mut window = Keyboard::new(&mut app);
        window.focus(&composer);
        window.update(Message::RunCommand(GlobalShortcut::ChatPermissions));
        assert_eq!(window.focused(), Some(first_answer));
        window.press(Named::ArrowUp);
        assert_eq!(window.focused(), Some(close));
        window.press(Named::Escape);
        assert!(!chat_runtime(window.app, card).permission_picker);
        assert_eq!(window.focused(), Some(composer));
    }

    // 4. Clicking the footer button and then pressing Enter or Home enters on
    // the first permission mode rather than Close.
    {
        let (mut app, card) = draft(Provider::Codex);
        let composer = card_control_id(card, "chat-composer");
        let read_only = permissions::mode_control_id(card, "readOnly");
        let workspace_write = permissions::mode_control_id(card, "workspaceWrite");
        let mut window = Keyboard::new(&mut app);
        window.focus(&composer);
        window.click(&card_control_id(card, PERMISSION_PICKER_CONTROL));
        assert_eq!(window.focused(), Some(composer.clone()));

        window.press(Named::Enter);
        assert_eq!(window.focused(), Some(read_only.clone()));
        window.press(Named::ArrowDown);
        assert_eq!(window.focused(), Some(workspace_write));
        window.press(Named::Home);
        assert_eq!(window.focused(), Some(read_only));
        window.press(Named::Escape);
        assert!(!chat_runtime(window.app, card).permission_picker);
        assert_eq!(window.focused(), Some(composer));
    }

    // 5. Between turns, with modes choosable and an approval pending above
    // them, Home goes to the top of the list (the approval), not down to the
    // first mode.
    {
        let mut app = context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Codex, Some("session"));
        drop(app.workspace.resize_viewport(1600.0));
        let target = chat_runtime(&app, card).target;
        let allow = chat::Choice {
            id: "allow".into(),
            label: "Allow".into(),
            description: String::new(),
        };
        let deny = chat::Choice {
            id: "deny".into(),
            label: "Deny".into(),
            description: String::new(),
        };
        {
            let snapshot =
                Arc::make_mut(&mut super::tests::chat_runtime_mut(&mut app, card).snapshot);
            snapshot.ready = true;
            snapshot.busy = false;
            snapshot.capabilities.permission_modes =
                vec!["readOnly".into(), "workspaceWrite".into()];
            snapshot.permission_mode = Some("workspaceWrite".into());
            snapshot.requests = vec![chat::Request {
                kind: chat::RequestKind::Approval,
                id: "approval".into(),
                title: "Allow Bash?".into(),
                description: String::new(),
                fields: vec![],
                actions: vec![allow.clone(), deny],
                subject: None,
            }];
        }

        let composer = card_control_id(card, "chat-composer");
        let workspace_write = permissions::mode_control_id(card, "workspaceWrite");
        let first_answer = view::answer_control_id(target, None, &allow);
        let mut window = Keyboard::new(&mut app);
        window.focus(&composer);
        window.update(Message::RunCommand(GlobalShortcut::ChatPermissions));
        assert_eq!(window.focused(), Some(workspace_write));
        window.press(Named::Home);
        assert_eq!(window.focused(), Some(first_answer));
        window.press(Named::Escape);
        assert!(!chat_runtime(window.app, card).permission_picker);
        assert_eq!(window.focused(), Some(composer));
    }
}
