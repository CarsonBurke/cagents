use super::*;

#[test]
fn settings_palette_release_commits_recent_panes_before_modal_capture() {
    for release_key in [false, true] {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let first = app.durable.cards[0].clone();
        let mut second = first.clone();
        second.id = CardId::new();
        let mut third = first.clone();
        third.id = CardId::new();
        let ids = [first.id, second.id, third.id];
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards = vec![first, second, third].into();
        durable.focused = Some(ids[2]);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.tab_history = crate::tab_history::TabHistory::from_recent([ids[2], ids[1], ids[0]]);
        let press = |key: keyboard::Key, physical, modifiers| Message::KeyEvent {
            event: keyboard::Event::KeyPressed {
                modified_key: key.clone(),
                key,
                physical_key: keyboard::key::Physical::Code(physical),
                location: keyboard::Location::Standard,
                modifiers,
                text: None,
                repeat: false,
            },
            captured: true,
        };
        let tab = || {
            press(
                keyboard::Key::Named(keyboard::key::Named::Tab),
                keyboard::key::Code::Tab,
                keyboard::Modifiers::CTRL,
            )
        };
        drop(app.update(tab()));
        assert_eq!(app.workspace.focused(), Some(ids[1]));
        assert!(app.tab_history.cycle_order().is_some());
        drop(app.update(press(
            keyboard::Key::Character("p".into()),
            keyboard::key::Code::KeyP,
            keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT,
        )));
        assert!(app.palette.is_open());
        let event = if release_key {
            keyboard::Event::KeyReleased {
                key: keyboard::Key::Named(keyboard::key::Named::Control),
                modified_key: keyboard::Key::Named(keyboard::key::Named::Control),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::ControlLeft),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
            }
        } else {
            keyboard::Event::ModifiersChanged(keyboard::Modifiers::empty())
        };
        drop(app.update(Message::KeyEvent {
            event,
            captured: true,
        }));
        assert!(app.palette.is_open());
        assert!(app.tab_history.cycle_order().is_none());
        drop(app.update(press(
            keyboard::Key::Named(keyboard::key::Named::Escape),
            keyboard::key::Code::Escape,
            keyboard::Modifiers::empty(),
        )));
        assert!(!app.palette.is_open());
        drop(app.update(tab()));
        assert_eq!(app.workspace.focused(), Some(ids[2]));
    }
}

#[test]
fn settings_capture_yields_to_a_current_form_dialog_and_resumes_after_escape() {
    let names = settings::ModifierNames::CURRENT;
    let recorded = format!("{}+{}+F8", names.control, names.alt);
    for filtering in [false, true] {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let field = SettingsField::ShortcutToggleProjects;
        drop(app.update_palette(if filtering {
            Action::FilterKey
        } else {
            Action::Record(field)
        }));
        let settings = app.settings.clone();
        let draft = app
            .settings_ui
            .draft
            .shortcut_value(Command::ToggleProjects)
            .unwrap()
            .to_owned();
        app.device_ui.open = true;
        let event = keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::F8),
            modified_key: keyboard::Key::Named(keyboard::key::Named::F8),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::F8),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::CTRL | keyboard::Modifiers::ALT,
            text: None,
            repeat: false,
        };
        drop(app.update(Message::KeyEvent {
            event: event.clone(),
            captured: false,
        }));
        assert!(app.device_ui.open);
        assert_eq!(app.palette.filtering_key, filtering);
        assert_eq!(app.palette.recording, (!filtering).then_some(field));
        assert!(app.palette.recording_error.is_none());
        assert_eq!(app.settings, settings);
        assert_eq!(
            app.settings_ui
                .draft
                .shortcut_value(Command::ToggleProjects)
                .unwrap(),
            draft
        );
        assert!(app.settings_ui.search.is_empty());
        drop(app.update(Message::KeyEvent {
            event: keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Escape),
                modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            },
            captured: false,
        }));
        assert!(!app.device_ui.open, "the visible form owns Escape");
        assert!(app.palette.is_open(), "covered capture was not cancelled");
        drop(app.update(Message::KeyEvent {
            event,
            captured: false,
        }));
        assert!(
            !app.palette.is_open(),
            "exposed capture accepts the fresh chord"
        );
        if filtering {
            assert_eq!(app.settings_ui.search, recorded);
            assert_eq!(app.settings, settings);
        } else {
            assert!(
                app.settings
                    .keyboard_shortcuts
                    .toggle_projects
                    .contains(&recorded)
            );
            assert!(app.settings_ui.invalid.is_empty());
        }
    }
}

