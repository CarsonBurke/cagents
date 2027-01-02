use super::*;
use crate::agent::Provider;
use crate::sidebar::SidebarChannel;

/// Presses `event` in the open palette as the window does: the palette's
/// widgets answer it first, with keyboard focus on `focus`, and then the
/// window hears the key, captured or not, after their messages.
pub(super) fn press_in_palette(app: &mut Cagents, focus: widget::Id, event: keyboard::Event) {
    use iced::{
        Size,
        advanced::{clipboard, widget::operation::Outcome},
        futures::{StreamExt, executor::block_on},
        mouse,
        runtime::user_interface::{Cache, UserInterface},
    };

    let mut renderer = super::super::tests::headless_renderer();
    let (messages, statuses) = {
        let surface = app.palette_surface().expect("the palette is open");
        let mut ui = UserInterface::build(
            surface,
            Size::new(800.0, 600.0),
            Cache::default(),
            &mut renderer,
        );
        let mut stream =
            iced::runtime::task::into_stream(iced::widget::operation::focus::<Message>(focus))
                .expect("a focus operation");
        while let Some(action) = block_on(stream.next()) {
            if let iced::runtime::Action::Widget(mut operation) = action {
                loop {
                    ui.operate(&renderer, operation.as_mut());
                    match operation.finish() {
                        Outcome::Chain(next) => operation = next,
                        _ => break,
                    }
                }
            }
        }
        let mut messages = Vec::new();
        let (_, statuses) = ui.update(
            &[iced::Event::Keyboard(event.clone())],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        (messages, statuses)
    };
    for message in messages {
        drop(app.update(message));
    }
    drop(app.update(Message::KeyEvent {
        event,
        captured: statuses == [iced::event::Status::Captured],
    }));
}

#[test]
fn a_dialog_a_palette_entry_opens_hands_tab_back_when_it_closes() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.core.set_keyboard_nav(true);
    drop(app.update(Message::Palette(Action::Open)));
    assert!(!app.core.keyboard_nav(), "the results own Tab");
    // The entry runs as the palette closes, while its Tab is still
    // suppressed: the dialog must not keep that as the reader's choice.
    drop(app.update(Message::Palette(Action::Run(MessageBox(Box::new(
        Message::ResumeConversation(resume_ui::Action::Open),
    ))))));
    assert!(!app.palette.is_open());
    assert!(app.resume_ui.open);
    assert!(!app.core.keyboard_nav(), "the picker owns Tab");
    drop(app.update(Message::ResumeConversation(resume_ui::Action::Close)));
    assert!(!app.resume_ui.open);
    assert!(app.core.keyboard_nav(), "the reader's choice is restored");
}

/// One result is highlighted, whichever of the pointer and the keys moved
/// last: the pointer moves the row Enter takes and draws nothing of its own.
#[test]
fn the_pointer_moves_the_row_enter_takes() {
    for theme in [cosmic::Theme::light(), cosmic::Theme::dark()] {
        let cosmic::theme::Button::Custom { hovered, .. } = sidebar::navigation_row_style(false)
        else {
            unreachable!("palette rows are custom styled");
        };
        assert_eq!(hovered(false, &theme).background, None);
    }
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.update(Message::Palette(Action::Open)));
    assert_eq!(app.selected_palette_index(), Some(0));
    drop(app.update(Message::Palette(Action::Pointed(1))));
    assert_eq!(app.selected_palette_index(), Some(1));
    drop(app.step_palette_selection(ListStep::Next));
    assert_eq!(
        app.selected_palette_index(),
        Some(2),
        "the keys go on from it"
    );
}

#[test]
fn overlay_card_uses_elevated_floating_surface_across_themes() {
    use cosmic::iced::widget::container::Catalog;
    for theme in [
        cosmic::Theme::dark(),
        cosmic::Theme::light(),
        cosmic::Theme::dark_hc(),
        cosmic::Theme::light_hc(),
    ] {
        let style = theme.style(&overlay_card());
        let elevated = theme.style(&crate::design::elevated());
        let expected_fill = crate::design::floating_fill(&theme);
        assert_eq!(
            style.background,
            Some(cosmic::iced::Background::Color(expected_fill))
        );
        assert!(
            (expected_fill.a - 1.0).abs() < 1e-6,
            "overlay surface fill must be opaque: {expected_fill:?}"
        );
        assert_eq!(style.border.color, crate::design::elevated_border(&theme));
        assert_eq!(style.border, elevated.border);
        assert_eq!(style.shadow, elevated.shadow);
    }
}

#[test]
fn a_focused_row_draws_the_focus_ring_apart_from_its_selection_fill() {
    let theme = cosmic::Theme::dark();
    let focus_bg = Some(iced::Background::Color(design::focus_fill(&theme)));
    for selected in [false, true] {
        let cosmic::theme::Button::Custom {
            active, hovered, ..
        } = sidebar::navigation_row_style(selected)
        else {
            unreachable!("palette rows are custom styled");
        };
        let resting = active(false, &theme);
        let focused = active(true, &theme);
        assert_eq!(resting.outline_width, 0.0, "selected: {selected}");
        if selected {
            assert!(focused.outline_width > 0.0, "selected: {selected}");
            assert_eq!(focused.outline_color, design::focus_edge(&theme));
            assert!(hovered(true, &theme).outline_width > 0.0);
            assert_eq!(focused.background, resting.background);
        } else {
            assert_eq!(focused.background, focus_bg);
            assert_eq!(focused.outline_width, 0.0);
            assert_eq!(hovered(true, &theme).background, focus_bg);
        }
    }
}

#[test]
fn enter_on_a_focused_row_that_cannot_open_chooses_nothing_else() {
    let (mut app, _, ids) = super::super::sidebar_selection_ui::tests::fixture();
    drop(app.update(Message::Palette(Action::Query("#Channel".into()))));
    let row = |app: &Cagents, channel| {
        app.palette
            .results()
            .find_map(|entry| match &entry.message {
                Message::Sidebar(SidebarAction::ActivateRow(activation))
                    if activation.row() == SelectionRow::Channel(channel) =>
                {
                    entry.identity.clone()
                }
                _ => None,
            })
            .expect("the channel is a palette result")
    };
    let selected = app.palette.selected.clone().expect("a selection");
    let (focused, other) = if selected == row(&app, ids[0]) {
        (ids[1], ids[0])
    } else {
        (ids[0], ids[1])
    };
    assert_eq!(selected, row(&app, other));
    let focus = row(&app, focused).widget_id();
    // The focused row's channel moved to another checkout since the
    // palette listed it, so its activation is refused and the palette
    // stays open on the selection, another channel.
    Arc::make_mut(&mut app.durable)
        .channels
        .iter_mut()
        .find(|channel| channel.id == focused)
        .unwrap()
        .checkout = Some("/selection-project/new-checkout".into());
    app.refresh_sidebar_channels();
    press_in_palette(
        &mut app,
        focus,
        crate::app::tests::KeyPress::named(keyboard::key::Named::Enter)
            .code(keyboard::key::Code::Enter)
            .event(),
    );
    assert!(app.palette.is_open(), "the refused row keeps the palette");
    assert_eq!(
        app.durable.active_channel,
        Some(ids[2]),
        "the Enter the row answered did not also open the selection"
    );
}

#[test]
fn a_held_reopen_leaves_the_palette_and_closed_pane_intact() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let mut closed = app.durable.cards[0].clone();
    closed.id = CardId::new();
    let card = closed.id;
    let scope = app.active_workspace_destination();
    app.recently_closed.push((closed, scope));
    drop(app.update_palette(Action::Open));
    let recents = app.settings.palette_recents.clone();
    let state = app.durable.clone();
    let open = app.workspace.focused();
    app.set_workspace_reopening(Some(
        super::super::shared_views::WorkspaceReopening::Unverified,
    ));
    let message = Message::RunCommand(Command::ReopenPane);
    assert_eq!(app.latest_reopen_candidate(), Some(card));
    assert_eq!(
        app.palette_workspace_hold_reason(&message),
        app.workspace_write_hold_reason()
    );
    drop(app.run_palette_command(message));
    drop(app.reopen_closed_pane(card)); // A keyboard or stale palette row can still dispatch.
    assert!(app.palette.is_open());
    assert_eq!(app.settings.palette_recents, recents);
    assert_eq!(app.recently_closed[0].0.id, card);
    assert_eq!(app.workspace.focused(), open);
    assert!(Arc::ptr_eq(&state, &app.durable));

    app.set_workspace_reopening(None);
    assert!(app.closed_pane_reopen_admitted(card));
}

/// Run a real scroll operation against the retained native widget tree.
fn scroll_fixture_step(
    app: &Cagents,
    tree: &mut iced::advanced::widget::Tree,
    palette: bool,
    task: Task<Message>,
) -> f32 {
    use iced::advanced::{Layout, layout, widget::Operation};
    use iced::{Size, futures::StreamExt};
    struct Probe {
        id: widget::Id,
        offset: Option<f32>,
    }
    impl Operation for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            _: iced::Rectangle,
            _: iced::Rectangle,
            translation: iced::Vector,
            _: &mut dyn iced::advanced::widget::operation::Scrollable,
        ) {
            if id == Some(&self.id) {
                self.offset = Some(translation.y);
            }
        }
    }
    let renderer = super::super::tests::headless_renderer();
    let mut view = if palette {
        app.palette_surface().unwrap()
    } else {
        app.card_view(app.workspace.focused().unwrap(), true, false)
    };
    tree.diff(view.as_widget_mut());
    let node = view.as_widget_mut().layout(
        tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(800.0, 300.0)),
    );
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    executor.block_on(async {
        if let Some(mut stream) = iced::runtime::task::into_stream(task) {
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Widget(mut operation) = action {
                    view.as_widget_mut().operate(
                        tree,
                        Layout::new(&node),
                        &renderer,
                        operation.as_mut(),
                    );
                }
            }
        }
    });
    let mut probe = Probe {
        id: if palette {
            widget::Id::new("palette.commands")
        } else {
            crate::settings_widgets::content_id()
        },
        offset: None,
    };
    view.as_widget_mut()
        .operate(tree, Layout::new(&node), &renderer, &mut probe);
    probe.offset.expect("the results scrollable is mounted")
}

#[test]
fn palette_query_and_reopen_reveal_the_first_selected_result() {
    use iced::advanced::widget::Tree;
    let mut app = settings_focus_fixture();
    let _ = app.update_palette(Action::Open);
    let mut tree = Tree::new(app.palette_surface().unwrap().as_widget());
    let scroll = || {
        iced::widget::operation::scroll_to(
            widget::Id::new("palette.commands"),
            iced::widget::operation::AbsoluteOffset { x: 0.0, y: 300.0 },
        )
    };
    assert!(scroll_fixture_step(&app, &mut tree, true, scroll()) > 0.0);
    // A space keeps every result, so clamping a shorter result set cannot
    // accidentally make this pass without applying the reveal operation.
    let query = app.update_palette(Action::Query(" ".into()));
    assert_eq!(scroll_fixture_step(&app, &mut tree, true, query), 0.0);
    assert!(scroll_fixture_step(&app, &mut tree, true, scroll()) > 0.0);
    let _ = app.update_palette(Action::Close);
    let reopen = app.update_palette(Action::Open);
    assert_eq!(scroll_fixture_step(&app, &mut tree, true, reopen), 0.0);
}

#[test]
fn settings_category_and_query_changes_reveal_the_new_content_start() {
    use iced::advanced::widget::Tree;
    let mut app = settings_focus_fixture();
    app.settings_ui.category = SettingsCategory::Keyboard;
    let mut tree = Tree::new(
        app.card_view(app.workspace.focused().unwrap(), true, false)
            .as_widget(),
    );
    let scroll = || {
        iced::widget::operation::scroll_to(
            crate::settings_widgets::content_id(),
            iced::widget::operation::AbsoluteOffset { x: 0.0, y: 300.0 },
        )
    };
    assert!(scroll_fixture_step(&app, &mut tree, false, scroll()) > 0.0);
    let category = app.update(Message::SelectSettingsCategory(SettingsCategory::Keyboard));
    assert_eq!(scroll_fixture_step(&app, &mut tree, false, category), 0.0);
    assert!(scroll_fixture_step(&app, &mut tree, false, scroll()) > 0.0);
    let query = app.update(Message::SettingsSearchChanged("keyboard".into()));
    assert_eq!(scroll_fixture_step(&app, &mut tree, false, query), 0.0);
}

/// Keep the real Settings pane mounted while the real palette comes and
/// goes. Both controls must receive the same runtime focus operation.
fn focus_fixture_view(app: &Cagents) -> Element<'_, Message> {
    widget::column::with_children(vec![
        app.card_view(app.workspace.focused().unwrap(), true, false),
        app.palette_surface()
            .unwrap_or_else(|| widget::Space::new().width(1).height(1).into()),
        app.pane_rename_surface()
            .unwrap_or_else(|| widget::Space::new().width(1).height(1).into()),
    ])
    .into()
}

fn focus_fixture_step(
    app: &Cagents,
    tree: &mut iced::advanced::widget::Tree,
    renderer: &cosmic::Renderer,
    task: Task<Message>,
    type_text: bool,
) -> Vec<Message> {
    use iced::advanced::{Layout, Shell, clipboard, layout, mouse};
    use iced::{Event, Rectangle, Size, futures::StreamExt};

    let mut element = focus_fixture_view(app);
    tree.diff(element.as_widget_mut());
    let viewport = Rectangle::with_size(Size::new(1000.0, 1600.0));
    let node = element.as_widget_mut().layout(
        tree,
        renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut messages = Vec::new();
    executor.block_on(async {
        if let Some(mut stream) = iced::runtime::task::into_stream(task) {
            // Apply actual immediate runtime effects. Destination changes
            // also schedule maintenance timers; they are not the focus
            // contract and need not finish before typing into the widget.
            while let Ok(Some(action)) =
                tokio::time::timeout(Duration::from_millis(250), stream.next()).await
            {
                match action {
                    iced::runtime::Action::Widget(operation) => {
                        let mut next = Some(operation);
                        while let Some(mut operation) = next.take() {
                            element.as_widget_mut().operate(
                                tree,
                                Layout::new(&node),
                                renderer,
                                operation.as_mut(),
                            );
                            if let iced::advanced::widget::operation::Outcome::Chain(chained) =
                                operation.finish()
                            {
                                next = Some(chained);
                            }
                        }
                    }
                    iced::runtime::Action::Output(cosmic::Action::App(message)) => {
                        messages.push(message);
                    }
                    iced::runtime::Action::Window(_) => {}
                    _ => panic!("unexpected runtime action in focus fixture"),
                }
            }
        }
    });
    executor.shutdown_background();
    if type_text {
        element.as_widget_mut().update(
            tree,
            &Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Character("x".into()),
                modified_key: keyboard::Key::Character("x".into()),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyX),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: Some("x".into()),
                repeat: false,
            }),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
    }
    messages
}

