/// A press of `key`, or a repeat of it held down.
fn press(key: cosmic::iced::keyboard::Key, repeat: bool) -> cosmic::iced::keyboard::Event {
    use cosmic::iced::keyboard;
    keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat,
    }
}

/// An Enter or Escape that rests does nothing pressed again or held down. Any
/// other press ends that, and a Space, which types, never rests.
#[test]
fn a_resting_key_does_nothing_until_another_is_pressed() {
    use super::{
        AnswerKey, answer_key_pressed_last, answer_key_rests, note_answer_key, rest_answer_key,
    };
    use cosmic::iced::keyboard::{self, Key, key::Named};
    use cosmic::iced::{Event, mouse};
    use std::time::Duration;

    let second_press = Duration::from_secs(60);
    let named = |key: Named| press(Key::Named(key), false);
    let note = |event: keyboard::Event| note_answer_key(&Event::Keyboard(event));

    for (key, other) in [(Named::Enter, Named::Escape), (Named::Escape, Named::Enter)] {
        note(named(key));
        assert!(!answer_key_rests(&named(key)), "nothing rested it");
        rest_answer_key(second_press);
        note(named(Named::Shift));
        note(named(key));
        assert!(answer_key_rests(&named(key)));
        assert!(!answer_key_rests(&named(other)));
        note(press(Key::Character("x".into()), false));
        assert!(!answer_key_rests(&named(key)), "typing ended it");
        assert_eq!(answer_key_pressed_last(), None);
    }

    // Once it is over, only the key still held down rests.
    note(named(Named::Enter));
    rest_answer_key(Duration::ZERO);
    assert!(!answer_key_rests(&named(Named::Enter)));
    assert!(answer_key_rests(&press(Key::Named(Named::Enter), true)));

    let space = press(Key::Character(" ".into()), false);
    note(space.clone());
    assert_eq!(answer_key_pressed_last(), Some(AnswerKey::Space));
    rest_answer_key(second_press);
    assert!(!answer_key_rests(&space));

    note(named(Named::Enter));
    note_answer_key(&Event::Mouse(mouse::Event::ButtonPressed(
        mouse::Button::Left,
    )));
    super::note_pointer_press();
    rest_answer_key(second_press);
    assert_eq!(answer_key_pressed_last(), None);
    assert!(!answer_key_rests(&named(Named::Enter)));
}

/// The window never sees the key an open menu takes. Pressed again right after
/// it, that key does nothing behind the menu, and in the menu it goes on
/// working.
#[test]
fn a_key_a_menu_took_does_nothing_behind_it_pressed_again() {
    use super::{answer_key_pressed_again, note_answer_key, rest_menu_key};
    use cosmic::iced::keyboard::{Key, key::Named};
    use cosmic::iced::{Event, mouse};
    use std::time::Duration;

    super::set_second_press_for_test(Duration::from_secs(60));
    let enter = Key::Named(Named::Enter);
    let escape = Key::Named(Named::Escape);
    let space = Key::Character(" ".into());
    let pressed = |key: &Key, repeat| Event::Keyboard(press(key.clone(), repeat));
    for (key, other) in [(&enter, &escape), (&escape, &enter), (&space, &enter)] {
        rest_menu_key(&pressed(key, false));
        rest_menu_key(&pressed(key, false));
        assert!(!answer_key_pressed_again(), "{key:?} in the menu");
        for repeat in [false, true] {
            note_answer_key(&pressed(key, repeat));
            assert!(answer_key_pressed_again(), "{key:?}, held {repeat}");
        }
        note_answer_key(&pressed(other, false));
        assert!(!answer_key_pressed_again(), "{other:?} after {key:?}");
        note_answer_key(&pressed(key, false));
        assert!(!answer_key_pressed_again(), "{key:?} after {other:?}");
    }

    rest_menu_key(&pressed(&enter, false));
    note_answer_key(&Event::Mouse(mouse::Event::ButtonPressed(
        mouse::Button::Left,
    )));
    note_answer_key(&pressed(&enter, false));
    assert!(!answer_key_pressed_again(), "after a click");

    // An arrow the menu took rests nothing.
    rest_menu_key(&pressed(&Key::Named(Named::ArrowDown), false));
    note_answer_key(&pressed(&enter, false));
    assert!(!answer_key_pressed_again(), "after an arrow");
}

/// A key that closed something is spent for as long as it is held down.
#[test]
fn a_key_that_closed_something_is_spent_until_the_next_press() {
    use super::{answer_key_spent, note_answer_key, spend_answer_key};
    use cosmic::iced::Event;
    use cosmic::iced::keyboard::{Key, key::Named};

    let note = |key: Named, repeat| {
        note_answer_key(&Event::Keyboard(press(Key::Named(key), repeat)));
    };
    note(Named::Escape, false);
    assert!(!answer_key_spent());
    spend_answer_key();
    note(Named::Escape, true);
    assert!(answer_key_spent());
    for next in [Named::Escape, Named::Enter] {
        spend_answer_key();
        note(next, false);
        assert!(!answer_key_spent(), "{next:?}");
    }

    note(Named::ArrowDown, false);
    spend_answer_key();
    assert!(!answer_key_spent(), "it closes nothing");
}

/// A key pressed a while ago is still the last press, and no longer what just
/// did something.
#[test]
fn an_answer_key_did_only_what_happened_right_after_it() {
    use super::{
        AnswerKey, age_answer_key_for_test, answer_key_pressed_last, answer_key_pressed_within,
        note_answer_key,
    };
    use cosmic::iced::Event;
    use cosmic::iced::keyboard::{Key, key::Named};
    use std::time::Duration;

    let second_press = Duration::from_secs(60);
    let escape = Some(AnswerKey::Escape);
    note_answer_key(&Event::Keyboard(press(Key::Named(Named::Escape), false)));
    assert_eq!(answer_key_pressed_within(second_press), escape);

    age_answer_key_for_test(second_press);
    assert_eq!(answer_key_pressed_within(second_press), None);
    assert_eq!(answer_key_pressed_last(), escape);
}

/// Whichever press came last, a key's or the pointer's or a finger's or
/// an assistive technology's action, and wherever it landed, is the one
/// noted; releases, motion and modifiers change nothing.
#[test]
fn notes_input_keeps_the_last_press_wherever_it_lands() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, keyboard, mouse, touch};
    use iced_accessibility::accesskit::{Action, ActionRequest, NodeId, TreeId};

    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut ui = UserInterface::build(
        super::notes_input(cosmic::iced::widget::Space::new().width(40).height(40)),
        Size::new(200.0, 200.0),
        Cache::new(),
        &mut renderer,
    );
    let mut send = |event: Event, at: Point| {
        let _ = ui.update(
            &[event],
            mouse::Cursor::Available(at),
            &mut renderer,
            &mut clipboard::Null,
            &mut Vec::<()>::new(),
        );
        super::pointer_pressed_last()
    };
    let key = |key: keyboard::Key| {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        })
    };
    let inside = Point::new(10.0, 10.0);
    let outside = Point::new(150.0, 150.0);
    let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));

    assert!(!super::pointer_pressed_last(), "nothing pressed yet");
    assert!(send(press.clone(), outside), "a click beyond the content");
    assert!(
        !send(
            key(keyboard::Key::Named(keyboard::key::Named::Tab)),
            outside
        ),
        "a key"
    );
    assert!(
        !send(
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            inside
        ),
        "a release is no press"
    );
    assert!(
        !send(
            Event::Mouse(mouse::Event::CursorMoved { position: inside }),
            inside
        ),
        "nor is motion"
    );
    assert!(
        send(
            Event::Touch(touch::Event::FingerPressed {
                id: touch::Finger(0),
                position: inside,
            }),
            inside
        ),
        "a finger"
    );
    assert!(
        send(
            Event::Keyboard(keyboard::Event::ModifiersChanged(
                keyboard::Modifiers::SHIFT
            )),
            inside
        ),
        "a modifier alone changes nothing"
    );
    assert!(!send(
        key(keyboard::Key::Named(keyboard::key::Named::Escape)),
        inside
    ));
    assert!(send(press, inside), "a click inside");
    assert!(
        !send(
            Event::A11y(
                cosmic::iced::advanced::widget::Id::from(7u64),
                ActionRequest {
                    action: Action::Click,
                    target_tree: TreeId::ROOT,
                    target_node: NodeId(7),
                    data: None,
                },
            ),
            outside
        ),
        "an assistive technology's click"
    );
}

/// A press where the keyboard was handed on may be meant for the control that
/// went. Once the reader moves or takes the pointer, they are where they chose.
#[test]
fn the_keyboard_is_handed_on_until_the_reader_moves() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::keyboard::{self, Key, key::Named};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Size, mouse};

    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut ui = UserInterface::build(
        super::notes_input(cosmic::iced::widget::Space::new().width(40).height(40)),
        Size::new(200.0, 200.0),
        Cache::new(),
        &mut renderer,
    );
    let key = |key: Key| {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        })
    };
    for (event, handed_on) in [
        (key(Key::Named(Named::Enter)), true),
        (key(Key::Character(" ".into())), true),
        (key(Key::Named(Named::Escape)), true),
        (key(Key::Named(Named::Shift)), true),
        (key(Key::Named(Named::Tab)), false),
        (key(Key::Named(Named::ArrowDown)), false),
        (
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            false,
        ),
    ] {
        super::note_keyboard_handed_on();
        let _ = ui.update(
            std::slice::from_ref(&event),
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut Vec::<()>::new(),
        );
        assert_eq!(super::keyboard_handed_on(), handed_on, "{event:?}");
    }
}

/// After a popover closed with the pointer, Tab moves on from its opener
/// as from focus there, without the opener being focused and ringed.
/// Shift+Tab goes back from it, either end wraps, and only the next
/// Tab uses the place: a press or any key but a modifier forgets it,
/// and a control already focused keeps the window's own traversal.
#[test]
fn tab_continues_from_a_pointer_closed_popovers_opener() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::advanced::widget::{Id, Operation, operation::focusable};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Length, Point, Rectangle, Size, keyboard, mouse};

    /// The focused control.
    #[derive(Default)]
    struct Focused(Option<Id>);
    impl Operation for Focused {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _: Rectangle,
            state: &mut dyn focusable::Focusable,
        ) {
            if state.is_focused() {
                assert!(self.0.is_none(), "more than one focused control");
                self.0 = id.cloned();
            }
        }
    }

    let ids = ["first", "opener", "last"].map(Id::new);
    // A disabled opener is no stop of its own, yet still a place.
    let overlay_control = Id::new("overlay");
    let view = |opener_enabled: bool, keyboard_nav: bool, overlay_open: bool| {
        let controls = cosmic::widget::row::with_children(
            ids.iter()
                .enumerate()
                .map(|(index, id)| {
                    cosmic::widget::button::custom(crate::design::caption("Control"))
                        .id(id.clone())
                        .width(Length::Fixed(80.0))
                        .on_press_maybe((index != 1 || opener_enabled).then_some(()))
                        .into()
                })
                .collect::<Vec<_>>(),
        );
        let mut surface = cosmic::widget::popover(controls);
        if overlay_open {
            surface = surface.popup(super::notes_input(
                cosmic::widget::button::custom(crate::design::caption("Overlay control"))
                    .id(overlay_control.clone())
                    .on_press(()),
            ));
        }
        super::window_input(surface, keyboard_nav)
    };
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let press = |key: keyboard::Key, modifiers: keyboard::Modifiers| {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        })
    };
    let tab = press(
        keyboard::Key::Named(keyboard::key::Named::Tab),
        keyboard::Modifiers::empty(),
    );
    let shift_tab = press(
        keyboard::Key::Named(keyboard::key::Named::Tab),
        keyboard::Modifiers::SHIFT,
    );
    // Each case starts from nothing focused, or from `focused`, sends
    // `events` in order, and reports where focus is after the last.
    let mut in_view =
        |opener_enabled, keyboard_nav, overlay_open, focused: Option<&Id>, events: &[Event]| {
            let mut ui = UserInterface::build(
                view(opener_enabled, keyboard_nav, overlay_open),
                Size::new(600.0, 100.0),
                Cache::new(),
                &mut renderer,
            );
            if let Some(focused) = focused {
                ui.operate(&renderer, &mut focusable::focus::<()>(focused.clone()));
            }
            for event in events {
                let _ = ui.update(
                    std::slice::from_ref(event),
                    mouse::Cursor::Available(Point::new(590.0, 90.0)),
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut Vec::new(),
                );
            }
            let mut found = Focused::default();
            ui.operate(&renderer, &mut found);
            found.0
        };
    let mut after =
        |focused: Option<&Id>, events: &[Event]| in_view(true, true, false, focused, events);
    let click = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    let [first, opener, last] = &ids;

    // As a popover's dismissal does after the click that closed it.
    assert_eq!(after(None, &[click.clone()]), None);
    let _ = crate::ui_controls::return_focus::<()>(opener.clone());
    assert!(super::pointer_pressed_last());
    assert_eq!(after(None, &[tab.clone()]), Some(last.clone()), "Tab");

    super::continue_tab_from(opener.clone());
    assert_eq!(
        after(None, &[shift_tab.clone()]),
        Some(first.clone()),
        "Shift+Tab"
    );
    super::continue_tab_from(last.clone());
    assert_eq!(after(None, &[tab.clone()]), Some(first.clone()), "wraps");
    super::continue_tab_from(first.clone());
    assert_eq!(
        after(None, &[shift_tab.clone()]),
        Some(last.clone()),
        "wraps back"
    );

    super::continue_tab_from(opener.clone());
    let shift = press(
        keyboard::Key::Named(keyboard::key::Named::Shift),
        keyboard::Modifiers::SHIFT,
    );
    assert_eq!(
        after(None, &[shift, tab.clone()]),
        Some(last.clone()),
        "a modifier alone keeps the place"
    );
    assert_eq!(after(None, &[tab.clone()]), None, "the place served once");

    super::continue_tab_from(opener.clone());
    assert_eq!(
        after(None, &[click, tab.clone()]),
        None,
        "a later click forgets it"
    );
    super::continue_tab_from(opener.clone());
    let escape = press(
        keyboard::Key::Named(keyboard::key::Named::Escape),
        keyboard::Modifiers::empty(),
    );
    assert_eq!(
        after(None, &[escape.clone(), tab.clone()]),
        None,
        "so does a key"
    );

    super::lead_tab_to(last.clone());
    assert_eq!(
        after(Some(first), &[tab.clone()]),
        Some(last.clone()),
        "Tab leads to what a shortcut showed, from whatever has focus"
    );
    super::lead_tab_to(last.clone());
    assert_eq!(
        after(Some(first), &[shift_tab.clone()]),
        Some(first.clone()),
        "Shift+Tab is the window's own"
    );
    super::lead_tab_to(last.clone());
    assert_eq!(
        after(Some(first), &[escape, tab.clone()]),
        Some(first.clone()),
        "and another key forgets it"
    );

    super::continue_tab_from(opener.clone());
    assert_eq!(
        after(Some(first), &[tab.clone()]),
        Some(first.clone()),
        "a focused control moves on by the window's own traversal"
    );
    assert_eq!(after(None, &[tab.clone()]), None, "which used up the place");

    super::continue_tab_from(opener.clone());
    let unfocused = Event::Window(cosmic::iced::window::Event::Unfocused);
    assert_eq!(
        after(None, &[unfocused, tab.clone()]),
        None,
        "leaving the window forgets it"
    );
    super::continue_tab_from(Id::new("closed with its pane"));
    assert_eq!(after(None, &[tab.clone()]), None, "a place no longer here");

    super::continue_tab_from(opener.clone());
    assert_eq!(
        in_view(false, true, false, None, &[tab.clone()]),
        Some(last.clone()),
        "disabled"
    );
    super::continue_tab_from(opener.clone());
    assert_eq!(
        in_view(false, true, false, None, &[shift_tab]),
        Some(first.clone()),
        "disabled, backwards"
    );

    super::continue_tab_from(opener.clone());
    assert_eq!(
        in_view(true, true, true, None, &[tab.clone()]),
        Some(last.clone()),
        "an unfocused overlay leaves traversal to the window"
    );
    super::continue_tab_from(opener.clone());
    assert_eq!(
        in_view(true, true, true, Some(&overlay_control), &[tab.clone()]),
        Some(overlay_control.clone()),
        "existing focus in an overlay takes precedence"
    );
    super::continue_tab_from(opener.clone());
    assert_eq!(
        in_view(true, false, false, None, &[tab.clone()]),
        None,
        "the saved opener cannot bypass disabled window traversal"
    );
    assert_eq!(in_view(true, true, false, None, &[tab]), None);
}

/// What a key opened gives the keyboard back to the control the key pressed,
/// so that control is known until the next press. A Space typed in a field, a
/// key that presses nothing and the pointer leave none.
#[test]
fn the_control_a_key_pressed_is_known_until_the_next_press() {
    use cosmic::iced::advanced::{
        clipboard,
        widget::{Id, operation::focusable},
    };
    use cosmic::iced::keyboard::{self, Key, key::Named};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, mouse};
    use iced_accessibility::accesskit::{Action, ActionRequest, NodeId, TreeId};

    let press = |key: Key, text: Option<&str>| {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: text.map(Into::into),
            repeat: false,
        })
    };
    let button = Id::new("button");
    let field = Id::new("field");
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut ui = UserInterface::build(
        super::window_input(
            cosmic::widget::row::with_children(vec![
                cosmic::widget::button::custom(crate::design::caption("Open"))
                    .id(button.clone())
                    .on_press(())
                    .into(),
                cosmic::widget::text_input("", "")
                    .id(field.clone())
                    .on_input(|_| ())
                    .width(100)
                    .into(),
                // A surface the keyboard is not in says nothing of the press.
                super::notes_input(cosmic::iced::widget::Space::new()),
            ]),
            true,
        ),
        Size::new(600.0, 100.0),
        Cache::new(),
        &mut renderer,
    );
    // The control known after `event` with `focused` holding the keyboard.
    let mut after = |focused: &Id, event: Event| {
        ui.operate(&renderer, &mut focusable::focus::<()>(focused.clone()));
        let _ = ui.update(
            &[event],
            mouse::Cursor::Available(Point::new(590.0, 90.0)),
            &mut renderer,
            &mut clipboard::Null,
            &mut Vec::new(),
        );
        super::key_pressed_control()
    };
    let space = || press(Key::Character(" ".into()), Some(" "));
    let enter = || press(Key::Named(Named::Enter), None);

    assert_eq!(after(&button, enter()), Some(button.clone()));
    assert_eq!(
        after(&button, press(Key::Named(Named::Shift), None)),
        Some(button.clone()),
        "a modifier alone changes nothing"
    );
    assert_eq!(
        after(&button, press(Key::Named(Named::ArrowDown), None)),
        None
    );
    assert_eq!(after(&button, space()), Some(button.clone()));
    assert_eq!(after(&field, space()), None, "typed, not pressed");
    let _ = after(&button, enter());
    assert_eq!(
        after(
            &button,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
        ),
        None,
        "the pointer's press"
    );
    let named = Id::from(7u64);
    let click = |action| {
        Event::A11y(
            named.clone(),
            ActionRequest {
                action,
                target_tree: TreeId::ROOT,
                target_node: NodeId(7),
                data: None,
            },
        )
    };
    assert_eq!(
        after(&button, click(Action::Click)),
        Some(named.clone()),
        "an assistive technology's"
    );
    assert_eq!(after(&button, click(Action::Focus)), None);
}