#[test]
fn settings_recorder_and_key_filter_share_dispatch_character_normalization() {
    let event = |value: &str, physical, modifiers| keyboard::Event::KeyPressed {
        key: keyboard::Key::Character(value.into()),
        modified_key: keyboard::Key::Character(value.into()),
        physical_key: keyboard::key::Physical::Code(physical),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    };
    let modifiers =
        keyboard::Modifiers::CTRL | keyboard::Modifiers::ALT | keyboard::Modifiers::SHIFT;
    let names = settings::ModifierNames::CURRENT;
    let held = format!("{}+{}+{}", names.control, names.alt, names.shift);
    for (value, physical, key) in [
        ("л", keyboard::key::Code::KeyK, "K"),
        ("!", keyboard::key::Code::Digit1, "1"),
        (",", keyboard::key::Code::Comma, "Comma"),
        ("+", keyboard::key::Code::Equal, "Plus"),
    ] {
        let chord = format!("{held}+{key}");
        let chord = chord.as_str();
        let mut app = super::super::tests::context_inspector_test_app(false);
        let field = SettingsField::ShortcutToggleProjects;
        let pressed = event(value, physical, modifiers);
        let binding = settings::parse_shortcut(chord).unwrap();
        assert!(workspace_widget::shortcut_event_matches(binding, &pressed));
        drop(app.update_palette(Action::Record(field)));
        drop(
            app.palette_key_event(&pressed)
                .expect("recorder owns the key")
                .0,
        );
        assert!(app.palette.recording_error.is_none());
        assert!(
            app.settings
                .keyboard_shortcuts
                .toggle_projects
                .iter()
                .any(|chord| settings::parse_shortcut(chord).ok() == Some(binding))
        );
        drop(app.update_palette(Action::FilterKey));
        drop(
            app.palette_key_event(&pressed)
                .expect("pressed-key filter owns the key")
                .0,
        );
        assert_eq!(app.settings_ui.search, chord);
        assert!(!app.palette.filtering_key);
    }
    let mut app = super::super::tests::context_inspector_test_app(false);
    let field = SettingsField::ShortcutToggleProjects;
    let before = app.settings.keyboard_shortcuts.clone();
    drop(app.update_palette(Action::Record(field)));
    let numpad = event("1", keyboard::key::Code::Numpad1, modifiers);
    drop(app.palette_key_event(&numpad));
    assert!(
        app.palette
            .recording_error
            .as_ref()
            .is_some_and(|reason| reason.contains("number row"))
    );
    assert_eq!(app.settings.keyboard_shortcuts, before);
    assert_eq!(app.palette.recording, Some(field));
    let interrupt = event("с", keyboard::key::Code::KeyC, keyboard::Modifiers::CTRL);
    drop(
        app.palette_key_event(&interrupt)
            .expect("recorder owns the key")
            .0,
    );
    assert!(
        app.palette
            .recording_error
            .as_ref()
            .is_some_and(|reason| reason.contains("interrupts"))
    );
    assert_eq!(app.settings.keyboard_shortcuts, before);
    assert_eq!(app.palette.recording, Some(field));
}