#[test]
fn empty_palette_enter_restores_retained_settings_input_like_escape() {
    use iced::advanced::widget::Tree;

    // Enter on nothing, Escape, and a press beyond it or the window
    // losing the keyboard, all give the keyboard back alike.
    for dismiss in [Action::Submit, Action::Close, Action::Dismiss] {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.cards.insert(card, CardRuntime::Settings);
        app.card_state_mut(card).unwrap().kind = CardKind::Settings;
        let renderer = super::super::tests::headless_renderer();
        let mut tree = Tree::new(focus_fixture_view(&app).as_widget());
        let focus = iced::widget::operation::focus(crate::settings_widgets::search_id())
            .map(cosmic::Action::App);
        let initial = focus_fixture_step(&app, &mut tree, &renderer, focus, true);
        assert!(initial.iter().any(|message| matches!(
            message, Message::SettingsSearchChanged(value) if value == "x"
        )));

        let open = app.update_palette(Action::Open);
        let _ = app.update_palette(Action::Query("zzqxv978unmatched".into()));
        assert!(app.palette_entries().is_empty());
        let while_open = focus_fixture_step(&app, &mut tree, &renderer, open, true);
        assert!(
            !while_open
                .iter()
                .any(|message| matches!(message, Message::SettingsSearchChanged(_)))
        );
        assert!(
            while_open
                .iter()
                .any(|message| matches!(message, Message::Palette(Action::Query(_))))
        );

        let dismiss = app.update_palette(dismiss);
        assert!(!app.palette.is_open());
        let after = focus_fixture_step(&app, &mut tree, &renderer, dismiss, true);
        assert!(after.iter().any(|message| matches!(
            message, Message::SettingsSearchChanged(value) if value == "x"
        )));
    }
}

fn palette_shortcut(character: &str, shift: bool) -> Message {
    let mut modifiers = keyboard::Modifiers::COMMAND;
    if shift {
        modifiers |= keyboard::Modifiers::SHIFT;
    }
    let code = match character {
        "p" => keyboard::key::Code::KeyP,
        other => panic!("no code for {other}"),
    };
    super::super::tests::KeyPress::character(character)
        .modified(&if shift {
            character.to_uppercase()
        } else {
            character.to_owned()
        })
        .code(code)
        .modifiers(modifiers)
        .message(false)
}

/// The window's whole view, laid out at 1200 by 900, takes one press of
/// `button` at `at`; what the press and its release publish is
/// returned, leaving out the hover that moving there reports.
fn press_in_window(app: &Cagents, at: iced::Point, button: iced::mouse::Button) -> Vec<Message> {
    use iced::{
        Size,
        advanced::clipboard,
        mouse,
        runtime::user_interface::{Cache, UserInterface},
    };
    let mut renderer = super::super::tests::headless_renderer();
    let mut ui = UserInterface::build(
        app.view(),
        Size::new(1200.0, 900.0),
        Cache::default(),
        &mut renderer,
    );
    let mut messages = Vec::new();
    let cursor = mouse::Cursor::Available(at);
    let _ = ui.update(
        &[iced::Event::Mouse(mouse::Event::CursorMoved {
            position: at,
        })],
        cursor,
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    messages.clear();
    let _ = ui.update(
        &[
            iced::Event::Mouse(mouse::Event::ButtonPressed(button)),
            iced::Event::Mouse(mouse::Event::ButtonReleased(button)),
        ],
        cursor,
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    messages
}

#[test]
fn a_press_beyond_the_palette_only_closes_it() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let left = iced::mouse::Button::Left;
    let closed = press_in_window(&app, iced::Point::new(600.0, 450.0), left);
    drop(app.update(Message::Palette(Action::Open)));
    assert!(app.palette.is_open());
    // On its search field, near the window's top, a press is its own.
    let field = iced::Point::new(600.0, 2.0 * design::HEADER_HEIGHT + 20.0);
    let inside = press_in_window(&app, field, left);
    assert!(
        !inside
            .iter()
            .any(|message| matches!(message, Message::Palette(Action::Dismiss))),
        "{inside:?}"
    );
    // Over the pane below it, the sidebar and the status bar, it closes
    // the palette and does nothing else, whatever it was over.
    for at in [
        iced::Point::new(600.0, 750.0),
        iced::Point::new(20.0, 450.0),
        iced::Point::new(600.0, 890.0),
    ] {
        // Whichever button: a right press asks nothing beneath for its
        // menu, nor does a middle one paste there.
        for button in [
            left,
            iced::mouse::Button::Right,
            iced::mouse::Button::Middle,
        ] {
            let outside = press_in_window(&app, at, button);
            assert!(
                matches!(outside.as_slice(), [Message::Palette(Action::Dismiss)]),
                "{button:?} at {at:?}: {outside:?}, with the palette closed: {closed:?}"
            );
        }
    }
    let card = app.workspace.focused();
    drop(app.update(Message::Palette(Action::Dismiss)));
    assert!(!app.palette.is_open());
    assert_eq!(app.workspace.focused(), card, "the pane in use stays so");
    // Closed, the window answers presses as it did.
    assert!(
        !press_in_window(&app, iced::Point::new(600.0, 450.0), left)
            .iter()
            .any(|message| matches!(message, Message::Palette(_)))
    );
}

#[test]
fn opening_the_palette_ends_a_shortcut_being_recorded() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let before = app.settings.keyboard_shortcuts.clone();
    drop(
        app.update(Message::Palette(Action::Record(Recording::another(
            SettingsField::ShortcutCommandPalette,
        )))),
    );
    assert!(app.palette_records_keys());
    assert!(!app.palette.is_open(), "the settings draw it");
    drop(app.update(Message::Palette(Action::Open)));
    assert!(app.palette.is_open() && !app.palette_records_keys());
    drop(app.update(Message::Palette(Action::Dismiss)));
    assert!(!app.palette.is_open());
    assert_eq!(app.settings.keyboard_shortcuts, before);
    // Nothing open, a stray dismissal changes nothing.
    drop(app.update(Message::Palette(Action::Dismiss)));
    assert!(!app.palette.is_open());
}

#[test]
fn the_palette_shortcut_closes_its_own_page_and_switches_from_another() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let everything = |app: &Cagents| app.palette.query.as_deref() == Some("");
    drop(app.update(palette_shortcut("p", true)));
    assert!(everything(&app));
    // Held, it repeats nothing.
    drop(
        app.update(
            super::super::tests::KeyPress::character("p")
                .modified("P")
                .code(keyboard::key::Code::KeyP)
                .modifiers(keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT)
                .repeat(true)
                .message(false),
        ),
    );
    assert!(everything(&app));
    drop(app.update(palette_shortcut("p", true)));
    assert!(!app.palette.is_open(), "pressed again, it closes");

    // A typed query is still the palette's own page.
    drop(app.update(palette_shortcut("p", true)));
    drop(app.update(Message::Palette(Action::Query("@pane".into()))));
    drop(app.update(palette_shortcut("p", true)));
    assert!(!app.palette.is_open());

    // From the saved commands, it goes to everything; their own
    // shortcut goes back to them, and pressed there closes them.
    drop(app.update(palette_shortcut("p", false)));
    assert!(app.palette_shows_commands());
    drop(app.update(palette_shortcut("p", true)));
    assert!(everything(&app) && !app.palette_shows_commands());
    drop(app.update(palette_shortcut("p", false)));
    assert!(app.palette_shows_commands());
    drop(app.update(palette_shortcut("p", false)));
    assert!(!app.palette.is_open());
}

#[test]
fn losing_the_keyboard_closes_the_palette_unless_it_comes_back() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let main = window::Id::RESERVED;
    app.core.set_main_window_id(Some(main));
    drop(app.update(Message::RefreshUi(
        super::super::refresh_ui::Action::Focused(main, true),
    )));
    drop(app.update(Message::Palette(Action::Open)));
    // The keyboard leaves and comes straight back, as it does through a
    // passing compositor surface: the palette stays.
    drop(app.update(Message::RefreshUi(
        super::super::refresh_ui::Action::Focused(main, false),
    )));
    assert!(
        app.palette.is_open(),
        "it waits to see where the keyboard goes"
    );
    drop(app.update(Message::RefreshUi(
        super::super::refresh_ui::Action::Focused(main, true),
    )));
    drop(app.update(Message::Palette(Action::KeyboardLeft)));
    assert!(app.palette.is_open());
    // Gone to another application, it closes.
    drop(app.update(Message::RefreshUi(
        super::super::refresh_ui::Action::Focused(main, false),
    )));
    drop(app.update(Message::Palette(Action::KeyboardLeft)));
    assert!(!app.palette.is_open());
}

#[test]
fn page_home_and_end_move_the_selection_without_wrapping() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    drop(app.update(Message::Palette(Action::Open)));
    let count = app.palette.matches.len();
    let page = ROWS.page(RESULTS_HEIGHT);
    assert!(count > 2 * page, "the fixture offers pages of results");
    let press = |app: &mut Cagents, key: keyboard::key::Named, modifiers: keyboard::Modifiers| {
        let event = super::super::tests::KeyPress::named(key)
            .modifiers(modifiers)
            .event();
        drop(app.palette_key_event(&event).expect("the palette's key"));
        app.selected_palette_index()
    };
    use keyboard::key::Named;
    let none = keyboard::Modifiers::empty();
    assert_eq!(app.selected_palette_index(), Some(0));
    assert_eq!(press(&mut app, Named::PageDown, none), Some(page));
    assert_eq!(press(&mut app, Named::PageDown, none), Some(2 * page));
    assert_eq!(press(&mut app, Named::PageUp, none), Some(page));
    assert_eq!(press(&mut app, Named::End, none), Some(count - 1));
    assert_eq!(
        press(&mut app, Named::PageDown, none),
        Some(count - 1),
        "a page step stops at the end rather than wrapping"
    );
    assert_eq!(
        press(&mut app, Named::ArrowDown, none),
        Some(0),
        "Down wraps"
    );
    assert_eq!(
        press(&mut app, Named::ArrowUp, none),
        Some(count - 1),
        "Up wraps"
    );
    assert_eq!(press(&mut app, Named::Home, none), Some(0));
    assert_eq!(press(&mut app, Named::PageUp, none), Some(0));
    // With text in the field, Home and End move its caret, and Ctrl
    // reaches the ends of the results.
    drop(app.update(Message::Palette(Action::Query("e".into()))));
    let count = app.palette.matches.len();
    assert_eq!(press(&mut app, Named::End, none), Some(0));
    let command = keyboard::Modifiers::COMMAND;
    assert_eq!(press(&mut app, Named::End, command), Some(count - 1));
    assert_eq!(press(&mut app, Named::Home, none), Some(count - 1));
    assert_eq!(press(&mut app, Named::Home, command), Some(0));
}

/// The keys reveal the result they move to in the frame they move, from
/// the view the results last reported, so the rows built are the ones
/// scrolled to rather than blank room until the scroll reports.
#[test]
fn the_keyboard_scrolls_the_results_it_builds_to_the_selection() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    drop(app.update(Message::Palette(Action::Open)));
    let recents = RecentRanks::from_recents(&app.settings.palette_recents);
    let entries: Vec<_> = (0..600)
        .map(|index| {
            app.palette_entry(
                (
                    format!("Open worktree: {index}"),
                    Detail::Text(String::new()),
                    // Each its own result, as panes are.
                    Message::Palette(Action::FocusPane(CardId::new())),
                ),
                false,
                false,
                &recents,
            )
        })
        .collect();
    app.palette.entries = entries;
    app.palette.matches = (0..600).collect();
    // The results stand in for the workspace's, which a projection
    // would build again, so they are told of their view directly.
    drop(app.update_palette(Action::Scrolled {
        offset: 0.0,
        viewport: RESULTS_HEIGHT,
    }));
    let key = |app: &mut Cagents, key: keyboard::key::Named| {
        let event = super::super::tests::KeyPress::named(key).event();
        drop(app.palette_key_event(&event).expect("the palette's key"));
    };
    let shows = |app: &Cagents| {
        let selected = app.selected_palette_index().unwrap();
        let scroll = app.palette.results.offset();
        let top = ROWS.top(selected);
        assert!(
            top >= scroll && top + ROWS.height <= scroll + RESULTS_HEIGHT,
            "result {selected} at {top} is outside {scroll}..{}",
            scroll + RESULTS_HEIGHT
        );
        let built = ROWS.built(scroll, RESULTS_HEIGHT, 600);
        assert!(built.contains(&selected), "{built:?}");
        assert!(built.len() < 40, "only the rows near view: {built:?}");
        selected
    };
    for _ in 0..40 {
        key(&mut app, keyboard::key::Named::PageDown);
    }
    assert!(shows(&app) > 100);
    // Up from the first wraps to the last, a long way down.
    key(&mut app, keyboard::key::Named::Home);
    assert_eq!(shows(&app), 0);
    key(&mut app, keyboard::key::Named::ArrowUp);
    assert_eq!(shows(&app), 599);
    key(&mut app, keyboard::key::Named::ArrowDown);
    assert_eq!(shows(&app), 0);
    // A new page of the palette starts from the top again.
    drop(app.update(Message::Palette(Action::Open)));
    assert_eq!(app.palette.results.offset(), 0.0);
}

#[test]
fn a_label_mutes_its_verb_and_place_around_the_matches() {
    let label = "Focus pane: Build · cagents";
    fn text<'a>(label: &'a str, query: &str, placed: bool) -> Vec<(&'a str, bool)> {
        label_marks(label, query, false, placed)
            .into_iter()
            .map(|(range, matched)| (&label[range], matched))
            .collect()
    }
    assert_eq!(
        text(label, "", true),
        [("Focus pane: ", false), (" · cagents", false)]
    );
    assert_eq!(
        text(label, "cag", true),
        [
            ("Focus pane: ", false),
            (" · ", false),
            ("cag", true),
            ("ents", false)
        ]
    );
    assert_eq!(
        text(label, "bui", true),
        [
            ("Focus pane: ", false),
            ("Bui", true),
            (" · cagents", false)
        ]
    );
    assert_eq!(
        text(label, "Focus pane: Build", true),
        [
            ("Focus pane: ", false),
            ("Build", true),
            (" · cagents", false)
        ]
    );
    assert_eq!(
        text("Settings: Keyboard", "Settings:Keyboard", false),
        [("Settings: ", false), ("Keyboard", true)]
    );
    // Multi-segment places mute from the first " · " so channel and project
    // both recede behind the pane title.
    let multi = "Focus pane: Save filters · Saved views · web-dashboard";
    assert_eq!(
        text(multi, "", true),
        [
            ("Focus pane: ", false),
            (" · Saved views · web-dashboard", false),
        ]
    );
    let (visible, shifted) = display_label_and_marks(multi, "views", false, true);
    assert_eq!(visible, "Save filters · Saved views · web-dashboard");
    let shifted_text: Vec<(&str, bool)> = shifted
        .into_iter()
        .map(|(range, matched)| (&visible[range], matched))
        .collect();
    assert_eq!(
        shifted_text,
        [
            (" · Saved ", false),
            ("views", true),
            (" · web-dashboard", false),
        ]
    );
    // "Move pane to channel: " stays visible outside the move picker so moving
    // a pane is never confused with opening a channel, and strips inside it.
    let move_label = "Move pane to channel: Saved views · web-dashboard";
    let (global_move, _) = display_label_and_marks(move_label, "move", false, true);
    assert_eq!(global_move, move_label);
    let (picker_move, _) = display_label_and_marks(move_label, "views", true, true);
    assert_eq!(picker_move, "Saved views · web-dashboard");
    // "Settings: " stays visible because it names the destination page.
    let (settings_visible, _) = display_label_and_marks("Settings: Keyboard", "key", false, false);
    assert_eq!(settings_visible, "Settings: Keyboard");
    // A command has no place to mute, and its matches stand alone.
    assert_eq!(text("New terminal", "term", false), [("term", true)]);
}