/// What a key chooses from the menu a key opened is the control's whose menu
/// it is, so that control is where the keyboard goes back to. Chosen with the
/// pointer, it is no key's.
#[test]
fn a_menu_a_key_opened_belongs_to_the_control_it_is_of() {
    use cosmic::iced::advanced::{
        clipboard,
        widget::{Id, operation::focusable},
    };
    use cosmic::iced::keyboard::{self, Key, key::Named};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, mouse, window};

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Open;
    impl cosmic::widget::menu::Action for Open {
        type Message = u8;
        fn message(&self) -> u8 {
            2
        }
    }

    let press = |key: Named| {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(key),
            modified_key: Key::Named(key),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        })
    };
    let thumbnail = Id::new("thumbnail");
    let click = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    for (last, chosen, known) in [
        (press(Named::Enter), vec![2], Some(thumbnail.clone())),
        (click, vec![], None),
    ] {
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut ui = UserInterface::build(
            super::window_input(
                super::context_menu(
                    cosmic::widget::button::custom(
                        cosmic::iced::widget::Space::new().width(100).height(40),
                    )
                    .id(thumbnail.clone())
                    .on_press(1_u8),
                    cosmic::widget::menu::items(
                        &std::collections::HashMap::new(),
                        vec![cosmic::widget::menu::Item::Button("Open", None, Open)],
                    ),
                ),
                true,
            ),
            Size::new(400.0, 400.0),
            Cache::new(),
            &mut renderer,
        );
        ui.operate(&renderer, &mut focusable::focus::<()>(thumbnail.clone()));
        let mut published = Vec::new();
        let frame = Event::Window(window::Event::RedrawRequested(std::time::Instant::now()));
        for event in [
            press(Named::ContextMenu),
            frame,
            press(Named::ArrowDown),
            last,
        ] {
            let _ = ui.update(
                &[event],
                mouse::Cursor::Available(Point::new(390.0, 390.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut published,
            );
        }
        assert_eq!(published, chosen);
        assert_eq!(super::key_pressed_control(), known);
    }
}

/// Space or Enter held on a menu's item chooses it once: its repeats neither
/// choose from the submenu it opened nor go on into what the item opened. The
/// window hears that a Space was a press, and that it ended in the menu.
#[test]
fn a_key_held_on_a_menu_item_chooses_once() {
    use cosmic::iced::advanced::{
        clipboard,
        widget::{Id, operation::focusable},
    };
    use cosmic::iced::keyboard::{self, Key, key::Named};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, event::Status, mouse, window};
    use cosmic::widget::menu::Item;

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Rename;
    impl cosmic::widget::menu::Action for Rename {
        type Message = u8;
        fn message(&self) -> u8 {
            2
        }
    }

    let physical_key =
        keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified);
    let press = |key: &Key, repeat| {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key.clone(),
            physical_key,
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat,
        })
    };
    let release = |key: &Key| {
        Event::Keyboard(keyboard::Event::KeyReleased {
            key: key.clone(),
            modified_key: key.clone(),
            physical_key,
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
        })
    };
    let row = Id::new("channel");
    let space = Key::Character(" ".into());
    for key in [space.clone(), Key::Named(Named::Enter)] {
        for folder in [false, true] {
            let rename = || Item::Button("Rename", None, Rename);
            let items = if folder {
                vec![Item::Folder("More", vec![rename()])]
            } else {
                vec![rename()]
            };
            let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let mut ui = UserInterface::build(
                super::window_input(
                    super::context_menu(
                        cosmic::widget::button::custom(
                            cosmic::iced::widget::Space::new().width(100).height(40),
                        )
                        .id(row.clone())
                        .on_press(1_u8),
                        cosmic::widget::menu::items(&std::collections::HashMap::new(), items),
                    ),
                    true,
                ),
                Size::new(800.0, 400.0),
                Cache::new(),
                &mut renderer,
            );
            ui.operate(&renderer, &mut focusable::focus::<()>(row.clone()));
            let mut published = Vec::new();
            let mut send = |event| {
                let (_, statuses) = ui.update(
                    &[event],
                    mouse::Cursor::Available(Point::new(790.0, 390.0)),
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut published,
                );
                (statuses == [Status::Captured], published.len())
            };
            let case = format!("{key:?}, in a submenu: {folder}");
            send(press(&Key::Named(Named::ContextMenu), false));
            send(Event::Window(window::Event::RedrawRequested(
                std::time::Instant::now(),
            )));
            send(press(&Key::Named(Named::ArrowDown), false));
            let chosen = usize::from(!folder);
            assert_eq!(send(press(&key, false)), (true, chosen), "{case}");
            assert_eq!(super::space_press_held(), key == space, "{case}");
            for _ in 0..2 {
                assert_eq!(send(press(&key, true)), (true, chosen), "{case}, held");
            }
            send(release(&key));
            assert!(!super::space_press_held(), "{case}, let go");
            if folder {
                assert_eq!(send(press(&key, false)), (true, 1), "{case}, again");
                send(release(&key));
            }
            assert_eq!(published, [2], "{case}");
        }
    }
}

/// Space presses the focused button wherever it is in the window, once however
/// long it is held, and stays a space in a field. Its repeats type nothing
/// where the press took the keyboard.
#[test]
fn space_presses_the_focused_control_and_types_in_a_field() {
    use cosmic::iced::advanced::{
        clipboard,
        widget::{Id, operation::focusable},
    };
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Size, event::Status, keyboard, mouse};

    #[derive(Clone, Debug, PartialEq)]
    enum Told {
        Pressed,
        Typed(String),
    }
    let space = |repeat| {
        let key = keyboard::Key::Character(" ".into());
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Space),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: Some(" ".into()),
            repeat,
        })
    };
    let ids = ["button", "disabled", "field"].map(Id::new);
    let [button, disabled, field] = &ids;
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    // Sends each key with the control it names focused.
    let mut told = |keys: &[(&Id, Event)]| {
        let mut ui = UserInterface::build(
            super::window_input(
                cosmic::widget::row::with_children(vec![
                    cosmic::widget::button::custom(crate::design::caption("Send"))
                        .id(button.clone())
                        .on_press(Told::Pressed)
                        .into(),
                    cosmic::widget::button::custom(crate::design::caption("Off"))
                        .id(disabled.clone())
                        .into(),
                    cosmic::widget::text_input("", "")
                        .id(field.clone())
                        .on_input(Told::Typed)
                        .width(100)
                        .into(),
                ]),
                true,
            ),
            Size::new(600.0, 100.0),
            Cache::new(),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let mut captured = Vec::new();
        for (id, event) in keys {
            ui.operate(&renderer, &mut focusable::focus::<()>((*id).clone()));
            let (_, statuses) = ui.update(
                std::slice::from_ref(event),
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            captured.push(statuses.first() == Some(&Status::Captured));
        }
        (messages, captured)
    };

    // Other tests press with Space at the same time, so that one is heard of
    // can be checked here, but not that none is.
    assert_eq!(
        told(&[(button, space(false))]),
        (vec![Told::Pressed], vec![true])
    );
    assert!(super::take_space_press(), "the application hears of it");
    assert_eq!(
        told(&[(button, space(false)), (field, space(true))]),
        (vec![Told::Pressed], vec![true, true]),
        "a held Space neither presses again nor types"
    );
    assert!(super::space_press_held(), "until it is let go");
    assert_eq!(
        told(&[(field, space(false))]),
        (vec![Told::Typed(" ".into())], vec![true])
    );
    assert!(!super::space_press_held(), "typing presses nothing");
    let (typed, captured) = told(&[(field, space(false)), (field, space(true))]);
    assert_eq!(
        (typed.len(), captured),
        (2, vec![true, true]),
        "held, it repeats"
    );
    assert_eq!(
        told(&[(disabled, space(false))]),
        (Vec::new(), vec![false]),
        "one that can't act leaves the key"
    );
}

/// The runtime never hears of a Tab the window answers itself, so the window
/// reports that one, and only that one.
#[test]
fn a_tab_that_continues_from_an_opener_is_reported() {
    use cosmic::iced::advanced::{clipboard, widget::Id};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Size, keyboard, mouse};

    let opener = Id::new("opener");
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut tab = || {
        let control = |id: Id| {
            cosmic::widget::button::custom(crate::design::caption("Control"))
                .id(id)
                .on_press("pressed")
                .into()
        };
        let mut ui = UserInterface::build(
            super::window_input_reporting_steps(
                cosmic::widget::row::with_children(vec![
                    control(opener.clone()),
                    control(Id::new("next")),
                ]),
                true,
                "stepped",
            ),
            Size::new(600.0, 100.0),
            Cache::new(),
            &mut renderer,
        );
        let key = keyboard::Key::Named(keyboard::key::Named::Tab);
        let mut messages = Vec::new();
        let _ = ui.update(
            &[Event::Keyboard(keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            })],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        messages
    };
    super::continue_tab_from(opener.clone());
    assert_eq!(tab(), ["stepped"]);
    assert!(tab().is_empty(), "the runtime's own Tab");
}

#[test]
fn latin_key_reads_latin_layouts_by_character_and_others_by_position() {
    use cosmic::iced::keyboard::{
        Key,
        key::{Code, Physical},
    };
    let read =
        |text: &str, code| super::latin_key(&Key::Character(text.into()), Physical::Code(code));
    // A Latin layout keeps its own letters, including a remapped one:
    // Dvorak's "o" sits where QWERTY has "s".
    assert_eq!(read("s", Code::KeyS), Some('s'));
    assert_eq!(read("S", Code::KeyS), Some('s'));
    assert_eq!(read("o", Code::KeyS), Some('o'));
    // Cyrillic and Greek letters fall back to the physical key.
    assert_eq!(read("ы", Code::KeyS), Some('s'));
    assert_eq!(read("Ы", Code::KeyS), Some('s'));
    assert_eq!(read("с", Code::KeyC), Some('c'));
    assert_eq!(read("σ", Code::KeyS), Some('s'));
    assert_eq!(
        super::latin_key(
            &Key::Named(cosmic::iced::keyboard::key::Named::Enter),
            Physical::Code(Code::Enter)
        ),
        None
    );
}

/// A menu's hint is the text form of the key caps a tooltip draws for
/// the same chord, so the two read as one shortcut.
#[test]
fn menu_hints_name_keys_as_their_key_caps_do() {
    let primary = cagents::settings::ModifierNames::CURRENT.primary;
    for chord in [
        format!("{primary}+Shift+T"),
        format!("{primary}+Comma"),
        "Ctrl+Alt+F5".to_owned(),
        "Alt+Shift+Left".to_owned(),
        format!("{primary}+PageDown"),
        "Ctrl+Tab".to_owned(),
        format!("{primary}+Shift+Space"),
    ] {
        let bind = crate::workspace_widget::menu_keybind(&chord).expect("a menu chord");
        assert_eq!(
            bind.to_string(),
            KeyChord::new(chord.as_str()).label(),
            "{chord}"
        );
    }
}

#[test]
fn native_menu_hints_use_effective_shortcut_configuration() {
    use cosmic::iced::keyboard::{Key, Modifiers};
    let chords = vec!["Ctrl+Alt+F5".to_owned(), "Ctrl+N".to_owned()];
    let bindings = menu_shortcuts([(chords.as_slice(), 7u8)]);
    assert_eq!(bindings.len(), 1);
    let (key, action) = bindings.iter().next().unwrap();
    assert_eq!(*action, 7);
    assert!(key.matches(
        Modifiers::CTRL | Modifiers::ALT,
        &Key::Named(cosmic::iced::keyboard::key::Named::F5),
        None
    ));
    assert!(!key.to_string().is_empty());
}

#[test]
fn pressed_tooltip_stays_hidden_until_pointer_leaves() {
    use cosmic::iced::advanced::{clipboard, renderer::Headless};
    let renderer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(Renderer::new(
            cosmic::iced::Font::default(),
            cosmic::iced::Pixels(14.0),
            Some("tiny-skia"),
        ))
        .unwrap();
    let mut element = tooltip(
        cosmic::widget::button::text("Settings").on_press(1u8),
        "Open settings",
    );
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(300.0, 100.0)),
    );
    let bounds = Rectangle::with_size(Size::new(300.0, 100.0));
    let pointer = mouse::Cursor::Available(node.bounds().center());
    let state = tree.state.downcast_mut::<State>();
    state.tip_open = true;
    state.tooltip = Animation::new(true).duration(HOVER_DURATION);
    state.entered = Some(Instant::now() - TOOLTIP_DELAY);
    let mut messages = Vec::new();
    for event in [
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        Event::Window(window::Event::RedrawRequested(
            Instant::now() + TOOLTIP_DELAY,
        )),
    ] {
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            pointer,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &bounds,
        );
        assert!(!tree.state.downcast_ref::<State>().tip_open);
        assert!(tree.state.downcast_ref::<State>().tip_suppressed.is_some());
    }
    // A context menu the press opened covers the control: the runtime
    // hands this layer an unavailable cursor while the pointer stays put.
    // Closing the menu returns the same position, which is not a re-entry.
    for (event, cursor) in [
        (
            Event::Mouse(mouse::Event::CursorMoved {
                position: node.bounds().center(),
            }),
            mouse::Cursor::Unavailable,
        ),
        (
            Event::Window(window::Event::RedrawRequested(
                Instant::now() + TOOLTIP_DELAY,
            )),
            mouse::Cursor::Unavailable,
        ),
        (
            Event::Window(window::Event::RedrawRequested(
                Instant::now() + TOOLTIP_DELAY * 2,
            )),
            pointer,
        ),
    ] {
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &bounds,
        );
        assert!(
            !tree.state.downcast_ref::<State>().tip_open,
            "a menu over the pressed control must not re-arm its tooltip"
        );
        assert!(tree.state.downcast_ref::<State>().tip_suppressed.is_some());
    }
    element.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::CursorLeft),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    assert!(tree.state.downcast_ref::<State>().tip_suppressed.is_none());
    for event in [
        Event::Mouse(mouse::Event::CursorMoved {
            position: node.bounds().center(),
        }),
        Event::Window(window::Event::RedrawRequested(
            Instant::now() + TOOLTIP_DELAY + Duration::from_millis(1),
        )),
    ] {
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            pointer,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &bounds,
        );
    }
    assert!(
        tree.state.downcast_ref::<State>().tip_open,
        "a fresh hover can show the tooltip again"
    );
}

#[test]
fn press_suppression_compares_against_the_last_position_before_it_was_hidden() {
    let control = Rectangle::new(Point::new(10.0, 10.0), Size::new(100.0, 20.0));
    let pressed = Point::new(20.0, 20.0);
    let released = Point::new(21.0, 20.0);
    let mut suppression = PressSuppression {
        at: Some(pressed),
        obscured: false,
    };
    // The right button is released a pixel away, then its menu opens.
    assert!(!suppression.released_by(mouse::Cursor::Available(released), Some(control)));
    assert!(!suppression.released_by(mouse::Cursor::Unavailable, Some(control)));
    assert!(
        !suppression.released_by(mouse::Cursor::Available(released), Some(control)),
        "a menu closing under the unmoved pointer keeps the tooltip hidden"
    );
    assert!(!suppression.released_by(mouse::Cursor::Unavailable, Some(control)));
    assert!(
        suppression.released_by(
            mouse::Cursor::Available(Point::new(90.0, 20.0)),
            Some(control)
        ),
        "returning elsewhere on the control after being hidden is a re-entry"
    );
}

#[test]
fn pressed_tooltip_returns_after_leaving_through_a_cursor_gate() {
    use cosmic::iced::advanced::clipboard;
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut element = tooltip(
        cosmic::widget::button::text("Settings").on_press(1u8),
        "Open settings",
    );
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(300.0, 100.0)),
    );
    let bounds = Rectangle::with_size(Size::new(300.0, 100.0));
    let control = node.bounds();
    let pressed = Point::new(control.x + 2.0, control.center_y());
    let returned = Point::new(control.x + control.width - 2.0, control.center_y());
    let start = Instant::now();
    let mut messages = Vec::new();
    // An ancestor that gates the cursor to its own region (a sidebar row
    // list, a scrollable) reports no position once the pointer leaves it,
    // so the control never sees a position outside itself.
    for (event, cursor) in [
        (
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            mouse::Cursor::Available(pressed),
        ),
        (
            Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(900.0, 900.0),
            }),
            mouse::Cursor::Unavailable,
        ),
        (
            Event::Mouse(mouse::Event::CursorMoved { position: returned }),
            mouse::Cursor::Available(returned),
        ),
        (
            Event::Window(window::Event::RedrawRequested(start + TOOLTIP_DELAY * 2)),
            mouse::Cursor::Available(returned),
        ),
    ] {
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &bounds,
        );
    }
    let state = tree.state.downcast_ref::<State>();
    assert!(state.tip_suppressed.is_none());
    assert!(
        state.tip_open,
        "returning to the control after leaving its region shows the tooltip"
    );
}

/// Gives or takes keyboard focus from every control an operation reaches.
struct SetFocus(bool);

impl Operation for SetFocus {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn focusable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if self.0 {
            state.focus();
        } else {
            state.unfocus();
        }
    }
}

/// What a focus tip's control goes through, in order.
#[derive(Clone)]
enum Step {
    /// Focus arrives or leaves without a key, as a click or a task gives it.
    Focus(bool),
    /// A key is pressed and released, after focus has moved.
    Key(cosmic::iced::keyboard::key::Named),
    /// The same with modifiers held for the press and let go before the key.
    Chord(
        cosmic::iced::keyboard::Modifiers,
        cosmic::iced::keyboard::key::Named,
    ),
    /// A key that types this text is pressed and released.
    Text(&'static str),
    /// The pointer moves this far, away from the control.
    Pointer(f32),
    /// The window gains or loses focus.
    Window(bool),
    /// The view scrolls the control out of sight, or back.
    Scrolled(bool),
    /// The pointer presses the control.
    Press,
    /// A frame this long after the test started.
    Frame(Duration),
}

/// Whether a settings button's tip is open after `steps`.
fn focus_tip(steps: &[Step]) -> bool {
    focus_tip_on(
        tooltip(
            cosmic::widget::button::text("Settings").on_press(1u8),
            "Open settings",
        ),
        steps,
    )
}

/// Whether `element`'s tip is open after `steps`.
fn focus_tip_on(mut element: Element<'_, u8>, steps: &[Step]) -> bool {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::keyboard::{self, Key, Location, Modifiers};
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(300.0, 100.0)),
    );
    let mut bounds = Rectangle::with_size(Size::new(300.0, 100.0));
    let start = Instant::now();
    let mut messages = Vec::new();
    // The pointer is elsewhere in the window throughout.
    let cursor = mouse::Cursor::Available(Point::new(600.0, 600.0));
    for step in steps {
        let events = match step {
            Step::Focus(focused) => {
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut SetFocus(*focused),
                );
                Vec::new()
            }
            Step::Key(_) | Step::Chord(..) | Step::Text(_) => {
                let modifiers = match step {
                    Step::Chord(modifiers, _) => *modifiers,
                    _ => Modifiers::empty(),
                };
                let key = match step {
                    Step::Key(named) | Step::Chord(_, named) => Key::Named(*named),
                    Step::Text(text) => Key::Character((*text).into()),
                    _ => unreachable!(),
                };
                vec![
                    Event::Keyboard(keyboard::Event::KeyPressed {
                        key: key.clone(),
                        modified_key: key.clone(),
                        physical_key: keyboard::key::Physical::Unidentified(
                            keyboard::key::NativeCode::Unidentified,
                        ),
                        location: Location::Standard,
                        modifiers,
                        text: None,
                        repeat: false,
                    }),
                    Event::Keyboard(keyboard::Event::KeyReleased {
                        key: key.clone(),
                        modified_key: key,
                        physical_key: keyboard::key::Physical::Unidentified(
                            keyboard::key::NativeCode::Unidentified,
                        ),
                        location: Location::Standard,
                        modifiers: Modifiers::empty(),
                    }),
                ]
            }
            Step::Press => {
                let on = mouse::Cursor::Available(node.bounds().center());
                for event in [
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                ] {
                    element.as_widget_mut().update(
                        &mut tree,
                        &event,
                        Layout::new(&node),
                        on,
                        &renderer,
                        &mut clipboard::Null,
                        &mut Shell::new(&mut messages),
                        &bounds,
                    );
                }
                Vec::new()
            }
            Step::Pointer(distance) => vec![Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(600.0 + distance, 600.0),
            })],
            Step::Scrolled(away) => {
                bounds.y = if *away { 500.0 } else { 0.0 };
                vec![Event::Mouse(mouse::Event::WheelScrolled {
                    delta: mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 },
                })]
            }
            Step::Window(focused) => vec![Event::Window(if *focused {
                window::Event::Focused
            } else {
                window::Event::Unfocused
            })],
            Step::Frame(after) => {
                vec![Event::Window(window::Event::RedrawRequested(
                    start + *after,
                ))]
            }
        };
        for event in events {
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                cursor,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &bounds,
            );
        }
    }
    tree.state.downcast_ref::<State>().tip_open
}

/// Tab onto a control shows its tooltip after a delay; focus no key
/// brought, a key acting on the control, Escape, the pointer and focus
/// leaving each keep or put it away (#5771).
#[test]
fn keyboard_focus_shows_a_controls_tooltip() {
    use Step::{Focus, Frame, Key, Pointer, Window};
    use cosmic::iced::keyboard::{Modifiers, key::Named};
    let settled = || Frame(Duration::ZERO);
    let late = || Frame(2 * FOCUS_TIP_DELAY);
    let later = || Frame(4 * FOCUS_TIP_DELAY);
    // libcosmic moves focus in a task after both of Tab's events.
    let tabbed = || [Key(Named::Tab), Focus(true), Frame(Duration::ZERO)];
    let after_tab = |rest: Vec<Step>| focus_tip(&[tabbed().into(), rest].concat());

    assert!(after_tab(vec![late()]), "Tab onto a control shows its tip");
    assert!(
        !after_tab(vec![Frame(TOOLTIP_DELAY * 3 / 2)]),
        "the tip waits longer than a resting pointer's"
    );
    assert!(
        !focus_tip(&[Focus(true), late()]),
        "focus a task gave shows nothing"
    );
    assert!(
        !focus_tip(&[Focus(true), Key(Named::ArrowDown), settled(), late()]),
        "a key after focus a task gave shows nothing"
    );
    assert!(
        !focus_tip(&[Step::Press, Focus(true), Key(Named::Tab), settled(), late()]),
        "a key after a click on the control shows nothing"
    );
    assert!(
        !focus_tip(&[Key(Named::Escape), Focus(true), settled(), late()]),
        "Escape that returns focus here shows nothing"
    );
    for modifiers in [Modifiers::ALT, Modifiers::CTRL, Modifiers::LOGO] {
        assert!(
            !focus_tip(&[
                Step::Chord(modifiers, Named::PageDown),
                Focus(true),
                settled(),
                late()
            ]),
            "a shortcut that opens a pane shows no tip on the control it focuses"
        );
    }
    assert!(
        focus_tip(&[
            Step::Chord(Modifiers::SHIFT, Named::Tab),
            Focus(true),
            settled(),
            late()
        ]),
        "Shift+Tab onto a control shows its tip"
    );
    assert!(
        !after_tab(vec![Key(Named::Tab), Focus(false), settled(), late()]),
        "focus passing through never flashes the tip"
    );
    for (name, key) in [
        ("Enter", Key(Named::Enter)),
        ("Escape", Key(Named::Escape)),
        ("Space", Step::Text(" ")),
        ("typing", Step::Text("a")),
    ] {
        assert!(
            !after_tab(vec![late(), key, later()]),
            "{name} on the focused control puts the tip away"
        );
    }
    assert!(
        after_tab(vec![Key(Named::Shift), late()]),
        "a modifier alone keeps the tip"
    );
    assert!(
        after_tab(vec![Pointer(2.0), late()]),
        "a pointer that barely moves keeps the tip"
    );
    assert!(
        !after_tab(vec![late(), Pointer(40.0), later()]),
        "the pointer takes over"
    );
    assert!(
        !after_tab(vec![late(), Key(Named::Tab), Focus(false), later()]),
        "focus a key moves away closes the tip"
    );
    assert!(
        !after_tab(vec![
            late(),
            Focus(false),
            later(),
            Frame(5 * FOCUS_TIP_DELAY)
        ]),
        "focus a task moves away closes the tip, on the frames that follow"
    );
    assert!(
        !after_tab(vec![late(), Step::Scrolled(true), later()]),
        "a control scrolled out of sight hides its tip"
    );
    assert!(
        after_tab(vec![
            late(),
            Step::Scrolled(true),
            later(),
            Step::Scrolled(false),
            later()
        ]),
        "the tip returns with its control"
    );
    assert!(
        !after_tab(vec![late(), Window(false), later()]),
        "the window losing focus hides the tip"
    );
    assert!(
        after_tab(vec![
            late(),
            Window(false),
            later(),
            Window(true),
            Frame(8 * FOCUS_TIP_DELAY)
        ]),
        "the window regaining focus shows the tip again"
    );
    assert!(
        after_tab(vec![
            Key(Named::Escape),
            Key(Named::Tab),
            Focus(false),
            settled(),
            Key(Named::Tab),
            Focus(true),
            Frame(Duration::ZERO),
            late(),
        ]),
        "focus returning by key shows the tip again"
    );
}