#[test]
fn recorder_refuses_shell_controls_and_fixed_chords_before_editing_the_draft() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let field = SettingsField::ShortcutToggleProjects;
    let original = app
        .settings_ui
        .draft
        .shortcut_value(Command::ToggleProjects)
        .unwrap()
        .to_owned();
    let primary = settings::ModifierNames::CURRENT.primary;
    for (chord, reason) in [
        ("Ctrl+C".to_owned(), "interrupts"),
        ("Ctrl+Tab".to_owned(), "Cycle recent panes"),
        (format!("{primary}+="), "Increase font size"),
    ] {
        drop(app.update_palette(Action::Record(field)));
        drop(app.record_shortcut(field, chord.clone()));
        assert!(
            app.palette
                .recording_error
                .as_ref()
                .is_some_and(|error| error.contains(reason)),
            "{chord}"
        );
        assert_eq!(app.palette.recording, Some(field));
        assert_eq!(
            app.settings_ui
                .draft
                .shortcut_value(Command::ToggleProjects)
                .unwrap(),
            original
        );
    }
}

#[test]
fn cancelling_a_recording_cannot_reassign_its_conflict_from_key_filter_mode() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let original = app.settings.keyboard_shortcuts.clone();
    let field = SettingsField::ShortcutToggleProjects;
    let chord = app.settings.keyboard_shortcuts.command_palette[0].clone();
    drop(app.update_palette(Action::Record(field)));
    drop(app.record_shortcut(field, chord));
    assert!(app.palette.reassign.is_some());
    let escape = keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::Escape),
        modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    };
    drop(app.palette_key_event(&escape));
    assert!(app.palette.reassign.is_none());
    drop(app.update_palette(Action::FilterKey));
    assert!(app.palette.recording.is_none());
    assert!(app.palette.reassign.is_none());
    drop(app.update_palette(Action::Reassign));
    assert_eq!(app.settings.keyboard_shortcuts, original);
}

#[test]
fn reassign_preserves_chord_drafts_still_waiting_for_autosave() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let field = SettingsField::ShortcutToggleProjects;
    let chord = app.settings.keyboard_shortcuts.command_palette[0].clone();
    drop(app.queue_setting_input(field, String::new()));
    drop(app.queue_setting_input(
        SettingsField::ShortcutCommandPalette,
        format!("{chord}, Ctrl+Alt+Shift+P"),
    ));
    drop(app.update_palette(Action::Record(field)));
    drop(app.record_shortcut(field, chord.clone()));
    drop(app.update_palette(Action::Reassign));
    assert_eq!(app.settings.keyboard_shortcuts.toggle_projects, [chord]);
    assert_eq!(
        app.settings.keyboard_shortcuts.command_palette,
        ["Ctrl+Alt+Shift+P"]
    );
    assert!(app.settings_ui.pending.is_empty());
    assert!(app.settings_ui.invalid.is_empty());
}