#[test]
fn many_results_build_only_the_rows_in_and_near_view() {
    use iced::advanced::{Layout, layout, widget::Operation, widget::Tree};
    use iced::{Rectangle, Size};
    struct Rows(usize);
    impl Operation for Rows {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            _id: Option<&widget::Id>,
            _bounds: Rectangle,
            _state: &mut dyn iced::advanced::widget::operation::Focusable,
        ) {
            self.0 += 1;
        }
    }
    let mut app = super::super::tests::context_inspector_test_app(true);
    drop(app.update(Message::Palette(Action::Open)));
    let recents = RecentRanks::from_recents(&app.settings.palette_recents);
    let entries: Vec<_> = (0..5_000)
        .map(|index| {
            app.palette_entry(
                (
                    format!("Open worktree: {index}"),
                    Detail::Text(String::new()),
                    Message::RunCommand(Command::NewTerminal),
                ),
                false,
                false,
                &recents,
            )
        })
        .collect();
    app.palette.entries = entries;
    app.palette.matches = (0..5_000).collect();
    let renderer = super::super::tests::headless_renderer();
    let mut element = app.palette_surface().unwrap();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(1000.0, 1600.0)),
    );
    let mut rows = Rows(0);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut rows);
    // The field, and three views of rows at most.
    let view = (RESULTS_HEIGHT / (ROW_HEIGHT + ROW_SPACING)).ceil() as usize;
    assert!(rows.0 <= 1 + 3 * view + 2, "{} focusable controls", rows.0);
    assert!(rows.0 > view, "{} focusable controls", rows.0);
}

fn settings_focus_fixture() -> Cagents {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.cards.insert(card, CardRuntime::Settings);
    app.card_state_mut(card).unwrap().kind = CardKind::Settings;
    app
}

#[test]
fn selected_no_op_command_restores_retained_settings_input() {
    use iced::advanced::widget::Tree;

    let mut app = settings_focus_fixture();
    let before = app.workspace.order().collect::<Vec<_>>();
    let renderer = super::super::tests::headless_renderer();
    let mut tree = Tree::new(focus_fixture_view(&app).as_widget());
    let open = app.update_palette(Action::Open);
    let _ = app.update_palette(Action::Query("toggle projects sidebar".into()));
    assert_eq!(app.palette_entries().len(), 1);
    let _ = focus_fixture_step(&app, &mut tree, &renderer, open, false);
    let submit = app.update_palette(Action::Submit);
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), before);
    assert!(!app.palette.is_open());
    let after = focus_fixture_step(&app, &mut tree, &renderer, submit, true);
    assert!(after.iter().any(|message| matches!(
        message, Message::SettingsSearchChanged(value) if value == "x"
    )));
}

#[test]
fn palette_command_uses_new_settings_destination_for_restoration() {
    use iced::advanced::widget::Tree;

    let mut app = super::super::tests::context_inspector_test_app(true);
    let original = app.workspace.focused().unwrap();
    let renderer = super::super::tests::headless_renderer();
    let mut tree = Tree::new(focus_fixture_view(&app).as_widget());
    let open = app.update_palette(Action::Open);
    let _ = app.update_palette(Action::Query("open settings".into()));
    // Opening the settings file answers to the same words, after the pane.
    assert_eq!(app.palette_entries()[0].0, "Open settings");
    let _ = focus_fixture_step(&app, &mut tree, &renderer, open, false);
    let submit = app.update_palette(Action::Submit);
    let destination = app.workspace.focused().unwrap();
    assert_ne!(destination, original);
    assert!(matches!(
        app.cards.get(&destination),
        Some(CardRuntime::Settings)
    ));
    let after = focus_fixture_step(&app, &mut tree, &renderer, submit, true);
    assert!(after.iter().any(|message| matches!(
        message, Message::SettingsSearchChanged(value) if value == "x"
    )));
}

#[test]
fn palette_command_explicit_rename_focus_wins_over_pane_restoration() {
    use iced::advanced::widget::Tree;

    for click in [false, true] {
        let mut app = settings_focus_fixture();
        let renderer = super::super::tests::headless_renderer();
        let mut tree = Tree::new(focus_fixture_view(&app).as_widget());
        let open = app.update_palette(Action::Open);
        let _ = app.update_palette(Action::Query("rename pane".into()));
        assert_eq!(app.palette_entries().len(), 1);
        let _ = focus_fixture_step(&app, &mut tree, &renderer, open, false);
        let run = if click {
            let (_, _, message) = app.palette_entries().pop().unwrap();
            app.update_palette(Action::Run(MessageBox(Box::new(message))))
        } else {
            app.update_palette(Action::Submit)
        };
        assert!(app.pane_rename_surface().is_some());
        let after = focus_fixture_step(&app, &mut tree, &renderer, run, true);
        assert!(after.iter().any(|message| matches!(
            message, Message::ChromeUi(chrome_ui::Action::RenameChanged(value)) if value == "x"
        )));
        assert!(
            !after
                .iter()
                .any(|message| matches!(message, Message::SettingsSearchChanged(_)))
        );
    }
}

#[test]
fn captured_new_tab_shortcut_creates_a_thread_once_and_respects_modals() {
    for captured in [false, true] {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let press = |repeat| keyboard::Event::KeyPressed {
            key: keyboard::Key::Character("t".into()),
            modified_key: keyboard::Key::Character("t".into()),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyT),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::COMMAND,
            text: None,
            repeat,
        };
        let before = app.workspace.order().count();
        let _ = app.update(Message::KeyEvent {
            event: press(false),
            captured,
        });
        assert_eq!(app.workspace.order().count(), before + 1);
        let card = app.workspace.focused().unwrap();
        assert!(matches!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(_)
        ));
        let _ = app.update(Message::KeyEvent {
            event: press(true),
            captured,
        });
        assert_eq!(app.workspace.order().count(), before + 1);

        let _ = app.update_palette(Action::Open);
        let _ = app.update(Message::KeyEvent {
            event: press(false),
            captured,
        });
        assert_eq!(app.workspace.order().count(), before + 1);
    }
}

/// An application page has no inspector, so the palette offers no
/// command to toggle one there.
#[test]
fn palette_offers_the_inspector_only_where_the_focused_pane_has_one() {
    let offers = |app: &Cagents| {
        app.palette_entries()
            .iter()
            .any(|(_, _, message)| matches!(message, Message::RunCommand(Command::ToggleInspector)))
    };
    let mut app = super::super::tests::context_inspector_test_app(true);
    assert!(offers(&app), "a terminal has an inspector");
    for page in [
        CardKind::Settings,
        CardKind::Accounts,
        CardKind::Automations,
        CardKind::Work,
    ] {
        drop(app.open_utility_card(page.clone()));
        assert!(!offers(&app), "{page:?} has no inspector");
    }
    assert!(
        !offers(&super::super::tests::context_inspector_test_app(false)),
        "nor does a window with no pane"
    );
}
#[test]
fn palette_filters_commands_without_changing_workspace() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let before = app.workspace.order().collect::<Vec<_>>();
    let _ = app.update_palette(Action::Open);
    // Its older name still finds it.
    for query in ["newch", "new thread"] {
        let _ = app.update_palette(Action::Query(query.into()));
        let entries = app.palette_entries();
        assert!(
            entries.iter().any(|(label, _, message)| label == "New chat"
                && matches!(message, Message::RunCommand(Command::NewThread))),
            "{query}"
        );
    }
    let _ = app.update_palette(Action::Query("resume conversation".into()));
    assert!(
        app.palette_entries()
            .iter()
            .any(|(_, _, message)| matches!(message, Message::ResumeConversation(_)))
    );
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), before);
    let _ = app.update_palette(Action::Close);
    assert!(!app.palette.is_open());
}
#[test]
fn palette_filter_scores_each_entry_once() {
    let mut app = settings_focus_fixture();
    drop(app.update_palette(Action::Open));
    app.palette.query = Some("se".into());
    let entry = |label: &str| {
        (
            label.into(),
            String::new().into(),
            // It goes by no other name.
            Message::RunCommand(Command::MovePaneLeft),
        )
    };
    let entries = vec![entry("Settings"), entry("New session"), entry("Unmatched")];
    let count = entries.len();
    SCORES.with(|scores| scores.set(0));
    let filtered = app.filter_palette_entries(entries);
    assert_eq!(SCORES.with(|scores| scores.get()), count);
    assert_eq!(filtered.len(), 2);
}

#[test]
fn typing_and_drawing_reuse_the_entries_the_palette_built() {
    super::super::projection_oracle::disable_settling();
    let mut app = settings_focus_fixture();
    drop(app.project_workspace(false));
    drop(app.update(Message::Palette(Action::Open)));
    CANDIDATE_BUILDS.with(|builds| builds.set(0));
    for query in ["s", "se", "set", "se"] {
        drop(app.update(Message::Palette(Action::Query(query.into()))));
        drop(app.palette_surface());
    }
    assert_eq!(CANDIDATE_BUILDS.with(|builds| builds.get()), 0);
    let fresh = app.palette_entries();
    let cached: Vec<_> = app
        .palette
        .results()
        .map(|entry| (entry.label.clone(), entry.message.clone()))
        .collect();
    assert!(!cached.is_empty());
    assert_eq!(
        format!("{cached:?}"),
        format!(
            "{:?}",
            fresh
                .into_iter()
                .map(|(label, _, message)| (label, message))
                .collect::<Vec<_>>()
        ),
        "a refiltered query shows what a fresh build would"
    );
}

/// A repository's terminal in front, beside a chat, with channels whose
/// titles hold the words commands go by.
fn ranked_app() -> (Cagents, tempfile::TempDir) {
    let (mut app, card) = super::super::pane_inspector::tests::worktree_app();
    let directory = tempfile::tempdir().unwrap();
    app.cards.insert(
        card,
        CardRuntime::Terminal(super::super::tests::unconnected_surface(
            directory.path(),
            crate::model::TerminalId::new(),
        )),
    );
    app.account_ui
        .add_managed_fixture(crate::agent::Provider::Codex, 22);
    let project = app.sidebar_model.projects[0].id;
    let mut other = super::super::tests::terminal_card_state();
    other.title = "Terminal colours".into();
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(other.clone());
    for (ordinal, (title, cards)) in [
        ("Commit palette work", vec![other.id]),
        ("settings", Vec::new()),
        ("New onboarding", Vec::new()),
        ("Fix the login page", Vec::new()),
        ("keyboard shortcuts rewrite", Vec::new()),
        ("rename everything", Vec::new()),
        ("Fix Actions cache", Vec::new()),
    ]
    .into_iter()
    .enumerate()
    {
        durable.channels.push(crate::model::ProjectChannel {
            title_source: Default::default(),
            id: crate::model::ChannelId::new(),
            project_id: project,
            title: title.into(),
            ordinal: ordinal as u32,
            shared: false,
            cards,
            focused: None,
            checkout: None,
        });
    }
    app.index_cards();
    app.refresh_sidebar_channels();
    drop(app.update_palette(Action::Open));
    (app, directory)
}