/// Focus on a disabled control opens its tip only when the tip says
/// why it is disabled: its ordinary tip offers what it can't do. Focus
/// aimed at one by id lands on it, as Tab passes it over (#5845).
#[test]
fn a_focused_disabled_control_shows_only_why() {
    use Step::{Focus, Frame, Key};
    use cosmic::iced::keyboard::key::Named;
    let steps = [
        Key(Named::Tab),
        Focus(true),
        Frame(Duration::ZERO),
        Frame(2 * FOCUS_TIP_DELAY),
    ];
    let disabled = || cosmic::widget::button::text("Settings");
    assert!(
        !focus_tip_on(tooltip(disabled(), "Open settings"), &steps),
        "a disabled control's name stays away"
    );
    assert!(
        focus_tip_on(disabled_tooltip(disabled(), "Sign in first"), &steps),
        "why it is disabled shows"
    );
    assert!(focus_tip(&steps), "an enabled control's tip shows");
}

/// Whether each tooltip an operation reaches shows its tip, in order.
struct TipsShown(Vec<bool>);

impl Operation for TipsShown {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(state) = state.downcast_ref::<State>() {
            self.0.push(state.tooltip.value());
        }
    }
}

/// Puts the time the pointer entered a tooltip, if an event since
/// `since` set it, at `at`.
struct Entered {
    since: Instant,
    at: Instant,
}

impl Operation for Entered {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(state) = state.downcast_mut::<State>()
            && state.entered.is_some_and(|entered| entered >= self.since)
        {
            state.entered = Some(self.at);
        }
    }
}

/// Several tooltips laid out in a 600 by 200 window, taking events.
/// Frames name their time and wait for it, so the time any other event
/// reads is on the same clock; the pointer enters at the last frame's
/// time, however long the step took.
struct Tips<'a> {
    element: Element<'a, u8>,
    tree: Tree,
    node: layout::Node,
    renderer: Renderer,
    start: Instant,
    /// The last frame's time.
    now: Duration,
    cursor: mouse::Cursor,
}

impl<'a> Tips<'a> {
    fn new(element: impl Into<Element<'a, u8>>) -> Self {
        let mut element = element.into();
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(600.0, 200.0)),
        );
        Self {
            element,
            tree,
            node,
            renderer,
            start: Instant::now(),
            now: Duration::ZERO,
            cursor: mouse::Cursor::Unavailable,
        }
    }

    /// The view is built again as `element`.
    fn rebuild(&mut self, element: impl Into<Element<'a, u8>>) {
        self.element = element.into();
        self.tree.diff(self.element.as_widget_mut());
        self.node = self.element.as_widget_mut().layout(
            &mut self.tree,
            &self.renderer,
            &layout::Limits::new(Size::ZERO, Size::new(600.0, 200.0)),
        );
    }

    fn send(&mut self, event: Event) -> Vec<u8> {
        self.send_with(event, &mut cosmic::iced::advanced::clipboard::Null)
    }

    /// Sends `event` with `clipboard`, returning what it published.
    fn send_with(&mut self, event: Event, clipboard: &mut dyn Clipboard) -> Vec<u8> {
        let mut messages = Vec::new();
        self.element.as_widget_mut().update(
            &mut self.tree,
            &event,
            Layout::new(&self.node),
            self.cursor,
            &self.renderer,
            clipboard,
            &mut Shell::new(&mut messages),
            &Rectangle::with_size(Size::new(600.0, 200.0)),
        );
        messages
    }

    fn operate(&mut self, operation: &mut dyn Operation) {
        self.element.as_widget_mut().operate(
            &mut self.tree,
            Layout::new(&self.node),
            &self.renderer,
            operation,
        );
    }

    /// The pointer moves to `at`, at the last frame's time.
    fn point(&mut self, at: Point) {
        let since = Instant::now();
        self.cursor = mouse::Cursor::Available(at);
        self.send(Event::Mouse(mouse::Event::CursorMoved { position: at }));
        self.operate(&mut Entered {
            since,
            at: self.start + self.now,
        });
    }

    /// `named` is pressed and released.
    fn key(&mut self, named: cosmic::iced::keyboard::key::Named) {
        use cosmic::iced::keyboard::{self, Key, Location, Modifiers};
        let key = Key::Named(named);
        let physical =
            keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified);
        self.send(Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key.clone(),
            physical_key: physical,
            location: Location::Standard,
            modifiers: Modifiers::empty(),
            text: None,
            repeat: false,
        }));
        self.send(Event::Keyboard(keyboard::Event::KeyReleased {
            key: key.clone(),
            modified_key: key,
            physical_key: physical,
            location: Location::Standard,
            modifiers: Modifiers::empty(),
        }));
    }

    /// Keyboard focus moves to the control `id`, as a task does.
    fn focus(&mut self, id: &'static str) {
        let mut focus = operation::focusable::focus::<()>(Id::new(id));
        self.operate(&mut focus);
    }

    /// A frame this long after the harness started.
    fn frame(&mut self, after: Duration) {
        self.now = after;
        std::thread::sleep((self.start + after).saturating_duration_since(Instant::now()));
        self.send(Event::Window(window::Event::RedrawRequested(
            self.start + after,
        )));
    }

    fn shown(&mut self) -> Vec<bool> {
        let mut shown = TipsShown(Vec::new());
        self.operate(&mut shown);
        shown.0
    }
}

/// An arrow in a keyboard list moves focus itself and takes the key, so
/// the tooltips in the list never see it. The row it reaches still opens
/// its tip, as Tab onto it would (#5845).
#[test]
fn an_arrow_in_a_keyboard_list_shows_the_reached_rows_tip() {
    use cosmic::iced::keyboard::key::Named;
    let row = |name: &'static str| {
        keyboard_list_row(tooltip(
            cosmic::widget::button::text(name)
                .id(Id::new(name))
                .on_press(1u8),
            name,
        ))
    };
    let mut tips = Tips::new(keyboard_list(
        widget::column::with_children(vec![row("first"), row("second")]),
        true,
    ));
    tips.focus("first");
    tips.key(Named::ArrowDown);
    tips.frame(Duration::ZERO);
    tips.frame(2 * FOCUS_TIP_DELAY);
    assert_eq!(tips.shown(), [false, true]);

    // At the end of the list, the arrow moves nothing, and the tip stays.
    tips.key(Named::ArrowDown);
    tips.frame(2 * FOCUS_TIP_DELAY + HOVER_DURATION);
    tips.frame(4 * FOCUS_TIP_DELAY);
    assert_eq!(tips.shown(), [false, true], "at the end of the list");

    tips.key(Named::ArrowUp);
    tips.frame(4 * FOCUS_TIP_DELAY + HOVER_DURATION);
    tips.frame(6 * FOCUS_TIP_DELAY);
    assert_eq!(tips.shown(), [true, false], "back up the list");
}

/// Page Down in a keyboard list goes as far as still shows the row it left,
/// and stops at the last.
#[test]
fn page_keys_step_a_keyboard_list_by_its_view() {
    use cosmic::iced::keyboard::key::Named;
    const NAMES: [&str; 8] = [
        "page.0", "page.1", "page.2", "page.3", "page.4", "page.5", "page.6", "page.7",
    ];
    let mut tips = Tips::new(
        widget::scrollable(keyboard_list(
            widget::column::with_children(
                NAMES
                    .iter()
                    .map(|name| {
                        keyboard_list_row(
                            widget::button::text(*name)
                                .id(Id::new(*name))
                                .on_press(1u8)
                                .height(Length::Fixed(50.0)),
                        )
                    })
                    .collect::<Vec<_>>(),
            ),
            true,
        ))
        .height(Length::Fixed(200.0)),
    );
    tips.focus(NAMES[0]);
    for (key, reached) in [
        (Named::PageDown, 3),
        (Named::PageDown, 6),
        (Named::PageDown, 7),
        (Named::PageDown, 7),
        (Named::PageUp, 4),
        (Named::PageUp, 1),
        (Named::PageUp, 0),
    ] {
        tips.key(key);
        assert_eq!(focused_controls(&mut tips), [Id::new(NAMES[reached])]);
    }
}

/// The Menu key and Shift+F10 ask for a row's menu while the row has the
/// keyboard, and for none while it offers none.
#[test]
fn a_rows_menu_opens_by_key_while_the_row_has_the_keyboard() {
    use cosmic::iced::keyboard::{self, Key, Location, Modifiers, key::Named};
    let press = |named, modifiers| {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(named),
            modified_key: Key::Named(named),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        })
    };
    let row = |menu| {
        row_menu(
            widget::button::text("Row")
                .id(Id::new("menu.row"))
                .on_press(1u8),
            menu,
        )
    };
    let mut tips = Tips::new(row(Some(2)));
    let menu_key = press(Named::ContextMenu, Modifiers::empty());
    assert!(tips.send(menu_key.clone()).is_empty(), "it has no keyboard");
    tips.focus("menu.row");
    assert_eq!(tips.send(menu_key.clone()), [2]);
    assert_eq!(tips.send(press(Named::F10, Modifiers::SHIFT)), [2]);
    assert!(tips.send(press(Named::F10, Modifiers::empty())).is_empty());
    tips.rebuild(row(None));
    assert!(tips.send(menu_key).is_empty());
}

/// With the pointer resting on one control and its tip open, Tab to
/// another opens that one's tip in its place; the pointer moving on
/// takes over again (#5845).
#[test]
fn one_tip_shows_at_a_time() {
    use cosmic::iced::keyboard::key::Named;
    let control = |name: &'static str| {
        tooltip(
            cosmic::widget::button::text(name)
                .id(Id::new(name))
                .on_press(1u8)
                .width(Length::Fixed(200.0)),
            name,
        )
    };
    let mut tips = Tips::new(widget::row::with_children(vec![
        control("pointed"),
        control("tabbed"),
    ]));
    let pointed = tips.node.children()[0].bounds().center();
    tips.point(pointed);
    // libcosmic moves focus in a task after both of Tab's events. The
    // pointer's tip opens sooner than focus's.
    tips.key(Named::Tab);
    tips.focus("tabbed");
    tips.frame(Duration::ZERO);
    tips.frame(TOOLTIP_DELAY * 3 / 2);
    assert_eq!(tips.shown(), [true, false], "the resting pointer's tip");

    tips.frame(2 * FOCUS_TIP_DELAY);
    tips.frame(2 * FOCUS_TIP_DELAY + HOVER_DURATION);
    assert_eq!(tips.shown(), [false, true], "Tab's tip takes its place");

    tips.point(pointed + Vector::new(20.0, 0.0));
    tips.frame(4 * FOCUS_TIP_DELAY);
    assert_eq!(tips.shown(), [true, false], "the pointer takes over");
}

/// With focus's tip open, a pointer that comes to rest on another
/// control without moving far, as when it arrives in the window, opens
/// that control's tip in its place. Focus's tip stays away after, until
/// focus moves on (#5845).
#[test]
fn a_pointer_tip_takes_the_place_of_an_open_focus_tip() {
    use cosmic::iced::keyboard::key::Named;
    let control = |name: &'static str| {
        tooltip(
            cosmic::widget::button::text(name)
                .id(Id::new(name))
                .on_press(1u8)
                .width(Length::Fixed(200.0)),
            name,
        )
    };
    let mut tips = Tips::new(widget::row::with_children(vec![
        control("pointed"),
        control("tabbed"),
    ]));
    tips.key(Named::Tab);
    tips.focus("tabbed");
    tips.frame(Duration::ZERO);
    tips.frame(2 * FOCUS_TIP_DELAY);
    assert_eq!(tips.shown(), [false, true], "focus's tip");

    let pointed = tips.node.children()[0].bounds().center();
    tips.point(pointed);
    tips.frame(2 * FOCUS_TIP_DELAY + TOOLTIP_DELAY * 3 / 2);
    assert_eq!(tips.shown(), [true, false], "the pointer's tip");

    tips.point(Point::new(900.0, 900.0));
    tips.frame(4 * FOCUS_TIP_DELAY);
    tips.frame(6 * FOCUS_TIP_DELAY);
    assert_eq!(tips.shown(), [false, false], "focus's tip stays away");
}

/// A row's own tip gives way to the tip of a mark or a button inside the row,
/// to the pointer and to the keyboard, and comes back on the row's title
/// (#6572).
#[test]
fn a_tip_inside_another_takes_its_place() {
    use cosmic::iced::keyboard::key::Named;
    let button = |name: &'static str, content: Element<'static, u8>| {
        cosmic::widget::button::custom(content)
            .id(Id::new(name))
            .on_press(1u8)
            .height(Length::Fixed(40.0))
    };
    let title = || widget::text("Channel").width(Length::Fixed(200.0));
    let row = tooltip(
        widget::row::with_children(vec![
            button("open", title().into()).into(),
            tooltip(
                button("status", widget::text("2 working").into()),
                "2 working",
            ),
        ]),
        "Channel\nOpen it",
    );
    let mut tips = Tips::new(row);
    let bounds = |tips: &Tips<'_>, child: usize| tips.node.children()[child].bounds().center();
    let (on_title, on_status) = (bounds(&tips, 0), bounds(&tips, 1));
    tips.point(on_title);
    tips.frame(2 * TOOLTIP_DELAY);
    assert_eq!(tips.shown(), [true, false], "the row's, on its title");
    tips.point(on_status);
    assert_eq!(tips.shown(), [false, false], "the row's goes at once");
    tips.frame(4 * TOOLTIP_DELAY);
    assert_eq!(tips.shown(), [false, true], "the status's alone");
    tips.point(on_title);
    tips.frame(6 * TOOLTIP_DELAY);
    assert_eq!(tips.shown(), [true, false], "the row's again");
    tips.point(Point::new(590.0, 190.0));

    let reached = |tips: &mut Tips<'_>, id: &'static str, from: Duration| {
        // The clock first: focus is a key's doing only just after the key.
        tips.frame(from);
        tips.key(Named::Tab);
        tips.focus(id);
        tips.frame(from);
        tips.frame(from + 2 * FOCUS_TIP_DELAY);
        tips.shown()
    };
    let from = 10 * TOOLTIP_DELAY;
    assert_eq!(reached(&mut tips, "status", from), [false, true]);
    let from = from + 4 * FOCUS_TIP_DELAY;
    assert_eq!(reached(&mut tips, "open", from), [true, false]);
}

/// A row whose mark has nothing to say, or whose button is unavailable, says
/// its own words there too.
#[test]
fn a_control_inside_without_a_tip_to_show_leaves_the_rows_open() {
    let row = |inner: Element<'static, u8>| {
        let open = cosmic::widget::button::text("Channel")
            .on_press(1u8)
            .width(Length::Fixed(100.0));
        tooltip(
            widget::row::with_children(vec![open.into(), inner]),
            "Channel",
        )
    };
    let button = |press: Option<u8>| {
        cosmic::widget::button::text("Status")
            .on_press_maybe(press)
            .width(Length::Fixed(100.0))
    };
    for inner in [
        tipless_tooltip(button(Some(1))),
        tooltip(button(None), "Open the status"),
    ] {
        let mut tips = Tips::new(row(inner));
        let at = tips.node.children()[1].bounds().center();
        tips.point(at);
        tips.frame(2 * TOOLTIP_DELAY);
        assert_eq!(tips.shown(), [true, false]);
    }
}

/// A menu's control with the pointer resting on it puts its tip away when a
/// shortcut opens the menu, and shows it again once the menu has closed.
#[test]
fn a_menus_control_shows_no_tip_over_its_open_menu() {
    let control = |open: bool| {
        menu_tooltip_above(
            cosmic::widget::button::text("Default").on_press(1u8),
            "Choose permissions",
            open,
        )
    };
    let mut tips = Tips::new(control(false));
    tips.point(tips.node.bounds().center());
    tips.frame(2 * TOOLTIP_DELAY);
    assert_eq!(tips.shown(), [true], "while the menu is closed");

    tips.rebuild(control(true));
    tips.frame(4 * TOOLTIP_DELAY);
    assert_eq!(tips.shown(), [false], "while it is open");

    tips.rebuild(control(false));
    tips.frame(5 * TOOLTIP_DELAY);
    tips.frame(8 * TOOLTIP_DELAY);
    assert_eq!(tips.shown(), [true], "once it has closed");
}

/// A focused control that a rebuilt view disables keeps focus, and puts
/// its tip away: it offers what the control can't do now (#5845).
#[test]
fn a_focused_control_disabled_by_a_rebuild_puts_its_tip_away() {
    use cosmic::iced::keyboard::key::Named;
    let settings = |enabled: bool| {
        tooltip(
            cosmic::widget::button::text("Settings")
                .id(Id::new("settings"))
                .on_press_maybe(enabled.then_some(1u8)),
            "Open settings",
        )
    };
    let mut tips = Tips::new(settings(true));
    tips.key(Named::Tab);
    tips.focus("settings");
    tips.frame(Duration::ZERO);
    tips.frame(2 * FOCUS_TIP_DELAY);
    assert_eq!(tips.shown(), [true], "while enabled");

    tips.rebuild(settings(false));
    tips.frame(2 * FOCUS_TIP_DELAY + HOVER_DURATION);
    assert_eq!(tips.shown(), [false], "once disabled");
}

/// Whether `element`'s tip opens for a pointer resting on it, pressing
/// it first when `press`.
fn tip_opens(mut element: Element<'_, u8>, press: bool) -> bool {
    use cosmic::iced::advanced::clipboard;
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(300.0, 100.0)),
    );
    let bounds = Rectangle::with_size(Size::new(300.0, 100.0));
    let pointer = node.bounds().center();
    let mut messages = Vec::new();
    let mut events = vec![Event::Mouse(mouse::Event::CursorMoved {
        position: pointer,
    })];
    if press {
        events.push(Event::Mouse(mouse::Event::ButtonPressed(
            mouse::Button::Left,
        )));
    }
    events.push(Event::Window(window::Event::RedrawRequested(
        Instant::now() + 2 * TOOLTIP_DELAY,
    )));
    for event in events {
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(pointer),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &bounds,
        );
    }
    // A control without a tooltip has none to open.
    match &tree.state {
        tree::State::Some(state) => state
            .downcast_ref::<State>()
            .is_some_and(|state| state.tip_open),
        tree::State::None => false,
    }
}

/// A tooltip that names a control hides on a disabled one, whose name is
/// no longer an offer, and a disabled checkbox is one: it has no
/// `on_toggle` (#3514). A tooltip that says why a control is disabled
/// shows on it, even after a press, which is when the reason is wanted.
#[test]
fn disabled_checkboxes_hide_name_tips_and_show_disabled_reasons() {
    let checkbox = || crate::ui_controls::field::checkbox::<u8>(false).label("Selection");
    assert!(
        tip_opens(
            tooltip(checkbox().on_toggle(|_| 1), "Search the selection"),
            false
        ),
        "an enabled checkbox shows its tip"
    );
    assert!(
        !tip_opens(
            tooltip(checkbox().on_toggle(|_| 1), "Search the selection"),
            true
        ),
        "pressing an enabled checkbox puts its tip away"
    );
    assert!(
        !tip_opens(tooltip(checkbox(), "Search the selection"), false),
        "a disabled checkbox hides its name tip"
    );
    for press in [false, true] {
        assert!(
            tip_opens(disabled_tooltip(checkbox(), "Select text first"), press),
            "a disabled checkbox shows why it is disabled (pressed: {press})"
        );
    }
    let button = || cosmic::widget::button::text("Refresh");
    assert!(!tip_opens(tooltip(button(), "Refresh"), false));
    assert!(tip_opens(
        disabled_tooltip(button(), "Opening agent…"),
        true
    ));
}

/// A disabled icon button hides the tooltip that names it, unless it was
/// given a reason, which shows on it while disabled and gives way to the
/// name once it can be pressed again.
#[test]
fn a_disabled_icon_button_shows_its_reason_rather_than_its_name() {
    use crate::ui_controls::{Icon, icon_button};
    let control = |enabled: bool, reason: bool| -> Element<'static, u8> {
        let mut control =
            icon_button(Icon::Edit, "Edit draft comment").on_press_maybe(enabled.then_some(1));
        if reason {
            control = control.disabled_reason("Wait for the GitHub write to finish");
        }
        control.into()
    };
    assert!(
        tip_opens(control(true, false), false),
        "enabled, it is named"
    );
    assert!(
        tip_opens(control(true, true), false),
        "a reason doesn't hide the name"
    );
    assert!(
        !tip_opens(control(false, false), false),
        "disabled without a reason"
    );
    for press in [false, true] {
        assert!(
            tip_opens(control(false, true), press),
            "disabled with a reason (pressed: {press})"
        );
    }
}