#[test]
fn keyboard_reaches_and_activates_a_pending_reassign() {
    use iced::{
        Size,
        advanced::clipboard,
        mouse,
        runtime::user_interface::{Cache, UserInterface},
    };

    let mut app = super::super::tests::context_inspector_test_app(false);
    app.core.set_keyboard_nav(true);
    let field = SettingsField::ShortcutToggleProjects;
    let chord = app.settings.keyboard_shortcuts.command_palette[0].clone();
    drop(app.update(Message::Palette(Action::Record(field))));
    assert!(
        !app.core.keyboard_nav(),
        "the shell's own Tab traversal would move focus out of the recorder"
    );
    drop(app.record_shortcut(field, chord.clone()));
    assert!(app.palette.reassign.is_some());

    let press = |key: keyboard::key::Named, code, modifiers| keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(key),
        modified_key: keyboard::Key::Named(key),
        physical_key: keyboard::key::Physical::Code(code),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    };
    let enter = press(
        keyboard::key::Named::Enter,
        keyboard::key::Code::Enter,
        keyboard::Modifiers::empty(),
    );
    let mut messages = Vec::new();
    for modifiers in [keyboard::Modifiers::empty(), keyboard::Modifiers::SHIFT] {
        let tab = press(
            keyboard::key::Named::Tab,
            keyboard::key::Code::Tab,
            modifiers,
        );
        let (task, _) = app.palette_key_event(&tab).expect("the recorder owns Tab");
        assert!(
            app.palette.reassign.is_some(),
            "Tab moves toward Reassign instead of being recorded"
        );
        assert_eq!(app.palette.recording, Some(field));

        // Nothing is focused until the Tab's own task runs on the
        // recorder; Enter then reaches Reassign only if that task put
        // focus there.
        messages.clear();
        let surface = app.palette_surface().expect("recording surface");
        let mut renderer = super::super::tests::headless_renderer();
        let mut ui = UserInterface::build(
            surface,
            Size::new(600.0, 300.0),
            Cache::default(),
            &mut renderer,
        );
        apply_widget_operations(task, &mut ui, &renderer);
        ui.update(
            &[iced::Event::Keyboard(enter.clone())],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert!(
            matches!(messages.as_slice(), [Message::Palette(Action::Reassign)]),
            "Tab with {modifiers:?} then Enter requests the reassignment: {}",
            messages.len()
        );
    }
    assert!(app.palette_key_event(&enter).is_some());
    assert!(app.palette.reassign.is_some(), "Enter is not recorded");
    assert_eq!(app.palette.focus_return, Some(field));
    for message in messages {
        drop(app.update(message));
    }
    assert_eq!(
        app.palette.focus_return, None,
        "focus goes back to the row's Record button"
    );
    assert!(app.palette.recording.is_none());
    assert!(
        app.core.keyboard_nav(),
        "traversal returns once recording ends"
    );
    assert!(app.settings.keyboard_shortcuts.command_palette.is_empty());
    assert!(
        app.settings
            .keyboard_shortcuts
            .toggle_projects
            .contains(&chord)
    );
}

/// Runs the widget operations of `task`, as the runtime would, on `ui`.
fn apply_widget_operations(
    task: Task<Message>,
    ui: &mut iced::runtime::user_interface::UserInterface<
        '_,
        Message,
        cosmic::Theme,
        cosmic::Renderer,
    >,
    renderer: &cosmic::Renderer,
) {
    use iced::{advanced::widget::operation::Outcome, futures::StreamExt};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut stream = iced::runtime::task::into_stream(task).expect("a focus task");
    while let Some(action) = runtime.block_on(stream.next()) {
        if let iced::runtime::Action::Widget(operation) = action {
            let mut next = Some(operation);
            while let Some(mut operation) = next.take() {
                ui.operate(renderer, operation.as_mut());
                if let Outcome::Chain(chained) = operation.finish() {
                    next = Some(chained);
                }
            }
        }
    }
}

#[test]
fn cancelling_a_focused_reassign_returns_focus_to_its_record_button() {
    use iced::{
        Size,
        advanced::clipboard,
        mouse,
        runtime::user_interface::{Cache, UserInterface},
    };

    let mut app = super::super::tests::context_inspector_test_app(false);
    let field = SettingsField::ShortcutToggleProjects;
    let chord = app.settings.keyboard_shortcuts.command_palette[0].clone();
    drop(app.update(Message::Palette(Action::Record(field))));
    drop(app.record_shortcut(field, chord));
    let key = |key: keyboard::key::Named, code| keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(key),
        modified_key: keyboard::Key::Named(key),
        physical_key: keyboard::key::Physical::Code(code),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    };
    drop(app.palette_key_event(&key(keyboard::key::Named::Tab, keyboard::key::Code::Tab)));
    let (task, _) = app
        .palette_key_event(&key(
            keyboard::key::Named::Escape,
            keyboard::key::Code::Escape,
        ))
        .expect("the recorder owns Escape");
    assert!(app.palette.recording.is_none());

    // A list of Record buttons stands in for the settings page: only
    // the one for the cancelled row receives focus.
    let list: Element<'_, Message> = widget::column::with_children(
        [SettingsField::ShortcutCommandPalette, field]
            .into_iter()
            .map(|candidate| {
                widget::button::text("Record")
                    .id(settings_ui::record_shortcut_button(candidate))
                    .on_press(Message::Palette(Action::Record(candidate)))
                    .into()
            })
            .collect::<Vec<_>>(),
    )
    .into();
    let mut renderer = super::super::tests::headless_renderer();
    let mut ui = UserInterface::build(
        list,
        Size::new(600.0, 300.0),
        Cache::default(),
        &mut renderer,
    );
    apply_widget_operations(task, &mut ui, &renderer);
    let mut messages = Vec::new();
    ui.update(
        &[iced::Event::Keyboard(key(
            keyboard::key::Named::Enter,
            keyboard::key::Code::Enter,
        ))],
        mouse::Cursor::Unavailable,
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    assert!(
        matches!(messages.as_slice(), [Message::Palette(Action::Record(candidate))] if *candidate == field),
        "Enter activates the cancelled row's Record button"
    );
}