/// What a person types, and what Enter must then do. A command comes before
/// a chat or a channel whose title holds the same words; a title nothing
/// else answers to still leads.
#[test]
fn what_is_typed_finds_what_it_means_first() {
    let (mut app, _directory) = ranked_app();
    let mut wrong = Vec::new();
    for (query, expected) in [
        ("commit", "Commit changes"),
        ("Commit", "Commit changes"),
        ("git commit", "Commit changes"),
        ("comm", "Commit changes"),
        ("#commit", "Open channel: Commit palette work · cagents"),
        (
            "commit palette",
            "Open channel: Commit palette work · cagents",
        ),
        (
            "palette commit",
            "Open channel: Commit palette work · cagents",
        ),
        ("settings", "Open settings"),
        ("preferences", "Open settings"),
        ("theme", "Settings: Appearance"),
        ("dark mode", "Settings: Appearance"),
        ("appearance", "Settings: Appearance"),
        ("shortcuts", "Settings: Keyboard"),
        ("keyboard", "Settings: Keyboard"),
        ("settings keyboard", "Settings: Keyboard"),
        ("notif", "Settings: Notifications"),
        ("version", "Settings: About"),
        ("general", "Settings: Closing & restarting"),
        ("settings general", "Settings: Closing & restarting"),
        ("terminal", "New terminal"),
        ("term", "New terminal"),
        ("newterm", "New terminal"),
        (
            "terminal col",
            "Focus pane: Terminal colours · Commit palette work · cagents",
        ),
        ("chat", "New chat"),
        ("new chat", "New chat"),
        ("channel", "New channel"),
        ("rename", "Rename focused pane"),
        ("close", "Close focused pane"),
        ("account", "Open Accounts"),
        ("accounts", "Open Accounts"),
        ("usage", "Open Accounts"),
        ("find", "Find in pane"),
        ("resume", "Resume chat"),
        ("history", "Resume chat"),
        ("add project", "Open project folder"),
        ("new project", "Open project folder"),
        ("next workspace", "Next channel or worktree"),
        ("previous workspace", "Previous channel or worktree"),
        ("fix login", "Open channel: Fix the login page · cagents"),
        ("new worktree", "New worktree"),
        ("worktree", "New worktree"),
        ("browser", super::super::start_ui::NEW_BROWSER),
        ("copy path", "Copy path"),
        ("onboard", "Open channel: New onboarding · cagents"),
        ("fix-sidebar", "Open worktree: fix-sidebar · cagents"),
    ] {
        drop(app.update_palette(Action::Query(query.into())));
        let found = app
            .palette
            .results()
            .next()
            .map(|entry| entry.label.clone());
        if found.as_deref() != Some(expected) {
            wrong.push(format!("{query:?} found {found:?}, not {expected:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Typing an entry's displayed label verbatim (including its kind prefix and
/// colon, with or without the following space) finds that entry first and runs
/// it on Enter, without breaking literal colons or Go to line mode.
#[test]
fn typing_displayed_labels_with_kind_prefixes_finds_their_entries_first() {
    let (mut app, _directory) = ranked_app();
    let project = app.sidebar_model.projects[0].id;
    app.sidebar_model.projects.push(
        SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "acme".into(),
            PathBuf::from("/palette-acme-folder"),
            Vec::new(),
            Vec::new(),
        )
        .with_kind(ProjectKind::Folder),
    );
    app.sidebar_model.projects[0]
        .worktrees
        .push(SidebarWorktree::from_durable(
            crate::model::WorktreeId::new(),
            PathBuf::from("/palette-feat-worktree"),
            Some("feat".into()),
        ));
    let mut notes = super::super::tests::terminal_card_state();
    notes.title = "notes".into();
    let mut local = super::super::tests::terminal_card_state();
    local.title = "localhost:3000".into();
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(notes.clone());
    durable.cards.push(local.clone());
    durable.channels.push(crate::model::ProjectChannel {
        title_source: Default::default(),
        id: crate::model::ChannelId::new(),
        project_id: project,
        title: "main".into(),
        ordinal: 99,
        shared: false,
        cards: vec![notes.id, local.id],
        focused: None,
        checkout: None,
    });
    app.index_cards();
    app.refresh_sidebar_channels();
    app.refresh_palette();

    let mut wrong = Vec::new();
    for (query, expected) in [
        ("Settings: Keyboard", "Settings: Keyboard"),
        ("Settings:Keyboard", "Settings: Keyboard"),
        ("Settings: key", "Settings: Keyboard"),
        (
            "Settings: Closing & restarting",
            "Settings: Closing & restarting",
        ),
        ("keyboard", "Settings: Keyboard"),
        ("settings keyboard", "Settings: Keyboard"),
        ("Open project: acme", "Open project: acme"),
        ("Open project:acme", "Open project: acme"),
        ("Open channel: main", "Open channel: main · cagents"),
        (
            "Open channel: main · cagents",
            "Open channel: main · cagents",
        ),
        ("Open worktree: main", "Open worktree: main · cagents"),
        ("Open worktree: feat", "Open worktree: feat · cagents"),
        (
            "Open worktree: feat · cagents",
            "Open worktree: feat · cagents",
        ),
        ("Focus pane: notes", "Focus pane: notes · main · cagents"),
        (
            "Focus pane: notes · main · cagents",
            "Focus pane: notes · main · cagents",
        ),
        (
            "localhost:3000",
            "Focus pane: localhost:3000 · main · cagents",
        ),
        (
            "Focus pane: localhost:3000",
            "Focus pane: localhost:3000 · main · cagents",
        ),
    ] {
        drop(app.update_palette(Action::Query(query.into())));
        let found = app
            .palette
            .results()
            .next()
            .map(|entry| entry.label.clone());
        if found.as_deref() != Some(expected) {
            wrong.push(format!("{query:?} found {found:?}, not {expected:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");

    for (prefix_query, expected_prefix) in [
        ("Settings:", "Settings: "),
        ("Open project:", "Open project: "),
        ("Open channel:", "Open channel: "),
        ("Open worktree:", "Open worktree: "),
        ("Focus pane:", "Focus pane: "),
    ] {
        drop(app.update_palette(Action::Query(prefix_query.into())));
        let labels: Vec<_> = app
            .palette
            .results()
            .map(|entry| entry.label.as_str())
            .collect();
        assert!(!labels.is_empty(), "{prefix_query} must list its entries");
        assert!(
            labels
                .iter()
                .all(|label| label.starts_with(expected_prefix)),
            "{prefix_query} matched unrelated entries: {labels:?}"
        );
    }

    // Pressing Enter after typing the exact displayed label runs that entry.
    drop(app.update_palette(Action::Query("Settings: Keyboard".into())));
    drop(app.update(Message::Palette(Action::Submit)));
    assert!(!app.palette.is_open());
    let front = app.workspace.focused().unwrap();
    assert!(matches!(app.cards.get(&front), Some(CardRuntime::Settings)));
    assert_eq!(app.settings_ui.category, SettingsCategory::Keyboard);

    // Leading `:` stays Go to line mode.
    let (mut editor_app, editor_card) = diagnostic_palette_fixture();
    let lines = "line\n".repeat(50);
    let (runtime, _) =
        repository_widget::RepositoryRuntime::open_fixture(editor_card, "notes.txt", &lines);
    editor_app.card_state_mut(editor_card).unwrap().kind =
        CardKind::Repository(runtime.descriptor.clone());
    editor_app
        .cards
        .insert(editor_card, CardRuntime::Repository(Box::new(runtime)));
    drop(editor_app.update_palette(Action::Open));
    drop(editor_app.update_palette(Action::Query(":42".into())));
    assert_eq!(
        editor_app
            .palette
            .results()
            .map(|entry| entry.label.as_str())
            .collect::<Vec<_>>(),
        vec!["Go to line 42"]
    );
}

/// The mode Claude Code calls Don't ask is found by that name and by the one
/// cagents shows, however either is typed. A chat without the mode has
/// nowhere for them to lead.
#[test]
fn a_permission_mode_s_names_find_where_it_is_chosen() {
    const PICKER: &str = "Choose chat permissions";
    for provider in [Provider::Claude, Provider::Codex] {
        let (mut app, _directory) = palette_over_chat(provider);
        assert!(found(&mut app, "permissions").contains(&PICKER.to_owned()));
        for query in [
            "Allowed actions only",
            "allowed actions",
            "allowed",
            "Don't ask",
            "don’t ask",
            "dont ask",
            "dontAsk",
        ] {
            let found = found(&mut app, query);
            if provider == Provider::Claude {
                assert_eq!(found.first().map(String::as_str), Some(PICKER), "{query}");
            } else {
                assert!(!found.contains(&PICKER.to_owned()), "{query}: {found:?}");
            }
        }
    }
}

/// A word that is only part of a mode's name isn't asking for the mode: what
/// has the word in its title comes first.
#[test]
fn part_of_a_permission_mode_s_name_leaves_titles_first() {
    let (mut app, _directory) = palette_over_chat(Provider::Claude);
    let found = found(&mut app, "actions");
    assert_eq!(
        found.first().map(String::as_str),
        Some("Open channel: Fix Actions cache · cagents")
    );
    assert!(found.contains(&"Choose chat permissions".to_owned()));
}

/// The palette open over a new chat of `provider`, among [`ranked_app`]'s
/// channels.
fn palette_over_chat(provider: Provider) -> (Cagents, tempfile::TempDir) {
    let (mut app, directory) = ranked_app();
    drop(app.update_palette(Action::Close));
    super::super::chat_ui::tests::draft_chat_for_provider(&mut app, provider);
    drop(app.update_palette(Action::Open));
    (app, directory)
}

/// What the palette lists for `query`, best first.
fn found(app: &mut Cagents, query: &str) -> Vec<String> {
    drop(app.update_palette(Action::Query(query.into())));
    app.palette
        .results()
        .map(|entry| entry.label.clone())
        .collect()
}

/// A command that would do nothing isn't offered, and comes back with what
/// it needs.
#[test]
fn a_command_is_offered_only_while_it_would_do_something() {
    let offers = |app: &Cagents, wanted: &str| {
        app.palette_entries()
            .iter()
            .any(|(label, ..)| label.as_str() == wanted)
    };
    let (mut app, _directory) = ranked_app();
    for idle in [
        "Move pane left",
        "Move pane right",
        "Previous pane",
        "Next pane",
        "Focus pane 1",
        "Focus pane 2",
        "Reopen closed pane",
        "Next agent to look at",
        "Previous agent to look at",
        "Next failed chat",
        "Mark all as read",
        "Choose chat model",
        "Choose chat account",
        "Choose chat permissions",
    ] {
        assert!(!offers(&app, idle), "{idle}");
    }
    for ready in [
        "Close focused pane",
        "Rename focused pane",
        "Find in pane",
        "Commit changes",
    ] {
        assert!(offers(&app, ready), "{ready}");
    }
    super::super::chat_ui::tests::draft_chat(&mut app);
    assert!(offers(&app, "Choose chat model"));
    assert!(offers(&app, "Choose chat account"), "there are two");

    // The first of four panes is in front.
    let (four, _) = super::super::tests::four_terminals();
    for ready in [
        "Move pane right",
        "Next pane",
        "Focus pane 2",
        "Focus pane 4",
    ] {
        assert!(offers(&four, ready), "{ready}");
    }
    for idle in [
        "Move pane left",
        "Previous pane",
        "Focus pane 1",
        "Focus pane 5",
    ] {
        assert!(!offers(&four, idle), "{idle}");
    }

    let empty = super::super::tests::context_inspector_test_app(false);
    for idle in [
        "Close focused pane",
        "Rename focused pane",
        "Clone focused pane",
        "Find in pane",
        "Cycle pane width",
        "Commit changes",
        "Next channel or worktree",
        "Next failed chat",
        "Show projects needing attention",
    ] {
        assert!(!offers(&empty, idle), "{idle}: nothing is open");
    }
    assert!(offers(&empty, "Open project folder"));
}

/// A pane in no channel and no open project is named alone.
#[test]
fn a_pane_in_no_place_names_none() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.open_utility_card(CardKind::Settings));
    let entries = app.palette_entries();
    let labels: Vec<_> = entries
        .iter()
        .map(|(label, ..)| label.as_str())
        .filter(|label| label.starts_with("Focus pane: "))
        .collect();
    assert_eq!(labels, ["Focus pane: Settings"]);
}

/// What a button or a tab's menu does is offered as well, only where that
/// would do something for the pane or the project in front (#1110).
#[test]
fn a_menu_s_command_is_offered_only_where_it_applies() {
    use super::super::{
        chat_ui::tests::{draft_chat, set_forkable},
        start_ui::NEW_BROWSER,
        tests::context_inspector_test_app,
    };
    let detail = |app: &Cagents, wanted: &str| {
        app.palette_entries()
            .into_iter()
            .find(|(label, ..)| label.as_str() == wanted)
            .map(|(_, detail, _)| detail)
    };
    let offers = |app: &Cagents, wanted: &str| detail(app, wanted).is_some();

    let empty = context_inspector_test_app(false);
    assert!(offers(&empty, NEW_BROWSER), "a page needs nothing open");
    for idle in [
        "New worktree",
        "Copy path",
        "Close other panes",
        "Fork chat",
    ] {
        assert!(!offers(&empty, idle), "{idle}: nothing is open");
    }

    let (mut app, _directory) = ranked_app();
    assert!(offers(&app, "Copy path"));
    assert!(!offers(&app, "Close other panes"), "it is the only one");
    let project = app.sidebar_model.projects[0].clone();
    let (_, _, message) = app
        .palette_entries()
        .into_iter()
        .find(|(label, ..)| label.as_str() == "New worktree")
        .unwrap();
    assert!(matches!(
        message,
        Message::Sidebar(SidebarAction::NewWorktree { project_id, repository })
            if project_id == project.id && repository == project.repository
    ));
    app.sidebar_model.projects[0].kind = ProjectKind::Folder;
    assert!(!offers(&app, "New worktree"), "a folder has no worktrees");
    // A bot works in any project, or in none.
    let new_bot = |app: &Cagents| {
        let (_, _, message) = app
            .palette_entries()
            .into_iter()
            .find(|(label, ..)| label.as_str() == "New bot")
            .expect("it is offered");
        match message {
            Message::Sidebar(SidebarAction::NewBot { project }) => project,
            other => panic!("it makes a bot: {other:?}"),
        }
    };
    assert_eq!(new_bot(&app), Some(project.id));
    assert_eq!(new_bot(&empty), None);
    // An application page works in no folder.
    drop(app.open_utility_card(CardKind::Settings));
    assert!(!offers(&app, "Copy path"));

    let (mut four, ids) = super::super::tests::four_terminals();
    assert_eq!(
        detail(&four, "Close other panes").as_deref(),
        Some("3 panes")
    );
    // The workspace's other slots belong to other places.
    four.slots_ui.slots.open(ids[0], None);
    four.slots_ui.installed = true;
    assert!(!offers(&four, "Close other panes"));

    let mut chat = context_inspector_test_app(false);
    let card = draft_chat(&mut chat);
    assert!(!offers(&chat, "Fork chat"), "nothing was said yet");
    set_forkable(&mut chat, card, false);
    assert!(offers(&chat, "Fork chat"));
    set_forkable(&mut chat, card, true);
    assert!(!offers(&chat, "Fork chat"), "a turn is under way");
}

#[test]
fn palette_hides_worktrees_toggle_without_git_projects_and_next_failed_without_failures() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    super::super::tests::offer_sidebar_checkouts(&mut app);

    let offers = |app: &Cagents, wanted: &str| {
        app.palette_entries()
            .iter()
            .any(|(label, ..)| label.as_str() == wanted)
    };

    // Fresh launch with 0 projects and 0 failed chats.
    assert!(!offers(&app, "Show or hide worktrees"));
    assert!(!offers(&app, "Next failed chat"));
    let initial_worktrees_mode = app.settings.sidebar_worktrees;
    drop(app.update(Message::RunCommand(Command::ToggleCheckouts)));
    assert_eq!(app.settings.sidebar_worktrees, initial_worktrees_mode);

    // Non-Git folder project only: attention filter applies, worktree toggle does not.
    app.sidebar_model.projects.push(
        SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "Notes".into(),
            PathBuf::from("/tmp/palette-folder-only"),
            Vec::new(),
            Vec::new(),
        )
        .with_kind(ProjectKind::Folder),
    );
    assert!(offers(&app, "Show projects needing attention"));
    assert!(!offers(&app, "Show or hide worktrees"));
    drop(app.update(Message::RunCommand(Command::ToggleCheckouts)));
    assert_eq!(app.settings.sidebar_worktrees, initial_worktrees_mode);

    // Adding a Git project enables the worktree toggle.
    app.sidebar_model.projects.push(SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        "Repo".into(),
        PathBuf::from("/tmp/palette-git-project"),
        Vec::new(),
        Vec::new(),
    ));
    assert!(offers(&app, "Show or hide worktrees"));

    // Next failed chat appears only while at least one chat has failed.
    app.sidebar_state.set_decisions(sidebar::DecisionSummary {
        pending: 0,
        needs_refresh: 0,
        failed: 1,
    });
    assert!(
        app.palette_entries()
            .iter()
            .any(|(label, detail, message)| {
                label == "Next failed chat"
                    && detail == "1 chat failed"
                    && matches!(message, Message::Sidebar(SidebarAction::NextFailed))
            })
    );

    app.sidebar_state
        .set_decisions(sidebar::DecisionSummary::default());
    assert!(!offers(&app, "Next failed chat"));
}

/// A page of Settings opens on the page, whichever was shown last.
#[test]
fn a_settings_result_opens_its_page() {
    let (mut app, _directory) = ranked_app();
    drop(app.update_palette(Action::Query("theme".into())));
    drop(app.update(Message::Palette(Action::Submit)));
    assert!(!app.palette.is_open());
    let front = app.workspace.focused().unwrap();
    assert!(matches!(app.cards.get(&front), Some(CardRuntime::Settings)));
    assert_eq!(app.settings_ui.category, SettingsCategory::Appearance);
    assert_eq!(app.settings.palette_recents[0], "settings:Appearance");
}

/// The settings of a window that had the Agents page may still name its
/// command among the recent ones.
#[test]
fn a_recent_command_that_is_gone_leaves_the_others_ranked() {
    let gone = "command:open_agents";
    assert_eq!(RecentKey::parse(gone), None);
    let (mut app, _directory) = ranked_app();
    let settings = AppSettings {
        palette_recents: vec![gone.into(), "command:open_settings".into()],
        ..AppSettings::default()
    };
    app.settings.palette_recents = settings.validate().unwrap().palette_recents;
    drop(app.update_palette(Action::Open));
    assert!(matches!(
        app.palette_entries()[0].2,
        Message::RunCommand(Command::OpenSettings)
    ));
}

/// Commit changes shows the worktree's changes and, once they are read, puts
/// the keyboard in the box above them.
#[test]
fn commit_changes_opens_source_control_on_its_message() {
    let (mut app, _directory) = ranked_app();
    let card = app.workspace.focused().unwrap();
    drop(app.workspace.resize_viewport(1600.0));
    drop(app.update_palette(Action::Query("commit".into())));
    drop(app.update(Message::Palette(Action::Submit)));
    assert!(!app.palette.is_open());
    assert_eq!(app.workspace.focused(), Some(card));
    app.settle_pane_inspectors();
    assert!(app.pane_inspectors.is_open(card));
    assert_eq!(app.settings.palette_recents[0], "command:commit");
}

#[test]
fn a_picker_orders_by_match_then_recent_use() {
    let mut app = settings_focus_fixture();
    let card = app.workspace.focused().unwrap();
    let other = CardId::new();
    let channel = crate::model::ChannelId::new();
    let other_channel = crate::model::ChannelId::new();
    let entry = |label: &str, message| (label.to_owned(), String::new().into(), message);
    let project = SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        "Fixture".into(),
        "/fixture".into(),
        Vec::new(),
        Vec::new(),
    );
    let channel_message = |id| {
        let entry = SidebarChannel::new(id, "release".into(), false, None, false, 0, false, 1);
        Message::Sidebar(SidebarAction::ActivateRow(Activation::open(
            Current::Channel(&project, &entry),
        )))
    };
    let entries = vec![
        entry("Settings", Message::RunCommand(Command::OpenSettings)),
        entry("Settings", Message::RunCommand(Command::ToggleInspector)),
        entry("Settings", Message::RunCommand(Command::CommandPalette)),
        entry("Settings", Message::RunCommand(Command::NewThread)),
        entry("Settings", Message::RunCommand(Command::NewTerminal)),
        entry(
            "Focus pane: Settings",
            Message::Palette(Action::FocusPane(card)),
        ),
        entry(
            "Focus pane: Settings",
            Message::Palette(Action::FocusPane(other)),
        ),
        entry("Open channel: release", channel_message(channel)),
        entry("Open channel: release", channel_message(other_channel)),
        entry(
            "Move pane to channel: #release",
            Message::MovePaneToChannel { card, channel },
        ),
        entry("ΟΣ", Message::RunCommand(Command::ReopenPane)),
        entry("ΟΣ extra", Message::RunCommand(Command::MovePaneLeft)),
        entry("ΟΣΑ", Message::RunCommand(Command::MovePaneRight)),
    ];
    app.settings.palette_recents = [8, 6, 3]
        .map(|index| entry_key(&entries[index].2).unwrap())
        .into();
    let identities = |entries: Vec<(String, String, Message)>| {
        entries
            .into_iter()
            .map(|(label, hint, message)| (label, hint, EntryIdentity::capture(&message)))
            .collect::<Vec<_>>()
    };
    app.palette.move_pane = Some(card);
    for raw_query in ["", "set", ">set", "@", "#rel", "ΟΣ"] {
        app.palette.query = Some(raw_query.into());
        let (_, query) = palette_mode_query(raw_query, true);
        let mut expected = entries.clone();
        expected.retain(|(label, ..)| match_score(search_label(label, true), query).is_some());
        expected.sort_by_cached_key(|(label, _, message)| {
            let recent = entry_key(message)
                .and_then(|key| {
                    app.settings
                        .palette_recents
                        .iter()
                        .position(|recent| *recent == key)
                })
                .unwrap_or(usize::MAX);
            let common = match message {
                Message::RunCommand(Command::NewTerminal) => 0,
                Message::RunCommand(Command::NewThread) => 1,
                Message::RunCommand(Command::OpenSettings) => 2,
                _ => 3,
            };
            (
                match_score(search_label(label, true), query).unwrap_or(usize::MAX),
                recent,
                common,
            )
        });
        assert_eq!(
            identities(app.filter_palette_entries(entries.clone())),
            identities(
                expected
                    .into_iter()
                    .map(|(label, hint, message)| {
                        (label, app.palette_detail(&hint).into_owned(), message)
                    })
                    .collect()
            ),
            "query {raw_query:?}"
        );
    }
}

#[test]
fn palette_ranks_useful_matches_and_restores_bounded_recent_commands() {
    assert!(match_score("feature login", "feat") < match_score("alpha-wt-feat", "feat"));
    assert!(match_score("alpha-wt-feat", "feat") < match_score("defeated", "feat"));
    let mut labels = [
        "Investigate task in alpha-wt-refactor-ui",
        "refactor ui · alpha",
        "prepare follow-on refactoring",
    ];
    labels.sort_by_cached_key(|label| match_score(label, "refactor"));
    assert_eq!(labels[0], "refactor ui · alpha");
    let mut app = settings_focus_fixture();
    app.settings.palette_recents = (0..30).map(|i| format!("retired:{i}")).collect();
    for command in [
        Command::NewTerminal,
        Command::OpenSettings,
        Command::OpenSettings,
    ] {
        drop(app.run_palette_command(Message::RunCommand(command)));
    }
    let selected = entry_key(&Message::RunCommand(Command::OpenSettings)).unwrap();
    assert_eq!(app.settings.palette_recents.len(), 24);
    assert_eq!(
        app.settings
            .palette_recents
            .iter()
            .filter(|key| **key == selected)
            .count(),
        1
    );
    drop(app.update_palette(Action::Open));
    let entries = app.palette_entries();
    assert!(matches!(
        entries[0].2,
        Message::RunCommand(Command::OpenSettings)
    ));
    assert!(matches!(
        entries[1].2,
        Message::RunCommand(Command::NewTerminal)
    ));
    for prefix in ['>', '@', '#'] {
        app.palette.query = Some(prefix.to_string());
        assert!(
            app.palette_entries()
                .iter()
                .all(|entry| entry_category(&entry.2) == prefix)
        );
    }
}

#[test]
fn palette_finds_inactive_panes_with_workspace_and_unread_status_then_navigates() {
    let mut app = settings_focus_fixture();
    let original = app.workspace.focused().unwrap();
    let mut other = app.card_state(original).unwrap().clone();
    other.id = CardId::new();
    other.title = "Migration agent".into();
    let path = PathBuf::from("/palette-inactive-worktree");
    app.worktree_owners.insert(other.id, path.clone());
    Arc::make_mut(&mut app.durable)
        .card_scopes
        .insert(other.id, path.clone());
    Arc::make_mut(&mut app.durable).cards.push(other.clone());
    app.sidebar_state.observe_agent_update(
        other.id,
        ProjectId::new(),
        crate::model::WorktreeId::new(),
    );
    drop(app.update_palette(Action::Open));
    drop(app.update_palette(Action::Query("@migration".into())));
    let mut entries = app.palette_entries();
    assert_eq!(entries.len(), 1);
    let (label, status, message) = entries.pop().unwrap();
    assert!(label.contains("palette-inactive-worktree"));
    assert_eq!(status, "Unread");
    drop(app.run_palette_command(message));
    assert_eq!(app.active_workspace, Some(path));
    assert_eq!(app.workspace.focused(), Some(other.id));
}

fn inactive_palette_pane(channel: bool) -> (Cagents, CardId, PathBuf) {
    let mut app = settings_focus_fixture();
    let mut card = app
        .card_state(app.workspace.focused().unwrap())
        .unwrap()
        .clone();
    card.id = CardId::new();
    card.title = "Held pane".into();
    let path = PathBuf::from("/palette-held-workspace");
    let project = ProjectId::new();
    app.sidebar_model.projects.push(
        SidebarProject::new(
            project,
            RepositoryId::new(),
            "Held workspace".into(),
            path.clone(),
            Vec::new(),
            Vec::new(),
        )
        .with_kind(ProjectKind::Folder),
    );
    if channel {
        Arc::make_mut(&mut app.durable)
            .channels
            .push(crate::model::ProjectChannel {
                id: crate::model::ChannelId::new(),
                project_id: project,
                title: "Held channel".into(),
                title_source: Default::default(),
                ordinal: 0,
                shared: false,
                cards: vec![card.id],
                focused: Some(card.id),
                checkout: None,
            });
    } else {
        app.worktree_owners.insert(card.id, path.clone());
        Arc::make_mut(&mut app.durable)
            .card_scopes
            .insert(card.id, path.clone());
    }
    let id = card.id;
    Arc::make_mut(&mut app.durable).cards.push(card);
    (app, id, path)
}

#[test]
fn held_palette_pane_action_cannot_change_scope_after_actual_update_prepare() {
    for channel in [false, true] {
        let (mut app, target, path) = inactive_palette_pane(channel);
        drop(app.update(Message::Palette(Action::Open)));
        drop(app.update(Message::Palette(Action::Query("@held pane".into()))));
        let (_, _, selected) = app
            .palette_entries()
            .into_iter()
            .find(
                |entry| matches!(entry.2, Message::Palette(Action::FocusPane(id)) if id == target),
            )
            .unwrap();
        let held = Message::Palette(Action::Run(MessageBox(Box::new(selected))));
        let before = (
            app.active_workspace.clone(),
            app.durable.active_channel,
            app.workspace.order().collect::<Vec<_>>(),
            app.workspace.focused(),
            app.settings.palette_recents.clone(),
        );
        let (response, _) = std::sync::mpsc::sync_channel(1);
        drop(app.update(Message::UiUpdate(instance::UiUpdateRequest {
            action: instance::UiUpdateAction::Prepare,
            response,
        })));
        assert!(
            app.window_exit.update_prepared,
            "real Prepare admitted the palette-open window"
        );
        drop(app.update(held.clone()));
        assert_eq!(
            (
                app.active_workspace.clone(),
                app.durable.active_channel,
                app.workspace.order().collect::<Vec<_>>(),
                app.workspace.focused(),
                app.settings.palette_recents.clone()
            ),
            before
        );
        assert_eq!(app.palette.query.as_deref(), Some("@held pane"));
        let (response, receiver) = std::sync::mpsc::sync_channel(1);
        drop(app.update(Message::UiUpdate(instance::UiUpdateRequest {
            action: instance::UiUpdateAction::Cancel,
            response,
        })));
        assert_eq!(receiver.try_recv().unwrap(), "ok");
        drop(app.update(held));
        assert_eq!(app.active_workspace.as_ref(), Some(&path));
        assert_eq!(app.workspace.focused(), Some(target));
    }
}

#[test]
fn held_palette_pane_action_refuses_deleting_workspaces_and_closing_projects() {
    for channel in [false, true] {
        for closing in [false, true] {
            let (mut app, target, path) = inactive_palette_pane(channel);
            let before = (
                app.active_workspace.clone(),
                app.durable.active_channel,
                app.workspace.order().collect::<Vec<_>>(),
                app.workspace.focused(),
            );
            if closing {
                let project = app.sidebar_model.projects.last().unwrap().id;
                app.project_ui.closing.insert(project, path.clone());
            } else {
                app.project_ui.begin_deleting(path);
            }
            drop(app.update(Message::Palette(Action::Run(MessageBox(Box::new(
                Message::Palette(Action::FocusPane(target)),
            ))))));
            assert_eq!(
                (
                    app.active_workspace.clone(),
                    app.durable.active_channel,
                    app.workspace.order().collect::<Vec<_>>(),
                    app.workspace.focused()
                ),
                before
            );
            let warning = TransientNotice::warning(
                Raised::Asked,
                if closing {
                    "That project is being removed."
                } else {
                    "That worktree is being deleted."
                },
            );
            assert!(app.status.is_none(), "actual update drained the warning");
            assert!(app.notices.recent().any(|entry| entry.notice == warning));
        }
    }
}

#[test]
fn a_pane_or_workspace_chosen_during_a_save_says_to_wait() {
    const WAIT: &str = "Wait for the file to finish saving, then try again.";
    let (mut app, target, _) = inactive_palette_pane(false);
    let focused = app.workspace.focused().unwrap();
    let runtime = repository_widget::RepositoryRuntime::post_persist_failure_fixture(focused).0;
    app.card_state_mut(focused).unwrap().kind = CardKind::Repository(runtime.descriptor.clone());
    app.cards
        .insert(focused, CardRuntime::Repository(Box::new(runtime)));
    assert!(app.focused_repository_is_saving());
    let recents = app.settings.palette_recents.clone();

    drop(app.cycle_workspace(
        crate::workspace::FocusDirection::Right,
        keyboard::Modifiers::ALT,
    ));
    assert_eq!(
        app.status.take().map(|notice| notice.message).as_deref(),
        Some(WAIT)
    );

    drop(app.update(Message::Palette(Action::Open)));
    drop(app.update(Message::Palette(Action::Query("@held pane".into()))));
    assert_eq!(app.palette.selected, Some(EntryIdentity::Pane(target)));
    drop(app.update(Message::Palette(Action::Submit)));

    assert!(app.palette.is_open(), "the choice can be made again");
    assert_eq!(app.palette_refusal(), Some(WAIT));
    assert_eq!(app.workspace.focused(), Some(focused));
    assert_eq!(app.settings.palette_recents, recents);
}

#[test]
fn captured_pane_focus_refuses_a_closed_target_and_a_modal() {
    let mut app = settings_focus_fixture();
    let focused = app.workspace.focused();
    let mut other = app.card_state(focused.unwrap()).unwrap().clone();
    other.id = CardId::new();
    Arc::make_mut(&mut app.durable).cards.push(other.clone());
    app.resume_ui.open = true;
    drop(app.update_palette(Action::FocusPane(other.id)));
    assert_eq!(app.workspace.focused(), focused);
    app.resume_ui.open = false;
    app.card_state_mut(other.id).unwrap().existence = project_ui::removed_existence("closed");
    drop(app.update_palette(Action::FocusPane(other.id)));
    assert_eq!(app.workspace.focused(), focused);
}

#[test]
fn pane_rename_survives_runtime_title_updates() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let id = app.workspace.focused().unwrap();
    let _ = app.update_chrome(chrome_ui::Action::Rename(id));
    let _ = app.update_chrome(chrome_ui::Action::RenameChanged("Migration agent".into()));
    let _ = app.update_chrome(chrome_ui::Action::RenameSubmit);
    // The card's own title follows its runtime beneath the name.
    assert!(app.apply_reported_title(id, "fish /some/path".into()));
    assert_eq!(app.card_state(id).unwrap().title, "fish /some/path");
    assert_eq!(
        app.card_display_title(app.card_state(id).unwrap()),
        "Migration agent"
    );
}