/// A text button has no tooltip while it can be pressed, as its label
/// names it; while disabled, a reason given for it shows, even after a
/// press, which is when it is wanted.
#[test]
fn a_disabled_text_button_shows_its_reason() {
    use crate::ui_controls::button;
    let control = |enabled: bool, reason: bool| -> Element<'static, u8> {
        let mut control =
            button::secondary("Add rule for this chat").on_press_maybe(enabled.then_some(1));
        if reason {
            control = control.disabled_reason("Type a rule first");
        }
        control.into()
    };
    let opened = TIPS_OPENED.get();
    assert!(!tip_opens(control(true, true), false), "enabled");
    assert_eq!(
        TIPS_OPENED.get(),
        opened,
        "an enabled button's empty tip counts as no tip opening"
    );
    assert!(
        !tip_opens(control(false, false), false),
        "disabled without a reason"
    );
    for press in [false, true] {
        assert!(
            tip_opens(control(false, true), press),
            "disabled with a reason (pressed: {press})"
        );
    }
}

/// An icon button kept a Tab stop while disabled says why on its tooltip,
/// so that tooltip opens to the pointer; a plain disabled icon button's
/// tooltip only names what it can't do now, and stays away.
#[test]
fn a_disabled_focus_stop_icon_button_shows_its_reason() {
    use crate::ui_controls::{Icon, icon_button};
    let reason = || RichTip::new("Can’t push").note("This branch’s upstream couldn’t be read.");
    for press in [false, true] {
        assert!(
            tip_opens(icon_button(Icon::Push, reason()).focus_stop().into(), press),
            "pressed: {press}"
        );
    }
    assert!(!tip_opens(icon_button(Icon::Push, reason()).into(), false));
    assert!(tip_opens(
        icon_button(Icon::Push, "Push")
            .focus_stop()
            .on_press(1)
            .into(),
        false
    ));
}

/// A Work list row is a `button::custom` holding tooltip-bearing
/// controls; the tooltip must open at the control, with the camera
/// translation of an enclosing workspace card applied once.
#[test]
fn tooltips_inside_an_offset_button_anchor_to_their_control() {
    use cosmic::iced::advanced::clipboard;
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let screen = Size::new(600.0, 400.0);
    let control = Size::new(24.0, 24.0);
    let mut element: Element<'_, u8> = widget::container(
        widget::button::custom(
            widget::row::with_children(vec![
                cosmic::iced::widget::Space::new()
                    .width(100)
                    .height(24)
                    .into(),
                tooltip(
                    cosmic::iced::widget::Space::new()
                        .width(control.width)
                        .height(control.height),
                    "Card actions",
                ),
            ])
            .spacing(8),
        )
        .padding(10)
        .on_press(1),
    )
    .padding(cosmic::iced::Padding {
        left: 140.0,
        top: 90.0,
        ..cosmic::iced::Padding::ZERO
    })
    .into();
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, screen),
    );
    let anchor = Rectangle::new(Point::new(140.0 + 10.0 + 100.0 + 8.0, 90.0 + 10.0), control);
    let start = Instant::now();
    let viewport = Rectangle::with_size(screen);
    for event in [
        Event::Mouse(mouse::Event::CursorMoved {
            position: anchor.center(),
        }),
        Event::Window(window::Event::RedrawRequested(start + TOOLTIP_DELAY * 2)),
    ] {
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(anchor.center()),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &viewport,
        );
    }
    for camera in [Vector::ZERO, Vector::new(-60.0, 35.0)] {
        let mut overlay = element
            .as_widget_mut()
            .overlay(&mut tree, Layout::new(&node), &renderer, &viewport, camera)
            .expect("hovering past the delay opens the tooltip");
        // An overlay group spans the screen; the surface is its child.
        let tip = overlay
            .as_overlay_mut()
            .layout(&renderer, screen)
            .children()[0]
            .bounds();
        let anchor = anchor + camera;
        assert!(
            (tip.center_x() - anchor.center_x()).abs() < 0.5
                && (tip.y - (anchor.y + anchor.height + TIP_GAP)).abs() < 0.5,
            "tooltip {tip:?} is not beneath its control {anchor:?}"
        );
    }
}

/// A rail the height of its pane: its tooltip opens at its leading side,
/// level with the pointer, not above it at the top of the window.
#[test]
fn a_tooltip_beside_a_tall_control_opens_level_with_the_pointer() {
    use cosmic::iced::advanced::clipboard;
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let screen = Size::new(600.0, 800.0);
    let rail = Rectangle::new(Point::new(540.0, 40.0), Size::new(40.0, 740.0));
    let mut element: Element<'_, u8> = widget::container(tooltip_beside(
        cosmic::iced::widget::Space::new()
            .width(rail.width)
            .height(rail.height),
        "Finished · 4 in Work\nShow inspector",
    ))
    .padding(cosmic::iced::Padding {
        left: rail.x,
        top: rail.y,
        ..cosmic::iced::Padding::ZERO
    })
    .into();
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, screen),
    );
    let pointer = Point::new(rail.center_x(), 420.0);
    let start = Instant::now();
    let viewport = Rectangle::with_size(screen);
    for event in [
        Event::Mouse(mouse::Event::CursorMoved { position: pointer }),
        Event::Window(window::Event::RedrawRequested(start + TOOLTIP_DELAY * 2)),
    ] {
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(pointer),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &viewport,
        );
    }
    for camera in [Vector::ZERO, Vector::new(-60.0, 35.0)] {
        let mut overlay = element
            .as_widget_mut()
            .overlay(&mut tree, Layout::new(&node), &renderer, &viewport, camera)
            .expect("hovering past the delay opens the tooltip");
        // With no overlay of its control's to group with, the tooltip
        // is the overlay.
        let tip = overlay.as_overlay_mut().layout(&renderer, screen).bounds();
        let rail = rail + camera;
        assert!(
            (tip.x + tip.width - (rail.x - TIP_GAP)).abs() < 0.5,
            "tooltip {tip:?} is not at the leading side of {rail:?}"
        );
        assert!(
            (tip.center_y() - (pointer.y + camera.y)).abs() < 0.5,
            "tooltip {tip:?} is not level with the pointer at {pointer:?}"
        );
    }
}

use super::*;
#[test]
fn an_exclusive_chooser_narrower_than_its_base_hides_the_base_from_the_pointer() {
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let bounds = Rectangle::with_size(Size::new(400.0, 200.0));
    // Only the gutter beside the narrower chooser lies over the base.
    let gutter = mouse::Cursor::Available(Point::new(390.0, 100.0));
    for (front, expected) in [
        (None, mouse::Interaction::Pointer),
        (
            Some(
                widget::container(cosmic::iced::widget::Space::new())
                    .width(300)
                    .height(Length::Fill)
                    .into(),
            ),
            mouse::Interaction::None,
        ),
    ] {
        let mut element: Element<'_, u8> = exclusive_layer(
            widget::button::custom(cosmic::iced::widget::Space::new())
                .width(Length::Fill)
                .height(Length::Fill)
                .on_press(1)
                .into(),
            front,
        );
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, bounds.size()),
        );
        assert_eq!(
            element.as_widget().mouse_interaction(
                &tree,
                Layout::new(&node),
                gutter,
                &bounds,
                &renderer,
            ),
            expected
        );
    }
}

/// The controls holding keyboard focus in a harness's view, by ID.
fn focused_controls(tips: &mut Tips<'_>) -> Vec<Id> {
    struct Focused(Vec<Id>);
    impl Operation for Focused {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused() {
                self.0.extend(id.cloned());
            }
        }
    }
    let mut focused = Focused(Vec::new());
    tips.operate(&mut focused);
    focused.0
}

/// Tab and Shift+Tab wrap within a form scope rather than reaching the
/// controls behind it, while the arrows stay with whatever is focused,
/// as they would in a text field (#7381).
#[test]
fn a_form_scope_keeps_tab_inside_and_leaves_the_arrows_alone() {
    use cosmic::iced::keyboard::{self, Key, Location, Modifiers, key::Named};
    let field = |name: &'static str| {
        widget::text_input("", "")
            .id(Id::new(name))
            .on_input(|_| 0u8)
    };
    let button = |name: &'static str| widget::button::text(name).id(Id::new(name)).on_press(1u8);
    let mut tips = Tips::new(widget::column::with_children(vec![
        button("form-scope.behind").into(),
        form_focus_scope(widget::column::with_children(vec![
            field("form-scope.field").into(),
            button("form-scope.run").into(),
        ])),
    ]));
    tips.focus("form-scope.run");
    tips.key(Named::Tab);
    assert_eq!(
        focused_controls(&mut tips),
        [Id::new("form-scope.field")],
        "Tab past the last control wraps to the first"
    );
    let shift_tab = |modifiers| {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(Named::Tab),
            modified_key: Key::Named(Named::Tab),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Tab),
            location: Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        })
    };
    tips.send(shift_tab(Modifiers::SHIFT));
    assert_eq!(
        focused_controls(&mut tips),
        [Id::new("form-scope.run")],
        "Shift+Tab before the first control wraps to the last"
    );
    tips.key(Named::ArrowRight);
    tips.key(Named::ArrowLeft);
    assert_eq!(
        focused_controls(&mut tips),
        [Id::new("form-scope.run")],
        "the arrows move no focus in a form"
    );
}

/// While the front of a layer holds focus, as the open palette does, a
/// press on a field beneath it leaves the front's field focused; without
/// it, the press gives the field beneath the caret (#7381).
#[test]
fn a_press_beneath_a_focus_holding_layer_leaves_the_front_its_focus() {
    for holds_focus in [true, false] {
        let mut tips = Tips::new(focus_holding_layer(
            widget::column::with_children(vec![
                widget::text_input("", "")
                    .id(Id::new("holding.find"))
                    .on_input(|_| 0u8)
                    .into(),
            ])
            .into(),
            // The front's field lies below the one beneath it.
            widget::container(
                widget::text_input("", "")
                    .id(Id::new("holding.query"))
                    .on_input(|_| 0u8),
            )
            .padding([100, 0, 0, 0])
            .into(),
            holds_focus,
        ));
        tips.focus("holding.query");
        tips.point(Point::new(300.0, 10.0));
        tips.send(Event::Mouse(mouse::Event::ButtonPressed(
            mouse::Button::Left,
        )));
        tips.send(Event::Mouse(mouse::Event::ButtonReleased(
            mouse::Button::Left,
        )));
        assert_eq!(
            focused_controls(&mut tips),
            [Id::new(if holds_focus {
                "holding.query"
            } else {
                "holding.find"
            })],
            "holds focus: {holds_focus}"
        );
    }
}

/// A press beneath a front that holds focus does nothing to a text field
/// there: what the field reported, its `on_focus`, goes with the focus
/// it never keeps, so the app records no focus that no `on_unfocus`
/// would end (#7397). A middle click reads no primary selection for
/// anything beneath to paste, while a button there still answers its
/// press. Without holding, the field and the paste have them.
#[test]
fn a_press_beneath_a_focus_holding_layer_reaches_no_text_field() {
    use cosmic::iced::advanced::clipboard;
    use std::{cell::Cell, rc::Rc};

    const FIELD_FOCUSED: u8 = 1;
    const BUTTON: u8 = 3;

    /// Counts the reads of a clipboard holding a primary selection.
    struct Primary(Rc<Cell<usize>>);
    impl Clipboard for Primary {
        fn read_text(&self, _: clipboard::Kind, reply: Box<dyn FnOnce(Option<String>) + Send>) {
            self.0.set(self.0.get() + 1);
            reply(Some("primary".into()));
        }
        fn write(&mut self, _: clipboard::Kind, _: String) {}
    }

    struct Bounds(Vec<(Id, Rectangle)>);
    impl Operation for Bounds {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            bounds: Rectangle,
            _: &mut dyn operation::Focusable,
        ) {
            self.0.extend(id.map(|id| (id.clone(), bounds)));
        }
    }

    let content = crate::repository_widget::text_editor::Content::with_text("text\n");
    for holds_focus in [true, false] {
        let mut tips = Tips::new(focus_holding_layer(
            widget::column::with_children(vec![
                widget::text_input("", "")
                    .id(Id::new("held.field"))
                    .on_input(|_| 0u8)
                    .on_focus(FIELD_FOCUSED)
                    .into(),
                crate::repository_widget::text_editor::TextEditor::new(&content)
                    .id(Id::new("held.editor"))
                    .height(Length::Fixed(40.0))
                    .on_action(|_| 2u8)
                    .into(),
                widget::button::text("Run")
                    .id(Id::new("held.button"))
                    .on_press(BUTTON)
                    .into(),
            ])
            .into(),
            widget::container(
                widget::text_input("", "")
                    .id(Id::new("held.query"))
                    .on_input(|_| 0u8),
            )
            .padding([160, 0, 0, 0])
            .into(),
            holds_focus,
        ));
        let mut bounds = Bounds(Vec::new());
        tips.operate(&mut bounds);
        let at = |name: &'static str| {
            let bounds = bounds
                .0
                .iter()
                .find(|(id, _)| *id == Id::new(name))
                .unwrap_or_else(|| panic!("{name} is laid out"))
                .1;
            Point::new(bounds.x + 8.0, bounds.center_y())
        };
        let (field, editor, button) = (at("held.field"), at("held.editor"), at("held.button"));
        let reads = Rc::new(Cell::new(0));
        let mut clipboard = Primary(reads.clone());
        let mut click = |tips: &mut Tips<'_>, at: Point, button: mouse::Button| {
            tips.focus("held.query");
            tips.point(at);
            let mut published = tips.send_with(
                Event::Mouse(mouse::Event::ButtonPressed(button)),
                &mut clipboard,
            );
            published.extend(tips.send_with(
                Event::Mouse(mouse::Event::ButtonReleased(button)),
                &mut clipboard,
            ));
            published
        };

        let published = click(&mut tips, field, mouse::Button::Left);
        assert_eq!(
            published.contains(&FIELD_FOCUSED),
            !holds_focus,
            "holds focus: {holds_focus}: {published:?}"
        );
        click(&mut tips, editor, mouse::Button::Middle);
        assert_eq!(
            reads.get(),
            usize::from(!holds_focus),
            "holds focus: {holds_focus}: the primary selection is read to paste"
        );
        let published = click(&mut tips, button, mouse::Button::Left);
        assert!(
            published.contains(&BUTTON),
            "holds focus: {holds_focus}: the button answers: {published:?}"
        );
        if holds_focus {
            assert_eq!(focused_controls(&mut tips), [Id::new("held.query")]);
        }
    }
}

/// A press that closed the front, as a right press beyond the command
/// palette does, ends with the front: its release opens no context menu
/// beneath, which a menu opens on the release. The front's own presses
/// release as they always did, and once it is gone, the base's do too.
#[test]
fn a_press_the_front_took_releases_there_even_once_it_closed() {
    use cosmic::iced::{advanced::clipboard, advanced::layout};
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Seen {
        Dismiss,
        BaseRelease(mouse::Button),
        FrontRelease,
    }
    let view = |open: bool| {
        let base = widget::mouse_area(
            cosmic::iced::widget::Space::new()
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .on_release(Seen::BaseRelease(mouse::Button::Left))
        .on_right_release(Seen::BaseRelease(mouse::Button::Right))
        .on_middle_release(Seen::BaseRelease(mouse::Button::Middle));
        let front: Element<'_, Seen> = if open {
            click_away(
                widget::mouse_area(cosmic::iced::widget::Space::new().width(40).height(40))
                    .on_release(Seen::FrontRelease),
                Some(Seen::Dismiss),
            )
        } else {
            cosmic::iced::widget::Space::new().into()
        };
        focus_holding_layer(base.into(), front, open)
    };
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut element = view(true);
    let mut tree = Tree::new(element.as_widget());
    let send = |element: &mut Element<'_, Seen>, tree: &mut Tree, event, at: Point| {
        let node = element.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 300.0)),
        );
        let mut published = Vec::new();
        let mut shell = Shell::new(&mut published);
        element.as_widget_mut().update(
            tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(at),
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &Rectangle::new(Point::ORIGIN, Size::new(400.0, 300.0)),
        );
        published
    };
    let beyond = Point::new(200.0, 200.0);
    let press = |button| Event::Mouse(mouse::Event::ButtonPressed(button));
    let release = |button| Event::Mouse(mouse::Event::ButtonReleased(button));
    for button in [
        mouse::Button::Right,
        mouse::Button::Left,
        mouse::Button::Middle,
    ] {
        element = view(true);
        tree.diff(element.as_widget_mut());
        assert_eq!(
            send(&mut element, &mut tree, press(button), beyond),
            [Seen::Dismiss]
        );
        // The press closed the front before its release arrives.
        element = view(false);
        tree.diff(element.as_widget_mut());
        assert_eq!(
            send(&mut element, &mut tree, release(button), beyond),
            [],
            "the {button:?} release of the dismissing press reached the base"
        );
        // The next click beneath is the base's, release and all.
        let _ = send(&mut element, &mut tree, press(button), beyond);
        assert_eq!(
            send(&mut element, &mut tree, release(button), beyond),
            [Seen::BaseRelease(button)]
        );
    }
    // A press on the front itself releases there.
    element = view(true);
    tree.diff(element.as_widget_mut());
    let on_front = Point::new(20.0, 20.0);
    let _ = send(
        &mut element,
        &mut tree,
        press(mouse::Button::Left),
        on_front,
    );
    assert_eq!(
        send(
            &mut element,
            &mut tree,
            release(mouse::Button::Left),
            on_front
        ),
        [Seen::FrontRelease]
    );
    // A release that never came, as when the pointer left the window or
    // something above took it, is not waited for: the next click beneath
    // is the base's.
    for lost in [Some(Event::Mouse(mouse::Event::CursorLeft)), None] {
        element = view(true);
        tree.diff(element.as_widget_mut());
        let _ = send(&mut element, &mut tree, press(mouse::Button::Right), beyond);
        element = view(false);
        tree.diff(element.as_widget_mut());
        if let Some(lost) = lost {
            let _ = send(&mut element, &mut tree, lost, beyond);
        }
        let _ = send(&mut element, &mut tree, press(mouse::Button::Right), beyond);
        assert_eq!(
            send(
                &mut element,
                &mut tree,
                release(mouse::Button::Right),
                beyond
            ),
            [Seen::BaseRelease(mouse::Button::Right)]
        );
    }
}

/// A field beneath a front that holds focus can still take the keyboard
/// without a press, as a filter its button opened and focused does.
/// A press beneath then still reaches a button there, and the next key
/// or press gives the keyboard back to the front (#7397).
#[test]
fn a_focus_holding_layer_takes_back_a_keyboard_taken_without_a_press() {
    use cosmic::iced::keyboard::key::Named;
    const BUTTON: u8 = 3;
    let view = || {
        focus_holding_layer(
            widget::column::with_children(vec![
                widget::text_input("", "")
                    .id(Id::new("taken.field"))
                    .on_input(|_| 0u8)
                    .into(),
                widget::button::text("Run")
                    .id(Id::new("taken.button"))
                    .on_press(BUTTON)
                    .into(),
            ])
            .into(),
            widget::container(
                widget::text_input("", "")
                    .id(Id::new("taken.query"))
                    .on_input(|_| 0u8),
            )
            .padding([160, 0, 0, 0])
            .into(),
            true,
        )
    };
    let mut tips = Tips::new(view());
    tips.focus("taken.field");
    tips.point(Point::new(20.0, 50.0));
    let mut published = tips.send(Event::Mouse(mouse::Event::ButtonPressed(
        mouse::Button::Left,
    )));
    published.extend(tips.send(Event::Mouse(mouse::Event::ButtonReleased(
        mouse::Button::Left,
    ))));
    assert!(published.contains(&BUTTON), "{published:?}");
    assert_eq!(focused_controls(&mut tips), [Id::new("taken.query")]);

    let mut tips = Tips::new(view());
    tips.focus("taken.field");
    tips.key(Named::ArrowLeft);
    assert_eq!(focused_controls(&mut tips), [Id::new("taken.query")]);
}