#[test]
fn recorder_reassigns_a_conflicting_optional_chord_atomically() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let field = SettingsField::ShortcutToggleProjects;
    let chord = app.settings.keyboard_shortcuts.command_palette[0].clone();
    drop(app.update_palette(Action::Record(field)));
    drop(app.record_shortcut(field, chord.clone()));
    assert!(app.palette.reassign.is_some());
    drop(app.update_palette(Action::Reassign));
    assert!(app.palette.recording.is_none());
    assert!(app.settings.keyboard_shortcuts.command_palette.is_empty());
    assert!(
        app.settings
            .keyboard_shortcuts
            .toggle_projects
            .contains(&chord)
    );
    assert!(app.settings_ui.invalid.is_empty());
    assert!(app.settings.clone().validate().is_ok());
}

/// The window forwards the press that opened the recorder to it.
#[test]
fn the_space_that_opens_a_recording_is_not_its_shortcut() {
    use cosmic::iced::advanced::widget::operation::focusable;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};

    let field = SettingsField::ShortcutToggleProjects;
    let space = |modifiers| {
        let key = keyboard::Key::Character(" ".into());
        keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Space),
            location: keyboard::Location::Standard,
            modifiers,
            text: Some(" ".into()),
            repeat: false,
        }
    };
    let release = {
        let key = keyboard::Key::Character(" ".into());
        keyboard::Event::KeyReleased {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Space),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
        }
    };
    let mut app = super::super::tests::context_inspector_test_app(true);
    let mut renderer = super::super::tests::headless_renderer();
    let button = widget::Id::unique();
    let mut ui = UserInterface::build(
        crate::interaction::window_input(
            widget::button::custom(crate::design::caption("Record"))
                .id(button.clone())
                .on_press(Message::Palette(Action::Record(field))),
            true,
        ),
        cosmic::iced::Size::new(200.0, 50.0),
        Cache::new(),
        &mut renderer,
    );
    ui.operate(&renderer, &mut focusable::focus::<()>(button));
    let mut send = |event: &keyboard::Event| {
        let mut messages = Vec::new();
        let _ = ui.update(
            &[cosmic::iced::Event::Keyboard(event.clone())],
            cosmic::iced::mouse::Cursor::Unavailable,
            &mut renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut messages,
        );
        messages
    };

    let opening = space(keyboard::Modifiers::empty());
    let messages = send(&opening);
    assert_eq!(messages.len(), 1, "it presses the button");
    for message in messages {
        drop(app.update(message));
    }
    drop(app.palette_key_event(&opening));
    assert_eq!(app.palette.recording, Some(field));
    assert_eq!(app.palette.recording_error, None);

    send(&release);
    drop(app.palette_key_event(&space(
        keyboard::Modifiers::CTRL | keyboard::Modifiers::ALT | keyboard::Modifiers::SHIFT,
    )));
    assert_eq!(app.palette.recording, None, "a later one is recorded");
    assert_eq!(app.palette.recording_error, None);
}