#[test]
fn an_open_palette_shows_a_pane_renamed_through_an_update() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let id = app.workspace.focused().unwrap();
    drop(app.update(Message::Palette(Action::Open)));
    drop(app.update(Message::Palette(Action::Query("@".into()))));
    let renamed = |app: &Cagents| app.palette.projection_view().contains("Migration agent");
    assert!(!renamed(&app));
    for action in [
        chrome_ui::Action::Rename(id),
        chrome_ui::Action::RenameChanged("Migration agent".into()),
        chrome_ui::Action::RenameSubmit,
    ] {
        drop(app.update(Message::ChromeUi(action)));
    }
    assert_eq!(
        app.card_display_title(app.card_state(id).unwrap()),
        "Migration agent"
    );
    assert!(renamed(&app), "{}", app.palette.projection_view());
}
#[test]
fn card_index_tolerates_insertions_before_the_cached_position() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let id = app.workspace.focused().unwrap();
    let _ = app.sync_chrome();
    let mut other = app.card_state(id).unwrap().clone();
    other.id = CardId::new();
    Arc::make_mut(&mut app.durable).cards.insert(0, other);
    assert_eq!(app.card_state(id).unwrap().id, id);
    assert_eq!(app.card_state_mut(id).unwrap().id, id);
}
#[test]
fn move_picker_ranks_destinations_and_keeps_category_prefixes_literal() {
    let mut app = settings_focus_fixture();
    let card = app.workspace.focused().unwrap();
    app.palette.move_pane = Some(card);
    let first = crate::model::ChannelId::new();
    let exact = crate::model::ChannelId::new();
    let entry = |label: &str, channel| {
        (
            format!("Move pane to channel: {label}"),
            String::new().into(),
            Message::MovePaneToChannel { card, channel },
        )
    };
    app.palette.query = Some("refactor".into());
    let entries = app.filter_palette_entries(vec![
        entry("alpha-wt-refactor-ui", first),
        entry("refactor", exact),
    ]);
    assert_eq!(entries.len(), 2);
    assert!(
        matches!(entries[0].2, Message::MovePaneToChannel { card: id, channel }
        if id == card && channel == exact)
    );
    app.palette.query = Some("#release".into());
    let entries =
        app.filter_palette_entries(vec![entry("#release", exact), entry("release", first)]);
    assert_eq!(entries.len(), 1);
    assert!(
        matches!(entries[0].2, Message::MovePaneToChannel { card: id, channel }
        if id == card && channel == exact)
    );
    assert_eq!(
        palette_mode_query("#release", false),
        (Some('#'), "release")
    );
    assert_eq!(palette_mode_query("#release", true), (None, "#release"));
    // The palette opened on "/", with "/triage" typed after it.
    assert_eq!(palette_mode_query("//triage", false), (Some('/'), "triage"));
    app.palette.move_pane = None;
    app.palette.query = Some(">move".into());
    let entries = app.filter_palette_entries(vec![entry("refactor", exact)]);
    assert_eq!(
        entries.len(),
        1,
        "normal command search must retain the move verb"
    );
    assert!(
        matches!(entries[0].2, Message::MovePaneToChannel { card: id, channel }
        if id == card && channel == exact)
    );
}