/// While `focus_holding_covering_layer` holds exclusivity, Tab traversal
/// (`focus_next` / `focus_previous`) stays inside the front layer and its open
/// popover overlays, never reaching controls in the base layer; toggling
/// exclusivity keeps the same `Layers` tree so retained state in either layer
/// survives.
#[test]
fn focus_holding_covering_layer_keeps_traversal_inside_front_and_its_popover() {
    use cosmic::iced::advanced::widget::operation::{Outcome, focusable};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};

    let view = |exclusive: bool, popup_open: bool| {
        let base: Element<'static, u8> = widget::column::with_children(vec![
            widget::button::text("Settings")
                .id(Id::new("covering.settings"))
                .on_press(1)
                .into(),
            widget::text_input("", "")
                .id(Id::new("covering.base"))
                .on_input(|_| 2)
                .into(),
        ])
        .into();
        let mut trigger = widget::popover(
            widget::button::text("Open picker")
                .id(Id::new("covering.trigger"))
                .on_press(3),
        );
        if popup_open {
            trigger = trigger.popup(widget::column::with_children(vec![
                widget::text_input("", "")
                    .id(Id::new("covering.popup.search"))
                    .on_input(|_| 4)
                    .into(),
                widget::button::text("Choice")
                    .id(Id::new("covering.popup.choice"))
                    .on_press(5)
                    .into(),
            ]));
        }
        let front: Element<'static, u8> = widget::column::with_children(vec![
            widget::button::text("First")
                .id(Id::new("covering.first"))
                .on_press(6)
                .into(),
            trigger.into(),
        ])
        .into();
        focus_holding_covering_layer(base, front, true, exclusive)
    };

    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut cache = Cache::new();
    let run_op = |ui: &mut UserInterface<'_, u8, Theme, Renderer>,
                  renderer: &Renderer,
                  mut op: Box<dyn Operation>| {
        loop {
            ui.operate(renderer, op.as_mut());
            match op.finish() {
                Outcome::Chain(next) => op = next,
                _ => break,
            }
        }
    };
    let focused_all = |ui: &mut UserInterface<'_, u8, Theme, Renderer>, renderer: &Renderer| {
        #[derive(Default)]
        struct All(Vec<Id>);
        impl Operation for All {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn focusable(
                &mut self,
                id: Option<&Id>,
                _: Rectangle,
                state: &mut dyn operation::Focusable,
            ) {
                if state.is_focused()
                    && let Some(id) = id
                {
                    self.0.push(id.clone());
                }
            }
        }
        let mut all = All::default();
        ui.operate(renderer, &mut all);
        all.0
    };

    // Before exclusivity activates (e.g., while reading where focus came from),
    // the base control is still visible to focus operations.
    let mut ui = UserInterface::build(
        view(false, false),
        Size::new(600.0, 400.0),
        cache,
        &mut renderer,
    );
    run_op(
        &mut ui,
        &renderer,
        Box::new(focusable::focus::<()>(Id::new("covering.base"))),
    );
    assert_eq!(focused_all(&mut ui, &renderer), [Id::new("covering.base")]);
    cache = ui.into_cache();

    // Once exclusive, focusing a front control unfocuses the base, and
    // focus_next / focus_previous wrap strictly within front.
    let mut ui = UserInterface::build(
        view(true, false),
        Size::new(600.0, 400.0),
        cache,
        &mut renderer,
    );
    run_op(
        &mut ui,
        &renderer,
        Box::new(focusable::focus::<()>(Id::new("covering.trigger"))),
    );
    assert_eq!(
        focused_all(&mut ui, &renderer),
        [Id::new("covering.trigger")]
    );
    run_op(&mut ui, &renderer, Box::new(focusable::focus_next::<()>()));
    assert_eq!(focused_all(&mut ui, &renderer), [Id::new("covering.first")]);
    run_op(
        &mut ui,
        &renderer,
        Box::new(focusable::focus_previous::<()>()),
    );
    assert_eq!(
        focused_all(&mut ui, &renderer),
        [Id::new("covering.trigger")]
    );
    cache = ui.into_cache();

    // With a popover open in front, focus_next walks front and its popover
    // overlay without dual focus and without ever reaching base controls.
    let mut ui = UserInterface::build(
        view(true, true),
        Size::new(600.0, 400.0),
        cache,
        &mut renderer,
    );
    for expected in [
        "covering.popup.search",
        "covering.popup.choice",
        "covering.first",
        "covering.trigger",
    ] {
        run_op(&mut ui, &renderer, Box::new(focusable::focus_next::<()>()));
        assert_eq!(focused_all(&mut ui, &renderer), [Id::new(expected)]);
    }
}

#[test]
fn font_zoom_accepts_layout_variants_without_claiming_typing() {
    use cosmic::iced::keyboard::{
        Key, Modifiers,
        key::{Code, Physical},
    };
    let equal = Physical::Code(Code::Equal);
    assert_eq!(
        font_zoom_chord(&Key::Character("=".into()), equal, Modifiers::COMMAND),
        Some(1)
    );
    assert_eq!(
        font_zoom_chord(
            &Key::Character("+".into()),
            equal,
            Modifiers::COMMAND | Modifiers::SHIFT
        ),
        Some(1)
    );
    assert_eq!(
        font_zoom_chord(
            &Key::Character("-".into()),
            Physical::Code(Code::Minus),
            Modifiers::COMMAND
        ),
        Some(-1)
    );
    assert_eq!(
        font_zoom_chord(
            &Key::Character("0".into()),
            Physical::Code(Code::Digit0),
            Modifiers::COMMAND
        ),
        Some(0)
    );
    assert_eq!(
        font_zoom_chord(&Key::Character("=".into()), equal, Modifiers::empty()),
        None
    );
    assert_eq!(
        font_zoom_chord(
            &Key::Character("=".into()),
            equal,
            Modifiers::COMMAND | Modifiers::ALT
        ),
        None
    );
}

#[test]
fn focused_escape_answers_before_the_native_field_blurs() {
    use cosmic::iced::{
        advanced::{clipboard, renderer::Headless},
        keyboard,
    };
    let renderer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(Renderer::new(
            cosmic::iced::Font::default(),
            cosmic::iced::Pixels(14.0),
            Some("tiny-skia"),
        ))
        .unwrap();
    let id = Id::from("escape.find");
    let mut element = focused_escape(
        crate::ui_controls::field::search("Find", "needle")
            .id(id.clone())
            .on_input(|_| 0_u8)
            .on_unfocus(2_u8),
        || 1_u8,
    );
    let mut tree = Tree::new(&element);
    let bounds = Rectangle::with_size(Size::new(260.0, 100.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, bounds.size()),
    );
    let event = Event::Keyboard(keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::Escape),
        modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    });
    let mut published = Vec::new();
    element.as_widget_mut().update(
        &mut tree,
        &event,
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut published),
        &bounds,
    );
    assert!(
        published.is_empty(),
        "an unfocused find field cannot steal Escape"
    );
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::focusable::focus::<()>(id),
    );
    let mut shell = Shell::new(&mut published);
    element.as_widget_mut().update(
        &mut tree,
        &event,
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut shell,
        &bounds,
    );
    assert!(shell.is_event_captured());
    assert_eq!(
        published,
        [1],
        "Escape closes find before COSMIC publishes blur"
    );
}

/// The first Escape in a panel's field leaves the panel, though a native field
/// lets go of the keyboard on that key. What has a use for Escape inside, such
/// as a search it closes, answers first, and so does an open menu. So it is when
/// Escape is the first thing after the keyboard moved, before any frame.
#[test]
fn escape_in_a_panels_field_reaches_the_panel_at_once() {
    use cosmic::iced::keyboard::{Event as Key, key::Named};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Point, Size, keyboard};

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Entry;
    impl widget::menu::Action for Entry {
        type Message = u8;
        fn message(&self) -> u8 {
            2
        }
    }

    let is_escape = |key: &Key| {
        matches!(
            key,
            Key::KeyPressed {
                key: keyboard::Key::Named(Named::Escape),
                ..
            }
        )
    };
    let escape = Event::Keyboard(Key::KeyPressed {
        key: keyboard::Key::Named(Named::Escape),
        modified_key: keyboard::Key::Named(Named::Escape),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    });
    let subject = cosmic::iced::widget::text_editor::Content::new();
    let ids = ["subject", "branch", "search", "menu"].map(|name| Id::from(name.to_owned()));
    let [subject_id, branch, search, menu] = &ids;
    for ((focused, right_click, first), drawn) in [
        (Some(subject_id), false, vec![1_u8]),
        (Some(branch), false, vec![1]),
        (Some(search), false, vec![3]),
        (Some(menu), true, vec![]),
        (None, false, vec![]),
    ]
    .into_iter()
    .flat_map(|case| [(case.clone(), false), (case, true)])
    {
        let panel = focused_unclaimed_key(
            widget::column::with_children(vec![
                context_menu(
                    widget::button::custom(
                        cosmic::iced::widget::Space::new().width(100).height(40),
                    )
                    .id(menu.clone())
                    .on_press(0_u8),
                    widget::menu::items(
                        &std::collections::HashMap::new(),
                        vec![widget::menu::Item::Button("Copy", None, Entry)],
                    ),
                ),
                crate::ui_controls::field::editor("Subject", &subject)
                    .id(subject_id.clone())
                    .on_action(|_| 0_u8)
                    .into(),
                crate::ui_controls::field::text("Remote branch", "topic")
                    .id(branch.clone())
                    .on_input(|_| 0_u8)
                    .into(),
                focused_escape(
                    crate::ui_controls::field::search("Find", "needle")
                        .id(search.clone())
                        .on_input(|_| 0_u8),
                    || 3_u8,
                ),
            ]),
            |key| is_escape(key).then_some(1_u8),
        );
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut ui =
            UserInterface::build(panel, Size::new(400.0, 400.0), Cache::new(), &mut renderer);
        if let Some(id) = focused {
            ui.operate(
                &renderer,
                &mut operation::focusable::focus::<()>(id.clone()),
            );
        }
        let mut send = |events: &[Event]| {
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                events,
                mouse::Cursor::Available(Point::new(20.0, 20.0)),
                &mut renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut messages,
            );
            (messages, statuses)
        };
        if drawn {
            send(&[Event::Window(window::Event::RedrawRequested(
                std::time::Instant::now(),
            ))]);
        }
        if right_click {
            send(&[
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
            ]);
        }
        let (mut messages, statuses) = send(std::slice::from_ref(&escape));
        // The editor that the keyboard moved past reports its dropped
        // selection on the next event: the frame, or else the key.
        if !drawn && (focused == Some(branch) || focused == Some(search)) {
            assert_eq!(messages.remove(0), 0, "{focused:?}");
        }
        assert_eq!(messages, first, "{focused:?}, drawn: {drawn}");
        // The window, which has its own use for an Escape nobody took, sees
        // only the one pressed outside the panel.
        let taken = statuses[0] == cosmic::iced::event::Status::Captured;
        assert_eq!(taken, focused.is_some(), "{focused:?}, drawn: {drawn}");
    }
}

/// A menu open on what a panel holds takes the first Escape, and the panel
/// the second, whether they come one by one or together, and before the menu's
/// first frame or after it.
#[test]
fn escape_closes_a_menu_open_in_a_panel_before_the_panel() {
    use cosmic::iced::keyboard::{Event as Key, key::Named};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Point, Size, keyboard};

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Entry;
    impl widget::menu::Action for Entry {
        type Message = u8;
        fn message(&self) -> u8 {
            2
        }
    }

    let escape = || {
        Event::Keyboard(Key::KeyPressed {
            key: keyboard::Key::Named(Named::Escape),
            modified_key: keyboard::Key::Named(Named::Escape),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        })
    };
    for (drawn, together) in [(false, false), (false, true), (true, false), (true, true)] {
        let id = Id::from("panel.control");
        let panel = focused_escape(
            context_menu(
                widget::button::custom(cosmic::iced::widget::Space::new().width(100).height(40))
                    .id(id.clone())
                    .on_press(0_u8),
                widget::menu::items(
                    &std::collections::HashMap::new(),
                    vec![widget::menu::Item::Button("Copy", None, Entry)],
                ),
            ),
            || 1_u8,
        );
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut ui =
            UserInterface::build(panel, Size::new(400.0, 400.0), Cache::new(), &mut renderer);
        ui.operate(
            &renderer,
            &mut operation::focusable::focus::<()>(id.clone()),
        );
        let mut send = |events: &[Event]| {
            let mut messages = Vec::new();
            let _ = ui.update(
                events,
                mouse::Cursor::Available(Point::new(20.0, 20.0)),
                &mut renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut messages,
            );
            messages
        };
        send(&[
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
        ]);
        if drawn {
            send(&[Event::Window(window::Event::RedrawRequested(
                std::time::Instant::now(),
            ))]);
        }
        if together {
            assert_eq!(send(&[escape(), escape()]), [1], "drawn: {drawn}");
        } else {
            assert!(send(&[escape()]).is_empty(), "drawn: {drawn}");
            assert_eq!(send(&[escape()]), [1], "drawn: {drawn}");
        }
    }
}

#[test]
fn list_arrows_move_native_focus_and_enter_activates_only_the_destination() {
    use cosmic::iced::{
        advanced::{clipboard, renderer::Headless},
        keyboard,
    };
    let renderer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(Renderer::new(
            cosmic::iced::Font::default(),
            cosmic::iced::Pixels(14.0),
            Some("tiny-skia"),
        ))
        .unwrap();
    let first = Id::from("list.first");
    let second = Id::from("list.second");
    let mut element = keyboard_list(
        widget::column::with_children(vec![
            keyboard_list_row(
                crate::ui_controls::button::quiet("First")
                    .id(first.clone())
                    .on_press(1_u8),
            ),
            keyboard_list_row(
                crate::ui_controls::button::quiet("Second")
                    .id(second)
                    .on_press(2_u8),
            ),
        ]),
        true,
    );
    let mut tree = Tree::new(&element);
    let bounds = Rectangle::with_size(Size::new(260.0, 200.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, bounds.size()),
    );
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::focusable::focus::<()>(first),
    );
    let mut published = Vec::new();
    for key in [keyboard::key::Named::ArrowDown, keyboard::key::Named::Enter] {
        let event = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key),
            modified_key: keyboard::Key::Named(key),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut published),
            &bounds,
        );
    }
    assert_eq!(published, [2]);
}

#[test]
fn filter_entry_keeps_editing_keys_and_down_enters_the_first_result() {
    use cosmic::iced::{
        advanced::{clipboard, renderer::Headless},
        keyboard,
    };
    let renderer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(Renderer::new(
            cosmic::iced::Font::default(),
            cosmic::iced::Pixels(14.0),
            Some("tiny-skia"),
        ))
        .unwrap();
    let entry = Id::from("filter.entry");
    let mut element = keyboard_list(
        widget::column::with_children(vec![
            keyboard_list_entry(
                crate::ui_controls::field::search("Filter", "long query")
                    .id(entry.clone())
                    .on_input(|_| 99_u8)
                    .on_submit(|_: String| 100_u8),
            ),
            keyboard_list_row(crate::ui_controls::button::quiet("First").on_press(1_u8)),
            keyboard_list_row(crate::ui_controls::button::quiet("Second").on_press(2_u8)),
        ]),
        true,
    );
    let mut tree = Tree::new(&element);
    let bounds = Rectangle::with_size(Size::new(260.0, 240.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, bounds.size()),
    );
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::focusable::focus::<()>(entry),
    );
    let mut published = Vec::new();
    for key in [
        keyboard::key::Named::Home,
        keyboard::key::Named::End,
        keyboard::key::Named::ArrowUp,
        keyboard::key::Named::Enter,
        keyboard::key::Named::ArrowDown,
        keyboard::key::Named::Enter,
        keyboard::key::Named::ArrowDown,
        keyboard::key::Named::Enter,
    ] {
        let event = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key),
            modified_key: keyboard::Key::Named(key),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut published),
            &bounds,
        );
    }
    assert_eq!(
        published,
        [100, 1, 2],
        "editing keys keep search focus; Down moves to results"
    );
}

/// A letter typed while a picker's row has focus goes on searching, and
/// a chord, a control key or Space (which presses the row) does not. Option
/// types on macOS, so a letter with it goes on searching there.
#[test]
fn typing_on_a_focused_result_row_goes_to_the_search() {
    use cosmic::iced::{advanced::clipboard, keyboard};
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let row = Id::from("picker.row");
    let mut element: Element<'_, String> = type_to_search(
        widget::column::with_children(vec![
            widget::button::custom(widget::text("First"))
                .id(row.clone())
                .on_press("pressed".to_owned())
                .into(),
        ]),
        |text| format!("typed {text}"),
    );
    let mut tree = Tree::new(&element);
    let bounds = Rectangle::with_size(Size::new(260.0, 120.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, bounds.size()),
    );
    let mut published = Vec::new();
    let mut press = |element: &mut Element<'_, String>,
                     tree: &mut Tree,
                     text: &str,
                     modifiers: keyboard::Modifiers| {
        let key = keyboard::Key::Character(text.into());
        element.as_widget_mut().update(
            tree,
            &Event::Keyboard(keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers,
                text: Some(text.into()),
                repeat: false,
            }),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut published),
            &bounds,
        );
    };
    // Nothing is focused yet, so a letter is not the list's.
    press(&mut element, &mut tree, "w", keyboard::Modifiers::empty());

    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::focusable::focus::<()>(row),
    );
    for (text, modifiers) in [
        ("w", keyboard::Modifiers::empty()),
        ("O", keyboard::Modifiers::SHIFT),
        ("a", keyboard::Modifiers::CTRL),
        ("s", keyboard::Modifiers::LOGO),
        ("x", keyboard::Modifiers::ALT),
        (" ", keyboard::Modifiers::empty()),
        ("\u{8}", keyboard::Modifiers::empty()),
    ] {
        press(&mut element, &mut tree, text, modifiers);
    }
    // Space is left to the row it would press.
    let typed: Vec<_> = published
        .iter()
        .filter(|message| message.starts_with("typed"))
        .collect();
    let expected: &[&str] = if cfg!(target_os = "macos") {
        &["typed w", "typed O", "typed x"]
    } else {
        &["typed w", "typed O"]
    };
    assert_eq!(typed, expected);
}

#[test]
fn a_vertical_wheel_becomes_horizontal_pixels() {
    let Event::Mouse(mouse::Event::WheelScrolled { delta }) =
        wheel_as_horizontal(mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 })
    else {
        panic!("expected a wheel event");
    };
    assert_eq!(delta, mouse::ScrollDelta::Pixels { x: 60.0, y: 0.0 });
}

#[test]
fn a_wheel_scrolls_the_lane_under_the_pointer_and_moves_the_row_between_lanes() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};

    /// Two 200-wide lanes, each a 40-high heading over a scrollable of
    /// 2000, in a 300-wide row that scrolls sideways by up to 120.
    fn view() -> Element<'static, ()> {
        let lane = || -> Element<'static, ()> {
            widget::column::with_children(vec![
                widget::Space::new().width(Length::Fill).height(40).into(),
                widget::scrollable(widget::Space::new().width(Length::Fill).height(2000))
                    .height(Length::Fill)
                    .into(),
            ])
            .width(200)
            .into()
        };
        horizontal_wheel_around_vertical(
            widget::scrollable::horizontal(
                widget::row::with_children(vec![lane(), lane()])
                    .spacing(20)
                    .height(Length::Fill),
            )
            .width(Length::Fill)
            .height(Length::Fill),
        )
    }
    /// The row's sideways offset and each lane's offset.
    struct Offsets(Vec<Vector>);
    impl Operation for Offsets {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn scrollable(
            &mut self,
            _id: Option<&Id>,
            _bounds: Rectangle,
            _content_bounds: Rectangle,
            translation: Vector,
            _state: &mut dyn operation::Scrollable,
        ) {
            self.0.push(translation);
        }
    }
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    // Built and drawn once, as the runtime does before any input arrives:
    // a scrollable's first redraw records its viewport, and until then
    // iced takes the first wheel it sees as news and keeps it.
    let mut ui = || {
        let mut ui =
            UserInterface::build(view(), Size::new(300.0, 400.0), Cache::new(), &mut renderer);
        let _ = ui.update(
            &[Event::Window(
                window::Event::RedrawRequested(Instant::now()),
            )],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut Vec::new(),
        );
        ui
    };
    let wheel = |ui: &mut UserInterface<'_, (), Theme, Renderer>,
                 x: f32,
                 y: f32,
                 delta: mouse::ScrollDelta| {
        let position = Point::new(x, y);
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let now = Instant::now();
        let mut events = vec![
            Event::Mouse(mouse::Event::CursorMoved { position }),
            Event::Mouse(mouse::Event::WheelScrolled { delta }),
        ];
        if matches!(delta, mouse::ScrollDelta::Lines { .. }) {
            events.push(Event::Window(window::Event::RedrawRequested(now)));
            events.push(Event::Window(window::Event::RedrawRequested(
                now + Duration::from_millis(200),
            )));
        }
        let _ = ui.update(
            &events,
            mouse::Cursor::Available(position),
            &mut renderer,
            &mut clipboard::Null,
            &mut Vec::new(),
        );
        let mut offsets = Offsets(Vec::new());
        ui.operate(&renderer, &mut offsets);
        let [row, first, second] = offsets.0[..] else {
            panic!("expected a row and two lanes: {:?}", offsets.0);
        };
        (row.x, first.y, second.y)
    };
    let notch = mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 };
    let pixels = |x, y| mouse::ScrollDelta::Pixels { x, y };

    // Over a lane the wheel scrolls that lane, and the row stays put.
    let mut over_lane = ui();
    assert_eq!(wheel(&mut over_lane, 100.0, 200.0, notch), (0.0, 60.0, 0.0));
    assert_eq!(
        wheel(&mut over_lane, 100.0, 200.0, notch),
        (0.0, 120.0, 0.0)
    );
    // So does a trackpad's vertical drag, whose small sideways jitter
    // must not hand the gesture to the row.
    assert_eq!(
        wheel(&mut over_lane, 100.0, 200.0, pixels(-1.5, -30.0)),
        (0.0, 150.0, 0.0)
    );
    // At the lane's end the wheel stays with the lane: the row does not
    // slide out from under the pointer. The lane scrolls 1640 at most.
    assert_eq!(
        wheel(&mut over_lane, 100.0, 200.0, pixels(0.0, -5000.0)),
        (0.0, 1640.0, 0.0)
    );
    assert_eq!(
        wheel(&mut over_lane, 100.0, 200.0, notch),
        (0.0, 1640.0, 0.0)
    );

    // A trackpad swipe that is mostly sideways moves the row, even over a
    // lane, and that lane keeps its place.
    let mut swiped = ui();
    assert_eq!(
        wheel(&mut swiped, 100.0, 200.0, pixels(-40.0, -10.0)),
        (40.0, 0.0, 0.0)
    );

    // Shift asks for sideways motion, as it does of iced's scrollables,
    // even over a lane.
    let mut shifted = ui();
    let shift = |ui: &mut UserInterface<'_, (), Theme, Renderer>, held: bool| {
        let modifiers = if held {
            cosmic::iced::keyboard::Modifiers::SHIFT
        } else {
            cosmic::iced::keyboard::Modifiers::empty()
        };
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let _ = ui.update(
            &[Event::Keyboard(
                cosmic::iced::keyboard::Event::ModifiersChanged(modifiers),
            )],
            mouse::Cursor::Available(Point::new(100.0, 200.0)),
            &mut renderer,
            &mut clipboard::Null,
            &mut Vec::new(),
        );
    };
    shift(&mut shifted, true);
    assert_eq!(wheel(&mut shifted, 100.0, 200.0, notch), (60.0, 0.0, 0.0));
    assert_eq!(wheel(&mut shifted, 100.0, 200.0, notch), (120.0, 0.0, 0.0));

    // Over a heading the wheel moves the row sideways, and goes on doing
    // so when that brings a lane under the pointer mid-gesture.
    let mut over_heading = ui();
    assert_eq!(
        wheel(&mut over_heading, 100.0, 20.0, notch),
        (60.0, 0.0, 0.0)
    );
    assert_eq!(
        wheel(&mut over_heading, 100.0, 200.0, notch),
        (120.0, 0.0, 0.0)
    );
}

#[test]
fn a_trackpad_drag_goes_sideways_along_the_axis_it_mostly_moves() {
    let Event::Mouse(mouse::Event::WheelScrolled { delta }) =
        wheel_as_horizontal(mouse::ScrollDelta::Pixels { x: 0.5, y: 12.0 })
    else {
        panic!("expected a wheel event");
    };
    assert_eq!(delta, mouse::ScrollDelta::Pixels { x: 12.0, y: 0.0 });
}

#[test]
fn a_diagonal_wheel_keeps_its_horizontal_component() {
    // Summing the axes cancelled this gesture to a standstill, and the
    // wrapper had already replaced the original event with the sum.
    for (delta, expected) in [
        (
            mouse::ScrollDelta::Lines { x: -1.0, y: 1.0 },
            mouse::ScrollDelta::Pixels { x: -60.0, y: 0.0 },
        ),
        (
            mouse::ScrollDelta::Pixels { x: -8.0, y: 8.0 },
            mouse::ScrollDelta::Pixels { x: -8.0, y: 0.0 },
        ),
        (
            mouse::ScrollDelta::Pixels { x: 0.0, y: 8.0 },
            mouse::ScrollDelta::Pixels { x: 8.0, y: 0.0 },
        ),
    ] {
        let Event::Mouse(mouse::Event::WheelScrolled { delta }) = wheel_as_horizontal(delta) else {
            panic!("expected a wheel event");
        };
        assert_eq!(delta, expected);
    }
}

#[test]
fn a_fade_runs_on_past_its_opaque_edge_at_full_strength() {
    let fade = Rectangle {
        x: 10.5,
        y: 20.25,
        width: 24.0,
        height: 30.0,
    };
    // Each quad reaches FADE_OVERDRAW beyond the edge it is opaque at and
    // no further on the clear side, with the colour reached at the edge.
    let right_end = |quad: Rectangle| quad.x + quad.width;
    let bottom_end = |quad: Rectangle| quad.y + quad.height;
    let (quad, _, opaque) = overflow_fade_quad(fade, Edge::Right);
    assert_eq!(
        (quad.x, right_end(quad)),
        (fade.x, right_end(fade) + FADE_OVERDRAW)
    );
    assert!((quad.x + quad.width * opaque - right_end(fade)).abs() < 1e-4);
    let (quad, _, opaque) = overflow_fade_quad(fade, Edge::Left);
    assert_eq!(
        (quad.x, right_end(quad)),
        (fade.x - FADE_OVERDRAW, right_end(fade))
    );
    assert!((right_end(quad) - quad.width * opaque - fade.x).abs() < 1e-4);
    let (quad, _, opaque) = overflow_fade_quad(fade, Edge::Bottom);
    assert_eq!(
        (quad.y, bottom_end(quad)),
        (fade.y, bottom_end(fade) + FADE_OVERDRAW)
    );
    assert!((quad.y + quad.height * opaque - bottom_end(fade)).abs() < 1e-4);
    let (quad, _, opaque) = overflow_fade_quad(fade, Edge::Top);
    assert_eq!(
        (quad.y, bottom_end(quad)),
        (fade.y - FADE_OVERDRAW, bottom_end(fade))
    );
    assert!((bottom_end(quad) - quad.height * opaque - fade.y).abs() < 1e-4);
}

#[test]
fn overflow_fades_are_clear_when_content_fits() {
    assert_eq!(overflow_fades(0.0, 200.0, 180.0), (0.0, 0.0));
    assert_eq!(overflow_fades(0.0, 200.0, 200.0), (0.0, 0.0));
    assert_eq!(overflow_fades(0.25, 200.0, 200.4), (0.0, 0.0));
}

#[test]
fn overflow_fades_mark_whichever_side_can_still_scroll() {
    assert_eq!(overflow_fades(0.0, 200.0, 400.0), (0.0, OVERFLOW_FADE));
    assert_eq!(
        overflow_fades(120.0, 200.0, 400.0),
        (OVERFLOW_FADE, OVERFLOW_FADE)
    );
    assert_eq!(overflow_fades(200.0, 200.0, 400.0), (OVERFLOW_FADE, 0.0));
}

/// A vertical fade reads the scrollable it wraps along the vertical
/// axis: none over content that fits, the far edge only at the start,
/// and both edges once a wheel has moved the content partway.
#[test]
fn vertical_fade_follows_the_scrollable_it_wraps() {
    use cosmic::iced::advanced::clipboard;
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let limits = layout::Limits::new(Size::ZERO, Size::new(300.0, 200.0));
    let faded = |content: f32| -> Element<'static, ()> {
        overflow_fade_y(
            widget::scrollable(widget::Space::new().width(300).height(content))
                .height(Length::Fill),
            crate::design::base,
        )
    };
    let mut fits = faded(180.0);
    let mut tree = Tree::new(&fits);
    fits.as_widget_mut().layout(&mut tree, &renderer, &limits);
    assert!(*tree.state.downcast_ref::<OverflowState>() == OverflowState::default());

    let mut tall = faded(1000.0);
    let mut tree = Tree::new(&tall);
    let node = tall.as_widget_mut().layout(&mut tree, &renderer, &limits);
    assert!(
        *tree.state.downcast_ref::<OverflowState>()
            == OverflowState {
                start: 0.0,
                end: OVERFLOW_FADE,
                ..OverflowState::default()
            }
    );
    let bounds = node.bounds();
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    tall.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -300.0 },
        }),
        Layout::new(&node),
        mouse::Cursor::Available(bounds.center()),
        &renderer,
        &mut clipboard::Null,
        &mut shell,
        &bounds,
    );
    assert!(
        *tree.state.downcast_ref::<OverflowState>()
            == OverflowState {
                start: OVERFLOW_FADE,
                end: OVERFLOW_FADE,
                ..OverflowState::default()
            }
    );
}

/// Under pinned headers, the top fade's room is the distance from the
/// edge to the nearest group: none while one spans the edge, and growing
/// from none as a header comes down from it or a group's end leaves it,
/// including the last group's, past which nothing else would say so.
#[test]
fn the_room_under_pinned_headers_follows_the_nearest_group() {
    use cosmic::iced::advanced::clipboard;
    struct Marked(fn() -> PinnedHeaders, Element<'static, ()>);
    impl Widget<(), Theme, Renderer> for Marked {
        fn children(&self) -> Vec<Tree> {
            vec![Tree::new(&self.1)]
        }
        fn diff(&mut self, tree: &mut Tree) {
            tree.diff_children(std::slice::from_mut(&mut self.1));
        }
        fn size(&self) -> Size<Length> {
            self.1.as_widget().size()
        }
        fn layout(
            &mut self,
            tree: &mut Tree,
            renderer: &Renderer,
            limits: &layout::Limits,
        ) -> layout::Node {
            let child = self
                .1
                .as_widget_mut()
                .layout(&mut tree.children[0], renderer, limits);
            layout::Node::with_children(child.size(), vec![child])
        }
        fn operate(
            &mut self,
            tree: &mut Tree,
            layout: Layout<'_>,
            renderer: &Renderer,
            operation: &mut dyn Operation,
        ) {
            operation.custom(None, layout.bounds(), &mut (self.0)());
            operation.container(None, layout.bounds());
            operation.traverse(&mut |operation| {
                self.1.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout.children().next().unwrap(),
                    renderer,
                    operation,
                );
            });
        }
        fn draw(
            &self,
            _: &Tree,
            _: &mut Renderer,
            _: &Theme,
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }
    }
    let group = || -> Element<'static, ()> {
        Element::new(Marked(
            || PinnedHeaders::Group,
            widget::Space::new().width(300).height(100).into(),
        ))
    };
    // Wrapped as deep as the sidebar wraps its list and groups, plus
    // room to spare: the compact rail puts each group in a container, and
    // the Attention filter adds sections after the list.
    let wrap = |content: Element<'static, ()>, times: usize| {
        (0..times).fold(content, |content, _| widget::container(content).into())
    };
    let list = Element::new(Marked(
        || PinnedHeaders::List,
        widget::column::with_children(vec![wrap(group(), 2), wrap(group(), 2)])
            .spacing(8)
            .into(),
    ));
    let mut list: Element<'static, ()> = overflow_fade_y_under_headers(
        widget::scrollable(wrap(
            widget::column::with_children(vec![
                wrap(list, 4),
                widget::Space::new().width(300).height(300).into(),
            ])
            .into(),
            2,
        ))
        .height(Length::Fill),
        crate::design::base,
    );
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(&list);
    let node = list.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(300.0, 200.0)),
    );
    let bounds = node.bounds();
    // Groups span 0..100 and 108..208 of the content.
    let expected = |offset: f32| {
        let room = |top: f32, bottom: f32| {
            if bottom <= offset {
                offset - bottom
            } else {
                (top - offset).max(0.0)
            }
        };
        room(0.0, 100.0).min(room(108.0, 208.0))
    };
    for offset in 1..=300 {
        let mut messages = Vec::new();
        list.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -1.0 },
            }),
            Layout::new(&node),
            mouse::Cursor::Available(bounds.center()),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &bounds,
        );
        let room = tree.state.downcast_ref::<OverflowState>().header_room;
        assert_eq!(room, Some(expected(offset as f32)), "at {offset}");
    }
}

/// The fade recedes with the content still hidden past an edge, so the
/// last stretch of travel ends at no fade instead of dropping a full one
/// over the rows that just arrived.
#[test]
fn overflow_fades_shrink_over_the_last_stretch_of_travel() {
    assert_eq!(overflow_fades(190.0, 200.0, 400.0), (OVERFLOW_FADE, 10.0));
    assert_eq!(overflow_fades(6.0, 200.0, 400.0), (6.0, OVERFLOW_FADE));
}

/// Whole frames of a real context menu, driven the way the runtime drives
/// them: build (which diffs and lays out), then update (which builds the
/// overlay, lays it out and feeds it the events). Menu state, overlays and
/// reconciliation therefore interleave exactly as they do in the app.
mod context_menus {
    use super::*;
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::event::Status;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Act {
        Item(usize),
    }

    impl widget::menu::Action for Act {
        type Message = Act;
        fn message(&self) -> Self::Message {
            *self
        }
    }

    /// A flat menu of `items` buttons, the shape every menu in this app has.
    fn menu(items: usize) -> Vec<widget::menu::Tree<Act>> {
        let entries = (0..items)
            .map(|index| {
                widget::menu::Item::Button(format!("Item {index}"), None, Act::Item(index))
            })
            .collect();
        widget::menu::items(&std::collections::HashMap::new(), entries)
    }

    fn row(items: usize) -> Element<'static, Act> {
        context_menu(bare_row(), menu(items))
    }

    fn bare_row() -> Element<'static, Act> {
        cosmic::iced::widget::Space::new()
            .width(Length::Fill)
            .height(ROW_HEIGHT)
            .into()
    }

    #[test]
    fn named_button_can_move_across_an_unnamed_spacer() {
        let row = |swapped: bool| -> Element<'static, Act> {
            let button: Element<'static, Act> = crate::ui_controls::button::secondary("Move")
                .id(Id::new("test.moving.named-button"))
                .on_press(Act::Item(7))
                .into();
            let spacer: Element<'static, Act> = cosmic::iced::widget::Space::new()
                .width(100)
                .height(ROW_HEIGHT)
                .into();
            widget::row::with_children(if swapped {
                vec![spacer, button]
            } else {
                vec![button, spacer]
            })
            .into()
        };
        let mut frames = Frames::new();
        for swapped in [false, true, false, true] {
            frames.frame(row(swapped), &[], ANCHOR);
        }
    }

    #[test]
    fn unchanged_lazy_named_buttons_keep_pressed_state_across_native_rebuilds() {
        let builds = std::rc::Rc::new(std::cell::Cell::new(0));
        let cached_button = || -> Element<'static, Act> {
            let builds = builds.clone();
            cosmic::iced::widget::lazy(0_u64, move |_| {
                builds.set(builds.get() + 1);
                // Exercise named descendants beneath both a named parent
                // and unnamed decorators, as in cached project rows.
                let content: Element<'static, Act> = widget::container(hover(
                    crate::ui_controls::button::secondary("Cached action")
                        .id(Id::new("test.cached.named-button"))
                        .on_press(Act::Item(7)),
                ))
                .id(Id::new("test.cached.named-container"))
                .width(200)
                .height(ROW_HEIGHT)
                .into();
                content
            })
            .into()
        };
        let mut frames = Frames::new();
        frames.frame(cached_button(), &[], ANCHOR);
        frames.frame(
            cached_button(),
            &[Event::Mouse(mouse::Event::ButtonPressed(
                mouse::Button::Left,
            ))],
            ANCHOR,
        );
        frames.frame(
            cached_button(),
            &[Event::Mouse(mouse::Event::ButtonReleased(
                mouse::Button::Left,
            ))],
            ANCHOR,
        );
        assert_eq!(frames.messages, vec![Act::Item(7)]);
        assert_eq!(
            builds.get(),
            1,
            "native rebuilds must restore state without rebuilding cached widgets"
        );
        // Removing the cached subtree must discard its named states.
        frames.frame(
            cached_button(),
            &[Event::Mouse(mouse::Event::ButtonPressed(
                mouse::Button::Left,
            ))],
            ANCHOR,
        );
        frames.frame(bare_row(), &[], ANCHOR);
        frames.frame(
            cached_button(),
            &[Event::Mouse(mouse::Event::ButtonReleased(
                mouse::Button::Left,
            ))],
            ANCHOR,
        );
        assert_eq!(
            frames.messages,
            vec![Act::Item(7)],
            "a new button must not inherit an old press"
        );
    }

    const ROW_HEIGHT: f32 = 32.0;

    #[test]
    fn reusing_a_named_button_id_for_stateless_content_discards_the_button_state() {
        let mut frames = Frames::new();
        let button = || -> Element<'static, Act> {
            widget::button::standard("Old action")
                .id(Id::new("test.reused.named-control"))
                .on_press(Act::Item(9))
                .width(200)
                .height(ROW_HEIGHT)
                .into()
        };
        frames.frame(
            button(),
            &[Event::Mouse(mouse::Event::ButtonPressed(
                mouse::Button::Left,
            ))],
            ANCHOR,
        );
        let replacement = || -> Element<'static, Act> {
            widget::container(widget::text("Replacement"))
                .id(Id::new("test.reused.named-control"))
                .width(200)
                .height(ROW_HEIGHT)
                .into()
        };
        frames.frame(replacement(), &[], ANCHOR);
        frames.frame(
            button(),
            &[Event::Mouse(mouse::Event::ButtonReleased(
                mouse::Button::Left,
            ))],
            ANCHOR,
        );
        assert!(
            frames.messages.is_empty(),
            "a type change must not revive an old button press"
        );
    }
    const WINDOW: Size = Size {
        width: 400.0,
        height: 400.0,
    };
    /// Inside the first row, so a right click here opens that row's menu.
    const ANCHOR: Point = Point { x: 20.0, y: 16.0 };
    /// Inside the menu the anchor opens, so an open menu captures motion
    /// here and a dismissed one does not.
    const OVER_MENU: Point = Point { x: 60.0, y: 60.0 };

    fn headless_renderer() -> Renderer {
        use cosmic::iced::advanced::renderer::Headless;
        use cosmic::iced::{Font, Pixels};

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("executor")
            .block_on(Renderer::new(
                Font::default(),
                Pixels(14.0),
                Some("tiny-skia"),
            ))
            .expect("a headless renderer")
    }

    struct Frames {
        renderer: Renderer,
        cache: Cache,
        messages: Vec<Act>,
    }

    impl Frames {
        fn new() -> Self {
            Self {
                renderer: headless_renderer(),
                cache: Cache::new(),
                messages: Vec::new(),
            }
        }

        fn frame(
            &mut self,
            element: Element<'static, Act>,
            events: &[Event],
            cursor: Point,
        ) -> Vec<Status> {
            let mut ui = UserInterface::build(
                element,
                WINDOW,
                std::mem::replace(&mut self.cache, Cache::new()),
                &mut self.renderer,
            );
            let (_, statuses) = ui.update(
                events,
                mouse::Cursor::Available(cursor),
                &mut self.renderer,
                &mut clipboard::Null,
                &mut self.messages,
            );
            self.cache = ui.into_cache();
            statuses
        }

        /// Whether the menu anchored at [`ANCHOR`] is on screen, asked the
        /// way a user asks: only an open menu swallows the pointer.
        fn menu_is_open(&mut self, element: Element<'static, Act>) -> bool {
            self.frame(element, &[moved(OVER_MENU)], OVER_MENU)
                .contains(&Status::Captured)
        }

        /// Mounts the row, right-clicks it and lets the requested frame
        /// arrive, which is when the native widget measures the menu.
        fn open_menu(&mut self, items: usize) {
            let _ = self.frame(row(items), &[], ANCHOR);
            let _ = self.frame(row(items), &right_click(), ANCHOR);
            let _ = self.frame(row(items), &[redraw()], ANCHOR);
            assert!(
                self.menu_is_open(row(items)),
                "a right click on the row should have opened its {items}-item menu"
            );
        }
    }

    fn moved(position: Point) -> Event {
        Event::Mouse(mouse::Event::CursorMoved { position })
    }

    /// The frame the opening right click asks for. The native widget only
    /// measures its menu while the pointer is still over the row, so this
    /// is the event that puts the menu on screen.
    fn redraw() -> Event {
        Event::Window(window::Event::RedrawRequested(Instant::now()))
    }

    fn right_click() -> Vec<Event> {
        vec![
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
        ]
    }

    /// A menu made on demand is made as it opens, for what is there then, and
    /// while it is open; one that has closed costs later frames nothing.
    #[test]
    fn a_closed_lazy_menu_is_not_built() {
        let builds = std::rc::Rc::new(std::cell::Cell::new(0));
        let row = || -> Element<'static, Act> {
            let builds = builds.clone();
            context_menu_lazy(bare_row(), move || {
                builds.set(builds.get() + 1);
                menu(3)
            })
        };
        let mut frames = Frames::new();
        frames.frame(row(), &[], ANCHOR);
        assert_eq!(builds.get(), 0);
        frames.frame(row(), &right_click(), ANCHOR);
        frames.frame(row(), &[redraw()], ANCHOR);
        assert!(frames.menu_is_open(row()));

        let escape = cosmic::iced::keyboard::Key::Named(cosmic::iced::keyboard::key::Named::Escape);
        frames.frame(
            row(),
            &[Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed {
                key: escape.clone(),
                modified_key: escape,
                physical_key: cosmic::iced::keyboard::key::Physical::Unidentified(
                    cosmic::iced::keyboard::key::NativeCode::Unidentified,
                ),
                location: cosmic::iced::keyboard::Location::Standard,
                modifiers: cosmic::iced::keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            })],
            ANCHOR,
        );
        frames.frame(row(), &[redraw()], ANCHOR);
        let closed = builds.get();
        for _ in 0..3 {
            frames.frame(row(), &[redraw()], ANCHOR);
        }
        assert_eq!(builds.get(), closed);
        frames.frame(row(), &right_click(), ANCHOR);
        frames.frame(row(), &[redraw()], ANCHOR);
        assert!(builds.get() > closed);
        assert!(frames.menu_is_open(row()));
    }

    /// A menu beneath opens where nothing in front of it has one, and only
    /// with something in it.
    #[test]
    fn a_menu_beneath_leaves_the_click_to_the_menu_of_what_is_there() {
        let inner = std::rc::Rc::new(std::cell::Cell::new(0));
        let outer = std::rc::Rc::new(std::cell::Cell::new(0));
        let view = |own_menu: bool, items: usize| -> Element<'static, Act> {
            let (inner, outer) = (inner.clone(), outer.clone());
            let content = if own_menu {
                context_menu_lazy(bare_row(), move || {
                    inner.set(inner.get() + 1);
                    menu(3)
                })
            } else {
                bare_row()
            };
            context_menu_beneath(content, move || {
                outer.set(outer.get() + 1);
                menu(items)
            })
        };
        let mut frames = Frames::new();
        frames.frame(view(true, 3), &[], ANCHOR);
        frames.frame(view(true, 3), &right_click(), ANCHOR);
        frames.frame(view(true, 3), &[redraw()], ANCHOR);
        assert!(frames.menu_is_open(view(true, 3)));
        assert!(inner.get() > 0);
        assert_eq!(outer.get(), 0, "the row's own menu took the click");

        let mut frames = Frames::new();
        frames.frame(view(false, 0), &[], ANCHOR);
        frames.frame(view(false, 0), &right_click(), ANCHOR);
        frames.frame(view(false, 0), &[redraw()], ANCHOR);
        assert!(!frames.menu_is_open(view(false, 0)), "it has nothing in it");
        frames.frame(view(false, 3), &right_click(), ANCHOR);
        frames.frame(view(false, 3), &[redraw()], ANCHOR);
        assert!(frames.menu_is_open(view(false, 3)));
    }

    /// A menu open beneath a front such as the command palette closes as
    /// the front takes the keyboard, though it has no message of its own
    /// to close with: it isn't there once the front closes.
    #[test]
    fn a_front_taking_the_keyboard_closes_a_menu_beneath() {
        let view = |front_open: bool| {
            let front: Element<'static, Act> = if front_open {
                click_away(
                    cosmic::iced::widget::Space::new().width(10).height(10),
                    None,
                )
            } else {
                cosmic::iced::widget::Space::new().into()
            };
            focus_holding_layer(row(3), front, front_open)
        };
        let mut frames = Frames::new();
        let _ = frames.frame(view(false), &[], ANCHOR);
        let _ = frames.frame(view(false), &right_click(), ANCHOR);
        let _ = frames.frame(view(false), &[redraw()], ANCHOR);
        assert!(frames.menu_is_open(view(false)), "a right click opened it");
        let _ = frames.frame(view(true), &[redraw()], ANCHOR);
        assert!(
            !frames.menu_is_open(view(false)),
            "the menu came back as the front closed"
        );
    }

    /// An open menu keeps the motions over it from everything beneath it,
    /// and the window's input trace records them all the same.
    #[test]
    fn an_open_menu_does_not_hide_motion_from_the_input_trace() {
        use crate::input_trace::{InputTrace, observe};

        let input = InputTrace::default();
        let traced = || observe(row(3), &input);
        let mut frames = Frames::new();
        let _ = frames.frame(traced(), &[moved(ANCHOR)], ANCHOR);
        let _ = frames.frame(traced(), &right_click(), ANCHOR);
        let _ = frames.frame(traced(), &[redraw()], ANCHOR);
        let further = Point::new(OVER_MENU.x + 1.0, OVER_MENU.y);
        let statuses = frames.frame(traced(), &[moved(OVER_MENU), moved(further)], further);
        assert_eq!(statuses, [Status::Captured, Status::Captured]);
        assert_eq!(input.previous_position(), Some(OVER_MENU));
    }

    #[test]
    fn a_single_item_context_menu_activates_its_visible_item() {
        for move_before_press in [false, true] {
            let mut frames = Frames::new();
            // The popup stays inside the window even when the clicked
            // row fills its width; this point is inside its visible item.
            let point = Point::new(220.0, 32.0);
            let _ = frames.frame(row(1), &[], ANCHOR);
            let _ = frames.frame(row(1), &right_click(), ANCHOR);
            let _ = frames.frame(row(1), &[redraw()], ANCHOR);
            if move_before_press {
                let _ = frames.frame(row(1), &[moved(point)], point);
            }
            let _ = frames.frame(
                row(1),
                &[Event::Mouse(mouse::Event::ButtonPressed(
                    mouse::Button::Left,
                ))],
                point,
            );
            let _ = frames.frame(
                row(1),
                &[Event::Mouse(mouse::Event::ButtonReleased(
                    mouse::Button::Left,
                ))],
                point,
            );
            assert_eq!(frames.messages, vec![Act::Item(0)]);
        }
    }

    #[test]
    fn a_menu_initializes_before_the_pointer_leaves_its_anchor() {
        let mut frames = Frames::new();
        frames.frame(row(3), &[], ANCHOR);
        frames.frame(row(3), &right_click(), ANCHOR);
        // Cursor motion may arrive before the requested redraw. The menu
        // must measure at the opening click before handling that motion.
        frames.frame(row(3), &[moved(OVER_MENU)], OVER_MENU);
        assert!(frames.menu_is_open(row(3)));
    }

    #[test]
    fn an_open_menu_outlives_frames_that_leave_its_items_alone() {
        // The dismissal below must cost something, or it would be no fix at
        // all: a menu that closes on the next frame regardless is useless.
        let mut frames = Frames::new();
        frames.open_menu(6);
        for _ in 0..3 {
            assert!(
                frames.menu_is_open(row(6)),
                "an unchanged menu should stay open across frames"
            );
        }
    }

    #[test]
    fn an_open_menu_losing_items_dismisses_itself() {
        // The native widget measures a position and a size per item once,
        // when the menu opens, and then reads that geometry against every
        // later frame's item list. Shrinking the list used to leave the
        // overlay indexing the new list by the old geometry.
        let mut frames = Frames::new();
        frames.open_menu(6);
        assert!(
            !frames.menu_is_open(row(4)),
            "a menu missing two of its items is not the menu that was opened"
        );
        for items in [3, 1] {
            assert!(!frames.menu_is_open(row(items)));
        }
    }

    #[test]
    fn an_open_menu_gaining_items_dismisses_itself() {
        let mut frames = Frames::new();
        frames.open_menu(2);
        assert!(!frames.menu_is_open(row(9)));
    }

    #[test]
    fn an_open_menu_whose_submenu_changes_dismisses_itself() {
        let row = |inner: usize| -> Element<'static, Act> {
            let button = |index: usize| {
                widget::menu::Item::Button(format!("Item {index}"), None, Act::Item(index))
            };
            let entries = vec![
                button(0),
                widget::menu::Item::Folder("More".to_owned(), (1..=inner).map(button).collect()),
            ];
            context_menu(
                bare_row(),
                widget::menu::items(&std::collections::HashMap::new(), entries),
            )
        };
        for changed in [4, 6] {
            let mut frames = Frames::new();
            frames.frame(row(5), &[], ANCHOR);
            frames.frame(row(5), &right_click(), ANCHOR);
            frames.frame(row(5), &[redraw()], ANCHOR);
            assert!(frames.menu_is_open(row(5)));
            assert!(!frames.menu_is_open(row(changed)));
        }
    }

    #[test]
    fn a_row_that_loses_its_menu_entirely_can_get_it_back() {
        // Sidebar and file rows drop the whole wrapper when a modal opens
        // or the host forbids the commands, so the menu leaves and returns.
        let mut frames = Frames::new();
        frames.open_menu(5);
        assert!(!frames.menu_is_open(bare_row()));
        let _ = frames.frame(row(5), &right_click(), ANCHOR);
        let _ = frames.frame(row(5), &[redraw()], ANCHOR);
        assert!(
            frames.menu_is_open(row(5)),
            "the row should open a fresh menu once its wrapper is back"
        );
    }

    #[test]
    fn a_dismissed_menu_leaves_the_row_able_to_open_another() {
        let mut frames = Frames::new();
        frames.open_menu(6);
        assert!(!frames.menu_is_open(row(3)));
        let _ = frames.frame(row(3), &right_click(), ANCHOR);
        let _ = frames.frame(row(3), &[redraw()], ANCHOR);
        assert!(
            frames.menu_is_open(row(3)),
            "the surface should still open the menu it now has"
        );
    }

    /// `rows` rows in a scrollable, the one at `anchored` carrying `items`.
    fn scrolled(rows: usize, anchored: usize, items: usize) -> Element<'static, Act> {
        let children = (0..rows)
            .map(|index| {
                if index == anchored {
                    row(items)
                } else {
                    row(items + 1)
                }
            })
            .collect::<Vec<_>>();
        widget::scrollable(widget::column::with_children(children))
            .height(Length::Fixed(WINDOW.height))
            .into()
    }

    #[test]
    fn a_menu_in_a_scrollable_survives_its_row_moving_and_leaving() {
        // A row can scroll away, or be replaced at its index by a row whose
        // menu is a different length, while its menu is still up.
        let mut frames = Frames::new();
        let _ = frames.frame(scrolled(40, 0, 5), &[], ANCHOR);
        let _ = frames.frame(scrolled(40, 0, 5), &right_click(), ANCHOR);
        let _ = frames.frame(scrolled(40, 0, 5), &[redraw()], ANCHOR);
        for events in [
            vec![Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -240.0 },
            })],
            vec![moved(OVER_MENU)],
        ] {
            let _ = frames.frame(scrolled(40, 0, 5), &events, OVER_MENU);
        }
        // The anchored row's menu grows, then the row is gone altogether.
        let _ = frames.frame(scrolled(40, 0, 8), &[moved(OVER_MENU)], OVER_MENU);
        let _ = frames.frame(scrolled(3, 2, 8), &[moved(OVER_MENU)], OVER_MENU);
        assert!(
            !frames.menu_is_open(scrolled(3, 9, 5)),
            "no menu should survive its row being replaced"
        );
    }
}