#[test]
fn palette_pane_labels_preserve_channel_title_precedence_across_live_renames() {
    let (mut app, primary, path) = inactive_palette_pane(true);
    let provider = crate::agent::Provider::Omp;
    let session = crate::chat::Session {
        id: crate::model::TerminalId::new(),
        launch: crate::chat::Launch {
            provider,
            recipe: crate::model::LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: Vec::new(),
                working_directory: path.clone(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    let mut secondary = app.card_state(primary).unwrap().clone();
    secondary.id = CardId::new();
    secondary.title = provider.chat_title().into();
    secondary.kind = CardKind::Chat(session.clone());
    let utility = app.workspace.focused().unwrap();
    let durable = Arc::make_mut(&mut app.durable);
    let card = durable
        .cards
        .iter_mut()
        .find(|card| card.id == primary)
        .unwrap();
    card.title = "Provider suggestion".into();
    card.kind = CardKind::Chat(session);
    durable.cards.push(secondary.clone());
    // The empty first channel owns the place label; the first nonempty
    // channel's given name titles its first chat, and no other.
    durable.channels[0].title.clear();
    durable.channels[0].cards.push(secondary.id);
    let mut named = durable.channels[0].clone();
    named.id = crate::model::ChannelId::new();
    named.title = "Investigation".into();
    named.title_source = crate::model::ChannelTitleSource::Manual;
    named.cards = vec![utility, primary, secondary.id];
    durable.channels.push(named.clone());
    named.id = crate::model::ChannelId::new();
    named.title = "Later membership".into();
    durable.channels.push(named);
    app.worktree_owners.insert(primary, "/ignored-owner".into());
    let labels = |app: &Cagents| {
        app.palette_pane_entries(false)
            .into_iter()
            .filter_map(|(label, _, message)| match message {
                Message::Palette(Action::FocusPane(id)) if id == primary || id == secondary.id => {
                    Some((id, label))
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        labels(&app),
        vec![
            (primary, "Focus pane: Investigation · Held workspace".into()),
            (secondary.id, "Focus pane: New chat · Held workspace".into()),
        ]
    );
    Arc::make_mut(&mut app.durable).channels[1].title = "Renamed".into();
    app.chrome_ui
        .user_titles
        .insert(secondary.id, "Local title".into());
    assert_eq!(
        labels(&app),
        vec![
            (primary, "Focus pane: Renamed · Held workspace".into()),
            (
                secondary.id,
                "Focus pane: Local title · Held workspace".into(),
            ),
        ]
    );
}

fn palette_pointer_step(
    app: &Cagents,
    tree: &mut iced::advanced::widget::Tree,
    renderer: &cosmic::Renderer,
    target: &EntryIdentity,
    event: iced::mouse::Event,
    point: Option<iced::Point>,
) -> (iced::Point, Vec<Message>) {
    use iced::advanced::{Layout, Shell, clipboard, layout, widget::Operation};
    use iced::{Event, Rectangle, Size, mouse};
    struct Bounds {
        id: widget::Id,
        found: Option<Rectangle>,
    }
    impl Operation for Bounds {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: Rectangle,
            _state: &mut dyn iced::advanced::widget::operation::Focusable,
        ) {
            if id == Some(&self.id) {
                self.found = Some(bounds);
            }
        }
    }
    let mut element = app.palette_surface().unwrap();
    tree.diff(element.as_widget_mut());
    let viewport = Rectangle::with_size(Size::new(1000.0, 1600.0));
    let node = element.as_widget_mut().layout(
        tree,
        renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let mut bounds = Bounds {
        id: target.widget_id(),
        found: None,
    };
    element
        .as_widget_mut()
        .operate(tree, Layout::new(&node), renderer, &mut bounds);
    let bounds = bounds
        .found
        .expect("actual production row is a native focusable button");
    assert!((bounds.height - ROW_HEIGHT).abs() < 0.5);
    let point = point.unwrap_or_else(|| bounds.center());
    assert!(
        bounds.contains(point),
        "held pointer must remain at the same row position"
    );
    let mut messages = Vec::new();
    element.as_widget_mut().update(
        tree,
        &Event::Mouse(event),
        Layout::new(&node),
        mouse::Cursor::Available(point),
        renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
        &viewport,
    );
    (point, messages)
}

#[test]
fn palette_row_accessibility_keeps_actionable_full_labels_after_target_reset() {
    use iced::advanced::{Layout, layout, widget::Tree};
    use iced::{Size, mouse};
    use iced_accessibility::accesskit::{Action as A11yAction, Role};
    fn accessible(
        app: &Cagents,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
    ) -> iced_accessibility::A11yTree {
        let mut element = app.palette_surface().unwrap();
        tree.diff(element.as_widget_mut());
        let node = element.as_widget_mut().layout(
            tree,
            renderer,
            &layout::Limits::new(Size::ZERO, Size::new(1000.0, 1600.0)),
        );
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), tree, mouse::Cursor::Unavailable)
    }
    fn assert_button(tree: &iced_accessibility::A11yTree, card: CardId, label: &str) {
        let expected: iced_accessibility::A11yId = EntryIdentity::Pane(card).widget_id().into();
        let node = tree
            .root()
            .iter()
            .chain(tree.children())
            .find(|node| iced_accessibility::IdEq::eq(node.id(), &expected))
            .expect("actual result button remains accessible");
        assert_eq!(node.node().role(), Role::ListBoxOption);
        assert!(node.node().supports_action(A11yAction::Click));
        assert!(node.node().supports_action(A11yAction::Focus));
        assert!(
            node.node()
                .label()
                .is_some_and(|actual| actual.contains(label))
        );
    }
    let (mut app, original, path) = inactive_palette_pane(false);
    app.card_state_mut(original).unwrap().title =
        "Archive held agent with a complete accessible name".into();
    let mut other = app.card_state(original).unwrap().clone();
    other.id = CardId::new();
    other.title = "Unrelated archive held agent with an even longer accessible name".into();
    let replacement = other.id;
    app.worktree_owners.insert(replacement, path.clone());
    Arc::make_mut(&mut app.durable)
        .card_scopes
        .insert(replacement, path);
    Arc::make_mut(&mut app.durable).cards.push(other);
    drop(app.update_palette(Action::Open));
    drop(app.update_palette(Action::Query("@held".into())));
    assert!(
        matches!(app.palette_entries()[0].2, Message::Palette(Action::FocusPane(id)) if id == original)
    );
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(app.palette_surface().unwrap().as_widget());
    let before = accessible(&app, &mut tree, &renderer);
    assert_button(
        &before,
        original,
        "Archive held agent with a complete accessible name",
    );
    assert_button(
        &before,
        replacement,
        "Unrelated archive held agent with an even longer accessible name",
    );
    app.card_state_mut(replacement).unwrap().title = "Held new agent".into();
    // As the projection after the rename rebuilds them.
    app.refresh_palette();
    assert_eq!(app.palette_entries().len(), 2);
    assert!(
        matches!(app.palette_entries()[0].2, Message::Palette(Action::FocusPane(id)) if id == replacement)
    );
    app.sidebar_state.observe_agent_update(
        replacement,
        ProjectId::new(),
        crate::model::WorktreeId::new(),
    );
    let after = accessible(&app, &mut tree, &renderer);
    assert_button(
        &after,
        original,
        "Archive held agent with a complete accessible name",
    );
    assert_button(&after, replacement, "Held new agent");
    // The mark a pane ends in is a picture; its button says it in words.
    let expected: iced_accessibility::A11yId = EntryIdentity::Pane(replacement).widget_id().into();
    assert!(after.root().iter().chain(after.children()).any(|node| {
        iced_accessibility::IdEq::eq(node.id(), &expected)
            && node.node().description() == Some("Unread")
    }));
}

/// A screen reader goes through the open palette as it is drawn: the field,
/// the results, then the keys that act on them, each as one phrase. A result
/// says the shortcut its key caps show.
#[test]
fn the_palette_reads_in_the_order_it_is_drawn() {
    use iced::advanced::{Layout, layout, widget::Tree};
    use iced::{Size, mouse};
    use iced_accessibility::accesskit::{Node, NodeId, Role};

    let (mut app, _, _) = inactive_palette_pane(false);
    drop(app.update_palette(Action::Open));
    drop(app.update_palette(Action::Query(">toggle projects sidebar".into())));
    let (label, chords) = app
        .palette
        .results()
        .find_map(|entry| match &entry.detail {
            Detail::Shortcut { chords, .. } if !chords.is_empty() => {
                Some((entry.label.clone(), chords.clone()))
            }
            _ => None,
        })
        .expect("showing the projects sidebar has a shortcut");
    let renderer = crate::app::tests::headless_renderer();
    let mut element = app.palette_surface().unwrap();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(1000.0, 1600.0)),
    );
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let tops: Vec<NodeId> = accessible
        .root()
        .iter()
        .map(|node| node.id().clone().into())
        .collect();
    let nodes: Vec<(NodeId, Node)> = accessible.into();
    fn read<'a>(nodes: &'a [(NodeId, Node)], id: NodeId, heard: &mut Vec<&'a Node>) {
        let (_, node) = nodes
            .iter()
            .find(|(node, _)| *node == id)
            .expect("every node is in the tree");
        heard.push(node);
        for child in node.children() {
            read(nodes, *child, heard);
        }
    }
    let mut heard = Vec::new();
    for top in tops {
        read(&nodes, top, &mut heard);
    }
    let place = |what: &str, found: &dyn Fn(&Node) -> bool| {
        heard
            .iter()
            .position(|node| found(node))
            .unwrap_or_else(|| panic!("{what} is read"))
    };
    let field = place("the field", &|node| node.role() == Role::EditableComboBox);
    let option = place("the command", &|node| {
        node.role() == Role::ListBoxOption && node.label() == Some(label.as_str())
    });
    let hint = place("the hint", &|node| node.label() == Some("Escape: close"));
    assert!(field < option && option < hint, "{field} {option} {hint}");

    let spoken = crate::interaction::spoken_chords(
        chords
            .iter()
            .map(|chord| crate::interaction::KeyChord::new(chord.as_str())),
    );
    assert_eq!(
        heard[option].description(),
        Some(format!("Shortcut: {spoken}").as_str())
    );
    assert!(!spoken.contains('+'), "{spoken}");
}

#[test]
fn native_palette_press_cannot_transfer_to_another_target_at_the_same_row() {
    use iced::advanced::widget::Tree;
    use iced::mouse::{Button, Event};
    let (mut app, original, path) = inactive_palette_pane(false);
    app.card_state_mut(original).unwrap().title = "Archive held agent".into();
    let mut other = app.card_state(original).unwrap().clone();
    other.id = CardId::new();
    other.title = "Unrelated archive held agent".into();
    let replacement = other.id;
    app.worktree_owners.insert(replacement, path.clone());
    Arc::make_mut(&mut app.durable)
        .card_scopes
        .insert(replacement, path);
    Arc::make_mut(&mut app.durable).cards.push(other);
    drop(app.update_palette(Action::Open));
    drop(app.update_palette(Action::Query("@held".into())));
    assert!(
        matches!(app.palette_entries()[0].2, Message::Palette(Action::FocusPane(id)) if id == original)
    );
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(app.palette_surface().unwrap().as_widget());
    let (point, messages) = palette_pointer_step(
        &app,
        &mut tree,
        &renderer,
        &EntryIdentity::Pane(original),
        Event::ButtonPressed(Button::Left),
        None,
    );
    assert!(messages.is_empty());
    app.card_state_mut(replacement).unwrap().title = "Held new agent".into();
    // As the projection after the rename rebuilds them.
    app.refresh_palette();
    assert_eq!(
        app.palette_entries().len(),
        2,
        "equal child count must exercise positional reuse"
    );
    assert!(
        matches!(app.palette_entries()[0].2, Message::Palette(Action::FocusPane(id)) if id == replacement)
    );
    let (_, messages) = palette_pointer_step(
        &app,
        &mut tree,
        &renderer,
        &EntryIdentity::Pane(replacement),
        Event::ButtonReleased(Button::Left),
        Some(point),
    );
    assert!(
        messages.is_empty(),
        "old press must not activate the rebuilt replacement callback"
    );
    let (_, messages) = palette_pointer_step(
        &app,
        &mut tree,
        &renderer,
        &EntryIdentity::Pane(replacement),
        Event::ButtonPressed(Button::Left),
        Some(point),
    );
    assert!(messages.is_empty());
    let (_, messages) = palette_pointer_step(
        &app,
        &mut tree,
        &renderer,
        &EntryIdentity::Pane(replacement),
        Event::ButtonReleased(Button::Left),
        Some(point),
    );
    assert!(
        matches!(messages.as_slice(), [Message::Palette(Action::Run(MessageBox(message)))]
        if matches!(message.as_ref(), Message::Palette(Action::FocusPane(id)) if *id == replacement))
    );
}

#[test]
fn native_palette_press_survives_status_refresh_of_the_same_target() {
    use iced::advanced::widget::Tree;
    use iced::mouse::{Button, Event};
    let (mut app, target, _) = inactive_palette_pane(false);
    drop(app.update_palette(Action::Open));
    drop(app.update_palette(Action::Query("@held".into())));
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(app.palette_surface().unwrap().as_widget());
    let (point, messages) = palette_pointer_step(
        &app,
        &mut tree,
        &renderer,
        &EntryIdentity::Pane(target),
        Event::ButtonPressed(Button::Left),
        None,
    );
    assert!(messages.is_empty());
    app.sidebar_state.observe_agent_update(
        target,
        ProjectId::new(),
        crate::model::WorktreeId::new(),
    );
    assert_eq!(app.palette_entries()[0].1, "Unread");
    // The row already built reads the new status when it draws, without
    // a projection building the entries again.
    let shown = app
        .palette
        .results()
        .find(|entry| entry.identity == Some(EntryIdentity::Pane(target)))
        .map(|entry| app.palette_detail(&entry.detail));
    assert_eq!(shown.as_deref(), Some("Unread"));
    let (_, messages) = palette_pointer_step(
        &app,
        &mut tree,
        &renderer,
        &EntryIdentity::Pane(target),
        Event::ButtonReleased(Button::Left),
        Some(point),
    );
    assert!(
        matches!(messages.as_slice(), [Message::Palette(Action::Run(MessageBox(message)))]
        if matches!(message.as_ref(), Message::Palette(Action::FocusPane(id)) if *id == target))
    );
}

#[test]
fn keyboard_selection_keeps_its_pane_when_live_results_rank_ahead() {
    let (mut app, target, path) = inactive_palette_pane(false);
    app.card_state_mut(target).unwrap().title = "Archive held agent".into();
    drop(app.update_palette(Action::Open));
    drop(app.update_palette(Action::Query("@held".into())));
    assert_eq!(app.palette.selected, Some(EntryIdentity::Pane(target)));
    let mut fresh = app.card_state(target).unwrap().clone();
    fresh.id = CardId::new();
    fresh.title = "Held new agent".into();
    let fresh_id = fresh.id;
    app.worktree_owners.insert(fresh_id, path.clone());
    let durable = Arc::make_mut(&mut app.durable);
    durable.card_scopes.insert(fresh_id, path.clone());
    durable.cards.push(fresh);
    let entries = app.palette_entries();
    assert!(matches!(entries[0].2, Message::Palette(Action::FocusPane(id)) if id == fresh_id));
    // As the projection after the workspace changed builds them.
    app.refresh_palette();
    assert_eq!(app.selected_palette_index(), Some(1));
    drop(app.update(Message::Palette(Action::Submit)));
    assert_eq!(app.active_workspace.as_ref(), Some(&path));
    assert_eq!(app.workspace.focused(), Some(target));
    assert_eq!(app.settings.palette_recents[0], format!("pane:{target}"));
}

#[test]
fn keyboard_selection_refuses_a_removed_pane_and_a_replaced_workspace_path() {
    for workspace_path_changed in [false, true] {
        let (mut app, target, _) = inactive_palette_pane(false);
        drop(app.update_palette(Action::Open));
        drop(app.update_palette(Action::Query(if workspace_path_changed {
            "#heldworkspace".into()
        } else {
            "@held".into()
        })));
        assert!(app.palette.selected.is_some());
        let before = (
            app.active_workspace.clone(),
            app.workspace.focused(),
            app.settings.palette_recents.clone(),
        );
        if workspace_path_changed {
            app.sidebar_model.projects.last_mut().unwrap().repository =
                PathBuf::from("/replacement-held-workspace");
        } else {
            let mut fresh = app.card_state(target).unwrap().clone();
            fresh.id = CardId::new();
            Arc::make_mut(&mut app.durable)
                .cards
                .retain(|card| card.id != target);
            Arc::make_mut(&mut app.durable).cards.push(fresh);
        }
        assert!(
            !app.palette_entries().is_empty(),
            "another live row must not inherit selection"
        );
        drop(app.update(Message::Palette(Action::Submit)));
        assert_eq!(
            (
                app.active_workspace.clone(),
                app.workspace.focused(),
                app.settings.palette_recents.clone()
            ),
            before
        );
        assert!(app.palette.is_open());
        assert_eq!(
            app.palette_refusal(),
            Some("That palette result is no longer available. Choose another result.")
        );
    }
}

#[test]
fn a_highlighted_channel_stays_highlighted_when_its_checkout_is_first_read() {
    use crate::{model::WorktreeId, sidebar::SidebarWorktree};

    let (mut app, _, ids) = super::super::sidebar_selection_ui::tests::fixture();
    Arc::make_mut(&mut app.durable).channels[0].checkout = Some("/selection-project/work".into());
    app.refresh_sidebar_channels();
    drop(app.update(Message::Palette(Action::Query("#Channel 0".into()))));
    assert!(app.selected_palette_index().is_some());

    app.sidebar_model.projects.last_mut().unwrap().worktrees = [
        ("/selection-project", "main"),
        ("/selection-project/work", "work"),
    ]
    .into_iter()
    .map(|(path, branch)| {
        SidebarWorktree::from_durable(WorktreeId::new(), path.into(), Some(branch.into()))
    })
    .collect();
    app.refresh_sidebar_channels();
    app.refresh_palette();

    let index = app
        .selected_palette_index()
        .expect("the channel is still highlighted");
    assert!(matches!(
        &app.palette.results().nth(index).unwrap().message,
        Message::Sidebar(SidebarAction::ActivateRow(activation))
            if activation.row() == SelectionRow::Channel(ids[0])
    ));
}

#[test]
fn a_queued_palette_workspace_result_refuses_a_retargeted_channel() {
    for keyboard in [false, true] {
        let (mut app, _, ids) = super::super::sidebar_selection_ui::tests::fixture();
        let choice = Message::Palette(Action::Query("#Channel 0".into()));
        drop(app.update(choice.clone()));
        let run = |app: &Cagents| {
            let entry = app.palette.results().find(|entry| {
                matches!(&entry.message, Message::Sidebar(SidebarAction::ActivateRow(activation))
                    if activation.row() == SelectionRow::Channel(ids[0]))
            }).expect("the channel is a palette result");
            Message::Palette(Action::Run(MessageBox(Box::new(entry.message.clone()))))
        };
        let activate = |app: &Cagents| -> Message {
            if keyboard {
                Message::Palette(Action::Submit)
            } else {
                run(app)
            }
        };
        let held = activate(&app);
        let before = app.settings.palette_recents.clone();
        Arc::make_mut(&mut app.durable).channels[0].checkout =
            Some("/selection-project/new-checkout".into());
        app.refresh_sidebar_channels();
        app.refresh_palette();

        drop(app.update(held));

        assert_eq!(app.durable.active_channel, Some(ids[2]));
        assert_eq!(app.settings.palette_recents, before);
        assert!(app.palette.is_open());
        assert_eq!(
            app.palette_refusal(),
            Some("That palette result is no longer available. Choose another result.")
        );

        // A new selection can still open the workspace shown now.
        drop(app.update(choice));
        let current = activate(&app);
        drop(app.update(current));
        assert_eq!(app.durable.active_channel, Some(ids[0]));
        assert_eq!(
            app.settings.palette_recents.first(),
            Some(&format!("channel:{}", ids[0]))
        );
    }
}

#[test]
fn palette_pane_navigation_preserves_scope_when_original_protection_is_refused() {
    for blocked in [true, false] {
        let destination = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let path = destination.path().canonicalize().unwrap();
        let (mut app, target, _) = inactive_palette_pane(false);
        app.sidebar_model.projects.last_mut().unwrap().repository = path.clone();
        app.worktree_owners.insert(target, path.clone());
        Arc::make_mut(&mut app.durable)
            .card_scopes
            .insert(target, path.clone());
        app.worktree_protections
            .use_fixture_runtime(runtime.path().into());
        let exclusive = blocked.then(|| {
            crate::worktree_cleanup::fixture_protection(runtime.path(), &path, true).unwrap()
        });
        let before = (
            app.active_workspace.clone(),
            app.durable.active_channel,
            app.workspace.order().collect::<Vec<_>>(),
            app.workspace.focused(),
        );
        drop(app.update(Message::Palette(Action::FocusPane(target))));
        if blocked {
            assert_eq!(
                (
                    app.active_workspace.clone(),
                    app.durable.active_channel,
                    app.workspace.order().collect::<Vec<_>>(),
                    app.workspace.focused()
                ),
                before
            );
            assert!(app.notices.recent().any(|entry| {
                entry
                    .notice
                    .message
                    .contains("This worktree is being removed")
            }));
        } else {
            assert_eq!(app.active_workspace.as_ref(), Some(&path));
            assert_eq!(app.workspace.focused(), Some(target));
            assert!(
                crate::worktree_cleanup::fixture_protection(runtime.path(), &path, true).is_err(),
                "the admitted destination keeps its actual shared protection"
            );
        }
        drop(exclusive);
    }
}

fn diagnostic_palette_fixture() -> (Cagents, CardId) {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    // Diagnostics are already-delivered fixture metadata. No server is
    // configured and every returned Task is dropped.
    app.settings.language_servers.clear();
    app.lsp_ui.manager = LspManager::new(Vec::new());
    let card = app.workspace.focused().unwrap();
    let (mut runtime, _) = repository_widget::RepositoryRuntime::open_fixture(
        card,
        "notes.txt",
        "first\nsecond\nthird\n",
    );
    runtime.set_editor_diagnostics(
        [1, 2]
            .into_iter()
            .map(|line| {
                crate::lsp::LspDiagnostic::new(
                    crate::lsp::LspRange::new(
                        crate::lsp::LspPosition::new(line, 0),
                        crate::lsp::LspPosition::new(line, 3),
                    ),
                    crate::lsp::LspSeverity::Warning,
                    "Fixture diagnostic".into(),
                    None,
                    None,
                )
            })
            .collect(),
    );
    assert!(runtime.move_cursor_to(crate::lsp::LspPosition::new(0, 0)));
    app.card_state_mut(card).unwrap().kind = CardKind::Repository(runtime.descriptor.clone());
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(runtime)));
    (app, card)
}