/// Drives `element` laid out in a 400 by 300 window, with the pointer
/// at `at`, returning what `event` published.
fn sent<Message>(
    element: &mut Element<'_, Message>,
    tree: &mut Tree,
    event: &Event,
    at: Point,
) -> Vec<Message> {
    use cosmic::iced::{advanced::clipboard, advanced::layout};
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let window = Size::new(400.0, 300.0);
    let node =
        element
            .as_widget_mut()
            .layout(tree, &renderer, &layout::Limits::new(Size::ZERO, window));
    let mut published = Vec::new();
    let mut shell = Shell::new(&mut published);
    element.as_widget_mut().update(
        tree,
        event,
        Layout::new(&node),
        mouse::Cursor::Available(at),
        &renderer,
        &mut clipboard::Null,
        &mut shell,
        &Rectangle::new(Point::ORIGIN, window),
    );
    published
}

/// A popup the window raised, such as a chat's account picker or a
/// composer's menu, closes as a front such as the command palette takes
/// the keyboard over it, as a press outside it would close it, so it
/// doesn't wait hidden beneath to come back as the front closes. A
/// popover it closed hands the keyboard back to its opener only once the
/// front has let go of it; any other popover's opener, such as one
/// opened over the front, takes it back as ever.
#[test]
fn a_front_taking_the_keyboard_closes_the_popups_raised_beneath() {
    #[derive(Clone, Debug, PartialEq)]
    enum Seen {
        PickerOutside,
        PickerEscape,
        ComposerClosed,
        LaterOutside,
    }
    let view = |front_open: bool, popups_open: bool, later_open: bool| {
        let content = || -> Element<'_, Seen> {
            cosmic::iced::widget::Space::new()
                .width(40)
                .height(40)
                .into()
        };
        let picker = crate::ui_controls::popover(
            widget::button::text("Account"),
            popups_open.then(content),
            widget::popover::Position::Bottom,
            crate::ui_controls::Close::new(Seen::PickerOutside, Id::new("raised.opener"), |_| {
                Seen::PickerEscape
            }),
        );
        let composer = composer_popover(
            widget::button::text("+"),
            popups_open.then(content),
            Id::new("raised.composer"),
            Seen::ComposerClosed,
        );
        // One opened while the front is up, as a dialog's over it would be.
        let later = crate::ui_controls::popover(
            widget::button::text("Later"),
            later_open.then(content),
            widget::popover::Position::Bottom,
            crate::ui_controls::Close::new(Seen::LaterOutside, Id::new("raised.later"), |_| {
                Seen::PickerEscape
            }),
        );
        let base = widget::column::with_children(vec![
            widget::Space::new().height(100).into(),
            picker,
            composer,
            later,
        ]);
        let front: Element<'_, Seen> = if front_open {
            click_away(content(), None)
        } else {
            cosmic::iced::widget::Space::new().into()
        };
        focus_holding_layer(base.into(), front, front_open)
    };
    let focus_returns =
        |opener: &'static str| crate::ui_controls::return_focus::<()>(Id::new(opener)).units() > 0;
    let redraw = Event::Window(window::Event::RedrawRequested(
        cosmic::iced::time::Instant::now(),
    ));
    let away = Point::new(390.0, 290.0);
    let mut element = view(false, true, false);
    let mut tree = Tree::new(element.as_widget());
    assert_eq!(sent(&mut element, &mut tree, &redraw, away), []);
    assert!(focus_returns("raised.opener"));
    element = view(true, true, false);
    tree.diff(element.as_widget_mut());
    let mut closed = sent(&mut element, &mut tree, &redraw, away);
    closed.sort_by_key(|seen| format!("{seen:?}"));
    assert_eq!(closed, [Seen::ComposerClosed, Seen::PickerOutside]);
    assert!(
        !focus_returns("raised.opener"),
        "no focus goes back beneath the front"
    );
    // Asked once: the app closed them, and nothing more is asked.
    element = view(true, false, false);
    tree.diff(element.as_widget_mut());
    assert_eq!(sent(&mut element, &mut tree, &redraw, away), []);
    // A popup opened while the front stays up isn't asked to close, and
    // returns focus to its opener as ever.
    element = view(true, false, true);
    tree.diff(element.as_widget_mut());
    assert_eq!(sent(&mut element, &mut tree, &redraw, away), []);
    assert!(
        focus_returns("raised.later"),
        "a popover the front didn't close returns focus"
    );
    element = view(false, true, false);
    tree.diff(element.as_widget_mut());
    assert_eq!(sent(&mut element, &mut tree, &redraw, away), []);
    assert!(
        focus_returns("raised.opener"),
        "the keyboard is the window's again"
    );
    // A front whose window closed while it held the keyboard holds it
    // no longer.
    element = view(true, true, false);
    tree.diff(element.as_widget_mut());
    let _ = sent(&mut element, &mut tree, &redraw, away);
    assert!(!focus_returns("raised.opener"));
    drop((element, tree));
    assert!(
        focus_returns("raised.opener"),
        "a closed window's front let go"
    );
}

/// A dropdown's menu left open beneath a front such as the command
/// palette closes as the front takes the keyboard, whether or not the
/// front moved focus, so it doesn't come back as the front closes.
#[test]
fn a_front_taking_the_keyboard_closes_a_dropdown_beneath() {
    #[derive(Clone, Debug)]
    struct Chose;
    let view = |front_open: bool| {
        let dropdown =
            crate::ui_controls::field::select(&["Light", "Dark"][..], Some(0), |_| Chose)
                .width(120);
        let front: Element<'_, Chose> = if front_open {
            click_away(
                cosmic::iced::widget::Space::new().width(40).height(40),
                None,
            )
        } else {
            cosmic::iced::widget::Space::new().into()
        };
        focus_holding_layer(dropdown.into(), front, front_open)
    };
    let menu_shown = |element: &mut Element<'_, Chose>, tree: &mut Tree| {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let window = Size::new(400.0, 300.0);
        let node = element.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, window),
        );
        element
            .as_widget_mut()
            .overlay(
                tree,
                Layout::new(&node),
                &renderer,
                &Rectangle::new(Point::ORIGIN, window),
                Vector::ZERO,
            )
            .is_some()
    };
    let redraw = Event::Window(window::Event::RedrawRequested(
        cosmic::iced::time::Instant::now(),
    ));
    let away = Point::new(390.0, 290.0);
    let mut element = view(false);
    let mut tree = Tree::new(element.as_widget());
    // As a running interface does, it diffs a tree once it is built: a
    // dropdown whose choices change closes its menu then.
    tree.diff(element.as_widget_mut());
    let _ = sent(&mut element, &mut tree, &redraw, away);
    let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    let _ = sent(&mut element, &mut tree, &press, Point::new(10.0, 10.0));
    assert!(menu_shown(&mut element, &mut tree), "a click opened it");
    element = view(true);
    tree.diff(element.as_widget_mut());
    let _ = sent(&mut element, &mut tree, &redraw, away);
    element = view(false);
    tree.diff(element.as_widget_mut());
    let _ = sent(&mut element, &mut tree, &redraw, away);
    assert!(
        !menu_shown(&mut element, &mut tree),
        "the menu came back as the front closed"
    );
}

/// A press of any button beyond a transient surface, Back and Forward
/// and the rest included, or a touch, dismisses it, and nothing beneath
/// answers; a press on the surface itself does not. So it is over every
/// kind of layer: one beside its base, one that takes the keyboard, one
/// that owns its region, and one that hides its base.
#[test]
fn any_press_beyond_a_click_away_surface_dismisses_it() {
    use cosmic::iced::touch;
    #[derive(Clone, Debug, PartialEq)]
    enum Seen {
        Dismiss,
        Base,
    }
    let view = |kind: usize| {
        let base = widget::mouse_area(
            cosmic::iced::widget::Space::new()
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .on_press(Seen::Base)
        .on_right_press(Seen::Base)
        .on_middle_press(Seen::Base);
        let front = click_away(
            opaque(cosmic::iced::widget::Space::new().width(40).height(40)),
            Some(Seen::Dismiss),
        );
        match kind {
            0 => layer(base.into(), front),
            1 => focus_holding_layer(base.into(), front, true),
            2 => covering_layer(base.into(), front),
            _ => exclusive_layer(base.into(), Some(front)),
        }
    };
    for kind in 0..4 {
        let mut element = view(kind);
        let mut tree = Tree::new(element.as_widget());
        let beyond = Point::new(200.0, 200.0);
        for button in [
            mouse::Button::Left,
            mouse::Button::Right,
            mouse::Button::Middle,
            mouse::Button::Back,
            mouse::Button::Forward,
            mouse::Button::Other(9),
        ] {
            let press = Event::Mouse(mouse::Event::ButtonPressed(button));
            assert_eq!(
                sent(&mut element, &mut tree, &press, beyond),
                [Seen::Dismiss],
                "layer {kind}: {button:?}"
            );
            let on_surface = Point::new(20.0, 20.0);
            assert_eq!(
                sent(&mut element, &mut tree, &press, on_surface),
                [],
                "layer {kind}: {button:?}"
            );
        }
        let touch = |position| {
            Event::Touch(touch::Event::FingerPressed {
                id: touch::Finger(0),
                position,
            })
        };
        // A finger's press is where the finger is; the pointer is there.
        assert_eq!(
            sent(&mut element, &mut tree, &touch(beyond), beyond),
            [Seen::Dismiss]
        );
        let on_surface = Point::new(20.0, 20.0);
        assert_eq!(
            sent(&mut element, &mut tree, &touch(on_surface), on_surface),
            []
        );
    }
}

#[test]
fn live_tooltip_builds_lazily_and_refreshes_when_generation_advances() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    };

    let generation = Arc::new(AtomicU64::new(1));
    let builds = Arc::new(AtomicUsize::new(0));
    let body = Arc::new(Mutex::new("Initial".to_owned()));

    let gen_ref = generation.clone();
    let builds_ref = builds.clone();
    let body_ref = body.clone();
    let mut element: Element<'_, ()> = tooltip_above_live(
        cosmic::iced::widget::Space::new().width(80).height(20),
        move || gen_ref.load(Ordering::Acquire),
        move || {
            builds_ref.fetch_add(1, Ordering::Relaxed);
            TipBody::from(body_ref.lock().unwrap().clone())
        },
    );
    let mut tree = Tree::new(element.as_widget());
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 200.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    // Never called while closed.
    assert_eq!(builds.load(Ordering::Relaxed), 0);

    // Hover over the control and advance past TOOLTIP_DELAY without rebuilding `element`.
    let inside = mouse::Cursor::Available(Point::new(10.0, 10.0));
    let mut messages = Vec::new();
    let mut dispatch = |event: Event, element: &mut Element<'_, ()>, tree: &mut Tree| {
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            tree,
            &event,
            Layout::new(&node),
            inside,
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut shell,
            &viewport,
        );
    };
    let start = Instant::now();
    dispatch(
        Event::Window(window::Event::Focused),
        &mut element,
        &mut tree,
    );
    dispatch(
        Event::Mouse(mouse::Event::CursorMoved {
            position: Point::new(10.0, 10.0),
        }),
        &mut element,
        &mut tree,
    );
    // Update the underlying body before the tooltip opens.
    *body.lock().unwrap() = "CPU: 12%".to_owned();
    generation.store(2, Ordering::Release);
    dispatch(
        Event::Window(window::Event::RedrawRequested(
            start + TOOLTIP_DELAY + Duration::from_millis(50),
        )),
        &mut element,
        &mut tree,
    );
    assert_eq!(builds.load(Ordering::Relaxed), 0);

    // Opening overlay builds once with the latest body (gen 2).
    let first_width = {
        let overlay = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("tooltip overlay open");
        overlay::Nested::new(overlay)
            .layout(&renderer, viewport.size())
            .size()
            .width
    };
    assert_eq!(builds.load(Ordering::Relaxed), 1);

    // Calling overlay again at the same generation does NOT rebuild.
    let _ = element
        .as_widget_mut()
        .overlay(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &viewport,
            Vector::ZERO,
        )
        .expect("tooltip overlay still open");
    assert_eq!(builds.load(Ordering::Relaxed), 1);

    // Advancing generation with a much wider body refreshes the open overlay
    // without rebuilding the enclosing element.
    *body.lock().unwrap() =
        "CPU: 98%, 16 cores · load average 12.4, Memory: 15.1 GB of 16.0 GB".to_owned();
    generation.store(3, Ordering::Release);
    let second_width = {
        let overlay = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("tooltip overlay refreshed");
        overlay::Nested::new(overlay)
            .layout(&renderer, viewport.size())
            .size()
            .width
    };
    assert_eq!(builds.load(Ordering::Relaxed), 2);
    assert!(
        second_width > first_width,
        "refreshed tooltip should relayout to new body: first={first_width}, second={second_width}"
    );
}