fn diagnostic_cursor(app: &Cagents, card: CardId) -> Option<crate::lsp::LspPosition> {
    crate::app::tests::repository_runtime(app, card).cursor_position()
}

fn click_diagnostic_palette_row(app: &Cagents, card: CardId, forward: bool) -> Message {
    use iced::advanced::widget::Tree;
    use iced::mouse::{Button, Event};
    let renderer = crate::app::tests::headless_renderer();
    let identity = EntryIdentity::Diagnostic(card, forward);
    let mut tree = Tree::new(app.palette_surface().unwrap().as_widget());
    let (point, messages) = palette_pointer_step(
        app,
        &mut tree,
        &renderer,
        &identity,
        Event::ButtonPressed(Button::Left),
        None,
    );
    assert!(messages.is_empty());
    let (_, mut messages) = palette_pointer_step(
        app,
        &mut tree,
        &renderer,
        &identity,
        Event::ButtonReleased(Button::Left),
        Some(point),
    );
    assert!(matches!(messages.as_slice(),
        [Message::Palette(Action::Run(MessageBox(message)))]
        if matches!(message.as_ref(), Message::Repository(RepositoryAction::Language {
            card: actual,
            action: repository_widget::EditorLspAction::Diagnostic(direction),
        }) if *actual == card && *direction == forward)));
    messages.pop().unwrap()
}

#[test]
fn diagnostic_palette_rows_mount_and_pointer_and_submit_navigate_the_exact_editor_direction() {
    let (mut app, card) = diagnostic_palette_fixture();
    for (query, forward, line) in [
        ("Next diagnostic", true, 1),
        ("Previous diagnostic", false, 2),
    ] {
        drop(app.update_palette(Action::Open));
        drop(app.update_palette(Action::Query(format!(">{query}"))));
        assert_eq!(
            app.palette.selected,
            Some(EntryIdentity::Diagnostic(card, forward))
        );
        let message = click_diagnostic_palette_row(&app, card, forward);
        drop(app.update(message));
        assert!(!app.palette.is_open());
        assert_eq!(
            diagnostic_cursor(&app, card),
            Some(crate::lsp::LspPosition::new(line, 0))
        );
    }
    drop(app.update_palette(Action::Open));
    drop(app.update_palette(Action::Query(">Next diagnostic".into())));
    drop(app.update(Message::Palette(Action::Submit)));
    assert!(!app.palette.is_open());
    assert_eq!(
        diagnostic_cursor(&app, card),
        Some(crate::lsp::LspPosition::new(1, 0))
    );
}

#[test]
fn candidates_are_an_actionable_palette_row_under_the_name_work_board() {
    use iced::advanced::widget::Tree;
    use iced::mouse::{Button, Event};
    let mut app = settings_focus_fixture();
    drop(app.update_palette(Action::Open));
    drop(app.update_palette(Action::Query(">work board".into())));
    let entries = app.palette_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, "Candidates");
    assert!(EntryIdentity::Command(Command::OpenCandidates).matches(&entries[0].2));
    assert_eq!(
        app.palette.selected,
        Some(EntryIdentity::Command(Command::OpenCandidates))
    );
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(app.palette_surface().unwrap().as_widget());
    let (point, messages) = palette_pointer_step(
        &app,
        &mut tree,
        &renderer,
        &EntryIdentity::Command(Command::OpenCandidates),
        Event::ButtonPressed(Button::Left),
        None,
    );
    assert!(messages.is_empty());
    let (_, messages) = palette_pointer_step(
        &app,
        &mut tree,
        &renderer,
        &EntryIdentity::Command(Command::OpenCandidates),
        Event::ButtonReleased(Button::Left),
        Some(point),
    );
    assert!(matches!(messages.as_slice(),
        [Message::Palette(Action::Run(MessageBox(message)))]
        if matches!(message.as_ref(), Message::RunCommand(Command::OpenCandidates))));
    drop(app.update(messages.into_iter().next().unwrap()));
    assert!(!app.palette.is_open());
    assert_eq!(
        app.settings.palette_recents.first().map(String::as_str),
        Some("command:open_candidates"),
    );
    drop(app.update_palette(Action::Open));
    let entries = app.palette_entries();
    assert!(EntryIdentity::Command(Command::OpenCandidates).matches(&entries[0].2));
    assert_eq!(
        app.palette.selected,
        Some(EntryIdentity::Command(Command::OpenCandidates))
    );
}