#[test]
fn live_tooltip_does_not_mutate_overlay_between_layout_and_draw() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    };

    let generation = Arc::new(AtomicU64::new(1));
    let builds = Arc::new(AtomicUsize::new(0));
    let body: Arc<Mutex<TipBody<'static>>> = Arc::new(Mutex::new(TipBody::from("Waiting…")));

    let gen_ref = generation.clone();
    let builds_ref = builds.clone();
    let body_ref = body.clone();
    let mut element: Element<'_, ()> = tooltip_above_live(
        cosmic::iced::widget::Space::new().width(80).height(20),
        move || gen_ref.load(Ordering::Acquire),
        move || {
            builds_ref.fetch_add(1, Ordering::Relaxed);
            body_ref.lock().unwrap().clone()
        },
    );
    let mut tree = Tree::new(element.as_widget());
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let viewport = Rectangle::new(Point::ORIGIN, Size::new(500.0, 200.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let inside = mouse::Cursor::Available(Point::new(10.0, 10.0));
    let mut messages = Vec::new();
    let mut dispatch = |event: Event, element: &mut Element<'_, ()>, tree: &mut Tree| {
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            tree,
            &event,
            Layout::new(&node),
            inside,
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut shell,
            &viewport,
        );
    };
    let start = Instant::now();
    dispatch(
        Event::Window(window::Event::Focused),
        &mut element,
        &mut tree,
    );
    dispatch(
        Event::Mouse(mouse::Event::CursorMoved {
            position: Point::new(10.0, 10.0),
        }),
        &mut element,
        &mut tree,
    );
    dispatch(
        Event::Window(window::Event::RedrawRequested(
            start + TOOLTIP_DELAY + Duration::from_millis(50),
        )),
        &mut element,
        &mut tree,
    );

    // Step 1: UserInterface::update lays out the overlay at generation 1 (plain text).
    let layout_v1 = {
        let overlay = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("overlay open");
        overlay::Nested::new(overlay).layout(&renderer, viewport.size())
    };
    assert_eq!(builds.load(Ordering::Relaxed), 1);

    // Step 2: Generation advances asynchronously BEFORE UserInterface::draw,
    // changing the tooltip shape completely (Text -> multi-row RichTip).
    *body.lock().unwrap() = TipBody::Rich(RichTip::new("This computer").rows([
        TipRow::new("CPU", "98%").detail("16 cores · load average 12.4"),
        TipRow::new("Memory", "13.6 GB of 16.0 GB").detail("swap 1.2 GB"),
        TipRow::new("Home disk", "238 GB of 1.98 TB"),
    ]));
    generation.store(2, Ordering::Release);

    // Step 3: UserInterface::draw calls root.overlay() and draws with layout_v1.
    // It MUST NOT rebuild or mutate tree.children[1] out from under layout_v1.
    let theme = Theme::dark();
    let style = renderer::Style::default();
    {
        let overlay = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("overlay still open");
        assert_eq!(
            builds.load(Ordering::Relaxed),
            1,
            "overlay() during draw must not mutate tip content out from under cached layout"
        );
        overlay::Nested::new(overlay).draw(
            &mut renderer,
            &theme,
            &style,
            Layout::new(&layout_v1),
            inside,
        );
    }

    // Step 4: Next UserInterface::update calls overlay.layout(), which cleanly
    // refreshes to generation 2 (RichTip), diffs tree.children[1], and draws.
    {
        let overlay = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("overlay open for gen 2");
        let mut nested = overlay::Nested::new(overlay);
        let layout_v2 = nested.layout(&renderer, viewport.size());
        assert_eq!(builds.load(Ordering::Relaxed), 2);
        assert!(
            layout_v2.size().height > layout_v1.size().height,
            "RichTip layout should be taller than single-line text: v1={:?}, v2={:?}",
            layout_v1.size(),
            layout_v2.size()
        );
        nested.draw(
            &mut renderer,
            &theme,
            &style,
            Layout::new(&layout_v2),
            inside,
        );
    }
}

#[test]
fn hosted_live_tooltip_diffs_tree_after_skipped_surface_claim() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    };

    // Helper widget that claims the host's single surface-tip slot while
    // `blocking` is true, forcing any later tooltip in the same `tip_host`
    // to have its measurement closure skipped by `surface_tip::claim`.
    struct Blocker(Arc<AtomicBool>);
    impl Widget<Option<SurfaceTip>, Theme, Renderer> for Blocker {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Fixed(1.0), Length::Fixed(1.0))
        }
        fn layout(
            &mut self,
            _tree: &mut Tree,
            _renderer: &Renderer,
            limits: &layout::Limits,
        ) -> layout::Node {
            layout::atomic(limits, 1.0, 1.0)
        }
        fn update(
            &mut self,
            _tree: &mut Tree,
            _event: &Event,
            _layout: Layout<'_>,
            _cursor: mouse::Cursor,
            _renderer: &Renderer,
            _clipboard: &mut dyn Clipboard,
            _shell: &mut Shell<'_, Option<SurfaceTip>>,
            _viewport: &Rectangle,
        ) {
            if self.0.load(Ordering::Acquire) {
                surface_tip::claim(
                    Rectangle::new(Point::ORIGIN, Size::new(10.0, 10.0)),
                    TipSide::Below,
                    &TipBody::from("Blocker"),
                    || Size::new(40.0, 20.0),
                );
            }
        }
        fn draw(
            &self,
            _tree: &Tree,
            _renderer: &mut Renderer,
            _theme: &Theme,
            _style: &renderer::Style,
            _layout: Layout<'_>,
            _cursor: mouse::Cursor,
            _viewport: &Rectangle,
        ) {
        }
    }

    let blocking = Arc::new(AtomicBool::new(false));
    let generation = Arc::new(AtomicU64::new(1));
    let body: Arc<Mutex<TipBody<'static>>> = Arc::new(Mutex::new(TipBody::from("Waiting…")));

    let gen_ref = generation.clone();
    let body_ref = body.clone();
    let live_tip = tooltip_above_live(
        cosmic::iced::widget::Space::new().width(80).height(20),
        move || gen_ref.load(Ordering::Acquire),
        move || body_ref.lock().unwrap().clone(),
    );
    let mut host: Element<'_, Option<SurfaceTip>> = tip_host(
        widget::row::with_children(vec![Element::new(Blocker(blocking.clone())), live_tip]),
        true,
        |tip| tip,
    );
    let mut tree = Tree::new(host.as_widget());
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 200.0));
    let node = host.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let mut messages = Vec::new();
    let on_live = Point::new(40.0, 10.0);
    let mut dispatch = |event: Event, messages: &mut Vec<Option<SurfaceTip>>| {
        let mut shell = Shell::new(messages);
        host.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(on_live),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut shell,
            &viewport,
        );
    };
    let t0 = Instant::now();
    dispatch(Event::Window(window::Event::Focused), &mut messages);
    dispatch(
        Event::Mouse(mouse::Event::CursorMoved { position: on_live }),
        &mut messages,
    );
    // Step 1: Open live tip at gen 1 (Text) -> tree.children[1] holds Text tree.
    let t1 = t0 + TOOLTIP_DELAY + Duration::from_millis(50);
    dispatch(
        Event::Window(window::Event::RedrawRequested(t1)),
        &mut messages,
    );
    assert!(matches!(
        messages.last(),
        Some(Some(SurfaceTip {
            body: TipBody::Text(_),
            ..
        }))
    ));

    // Step 2: Advance gen to 2 with a different widget tree shape (RichTip)
    // while `Blocker` claims the host first. `claim_surface_tip` refreshes
    // `source.built` to gen 2 and clears `tip.content = None`, then
    // `surface_tip::claim` skips the measurement closure, leaving
    // `tree.children[1]` still holding the gen 1 Text tree.
    blocking.store(true, Ordering::Release);
    *body.lock().unwrap() = TipBody::Rich(
        RichTip::new("This computer")
            .rows([TipRow::new("CPU", "42%").detail("16 cores · load average 1.5")]),
    );
    generation.store(2, Ordering::Release);
    dispatch(
        Event::Window(window::Event::RedrawRequested(
            t1 + Duration::from_millis(10),
        )),
        &mut messages,
    );
    assert!(matches!(
        messages.last(),
        Some(Some(SurfaceTip {
            body: TipBody::Text(text),
            ..
        })) if text == "Blocker"
    ));

    // Step 3: Release blocker at the SAME generation 2. `source.refresh()`
    // returns false, `tip.content` is newly created as RichTip, and
    // `tree.children[1]` MUST be diffed before laying out RichTip.
    blocking.store(false, Ordering::Release);
    dispatch(
        Event::Window(window::Event::RedrawRequested(
            t1 + Duration::from_millis(20),
        )),
        &mut messages,
    );
    assert!(matches!(
        messages.last(),
        Some(Some(SurfaceTip {
            body: TipBody::Rich(_),
            ..
        }))
    ));
}

/// A key is taken from a control that is cut off, whether by the scrollable
/// it is in or by what is around that, and from no other.
#[test]
fn a_key_is_taken_from_a_named_control_that_is_cut_off() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::{Point, keyboard};
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let wide = Rectangle::new(Point::ORIGIN, Size::new(400.0, 200.0));
    let narrow = Rectangle::new(Point::ORIGIN, Size::new(220.0, 200.0));
    let named = Id::new("answer");
    let taken = |above: f32, scrolled: f32, viewport: Rectangle, focused: Id| {
        let button = |id: &Id| {
            crate::ui_controls::button::secondary("Allow this command")
                .id(id.clone())
                .on_press(false)
        };
        let list = Id::new("list");
        let mut content = key_out_of_view(
            widget::scrollable(
                widget::column::with_capacity(4)
                    .push(widget::Space::new().height(above))
                    .push(
                        widget::row::with_capacity(2)
                            .push(widget::Space::new().width(200))
                            .push(button(&named)),
                    )
                    .push(
                        widget::row::with_capacity(2)
                            .push(widget::Space::new().width(200))
                            .push(button(&Id::new("other"))),
                    )
                    .push(widget::Space::new().height(600)),
            )
            .id(list.clone())
            .width(Length::Fill)
            .height(Length::Fill),
            vec![named.clone()],
            |event| matches!(event, keyboard::Event::KeyPressed { .. }).then_some(true),
        );
        let mut tree = Tree::new(&content);
        let node = content.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, wide.size()),
        );
        let mut scroll = operation::scrollable::scroll_to::<()>(
            list,
            operation::scrollable::AbsoluteOffset {
                x: None,
                y: Some(scrolled),
            },
        );
        content
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut scroll);
        let mut focus = operation::focusable::focus::<()>(focused);
        content
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut focus);
        let key = keyboard::Key::Named(keyboard::key::Named::Enter);
        let mut messages = Vec::new();
        content.as_widget_mut().update(
            &mut tree,
            &Event::Keyboard(keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            }),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        messages.contains(&true)
    };
    assert!(!taken(0.0, 0.0, wide, named.clone()), "all of it shows");
    assert!(taken(400.0, 0.0, wide, named.clone()), "below the list");
    assert!(!taken(400.0, 390.0, wide, named.clone()), "scrolled to");
    assert!(taken(0.0, 0.0, narrow, named.clone()), "past the pane");
    assert!(!taken(0.0, 0.0, narrow, Id::new("other")), "not asked for");
}

/// Option types characters on macOS, such as `@` on a German keyboard; Alt
/// makes a chord everywhere else.
#[test]
fn option_types_on_macos_and_alt_is_a_chord_elsewhere() {
    use cosmic::iced::keyboard::Modifiers as Held;
    for (held, macos, linux) in [
        (Held::empty(), false, false),
        (Held::SHIFT, false, false),
        (Held::ALT, false, true),
        (Held::ALT | Held::SHIFT, false, true),
        (Held::CTRL, true, true),
        (Held::LOGO, true, true),
        (Held::ALT | Held::LOGO, true, true),
    ] {
        assert_eq!(super::chord_held(held, true), macos, "{held:?} on macOS");
        assert_eq!(super::chord_held(held, false), linux, "{held:?} on Linux");
    }
}

/// Escape is a dialog's ahead of the field that would blur on it. A menu open
/// in the dialog takes it first, and one held down answers once.
#[test]
fn escape_answers_a_dialog_once_the_menu_open_in_it_has_closed() {
    use cosmic::iced::keyboard::{Event as Key, key::Named};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Point, Size, event::Status, keyboard};

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Entry;
    impl widget::menu::Action for Entry {
        type Message = u8;
        fn message(&self) -> u8 {
            2
        }
    }

    let escape = |repeat| {
        Event::Keyboard(Key::KeyPressed {
            key: keyboard::Key::Named(Named::Escape),
            modified_key: keyboard::Key::Named(Named::Escape),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat,
        })
    };
    let field = Id::from("dialog.field");
    let content = widget::column::with_children(vec![
        context_menu(
            widget::button::custom(cosmic::iced::widget::Space::new().width(100).height(40))
                .on_press(0_u8),
            widget::menu::items(
                &std::collections::HashMap::new(),
                vec![widget::menu::Item::Button("Copy", None, Entry)],
            ),
        ),
        widget::text_input("", "typed")
            .id(field.clone())
            .on_input(|_| 0_u8)
            .into(),
    ]);
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut ui = UserInterface::build(
        dialog(content, || 1_u8),
        Size::new(400.0, 400.0),
        Cache::new(),
        &mut renderer,
    );
    let mut send = |events: &[Event]| {
        let mut messages = Vec::new();
        let (_, statuses) = ui.update(
            events,
            mouse::Cursor::Available(Point::new(20.0, 20.0)),
            &mut renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut messages,
        );
        (messages, statuses)
    };
    send(&[
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
    ]);
    assert!(send(&[escape(false)]).0.is_empty(), "the menu's");
    assert_eq!(
        send(&[escape(true)]),
        (Vec::new(), vec![Status::Captured]),
        "held from the menu"
    );
    assert_eq!(send(&[escape(false)]), (vec![1], vec![Status::Captured]));

    ui.operate(&renderer, &mut operation::focusable::focus::<()>(field));
    let mut messages = Vec::new();
    let _ = ui.update(
        &[escape(false)],
        mouse::Cursor::Unavailable,
        &mut renderer,
        &mut cosmic::iced::advanced::clipboard::Null,
        &mut messages,
    );
    assert_eq!(messages, [1], "from a field in it");
}

/// A dialog says what it is by its title, however its header is built. One that
/// takes its place is the same node, whose new title is said.
#[test]
fn a_dialog_is_named_by_its_title() {
    use cosmic::iced::mouse;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use iced_accessibility::accesskit::{Live, NodeId, Role};
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut cache = Cache::new();
    let mut read = |title: &'static str, cache: &mut Cache| {
        let content: Element<'_, ()> = widget::column::with_children(vec![
            // A button ahead of the title, and the title in a wrapper.
            widget::row::with_children(vec![
                crate::ui_controls::button::secondary("Back")
                    .on_press(())
                    .into(),
                focus_scope(widget::text(title)),
            ])
            .into(),
            widget::text("This can't be undone.").into(),
            crate::ui_controls::button::secondary("Cancel")
                .on_press(())
                .into(),
        ])
        .into();
        let ui = UserInterface::build(
            dialog(content, || ()),
            Size::new(400.0, 200.0),
            std::mem::take(cache),
            &mut renderer,
        );
        let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
        let dialogs: Vec<_> = tree
            .root()
            .iter()
            .chain(tree.children())
            .filter(|node| node.node().role() == Role::Dialog)
            .collect();
        assert_eq!(dialogs.len(), 1);
        assert!(dialogs[0].node().is_modal());
        // Only the title is said, not everything else that changes in it.
        for inside in tree.root().iter().chain(tree.children()) {
            if dialogs[0]
                .node()
                .children()
                .contains(&NodeId::from(inside.id().clone()))
            {
                let quiet = dialogs[0].node().live().map(|_| Live::Off);
                assert_eq!(inside.node().live(), quiet);
            }
        }
        let found = (
            NodeId::from(dialogs[0].id().clone()),
            dialogs[0].node().label().map(str::to_owned),
            dialogs[0].node().live(),
        );
        *cache = ui.into_cache();
        found
    };
    let (first, name, live) = read("Delete it?", &mut cache);
    assert_eq!(name.as_deref(), Some("Delete it?"));
    assert_eq!(live, None);
    for title in ["Delete them all?", "Delete it?"] {
        let (next, name, live) = read(title, &mut cache);
        assert_eq!(name.as_deref(), Some(title));
        assert_eq!(live, Some(Live::Polite));
        assert_eq!(first, next);
    }
}

/// A tooltip never opens for a screen reader, so what it says beyond its
/// control's name is the control's description: once, and only where the tip
/// itself would show.
#[test]
fn a_tooltip_describes_its_control_once() {
    use iced_accessibility::accesskit::Role;

    let button = || {
        widget::button::custom(widget::Space::new().width(40).height(20))
            .name("Commit")
            .on_press(())
    };
    let greyed = || widget::button::custom(widget::Space::new()).name("Commit");
    // Each button's description, in order.
    let described = |element: Element<'_, ()>| -> Vec<Option<String>> {
        let mut element = element;
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 200.0)),
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .filter(|node| node.node().role() == Role::Button)
            .map(|node| node.node().description().map(str::to_owned))
            .collect()
    };
    let says = |text: &str| vec![Some(text.to_owned())];

    assert_eq!(
        described(tooltip(button(), "Stage changes first")),
        says("Stage changes first")
    );
    assert_eq!(described(tooltip(button(), "Commit")), [None::<String>]);
    assert_eq!(
        described(tooltip(
            button(),
            RichTip::new("Commit").shortcut("Shift+F8").note("On main")
        )),
        says("Shortcut: Shift F8\nOn main")
    );
    assert_eq!(
        described(tooltip(button().description("Its own words"), "Others")),
        says("Its own words")
    );
    assert_eq!(
        described(tooltip_above_live(
            button(),
            || 1,
            || TipBody::from("Up to date".to_owned())
        )),
        says("Up to date"),
        "never having opened"
    );

    // Only a whole phrase of the name counts as said.
    let named = |name: &'static str| {
        widget::button::custom(widget::Space::new().width(40).height(20))
            .name(name)
            .on_press(())
    };
    for (name, tip) in [
        ("Close other tabs", "Close"),
        ("Close other tabs", "tabs"),
        ("Context 15% used", "5% used"),
        ("Recommit", "commit"),
    ] {
        assert_eq!(described(tooltip(named(name), tip)), says(tip), "{name}");
    }
    for (name, tip) in [
        ("Account: Work, 5% left", "Work"),
        ("Account: Work, 5% left", "5% left"),
        ("Fix login · Cagents", "Fix login"),
        ("Open (Ready)", "Ready"),
        ("Nothing to commit", "Nothing to commit."),
        (
            "Runs again at 09:00, show the schedule",
            "Show the schedule",
        ),
        ("Load\nUp to date", "Up to date"),
    ] {
        assert_eq!(
            described(tooltip(named(name), tip)),
            [None::<String>],
            "{name}"
        );
    }

    // libcosmic's own buttons describe themselves with nothing, which is no
    // description. A tip that only repeats the label leaves it so.
    let link = |label: &'static str| widget::button::link(label).on_press(());
    let address = "https://example.test/plan.md";
    assert_eq!(
        described(tooltip(link("Open artifact: Plan"), address)),
        says(address)
    );
    assert_eq!(
        described(tooltip(link("Turn on").description(" "), "Offer it again")),
        says("Offer it again")
    );
    assert_eq!(described(tooltip(link(address), address)), says(""));
    assert_eq!(
        described(tooltip(
            link("Open artifact: https://example.test/plan.md"),
            address
        )),
        says("")
    );
    assert_eq!(
        described(tooltip(link("Open").description("Its own words"), "Others")),
        says("Its own words")
    );

    // A row can show what the name says in other words.
    let picker = RichTip::new("Choose a model")
        .row(TipRow::new("Model", "Synthetic").named())
        .note("Applies from the next turn");
    assert!(
        TipBody::from(picker.clone())
            .plain()
            .contains("Model: Synthetic")
    );
    assert_eq!(
        described(tooltip(named("Choose a model, now Synthetic"), picker)),
        says("Applies from the next turn")
    );

    // A tip can come with the words to say, or with none.
    assert_eq!(
        described(tooltip_described(button(), "Commit\nmain", "On main")),
        says("On main")
    );
    assert_eq!(
        described(tooltip_described(button(), "On main", "")),
        [None::<String>]
    );

    // A disabled control's tip shows only to say why it is.
    assert_eq!(
        described(tooltip(greyed(), "Stage changes")),
        [None::<String>]
    );
    assert_eq!(
        described(disabled_tooltip(greyed(), "Nothing to commit")),
        says("Nothing to commit")
    );

    // The tip speaks for the control it is on, not for its neighbours, and
    // one around several controls for none of them.
    let pair =
        |first: Element<'static, ()>| widget::row::with_children(vec![first, button().into()]);
    assert_eq!(
        described(pair(tooltip(button(), "First")).into()),
        [Some("First".to_owned()), None]
    );
    assert_eq!(
        described(tooltip(pair(button().into()), "Both")),
        [None::<String>, None]
    );
    // An icon button names and describes itself by the same tip.
    assert_eq!(
        described(
            crate::ui_controls::icon_button(
                crate::ui_controls::Icon::Close,
                RichTip::new("Close").shortcut("F8"),
            )
            .on_press(())
            .into()
        ),
        says("Shortcut: F8")
    );
}

/// What a key does from a control is heard after what the control says of
/// itself, once, and not on one that is off.
#[test]
fn a_controls_own_description_comes_before_what_a_key_does() {
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use iced_accessibility::accesskit::Role;

    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let button = |name: &'static str| crate::ui_controls::button::secondary(name).on_press(());
    let controls: Element<'_, ()> = widget::column::with_children(vec![
        button("Copy").into(),
        button("Copy all").description("Copies every line").into(),
        button("Close")
            .description("Closes it\nEscape: Closes it")
            .into(),
        crate::ui_controls::button::secondary::<()>("Send")
            .description("Nothing is written")
            .into(),
        // libcosmic's own describes itself with nothing.
        widget::button::link("Open").on_press(()).into(),
    ])
    .into();
    let ui = UserInterface::build(
        describe_controls(controls, Some("Escape: Deny".into())),
        Size::new(400.0, 400.0),
        Cache::new(),
        &mut renderer,
    );
    let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
    let said: Vec<_> = tree
        .root()
        .iter()
        .chain(tree.children())
        .filter(|node| node.node().role() == Role::Button)
        .map(|node| {
            let node = node.node();
            (
                node.label().unwrap_or_default(),
                node.description().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        said,
        [
            ("Copy", "Escape: Deny"),
            ("Copy all", "Copies every line\nEscape: Deny"),
            ("Close", "Closes it\nEscape: Closes it"),
            ("Send", "Nothing is written"),
            ("Open", "Escape: Deny"),
        ]
    );
}