#[test]
fn opening_and_closing_palette_builds_candidates_once_without_full_projection() {
    super::super::projection_oracle::disable_settling();
    let mut app = settings_focus_fixture();
    drop(app.project_workspace(false));

    CANDIDATE_BUILDS.with(|builds| builds.set(0));
    drop(app.update(Message::Palette(Action::OpenCommands)));
    assert_eq!(
        CANDIDATE_BUILDS.with(|builds| builds.get()),
        1,
        "OpenCommands builds palette candidates exactly once"
    );
    assert_eq!(app.palette.query.as_deref(), Some("/"));

    CANDIDATE_BUILDS.with(|builds| builds.set(0));
    for query in ["", "a", "open", ""] {
        drop(app.update(Message::Palette(Action::Query(query.into()))));
    }
    assert_eq!(
        CANDIDATE_BUILDS.with(|builds| builds.get()),
        0,
        "deleting '/' or typing queries reuses cached palette entries"
    );

    drop(app.update(Message::Palette(Action::Dismiss)));
    assert!(!app.palette.is_open());
    assert_eq!(CANDIDATE_BUILDS.with(|builds| builds.get()), 0);

    drop(app.update(Message::Palette(Action::Open)));
    assert_eq!(CANDIDATE_BUILDS.with(|builds| builds.get()), 1);

    CANDIDATE_BUILDS.with(|builds| builds.set(0));
    let escape = keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::Escape),
        modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::NONE,
        text: None,
        repeat: false,
    };
    drop(app.update(Message::KeyEvent {
        event: escape,
        captured: false,
    }));
    assert!(!app.palette.is_open());
    assert_eq!(CANDIDATE_BUILDS.with(|builds| builds.get()), 0);

    // RunCommand shortcuts also build candidates once without full projection.
    drop(app.update(Message::RunCommand(Command::CommandPalette)));
    assert_eq!(CANDIDATE_BUILDS.with(|builds| builds.get()), 1);
    drop(app.update(Message::Palette(Action::Close)));
    CANDIDATE_BUILDS.with(|builds| builds.set(0));
    drop(app.update(Message::RunCommand(Command::RunSavedCommand)));
    assert_eq!(CANDIDATE_BUILDS.with(|builds| builds.get()), 1);
    assert_eq!(app.palette.query.as_deref(), Some("/"));
}

#[test]
fn recent_ranks_match_entry_key_for_every_entry_kind() {
    let card = CardId::new();
    let project = ProjectId::new();
    let repository = RepositoryId::new();
    let worktree = crate::model::WorktreeId::new();
    let channel = crate::model::ChannelId::new();
    let saved = uuid::Uuid::new_v4();
    let mut sidebar_project = SidebarProject::new(
        project,
        repository,
        "Repo".into(),
        PathBuf::from("/tmp/recent-ranks-repo"),
        Vec::new(),
        Vec::new(),
    );
    sidebar_project.kind = ProjectKind::Folder;
    let sidebar_worktree = SidebarWorktree::new(
        worktree,
        PathBuf::from("/tmp/recent-ranks-repo"),
        Some("main".into()),
        true,
        false,
        None,
        None,
        None,
    );
    let sidebar_channel =
        SidebarChannel::new(channel, "Main".into(), false, None, false, 0, false, 1);
    let messages = vec![
        Message::RunCommand(Command::NewTerminal),
        Message::RunCommand(Command::OpenSettings),
        Message::Palette(Action::FocusPane(card)),
        Message::Slots(slots::Action::Choose {
            pick: slots::Pick::Add,
            card,
        }),
        Message::Sidebar(SidebarAction::ActivateRow(Activation::open(
            Current::Project(&sidebar_project),
        ))),
        Message::Sidebar(SidebarAction::ActivateRow(Activation::open(
            Current::Worktree(&sidebar_project, &sidebar_worktree),
        ))),
        Message::Sidebar(SidebarAction::ActivateRow(Activation::open(
            Current::Channel(&sidebar_project, &sidebar_channel),
        ))),
        Message::ResumeConversation(resume_ui::Action::Open),
        Message::RunCommand(Command::OpenCandidates),
        Message::Palette(Action::SavedCommand(command_run::Action::Choose(saved))),
        Message::ContextSection(context_sections::Action::Commit(card)),
        Message::AccountUi(account_ui::Action::OpenPane),
        Message::Palette(Action::OpenSettingsPage(SettingsCategory::Keyboard)),
        Message::Sidebar(SidebarAction::NewWorktree {
            project_id: project,
            repository: PathBuf::from("/tmp/recent-ranks-repo"),
        }),
        Message::NewBrowser,
        Message::ChromeUi(chrome_ui::Action::CopyPath(card)),
        Message::ChromeUi(chrome_ui::Action::CloseOthers(card)),
        Message::ChatUi(chat_ui::Action::BranchPicker(
            chat_ui::Target {
                card,
                generation: 1,
            },
            true,
        )),
    ];
    let recents: Vec<String> = messages.iter().filter_map(entry_key).collect();
    let ranks = RecentRanks::from_recents(&recents);
    for message in &messages {
        let key = entry_key(message).expect("every message has an entry key");
        let expected = recents.iter().position(|recent| recent == &key).unwrap();
        assert_eq!(
            ranks.rank(message),
            expected,
            "RecentRanks must match entry_key for {key}"
        );
    }
    let uppercase = format!("pane:{}", card.to_string().to_uppercase());
    assert_eq!(RecentKey::parse(&uppercase), None);
    let simple = format!("pane:{}", card.as_uuid().simple());
    assert_eq!(RecentKey::parse(&simple), None);
    // Unknown or duplicate entries preserve first-occurrence indices.
    let mut with_noise = vec!["unknown:entry".to_owned(), "pane:not-a-uuid".to_owned()];
    with_noise.extend(recents.iter().cloned());
    with_noise.push(recents[0].clone());
    let noisy_ranks = RecentRanks::from_recents(&with_noise);
    for message in &messages {
        let key = entry_key(message).unwrap();
        let expected = with_noise.iter().position(|recent| recent == &key).unwrap();
        assert_eq!(noisy_ranks.rank(message), expected);
    }
}

#[test]
fn pane_move_labeled_destinations_matches_per_channel_labels() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().expect("focused pane");
    let card_kind = app
        .card_state(card)
        .expect("focused card state")
        .kind
        .clone();
    let repo_a = PathBuf::from("/tmp/palette-move-a");
    let repo_b = PathBuf::from("/tmp/palette-move-b");
    let ch_source = crate::model::ChannelId::new();
    let ch_dup_1 = crate::model::ChannelId::new();
    let ch_dup_2 = crate::model::ChannelId::new();
    let ch_empty = crate::model::ChannelId::new();
    let ch_other_1 = crate::model::ChannelId::new();
    let ch_other_2 = crate::model::ChannelId::new();
    app.workspace_model
        .projects
        .push(crate::workspace_model::ModelProject {
            name: "Project A".into(),
            repository: repo_a.clone(),
            kind: ProjectKind::Git,
            ordinal: 1,
        });
    app.workspace_model
        .projects
        .push(crate::workspace_model::ModelProject {
            name: "Project B".into(),
            repository: repo_b.clone(),
            kind: ProjectKind::Git,
            ordinal: 2,
        });
    for (id, repository, title, ordinal) in [
        (ch_source, &repo_a, "Source", 1),
        (ch_dup_1, &repo_a, "Shared", 2),
        (ch_dup_2, &repo_a, "Shared", 3),
        (ch_empty, &repo_a, "", 4),
        (ch_other_1, &repo_b, "Feature", 1),
        (ch_other_2, &repo_b, "Feature", 2),
    ] {
        app.workspace_model
            .channels
            .push(crate::workspace_model::ModelChannel {
                id,
                repository: repository.clone(),
                title: title.into(),
                ordinal,
                checkout: None,
                internal: false,
                title_source: crate::model::ChannelTitleSource::default(),
                agent_title: None,
            });
    }
    app.workspace_model
        .views
        .push(crate::workspace_model::views::View {
            scope: crate::workspace_model::views::Scope::Channel(ch_source),
            revision: 1,
            panes: vec![crate::workspace_model::views::Pane {
                id: card,
                title: "Shell".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 1.0,
                kind: card_kind,
                scope: Some(repo_a.clone()),
            }],
            retired: Vec::new(),
            chat_pane_successions: Vec::new(),
        });

    let shown_in = app.pane_move_shown_in(card);
    for elsewhere in [false, true] {
        let expected: Vec<_> = app
            .pane_move_destinations(card)
            .into_iter()
            .filter(|channel| !elsewhere || Some(channel.repository.as_path()) != shown_in)
            .map(|channel| {
                (
                    channel.id,
                    app.pane_move_destination_label(card, channel).into_owned(),
                )
            })
            .collect();
        let actual: Vec<_> = app
            .pane_move_labeled_destinations(card, elsewhere)
            .into_iter()
            .map(|(channel, label)| (channel.id, label.into_owned()))
            .collect();
        assert_eq!(actual, expected, "elsewhere={elsewhere}");
        assert!(!actual.is_empty());
    }
}

#[test]
fn deleting_slash_on_large_workspace_virtualizes_results_without_rebuilding_candidates() {
    super::super::projection_oracle::disable_settling();
    let mut app = settings_focus_fixture();
    let project_id = ProjectId::new();
    let mut project = SidebarProject::new(
        project_id,
        RepositoryId::new(),
        "LargeRepo".into(),
        PathBuf::from("/tmp/palette-large-repo"),
        Vec::new(),
        Vec::new(),
    );
    for index in 0..600 {
        project.worktrees.push(SidebarWorktree::new(
            crate::model::WorktreeId::new(),
            PathBuf::from(format!("/tmp/palette-large-repo/.worktrees/wt-{index:04}")),
            Some(format!("branch-{index:04}")),
            false,
            false,
            None,
            None,
            None,
        ));
    }
    app.sidebar_model.projects.push(project);
    drop(app.project_workspace(false));

    CANDIDATE_BUILDS.with(|builds| builds.set(0));
    drop(app.update(Message::Palette(Action::OpenCommands)));
    assert_eq!(CANDIDATE_BUILDS.with(|builds| builds.get()), 1);
    let slash_count = app.palette.matches.len();
    assert!(
        slash_count < 20,
        "expected few '/' commands, got {slash_count}"
    );

    CANDIDATE_BUILDS.with(|builds| builds.set(0));
    drop(app.update(Message::Palette(Action::Query(String::new()))));
    assert_eq!(CANDIDATE_BUILDS.with(|builds| builds.get()), 0);
    assert!(
        app.palette.matches.len() >= 600,
        "expected >= 600 matches on empty query, got {}",
        app.palette.matches.len()
    );

    let built = ROWS.built(0.0, RESULTS_HEIGHT, app.palette.matches.len());
    assert!(
        built.len() <= 24,
        "virtualized palette should build a bounded window of rows, built {}",
        built.len()
    );
    let mut surface = app.palette_surface().expect("open palette surface");
    let renderer = super::super::tests::headless_renderer();
    use iced::{Size, advanced::widget::Tree};
    let mut tree = Tree::new(surface.as_widget());
    let _layout = surface.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &iced::advanced::layout::Limits::new(Size::ZERO, Size::new(PALETTE_WIDTH, 600.0)),
    );
    let mut buttons = 0usize;
    fn count_row_widgets(tree: &Tree, buttons: &mut usize) {
        if tree.tag == iced::advanced::widget::tree::Tag::of::<EntryIdentity>() {
            *buttons += 1;
        }
        for child in &tree.children {
            count_row_widgets(child, buttons);
        }
    }
    count_row_widgets(&tree, &mut buttons);
    assert_eq!(
        buttons,
        built.len(),
        "only the virtualized viewport window of rows should mount"
    );
}

#[test]
fn palette_offers_rename_and_delete_for_active_channel_only() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let has_label = |app: &Cagents, label: &str| {
        app.palette_entries()
            .into_iter()
            .any(|(entry_label, _, _)| entry_label == label)
    };
    assert!(!has_label(&app, "Rename channel"));
    assert!(!has_label(&app, "Delete channel"));

    let project_id = ProjectId::new();
    let channel_id = crate::model::ChannelId::new();
    app.sidebar_model
        .projects
        .push(sidebar::SidebarProject::new(
            project_id,
            crate::repository::RepositoryId::new(),
            "Acme".into(),
            "/tmp/acme".into(),
            Vec::new(),
            Vec::new(),
        ));
    Arc::make_mut(&mut app.durable)
        .channels
        .push(crate::model::ProjectChannel {
            id: channel_id,
            project_id,
            title: "Release".into(),
            title_source: crate::model::ChannelTitleSource::Manual,
            ordinal: 0,
            shared: false,
            checkout: None,
            cards: Vec::new(),
            focused: None,
        });
    Arc::make_mut(&mut app.durable).active_channel = Some(channel_id);

    let entries = app.palette_entries();
    assert!(
        entries.iter().any(|(label, detail, message)| {
            label == "Rename channel"
                && detail == "Release"
                && matches!(
                    message,
                    Message::Sidebar(SidebarAction::RenameChannel(id)) if *id == channel_id
                )
        }),
        "Rename channel should be offered for the active channel"
    );
    assert!(
        entries.iter().any(|(label, detail, message)| {
            label == "Delete channel"
                && detail == "Release"
                && matches!(
                    message,
                    Message::Sidebar(SidebarAction::DeleteChannel { channel_id: id })
                        if *id == channel_id
                )
        }),
        "Delete channel should be offered for the active channel"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn palette_gates_import_browser_logins_and_relabels_new_browser_when_unavailable() {
    use crate::capability::{BrowserUnavailable, MissingWaylandProtocols};

    let mut app = super::super::tests::context_inspector_test_app(false);
    let entries = app.palette_entries();
    assert!(
        entries.iter().any(|(label, _, message)| {
            label == "New browser" && matches!(message, Message::NewBrowser)
        }),
        "integrated Linux build should offer New browser when available"
    );
    assert!(
        entries.iter().any(|(label, _, message)| {
            label == "Import browser logins"
                && matches!(
                    message,
                    Message::BrowserImport(browser_import_ui::Action::Open)
                )
        }),
        "integrated Linux build should offer Import browser logins when available"
    );

    let missing = MissingWaylandProtocols::from_advertised([]);
    drop(app.browser_factory_unavailable(BrowserUnavailable::MissingProtocols(missing)));
    let entries = app.palette_entries();
    assert!(
        entries.iter().any(|(label, _, message)| {
            label == "Open in system browser" && matches!(message, Message::NewBrowser)
        }),
        "unavailable Linux browser should relabel New browser to Open in system browser"
    );
    assert!(
        !entries
            .iter()
            .any(|(label, _, _)| label == "New browser" || label == "Import browser logins"),
        "unavailable Linux browser must hide New browser and Import browser logins"
    );
}
