use super::*;
use crate::ui_controls::accessibility_probe::headless_renderer;

/// A menu's row is filled, not ringed, while the keyboard is on it: as a
/// chosen row is, while one the pointer is only over is lighter; the pointer
/// over the keyboard's row adds nothing. In every theme the keyboard's row
/// stands off the popover and off the pointer's, and keeps its text at 4.5:1
/// and its accent check legible. A high-contrast theme rings the row as well.
#[test]
fn a_menu_row_fills_where_the_keyboard_is_and_never_rings_it() {
    use crate::settings::AppTheme;
    let cosmic::theme::Button::Custom {
        active, hovered, ..
    } = crate::sidebar::menu_row_style()
    else {
        panic!("a custom style");
    };
    let fill = |style: widget::button::Style| match style.background {
        Some(iced::Background::Color(color)) => color,
        None => iced::Color::TRANSPARENT,
        Some(other) => panic!("a flat fill, not {other:?}"),
    };
    let system = cosmic::Theme::dark();
    let themes = AppTheme::ALL
        .into_iter()
        .map(|app_theme| {
            (
                app_theme.label(),
                crate::theme::resolve_theme(app_theme, &system),
                false,
            )
        })
        .chain([
            ("Dark high-contrast", cosmic::Theme::dark_hc(), true),
            ("Light high-contrast", cosmic::Theme::light_hc(), true),
        ]);
    for (name, theme, high_contrast) in themes {
        let surface = design::floating_fill(&theme);
        let over = |color: iced::Color| design::mix(surface, color, color.a);
        assert_eq!(active(false, &theme).background, None, "{name} at rest");
        let keyboard = active(true, &theme);
        if high_contrast {
            assert!(
                keyboard.outline_width > 0.0,
                "{name}: high-contrast rings the row"
            );
        } else {
            assert_eq!(keyboard.outline_width, 0.0, "{name}: no ring");
        }
        assert_eq!(fill(hovered(true, &theme)), fill(keyboard), "{name}");
        let (keyboard, pointer) = (fill(keyboard), fill(hovered(false, &theme)));
        assert_eq!(keyboard, design::chosen_fill(&theme), "{name}");
        let (keyboard, pointer) = (over(keyboard), over(pointer));
        let lift = |color: iced::Color| design::contrast(color, surface);
        assert!(
            lift(keyboard) >= 1.17,
            "{name}: the keyboard's row at {}",
            lift(keyboard)
        );
        assert!(lift(keyboard) > lift(pointer) * 1.05, "{name}");
        let ink: iced::Color = theme.current_container().on.into();
        let text_contrast = design::contrast(ink, keyboard);
        assert!(
            text_contrast >= 4.5,
            "{name}: text on the keyboard's row at {text_contrast}"
        );
        let check = design::contrast(design::accent_color(&theme), keyboard);
        let plain = design::contrast(design::accent_color(&theme), surface);
        assert!(
            check >= 3.0 || check >= plain * 0.7,
            "{name}: the check on the keyboard's row at {check}, {plain} on a plain one"
        );
    }
}

/// An item with nothing to add to its title is one line, as high as the rows
/// of the menus drawn from list rows; only a description makes it taller.
#[test]
fn a_menu_item_without_a_description_is_as_high_as_a_list_row() {
    use iced::{
        Size,
        advanced::{layout, widget::Tree},
    };
    let renderer = headless_renderer();
    let height = |mut item: Element<'_, u8>| {
        let mut tree = Tree::new(item.as_widget());
        item.as_widget_mut()
            .layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(300.0, 300.0)),
            )
            .size()
            .height
    };
    let icon = || crate::ui_controls::Icon::Folder.handle();
    let row = height(
        crate::ui_controls::list_row(None, "Copy branch")
            .menu()
            .on_press(1)
            .into(),
    );
    assert_eq!(
        height(popover_item(icon(), "Copy branch", "", 1).into()),
        row
    );
    assert_eq!(
        height(popover_choice(icon(), "Any", "", true, 1).into()),
        row
    );
    assert!(height(popover_item(icon(), "Copy path", "~/src/cagents", 1).into()) > row);
}

/// An item that can't be pressed is still a stop for the arrows and Tab, says
/// why, shows that it has the keyboard, and does nothing for Enter.
#[test]
fn an_unavailable_menu_item_takes_the_keyboard_and_says_why() {
    use crate::interaction::{keyboard_list, keyboard_list_row};
    use iced::{
        Event, Rectangle, Size,
        advanced::{Layout, Shell, clipboard, layout, widget::Tree},
        keyboard, mouse,
    };
    let (first, waits, last) = (
        widget::Id::from("menu.first"),
        widget::Id::from("menu.waits"),
        widget::Id::from("menu.last"),
    );
    let icon = || crate::ui_controls::Icon::Folder.handle();
    let mut menu: Element<'_, u8> = keyboard_list(
        widget::column::with_children(vec![
            keyboard_list_row(popover_item(icon(), "First", "", 1).id(first.clone())),
            keyboard_list_row(
                popover_item_unavailable(icon(), "Waits", "Not yet").id(waits.clone()),
            ),
            keyboard_list_row(popover_item(icon(), "Last", "", 3).id(last.clone())),
        ]),
        true,
    );
    let renderer = headless_renderer();
    let mut tree = Tree::new(menu.as_widget());
    let bounds = Rectangle::with_size(Size::new(300.0, 300.0));
    let node = menu.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, bounds.size()),
    );
    let nodes = menu
        .as_widget()
        .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let said = nodes
        .root()
        .iter()
        .chain(nodes.children())
        .map(|node| node.node())
        .find(|node| node.label() == Some("Waits") && node.description().is_some())
        .expect("the waiting item, with its reason");
    assert_eq!(said.description(), Some("Not yet"));
    assert!(said.is_disabled());

    menu.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::focusable::focus::<()>(first.clone()),
    );
    let mut pressed = Vec::new();
    use keyboard::key::Named;
    for (key, on) in [
        (Named::ArrowDown, &waits),
        (Named::Enter, &waits),
        (Named::ArrowDown, &last),
        (Named::Home, &first),
        (Named::End, &last),
        (Named::ArrowUp, &waits),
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
        menu.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut pressed),
            &bounds,
        );
        let mut find = operation::focusable::find_focused();
        menu.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut operation::black_box(&mut find),
        );
        let operation::Outcome::Some(focused) = find.finish() else {
            panic!("{key:?} dropped the keyboard");
        };
        assert_eq!(&focused, on, "{key:?}");
    }
    assert!(pressed.is_empty(), "{pressed:?}");

    let cosmic::theme::Button::Custom { active, .. } = crate::sidebar::sidebar_button_style(false)
    else {
        panic!("a custom style");
    };
    let focused = active(true, &cosmic::Theme::dark());
    assert_eq!(
        focused.background,
        Some(iced::Background::Color(design::focus_fill(
            &cosmic::Theme::dark()
        )))
    );
    assert_eq!(focused.outline_width, 0.0);
}

/// The menus COSMIC draws, a context menu's rows, a popover menu's and a
/// dropdown's, fill the row the pointer or keyboard is on as the
/// application's own menus do.
#[test]
fn cosmic_menus_fill_their_current_row_as_the_applications_do() {
    use cosmic::widget::button::Catalog;
    use cosmic::widget::dropdown::menu::StyleSheet;
    for (name, theme) in design::every_theme() {
        let component = &theme.cosmic().background(theme.transparent).component;
        let tinted = |share: f32| {
            let base: iced::Color = component.base.into();
            iced::Color {
                a: base.a,
                ..design::mix(base, component.on.into(), share)
            }
        };
        let (chosen, held) = (
            tinted(design::chosen_tint(&theme)),
            tinted(design::pressed_tint(&theme)),
        );
        let close = |background: Option<iced::Background>, expected: iced::Color| match background {
            Some(iced::Background::Color(color)) => {
                let near = |a: f32, b: f32| (a - b).abs() < 1e-4;
                near(color.r, expected.r)
                    && near(color.g, expected.g)
                    && near(color.b, expected.b)
                    && near(color.a, expected.a)
            }
            _ => false,
        };
        let row = theme.hovered(false, false, &cosmic::theme::Button::MenuItem);
        assert!(close(row.background, chosen), "{name}: a menu row");
        assert_eq!(
            row.outline_width > 0.0,
            theme.cosmic().is_high_contrast,
            "{name}: ringed"
        );
        let pressed = theme.pressed(false, false, &cosmic::theme::Button::MenuItem);
        assert!(close(pressed.background, held), "{name}: pressed");
        let dropdown = theme.appearance(&());
        assert!(
            close(Some(dropdown.hovered_background), chosen),
            "{name}: a dropdown's highlighted row"
        );
        assert!(
            close(Some(dropdown.selected_background), chosen),
            "{name}: a dropdown's chosen row"
        );
    }
}

/// Tab in a popover drawn as a surface of its own walks its controls
/// alone, round from the last to the first and back, and takes the
/// keyboard off the control outside it that had it.
#[test]
fn focus_within_walks_the_scope_alone() {
    use cosmic::iced::advanced::widget::{Tree, operation::Outcome};
    use cosmic::iced::advanced::{Layout, layout, widget::Operation};
    use cosmic::iced::futures::{FutureExt, StreamExt};
    use std::sync::{Arc, Mutex};

    let renderer = headless_renderer();
    let scope = widget::Id::new("popover");
    let [outside, first, second] = ["outside", "first", "second"].map(widget::Id::new);
    let button = |id: &widget::Id| -> Element<'static, ()> {
        widget::button::custom(design::caption("Action"))
            .id(id.clone())
            .on_press(())
            .into()
    };
    let mut element: Element<'static, ()> = widget::row::with_children(vec![
        button(&outside),
        widget::container(widget::row::with_children(vec![
            button(&first),
            button(&second),
        ]))
        .id(scope.clone())
        .into(),
    ])
    .into();
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 100.0)),
    );
    let mut run = |mut operation: Box<dyn Operation>| loop {
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            operation.as_mut(),
        );
        match operation.finish() {
            Outcome::Chain(next) => operation = next,
            _ => break,
        }
    };
    let step = |run: &mut dyn FnMut(Box<dyn Operation>), task: iced::Task<()>| {
        let mut stream = cosmic::iced::runtime::task::into_stream(task).expect("an operation");
        while let Some(Some(action)) = stream.next().now_or_never() {
            if let cosmic::iced::runtime::Action::Widget(operation) = action {
                run(operation);
            }
        }
    };
    let focused = |run: &mut dyn FnMut(Box<dyn Operation>)| {
        let found: Arc<Mutex<Vec<widget::Id>>> = Arc::default();
        struct Find(Arc<Mutex<Vec<widget::Id>>>);
        impl Operation for Find {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                _bounds: iced::Rectangle,
                state: &mut dyn cosmic::iced::advanced::widget::operation::Focusable,
            ) {
                if state.is_focused() {
                    self.0.lock().unwrap().extend(id.cloned());
                }
            }
        }
        run(Box::new(Find(Arc::clone(&found))));
        Arc::try_unwrap(found).unwrap().into_inner().unwrap()
    };

    step(&mut run, iced::widget::operation::focus(outside.clone()));
    assert_eq!(focused(&mut run), [outside.clone()]);
    step(&mut run, focus_within(scope.clone(), FocusStep::First));
    assert_eq!(
        focused(&mut run),
        [first.clone()],
        "off the control outside"
    );
    step(&mut run, focus_within(scope.clone(), FocusStep::Next));
    assert_eq!(focused(&mut run), [second.clone()]);
    step(&mut run, focus_within(scope.clone(), FocusStep::Next));
    assert_eq!(focused(&mut run), [first.clone()], "round to the first");
    step(&mut run, focus_within(scope.clone(), FocusStep::Previous));
    assert_eq!(
        focused(&mut run),
        [second.clone()],
        "back round to the last"
    );
    step(
        &mut run,
        focus_within(widget::Id::new("nowhere"), FocusStep::Next),
    );
    assert_eq!(focused(&mut run), [second], "no stops leave the focus");
}

/// A surface that opens over the window returns the keyboard to the control
/// that had it. Text a click left the keyboard on is none: nothing typed there
/// goes anywhere, so the surface answers as if nothing had the keyboard.
#[test]
fn text_with_the_keyboard_is_no_place_to_return_it_to() {
    use cosmic::iced::advanced::widget::{Tree, operation, operation::Outcome};
    use cosmic::iced::advanced::{Layout, layout, widget::Operation};
    use cosmic::iced::futures::{FutureExt, StreamExt};
    use cosmic::iced::runtime::{Action, task::into_stream};

    /// The ID of the one text in the row.
    #[derive(Default)]
    struct Words(Option<widget::Id>);
    impl Operation for Words {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if !state.is_control() {
                self.0 = id.cloned();
            }
        }
    }

    let renderer = headless_renderer();
    let [answer, field] = ["answer", "field"].map(widget::Id::new);
    let button = |id: &widget::Id| -> Element<'static, ()> {
        widget::button::custom(design::caption("Action"))
            .id(id.clone())
            .on_press(())
            .into()
    };
    let mut element: Element<'static, ()> = widget::row::with_children(vec![
        widget::selectable_text("Which shape?").into(),
        button(&answer),
        button(&field),
    ])
    .into();
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 100.0)),
    );
    let mut words = Words::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut words);
    let words = words.0.expect("the text is told of, by its ID");
    // Runs what `task` does to the row, and answers what it gives back.
    let mut run = |task: iced::Task<Option<widget::Id>>| {
        let mut given = None;
        let mut steps = into_stream(task).expect("an operation");
        while let Some(Some(step)) = steps.next().now_or_never() {
            match step {
                Action::Widget(mut walk) => loop {
                    element.as_widget_mut().operate(
                        &mut tree,
                        Layout::new(&node),
                        &renderer,
                        walk.as_mut(),
                    );
                    match walk.finish() {
                        Outcome::Chain(next) => walk = next,
                        _ => break,
                    }
                },
                Action::Output(output) => given = output,
                _ => {}
            }
        }
        given
    };

    for (held, control) in [(words, None), (answer.clone(), Some(answer))] {
        run(iced::widget::operation::focus(held));
        assert_eq!(run(focused_control()), control);
        run(focus_from(field.clone()));
        assert_eq!(take_left(), control);
        assert_eq!(run(focused_control()), Some(field.clone()));
    }
}

/// A line that has just listed more beneath it is brought near the top of
/// its list, with some of what precedes it still in view, and no further
/// than the list scrolls.
#[test]
fn a_line_is_revealed_with_some_of_its_list_above_it() {
    use cosmic::iced::advanced::widget::{
        Operation, Tree,
        operation::{self, Outcome},
    };
    use cosmic::iced::advanced::{Layout, layout};
    use cosmic::iced::futures::{FutureExt, StreamExt};
    use cosmic::iced::{Rectangle, Size, Vector};

    struct Offset(f32);
    impl Operation for Offset {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            _id: Option<&widget::Id>,
            _bounds: Rectangle,
            _content: Rectangle,
            translation: Vector,
            _state: &mut dyn operation::Scrollable,
        ) {
            self.0 = translation.y;
        }
    }

    let renderer = headless_renderer();
    let list = widget::Id::new("list");
    let line = |line: usize| widget::Id::new(format!("line {line}"));
    // 20 lines of 30 px in 200 px, so the list scrolls 400 px.
    let lines: Vec<Element<'static, ()>> = (0..20)
        .map(|index| {
            widget::button::custom(widget::Space::new())
                .id(line(index))
                .padding(0)
                .width(iced::Length::Fill)
                .height(30.0)
                .on_press(())
                .into()
        })
        .collect();
    let mut element: Element<'static, ()> =
        widget::scrollable(widget::column::with_children(lines))
            .id(list.clone())
            .height(200.0)
            .into();
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(300.0, 200.0)),
    );
    let mut revealed = |index: usize| {
        let task = reveal_near_top::<()>(line(index), list.clone(), 120.0);
        let mut actions = cosmic::iced::runtime::task::into_stream(task).expect("an operation");
        while let Some(Some(action)) = actions.next().now_or_never() {
            let cosmic::iced::runtime::Action::Widget(mut operation) = action else {
                continue;
            };
            loop {
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    operation.as_mut(),
                );
                match operation.finish() {
                    Outcome::Chain(next) => operation = next,
                    _ => break,
                }
            }
        }
        let mut offset = Offset(0.0);
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut offset);
        offset.0
    };
    assert_eq!(revealed(10), 300.0 - 120.0);
    assert_eq!(revealed(2), 0.0, "nothing is above the first line");
    assert_eq!(revealed(19), 400.0, "the list ends there");
}

/// A Work card's actions menu is a popover inside the card's
/// `button::custom`; it must open beneath its anchor, not displaced by
/// the card's origin.
#[test]
fn popovers_inside_an_offset_button_open_beneath_their_anchor() {
    use cosmic::iced::advanced::{Layout, layout, widget::Tree};
    use cosmic::iced::{Padding, Point, Rectangle, Size, Vector};

    let renderer = headless_renderer();
    let screen = Size::new(600.0, 400.0);
    let anchor = Size::new(24.0, 24.0);
    let mut element: Element<'_, ()> = widget::container(
        widget::button::custom(
            widget::row::with_children(vec![
                iced::widget::Space::new().width(100).height(24).into(),
                popover(
                    iced::widget::Space::new()
                        .width(anchor.width)
                        .height(anchor.height),
                    Some(iced::widget::Space::new().width(120).height(60).into()),
                    widget::popover::Position::Bottom,
                    Close::new((), widget::Id::new("opener"), |_| ()),
                ),
            ])
            .spacing(8),
        )
        .padding(10)
        .on_press(()),
    )
    .padding(Padding {
        left: 140.0,
        top: 90.0,
        ..Padding::ZERO
    })
    .into();
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, screen),
    );
    let anchor = Rectangle::new(Point::new(140.0 + 10.0 + 100.0 + 8.0, 90.0 + 10.0), anchor);
    let viewport = Rectangle::with_size(screen);
    for camera in [Vector::ZERO, Vector::new(-60.0, 35.0)] {
        let mut overlay = element
            .as_widget_mut()
            .overlay(&mut tree, Layout::new(&node), &renderer, &viewport, camera)
            .expect("an open popover raises its surface");
        // An overlay group spans the screen; the surface is its child.
        let surface = overlay
            .as_overlay_mut()
            .layout(&renderer, screen)
            .children()[0]
            .bounds();
        let anchor = anchor + camera;
        assert!(
            (surface.center_x() - anchor.center_x()).abs() <= 1.0
                && (surface.y - (anchor.y + anchor.height)).abs() <= 1.0,
            "popover {surface:?} is not beneath its anchor {anchor:?}"
        );
    }
}

#[test]
fn queued_overlay_clicks_use_the_position_before_later_motion() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, mouse};

    #[derive(Clone, Debug, PartialEq)]
    enum Action {
        Press,
        Close,
    }

    let mut renderer = headless_renderer();
    let inside = Point::new(60.0, 60.0);
    let outside = Point::new(180.0, 160.0);
    for (start, finish, expected_press) in [(inside, outside, false), (outside, inside, true)] {
        let base = iced::widget::mouse_area(iced::widget::Space::new().width(200).height(200))
            .on_press(Action::Press);
        let element = popover(
            base,
            Some(iced::widget::Space::new().width(100).height(60).into()),
            widget::popover::Position::Point(Point::new(40.0, 40.0)),
            Close::new(Action::Close, widget::Id::new("opener"), |_| Action::Close),
        );
        let mut ui = UserInterface::build(
            element,
            Size::new(200.0, 200.0),
            Cache::new(),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: start }),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::CursorMoved { position: finish }),
            ],
            mouse::Cursor::Available(finish),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert_eq!(
            messages.contains(&Action::Press),
            expected_press,
            "{start:?} to {finish:?}"
        );
    }
}

#[test]
fn popover_inert_surface_blocks_underlying_hover_and_clicks() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, mouse};

    #[derive(Clone, Debug, PartialEq)]
    enum Action {
        Hover,
        Press,
        Close,
    }

    let mut renderer = headless_renderer();
    // The popup covers x=40..148, y=40..108. Probe its padding,
    // disabled control and empty area, then the exposed background.
    for (point, covered) in [
        (Point::new(42.0, 42.0), true),
        (Point::new(60.0, 55.0), true),
        (Point::new(60.0, 95.0), true),
        (Point::new(180.0, 160.0), false),
    ] {
        let base = iced::widget::mouse_area(iced::widget::Space::new().width(200).height(200))
            .on_enter(Action::Hover)
            .on_press(Action::Press);
        let content = widget::column::with_children(vec![
            widget::button::text("Disabled")
                .width(100)
                .height(30)
                .into(),
            iced::widget::Space::new().width(100).height(30).into(),
        ]);
        let element = popover(
            base,
            Some(content.into()),
            widget::popover::Position::Point(Point::new(40.0, 40.0)),
            Close::new(Action::Close, widget::Id::new("opener"), |_| Action::Close),
        );
        let mut ui = UserInterface::build(
            element,
            Size::new(200.0, 200.0),
            Cache::new(),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: point }),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(point),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert_eq!(messages.contains(&Action::Hover), !covered, "{point:?}");
        assert_eq!(messages.contains(&Action::Press), !covered, "{point:?}");
        assert!(!messages.contains(&Action::Close));
    }
}

#[test]
fn popover_dismisses_when_clicking_outside_its_anchor_and_surface() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, mouse};

    let mut renderer = headless_renderer();
    let element = popover(
        iced::widget::Space::new().width(20).height(20),
        Some(iced::widget::Space::new().width(100).height(60).into()),
        widget::popover::Position::Bottom,
        Close::new((), widget::Id::new("opener"), |_| ()),
    );
    let mut ui = UserInterface::build(
        element,
        Size::new(200.0, 200.0),
        Cache::new(),
        &mut renderer,
    );
    let mut messages = Vec::new();
    let _ = ui.update(
        &[Event::Mouse(mouse::Event::ButtonPressed(
            mouse::Button::Left,
        ))],
        mouse::Cursor::Available(Point::new(180.0, 160.0)),
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    assert_eq!(messages, vec![()]);
}

/// A surface popover's frame ends on a whole pixel of its surface at any
/// interface scale, and a hair over one is that pixel.
#[test]
fn a_surface_popover_frame_is_whole_surface_pixels() {
    let size = whole_pixels(iced::Size::new(300.0, 123.4), 1.25);
    assert_eq!((size.width * 1.25, size.height * 1.25), (375.0, 155.0));
    let size = whole_pixels(iced::Size::new(100.0004, 20.0), 1.0);
    assert_eq!((size.width, size.height), (100.0, 20.0));
}

/// A field in a popover drawn as its own surface takes dropped text as one in
/// the window does.
#[test]
fn a_field_in_a_popover_surface_takes_drops() {
    use cosmic::iced::advanced::{
        Layout, clipboard::DndDestinationRectangles, layout::Limits, widget::Tree,
    };

    let field = crate::ui_controls::editable::TextInput::new("Name", "")
        .width(200)
        .on_input(|_| ());
    let close = Close::new((), widget::Id::new("opener"), |_| ());
    let mut surface: Element<'_, ()> = framed_surface(field, close, 1.25, 8.0.into());
    let mut tree = Tree::new(surface.as_widget());
    let renderer = headless_renderer();
    let limits = Limits::new(iced::Size::ZERO, iced::Size::new(300.0, 200.0));
    let node = surface
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let mut destinations = DndDestinationRectangles::new();
    surface
        .as_widget()
        .drag_destinations(&tree, Layout::new(&node), &renderer, &mut destinations);
    assert_eq!(destinations.into_rectangles().len(), 1);
}

/// A popover drawn as its own surface is told where its anchor is when
/// it opens and again only once the anchor moves, and closes on a press
/// in the window beyond the anchor, which goes on to do what it would,
/// but not on one on the anchor, whose toggle that press is.
#[test]
fn a_surface_popover_reports_its_anchor_and_closes_on_a_press_beyond_it() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Rectangle, Size, mouse};

    #[derive(Clone, Debug, PartialEq)]
    enum Popover {
        Placed(Rectangle),
        Toggled,
        Beside,
        Closed,
    }

    let view = |inset: f32, open: bool| -> Element<'static, Popover> {
        widget::row::with_children(vec![
            iced::widget::Space::new().width(inset).height(20).into(),
            surface_popover(
                widget::button::custom(iced::widget::Space::new().width(20).height(20))
                    .padding(0)
                    .on_press(Popover::Toggled),
                open.then(|| Box::new(Popover::Placed) as Box<dyn Fn(Rectangle) -> Popover>),
                Close::new(Popover::Closed, widget::Id::new("opener"), |_| {
                    Popover::Closed
                }),
            ),
            iced::widget::mouse_area(iced::widget::Space::new().width(100).height(20))
                .on_press(Popover::Beside)
                .into(),
        ])
        .into()
    };
    let mut renderer = headless_renderer();
    let mut cache = Cache::new();
    let mut step = |inset: f32, open: bool, events: &[Event], at: Point| {
        let mut ui = UserInterface::build(
            view(inset, open),
            Size::new(200.0, 200.0),
            std::mem::take(&mut cache),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let _ = ui.update(
            events,
            mouse::Cursor::Available(at),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        cache = ui.into_cache();
        messages
    };
    let moved = Event::Mouse(mouse::Event::CursorMoved {
        position: Point::new(150.0, 150.0),
    });
    let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    let release = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
    let anchor = |x| Rectangle::new(Point::new(x, 0.0), Size::new(20.0, 20.0));

    assert!(step(10.0, false, &[moved.clone()], Point::ORIGIN).is_empty());
    assert_eq!(
        step(10.0, true, &[moved.clone()], Point::ORIGIN),
        [Popover::Placed(anchor(10.0))]
    );
    assert!(step(10.0, true, &[moved.clone()], Point::ORIGIN).is_empty());
    assert_eq!(
        step(30.0, true, &[moved.clone()], Point::ORIGIN),
        [Popover::Placed(anchor(30.0))],
        "the anchor moved"
    );
    assert_eq!(
        step(
            30.0,
            true,
            &[press.clone(), release.clone()],
            Point::new(40.0, 10.0)
        ),
        [Popover::Toggled],
        "a press on the anchor is the toggle's"
    );
    assert_eq!(
        step(30.0, true, &[press.clone()], Point::new(100.0, 10.0)),
        [Popover::Closed, Popover::Beside],
        "a press beyond the anchor closes it and does what it would"
    );
    assert!(step(30.0, false, &[press], Point::new(100.0, 10.0)) == [Popover::Beside]);
    assert_eq!(
        step(30.0, true, &[moved], Point::ORIGIN),
        [Popover::Placed(anchor(30.0))],
        "opened again, it is told afresh"
    );
}

/// A menu opened at a point on a surface, as the terminal opens its own,
/// closes as the native menu does, wherever on that surface the reader
/// presses: COSMIC's test spares the whole anchor, so a click on the
/// terminal beside the menu left it open.
#[test]
fn a_menu_opened_on_a_surface_closes_on_a_press_anywhere_outside_it() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, mouse, window};

    #[derive(Clone, Debug, PartialEq)]
    enum Menu {
        /// The surface beneath took a press, as a terminal opens its
        /// menu on a right click or starts a selection on a left one.
        Surface,
        Chosen,
        Closed,
        Dismissed,
    }

    let wheel = Event::Mouse(mouse::Event::WheelScrolled {
        delta: mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 },
    });
    let press = |button| Event::Mouse(mouse::Event::ButtonPressed(button));
    let left = press(mouse::Button::Left);
    let right = press(mouse::Button::Right);
    // The surface fills 300 by 200 of a 400 by 300 window; the menu
    // opens at (40, 40) on it and is at least 240 wide.
    let menu_row = Point::new(60.0, 50.0);
    let on_surface = Point::new(200.0, 180.0);
    let beside = Point::new(360.0, 260.0);
    let unfocused = Event::Window(window::Event::Unfocused);
    let still = Event::Mouse(mouse::Event::WheelScrolled {
        delta: mouse::ScrollDelta::Pixels { x: 0.0, y: 0.0 },
    });
    let cases: [(&str, Point, &Event, bool, &[Menu]); 9] = [
        // A press on the surface only closes the menu.
        (
            "a click on the surface",
            on_surface,
            &left,
            true,
            &[Menu::Closed],
        ),
        (
            "a second right click",
            on_surface,
            &right,
            true,
            &[Menu::Closed],
        ),
        (
            "a click beside the surface",
            beside,
            &left,
            true,
            &[Menu::Closed],
        ),
        (
            "the wheel over the surface",
            on_surface,
            &wheel,
            true,
            &[Menu::Closed],
        ),
        ("the wheel beside the surface", beside, &wheel, true, &[]),
        (
            "the window losing focus",
            on_surface,
            &unfocused,
            true,
            &[Menu::Closed],
        ),
        ("a closed menu", on_surface, &left, false, &[Menu::Surface]),
        ("the wheel over the menu", menu_row, &wheel, true, &[]),
        (
            "a touchpad lifting over the surface",
            on_surface,
            &still,
            true,
            &[],
        ),
    ];
    let mut renderer = headless_renderer();
    for (case, point, event, open, expected) in cases {
        let surface = iced::widget::mouse_area(iced::widget::Space::new().width(300).height(200))
            .on_press(Menu::Surface)
            .on_right_press(Menu::Surface);
        let element = widget::container(popover_menu(
            surface,
            open.then(|| {
                vec![
                    menu_item("Copy", None, Some(Menu::Chosen)),
                    menu_item("Paste", None, Some(Menu::Chosen)),
                ]
            }),
            widget::popover::Position::Point(Point::new(40.0, 40.0)),
            Close::new(Menu::Closed, widget::Id::new("opener"), |_| Menu::Dismissed),
        ))
        .width(400)
        .height(300);
        let mut ui = UserInterface::build(
            element,
            Size::new(400.0, 300.0),
            Cache::new(),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: point }),
                event.clone(),
            ],
            mouse::Cursor::Available(point),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert_eq!(messages, expected, "{case}");
    }
}

/// Choosing a row runs it and leaves closing to its handler, as every
/// terminal action does; the press never reaches the surface beneath.
#[test]
fn a_menu_row_takes_its_press_without_closing_the_menu_twice() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, mouse};

    #[derive(Clone, Debug, PartialEq)]
    enum Menu {
        Surface,
        Chosen,
        Closed,
    }

    let mut renderer = headless_renderer();
    let row = Point::new(60.0, 50.0);
    let surface = iced::widget::mouse_area(iced::widget::Space::new().width(300).height(200))
        .on_press(Menu::Surface);
    let element = popover_menu(
        surface,
        Some(vec![menu_item("Copy", None, Some(Menu::Chosen))]),
        widget::popover::Position::Point(Point::new(40.0, 40.0)),
        Close::new(Menu::Closed, widget::Id::new("opener"), |_| Menu::Closed),
    );
    let mut ui = UserInterface::build(
        element,
        Size::new(300.0, 200.0),
        Cache::new(),
        &mut renderer,
    );
    let mut messages = Vec::new();
    let _ = ui.update(
        &[
            Event::Mouse(mouse::Event::CursorMoved { position: row }),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ],
        mouse::Cursor::Available(row),
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    assert_eq!(messages, [Menu::Chosen]);
}

/// A popover its anchor only places closes on a press anywhere outside
/// it, the anchor included, but for its toggles, whose press and release
/// close it once; the press still does what it does on the anchor.
#[test]
fn a_popover_placed_by_its_anchor_closes_on_a_press_beside_its_toggle() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, mouse};

    #[derive(Clone, Debug, PartialEq)]
    enum Picker {
        Footer,
        Toggled,
        Resolved,
        Chosen,
        Closed,
    }

    let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    let release = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
    // The footer is 400 by 40 at the foot of a 400 by 300 window, with
    // two 80 wide toggles at its start, the second under a tooltip as
    // the composer's are; the picker opens above its middle.
    let on_toggle = Point::new(40.0, 280.0);
    let on_resolve = Point::new(120.0, 280.0);
    let on_footer = Point::new(300.0, 280.0);
    let above = Point::new(300.0, 40.0);
    let in_picker = Point::new(200.0, 245.0);
    let cases: [(&str, Point, &[Picker]); 5] = [
        (
            "empty footer space",
            on_footer,
            &[Picker::Closed, Picker::Footer],
        ),
        ("the toggle", on_toggle, &[Picker::Toggled]),
        ("a toggle under a tooltip", on_resolve, &[Picker::Resolved]),
        ("above the footer", above, &[Picker::Closed]),
        ("a row in the picker", in_picker, &[Picker::Chosen]),
    ];
    let mut renderer = headless_renderer();
    for (case, point, expected) in cases {
        let toggle = widget::Id::new("toggle");
        let resolve = widget::Id::new("resolve");
        let footer = widget::row::with_children(vec![
            widget::button::custom(iced::widget::Space::new().width(80).height(40))
                .id(toggle.clone())
                .on_press(Picker::Toggled)
                .into(),
            crate::interaction::tooltip_above(
                widget::button::custom(iced::widget::Space::new().width(80).height(40))
                    .id(resolve.clone())
                    .on_press(Picker::Resolved),
                "Resolve",
            ),
            iced::widget::mouse_area(iced::widget::Space::new().width(240).height(40))
                .on_press(Picker::Footer)
                .into(),
        ]);
        let element = widget::column::with_children(vec![
            iced::widget::Space::new().width(400).height(260).into(),
            scrolling_popover(
                footer,
                Some(
                    widget::button::custom(iced::widget::Space::new().width(200).height(30))
                        .on_press(Picker::Chosen)
                        .into(),
                ),
                widget::popover::Position::Top,
                Close::new(Picker::Closed, widget::Id::new("opener"), |_| {
                    Picker::Closed
                })
                .placed_by_anchor([toggle, resolve]),
            ),
        ]);
        let mut ui = UserInterface::build(
            element,
            Size::new(400.0, 300.0),
            Cache::new(),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: point }),
                press.clone(),
                release.clone(),
            ],
            mouse::Cursor::Available(point),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert_eq!(messages, expected, "{case}");
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Closed {
    Outside,
    Dismissed(widget::Id),
    Typed,
}

fn escape() -> cosmic::iced::Event {
    use cosmic::iced::keyboard;
    let key = keyboard::Key::Named(keyboard::key::Named::Escape);
    cosmic::iced::Event::Keyboard(keyboard::Event::KeyPressed {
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
}

/// The messages `events` raise in an open popover whose surface holds
/// a search field, focused when `focused`, over a base that takes keys.
fn closes(events: &[cosmic::iced::Event], focused: bool) -> Vec<Closed> {
    closes_with(events, focused, true)
}

fn closes_with(events: &[cosmic::iced::Event], focused: bool, from_anywhere: bool) -> Vec<Closed> {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Point, Size, mouse};

    let mut renderer = headless_renderer();
    let field = widget::Id::new("popover.search");
    // The opener, which, like a terminal beneath, reads every key.
    let base =
        crate::interaction::unclaimed_key(iced::widget::Space::new().width(20).height(20), |_| {
            Some(Closed::Typed)
        });
    let close = Close::new(
        Closed::Outside,
        widget::Id::new("opener"),
        Closed::Dismissed,
    );
    let element = popover(
        base,
        Some(
            widget::text_input("Search", "")
                .id(field.clone())
                .on_input(|_| Closed::Typed)
                .width(100)
                .into(),
        ),
        widget::popover::Position::Point(Point::new(40.0, 40.0)),
        if from_anywhere {
            close
        } else {
            close.only_from_inside()
        },
    );
    let mut ui = UserInterface::build(
        element,
        Size::new(200.0, 200.0),
        Cache::new(),
        &mut renderer,
    );
    if focused {
        let mut focus = cosmic::iced::advanced::widget::operation::focusable::focus(field);
        ui.operate(&renderer, &mut focus);
    }
    let mut messages = Vec::new();
    let _ = ui.update(
        events,
        mouse::Cursor::Available(Point::new(180.0, 160.0)),
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    messages
}

/// Escape dismisses the popover, naming the opener to return to, from
/// wherever the keyboard is: before a focused field in it can take the
/// key to blur itself, and before the window beneath can read it.
#[test]
fn escape_dismisses_back_to_the_opener_before_the_field_or_window_takes_it() {
    let dismissed = vec![Closed::Dismissed(widget::Id::new("opener"))];
    assert_eq!(closes(&[escape()], false), dismissed, "nothing focused");
    assert_eq!(closes(&[escape()], true), dismissed, "its field focused");
}

/// A popover that opened by itself answers Escape only from inside it,
/// leaving the key to the window the reader is still in.
#[test]
fn a_popover_open_by_itself_leaves_escape_outside_it_to_the_window() {
    assert_eq!(
        closes_with(&[escape()], false, false),
        vec![Closed::Typed],
        "the window beneath reads it"
    );
    assert_eq!(
        closes_with(&[escape()], true, false),
        vec![Closed::Dismissed(widget::Id::new("opener"))],
        "from inside, it dismisses"
    );
}

/// What the reader types while a menu is open over a terminal never reaches
/// it, nor do the key's repeats and its release, even once the menu has closed.
/// A chord goes on, and so does the release of a key held down since before it
/// opened. Escape closes the menu, and goes no further either.
#[test]
fn typing_over_a_menu_stops_at_it() {
    use cosmic::iced::advanced::{clipboard, input_method};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{
        Event, Point, Size,
        event::Status,
        keyboard::{self, Key, Modifiers, key},
        mouse,
    };

    let press = |key: Key, code: key::Code, text: Option<&str>, modifiers, repeat| {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: key::Physical::Code(code),
            location: keyboard::Location::Standard,
            modifiers,
            text: text.map(Into::into),
            repeat,
        })
    };
    let release = |text: &str, code: key::Code| {
        Event::Keyboard(keyboard::Event::KeyReleased {
            key: Key::Character(text.into()),
            modified_key: Key::Character(text.into()),
            physical_key: key::Physical::Code(code),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::empty(),
        })
    };
    let letter = |text: &str, code, repeat| {
        press(
            Key::Character(text.into()),
            code,
            Some(text),
            Modifiers::empty(),
            repeat,
        )
    };
    let mut renderer = headless_renderer();
    let mut cache = Some(Cache::new());
    let mut drive = |open: bool, events: &[Event]| {
        let element: Element<'_, Closed> = crate::interaction::notes_input(popover_menu(
            iced::widget::Space::new().width(200).height(200),
            open.then(|| vec![menu_item("Copy", None, Some(Closed::Typed))]),
            widget::popover::Position::Point(Point::new(40.0, 40.0)),
            Close::new(
                Closed::Outside,
                widget::Id::new("opener"),
                Closed::Dismissed,
            ),
        ));
        let mut ui = UserInterface::build(
            element,
            Size::new(400.0, 400.0),
            cache.take().expect("the last pass kept its cache"),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let (_, statuses) = ui.update(
            events,
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        cache = Some(ui.into_cache());
        (statuses, messages)
    };
    let mut statuses = |open: bool, events: &[Event]| {
        let (statuses, messages) = drive(open, events);
        assert_eq!(messages, Vec::new(), "typing neither picks nor closes");
        statuses
    };

    assert_eq!(
        statuses(true, &[letter("h", key::Code::KeyH, true)]),
        [Status::Captured],
        "a repeat of a key held since before"
    );
    assert_eq!(
        statuses(true, &[release("h", key::Code::KeyH)]),
        [Status::Ignored],
        "whose release its press's owner still needs"
    );
    for (name, event) in [
        ("a letter", letter("a", key::Code::KeyA, false)),
        ("Space", letter(" ", key::Code::Space, false)),
        (
            "Enter",
            press(
                Key::Named(key::Named::Enter),
                key::Code::Enter,
                Some("\r"),
                Modifiers::empty(),
                false,
            ),
        ),
        (
            "Backspace",
            press(
                Key::Named(key::Named::Backspace),
                key::Code::Backspace,
                None,
                Modifiers::empty(),
                false,
            ),
        ),
        (
            "composed text",
            Event::InputMethod(input_method::Event::Commit("å".into())),
        ),
    ] {
        assert_eq!(statuses(true, &[event]), [Status::Captured], "{name}");
    }
    assert_eq!(
        statuses(true, &[release("a", key::Code::KeyA)]),
        [Status::Captured]
    );
    assert_eq!(
        statuses(false, &[letter(" ", key::Code::Space, true)]),
        [Status::Captured],
        "held on once the menu has closed"
    );
    assert_eq!(
        statuses(false, &[release(" ", key::Code::Space)]),
        [Status::Captured],
        "let go of once the menu has closed"
    );
    assert_eq!(
        statuses(
            true,
            &[press(
                Key::Character("k".into()),
                key::Code::KeyK,
                None,
                Modifiers::CTRL,
                false,
            )]
        ),
        [Status::Ignored],
        "a chord goes on"
    );
    assert_eq!(
        statuses(false, &[letter("a", key::Code::KeyA, false)]),
        [Status::Ignored],
        "closed, it takes nothing"
    );

    let escape = |repeat| {
        press(
            Key::Named(key::Named::Escape),
            key::Code::Escape,
            None,
            Modifiers::empty(),
            repeat,
        )
    };
    let (status, messages) = drive(true, &[escape(false)]);
    assert_eq!(status, [Status::Captured]);
    assert_eq!(messages, [Closed::Dismissed(widget::Id::new("opener"))]);
    for (event, expected) in [
        (escape(true), Status::Captured),
        (escape(false), Status::Ignored),
    ] {
        assert_eq!(drive(false, &[event]), (vec![expected], Vec::new()));
    }
}

/// A press outside closes the popover without naming anywhere to
/// return to: focus stays where the press put it.
#[test]
fn a_press_outside_closes_without_returning_focus() {
    use cosmic::iced::{Event, mouse};
    assert_eq!(
        closes(
            &[Event::Mouse(mouse::Event::ButtonPressed(
                mouse::Button::Left
            ))],
            false
        ),
        vec![Closed::Outside]
    );
}

/// The task a dismissal's handler returns focuses the opener.
#[test]
fn return_focus_focuses_the_opener() {
    let opener = widget::Id::new("opener");
    assert!(focuses(return_focus::<()>(opener.clone()), &opener));
    assert!(!focuses(iced::Task::<()>::none(), &opener));
}

/// An opener that went with its popover leaves the keyboard to the fallback.
#[test]
fn return_focus_or_falls_back_where_the_opener_has_gone() {
    let [opener, fallback] = ["opener", "fallback"].map(widget::Id::new);
    let returned = || return_focus_or::<()>(opener.clone(), fallback.clone());
    assert!(focuses(returned(), &opener));
    assert!(focuses(returned(), &fallback));
}

/// A Close control pressed from the keyboard hands focus back to the
/// opener, and so does Escape. Clicked with the pointer, it leaves focus
/// where the click put it, so the opener doesn't wear the focus ring for
/// a reader using the mouse. A popover's own first control takes focus as it
/// opens by the same rule.
#[test]
fn only_a_keyboard_dismissal_returns_focus_to_the_opener() {
    use cosmic::iced::{Event, keyboard, mouse};

    let opener = widget::Id::new("opener");
    let dismissed = vec![Closed::Dismissed(opener.clone())];
    let enter = {
        let key = keyboard::Key::Named(keyboard::key::Named::Enter);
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
    let click = [
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
    ];

    assert_eq!(close_control(&click, false), dismissed, "clicked");
    assert!(
        !focuses(return_focus::<()>(opener.clone()), &opener),
        "a click leaves focus where it put it"
    );
    let enters = || {
        let task = enter_popover::<()>(widget::Id::new("popover"));
        cosmic::iced::runtime::task::into_stream(task).is_some()
    };
    assert!(!enters(), "nor does a popover the click opened take it");
    assert_eq!(close_control(&[enter], true), dismissed, "Enter");
    assert!(enters());
    assert!(focuses(return_focus::<()>(opener.clone()), &opener));
    assert_eq!(close_control(&click, false), dismissed, "clicked again");
    assert_eq!(close_control(&[escape()], false), dismissed, "Escape");
    assert!(focuses(return_focus::<()>(opener.clone()), &opener));
}

/// A key that takes away the popover control it was pressed on leaves the
/// keyboard in the popover while it is open, and otherwise returns it to the
/// opener, or to the fallback where the opener can't take it. A key pressed
/// in the window, beside an open popover, is none of the popover's.
#[test]
fn a_key_that_takes_its_control_away_keeps_the_keyboard_in_reach() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::advanced::widget::operation::{self, Outcome};
    use cosmic::iced::futures::{FutureExt, StreamExt};
    use cosmic::iced::runtime::{Action, UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Size, keyboard, mouse};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Copy)]
    struct Shown {
        opener: bool,
        /// The control in the open popover.
        step: Option<&'static str>,
    }
    let [opener, pane] = ["opener", "pane"].map(widget::Id::new);
    let button = |id: widget::Id, enabled: bool| -> Element<'static, ()> {
        widget::button::custom(design::caption("Action"))
            .id(id)
            .on_press_maybe(enabled.then_some(()))
            .into()
    };
    let view = |shown: Shown| -> Element<'static, ()> {
        crate::interaction::notes_input(widget::row::with_children(vec![
            button(pane.clone(), true),
            popover(
                button(opener.clone(), shown.opener),
                shown.step.map(|step| button(widget::Id::new(step), true)),
                widget::popover::Position::Bottom,
                Close::new((), opener.clone(), |_| ()),
            ),
        ]))
    };
    let mut renderer = headless_renderer();
    let mut cache = Cache::new();
    // Runs `task`, or presses Enter, over `shown`, and returns who holds the
    // keyboard then.
    let mut over = |shown: Shown, task: iced::Task<()>, enter: bool| {
        let mut ui = UserInterface::build(
            view(shown),
            Size::new(400.0, 300.0),
            std::mem::take(&mut cache),
            &mut renderer,
        );
        if let Some(mut stream) = cosmic::iced::runtime::task::into_stream(task) {
            while let Some(Some(action)) = stream.next().now_or_never() {
                let Action::Widget(mut operation) = action else {
                    continue;
                };
                loop {
                    ui.operate(&renderer, operation.as_mut());
                    match operation.finish() {
                        Outcome::Chain(next) => operation = next,
                        _ => break,
                    }
                }
            }
        }
        if enter {
            let key = keyboard::Key::Named(keyboard::key::Named::Enter);
            let mut pressed = Vec::new();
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
                &mut pressed,
            );
            assert_eq!(pressed, [()], "the control took the key");
        }
        let found: Arc<Mutex<Option<widget::Id>>> = Arc::default();
        let sink = Arc::clone(&found);
        let mut probe = operation::map(operation::focusable::find_focused(), move |id| {
            *sink.lock().unwrap() = Some(id);
        });
        ui.operate(&renderer, &mut probe);
        let _ = probe.finish();
        cache = ui.into_cache();
        found.lock().unwrap().clone()
    };
    let on = |control: &widget::Id| iced::widget::operation::focus(control.clone());
    let keep = || keep_keyboard(opener.clone(), pane.clone());
    let shows = |step| Shown { opener: true, step };
    let [first, second] = ["first", "second"].map(widget::Id::new);

    assert_eq!(over(shows(Some("first")), on(&first), true), Some(first));
    assert_eq!(crate::interaction::key_popover(), Some(opener.clone()));
    // The next step takes the first one's place.
    assert_eq!(over(shows(Some("second")), iced::Task::none(), false), None);
    assert_eq!(
        over(shows(Some("second")), keep(), false),
        Some(second.clone())
    );
    // Its answer closes the popover.
    assert_eq!(over(shows(None), iced::Task::none(), false), None);
    assert_eq!(over(shows(None), keep(), false), Some(opener.clone()));
    let off = Shown {
        opener: false,
        step: None,
    };
    let unheld = || on(&widget::Id::new("nowhere"));
    assert_eq!(over(off, unheld(), false), None);
    assert_eq!(over(off, keep(), false), Some(pane.clone()));
    // Whatever has the keyboard keeps it, and the window's keys are its own.
    assert_eq!(over(shows(Some("first")), keep(), true), Some(pane));
    assert_eq!(crate::interaction::key_popover(), None);
}

/// The messages `events` raise in an open popover holding a Close
/// control, focused when `focused`, under a pointer over that control.
fn close_control(events: &[cosmic::iced::Event], focused: bool) -> Vec<Closed> {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Point, Size, mouse};

    let mut renderer = headless_renderer();
    let control = widget::Id::new("popover.close");
    let close = Close::new(
        Closed::Outside,
        widget::Id::new("opener"),
        Closed::Dismissed,
    );
    let element = popover(
        iced::widget::Space::new().width(20).height(20),
        Some(
            widget::button::text("Close")
                .id(control.clone())
                .on_press(close.dismiss())
                .width(120)
                .height(80)
                .into(),
        ),
        widget::popover::Position::Point(Point::new(40.0, 40.0)),
        close,
    );
    let mut ui = UserInterface::build(
        element,
        Size::new(200.0, 200.0),
        Cache::new(),
        &mut renderer,
    );
    if focused {
        let mut focus = cosmic::iced::advanced::widget::operation::focusable::focus(control);
        ui.operate(&renderer, &mut focus);
    }
    let mut messages = Vec::new();
    let _ = ui.update(
        events,
        mouse::Cursor::Available(Point::new(90.0, 80.0)),
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    messages
}

/// A page beneath a menu drawn as its own surface: what reaches it.
mod menu_anchor_page {
    use super::*;
    use cosmic::iced::advanced::{Shell, layout, renderer, widget::Tree};
    use cosmic::iced::{Event, Rectangle, Size, keyboard, mouse};

    #[derive(Clone, Debug, PartialEq)]
    pub(super) enum Seen {
        Close,
        Pressed(keyboard::key::Code),
        Released(keyboard::key::Code),
        Button(mouse::Button),
    }

    /// Answers every key and press it is given with what it saw.
    pub(super) struct Page;

    impl iced::advanced::Widget<Seen, cosmic::Theme, cosmic::Renderer> for Page {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Fixed(200.0), Length::Fixed(200.0))
        }

        fn layout(
            &mut self,
            _tree: &mut Tree,
            _renderer: &cosmic::Renderer,
            _limits: &layout::Limits,
        ) -> layout::Node {
            layout::Node::new(Size::new(200.0, 200.0))
        }

        fn draw(
            &self,
            _tree: &Tree,
            _renderer: &mut cosmic::Renderer,
            _theme: &cosmic::Theme,
            _style: &renderer::Style,
            _layout: layout::Layout<'_>,
            _cursor: mouse::Cursor,
            _viewport: &Rectangle,
        ) {
        }

        fn update(
            &mut self,
            _tree: &mut Tree,
            event: &Event,
            _layout: layout::Layout<'_>,
            _cursor: mouse::Cursor,
            _renderer: &cosmic::Renderer,
            _clipboard: &mut dyn iced::advanced::Clipboard,
            shell: &mut Shell<'_, Seen>,
            _viewport: &Rectangle,
        ) {
            let code = |key: &keyboard::key::Physical| match key {
                keyboard::key::Physical::Code(code) => Some(*code),
                keyboard::key::Physical::Unidentified(_) => None,
            };
            let seen = match event {
                Event::Keyboard(keyboard::Event::KeyPressed { physical_key, .. }) => {
                    code(physical_key).map(Seen::Pressed)
                }
                Event::Keyboard(keyboard::Event::KeyReleased { physical_key, .. }) => {
                    code(physical_key).map(Seen::Released)
                }
                Event::Mouse(mouse::Event::ButtonPressed(button)) => Some(Seen::Button(*button)),
                _ => None,
            };
            if let Some(seen) = seen {
                shell.publish(seen);
            }
        }
    }
}

/// Keys reach a page beneath a surface menu as they would with no menu,
/// except those steering the menu: a key held down as the menu opened,
/// such as the Shift of Shift+F10, is let go of in the page too, so it
/// isn't left held there.
#[test]
fn a_surface_menus_frame_is_a_whole_number_of_its_surfaces_pixels() {
    let items = vec![
        menu_item::<()>("Open link in system browser", None, Some(())),
        menu_divider(),
        menu_item("Copy", Some("Ctrl+C"), Some(())),
    ];
    for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0] {
        let width = menu_frame_width(&items, scale);
        // The shell sizes the surface as the frame's width rounded up.
        let pixels = (f64::from(width) * f64::from(scale)).ceil();
        assert!(pixels - f64::from(width * scale) < 1e-2, "{scale}: {width}");
        assert!(width > menu_rows_width(&items) + 2.0 * design::BORDER_WIDTH - 1e-2);
        assert_eq!(f64::from(menu_frame_size(&items, scale).0), pixels);
    }
}

#[test]
fn a_surface_menu_keeps_the_keys_that_steer_it_and_only_those() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, keyboard, mouse};
    use keyboard::key::Code;
    use menu_anchor_page::{Page, Seen};

    fn key(code: Code, pressed: bool) -> Event {
        let (key, physical_key) = (
            keyboard::Key::Unidentified,
            keyboard::key::Physical::Code(code),
        );
        Event::Keyboard(if pressed {
            keyboard::Event::KeyPressed {
                modified_key: key.clone(),
                key,
                physical_key,
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            }
        } else {
            keyboard::Event::KeyReleased {
                modified_key: key.clone(),
                key,
                physical_key,
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
            }
        })
    }

    let mut renderer = headless_renderer();
    let mut cache = Cache::new();
    let at = Point::new(100.0, 100.0);
    let mut send_at = |left: f32, open: bool, events: &[Event]| {
        let anchor =
            widget::container(menu_anchor(Element::new(Page), open.then_some(Seen::Close)))
                .padding(iced::Padding {
                    left,
                    ..iced::Padding::ZERO
                });
        let mut ui = UserInterface::build(
            anchor,
            Size::new(400.0, 200.0),
            std::mem::take(&mut cache),
            &mut renderer,
        );
        let mut seen = Vec::new();
        let _ = ui.update(
            events,
            mouse::Cursor::Available(at),
            &mut renderer,
            &mut clipboard::Null,
            &mut seen,
        );
        cache = ui.into_cache();
        seen
    };

    // Shift+F10 reaches the page, which asks for its menu.
    assert_eq!(
        send_at(
            0.0,
            false,
            &[key(Code::ShiftLeft, true), key(Code::F10, true)]
        ),
        [Seen::Pressed(Code::ShiftLeft), Seen::Pressed(Code::F10)]
    );
    // With the menu open, the arrows steer it, but Shift and F10 are
    // let go of in the page.
    assert_eq!(
        send_at(
            0.0,
            true,
            &[
                key(Code::ArrowDown, true),
                key(Code::F10, false),
                key(Code::ArrowDown, false),
                key(Code::ShiftLeft, false),
            ]
        ),
        [Seen::Released(Code::F10), Seen::Released(Code::ShiftLeft)]
    );
    // Enter chooses, closing the menu: its release, after, is the
    // menu's still, and the next key is the page's.
    assert!(send_at(0.0, true, &[key(Code::Enter, true)]).is_empty());
    assert_eq!(
        send_at(
            0.0,
            false,
            &[key(Code::Enter, false), key(Code::KeyA, true)]
        ),
        [Seen::Pressed(Code::KeyA)]
    );
    // A left press on the page only closes the menu; a right press also
    // asks the page for one at its point.
    let left = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    let right = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right));
    assert_eq!(send_at(0.0, true, &[left]), [Seen::Close]);
    assert_eq!(
        send_at(0.0, true, &[right]),
        [Seen::Close, Seen::Button(mouse::Button::Right)]
    );
    // Alt pressed with the menu open and let go of in another window,
    // after Alt+Tab, is the page's again the next time it is pressed.
    assert!(send_at(0.0, true, &[key(Code::AltLeft, true)]).is_empty());
    assert_eq!(
        send_at(
            0.0,
            false,
            &[key(Code::AltLeft, true), key(Code::AltLeft, false)]
        ),
        [Seen::Pressed(Code::AltLeft), Seen::Released(Code::AltLeft)]
    );
    // The window losing focus forgets the keys held for the menu.
    let unfocused = Event::Window(iced::window::Event::Unfocused);
    assert_eq!(
        send_at(0.0, true, &[key(Code::AltLeft, true), unfocused]),
        [Seen::Close]
    );
    assert_eq!(
        send_at(0.0, false, &[key(Code::AltLeft, false)]),
        [Seen::Released(Code::AltLeft)]
    );
    // The page moving, as a pane does when the panes beside it change,
    // closes the menu once, and nothing else does.
    let redraw = Event::Window(iced::window::Event::RedrawRequested(
        std::time::Instant::now(),
    ));
    assert!(send_at(0.0, true, std::slice::from_ref(&redraw)).is_empty());
    assert_eq!(send_at(40.0, true, &[redraw.clone()]), [Seen::Close]);
    assert!(send_at(40.0, true, &[redraw]).is_empty());
}

/// A dialog on a surface of its own leaves its copy in the window to
/// take the window's keys: the copy, laid out but not drawn, keeps a
/// keyboard-modal dialog modal there, so no key reaches what it covers,
/// as it didn't while the window drew the dialog (#5925). Without the
/// modal, the keys pass through.
#[test]
fn a_hidden_dialogs_keyboard_modal_takes_the_windows_keys() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::event::Status;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, keyboard, mouse};

    fn press(key: keyboard::Key) -> Event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            modified_key: key.clone(),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            key,
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        })
    }

    let mut renderer = headless_renderer();
    let keys = [
        press(keyboard::Key::Character("w".into())),
        press(keyboard::Key::Named(keyboard::key::Named::Tab)),
        press(keyboard::Key::Named(keyboard::key::Named::Enter)),
    ];
    let mut statuses = |modal: bool, kept: InWindow| {
        let content = cosmic::iced::widget::Space::new()
            .width(Length::Fill)
            .height(Length::Fill);
        let content = if modal {
            crate::interaction::keyboard_modal(content)
        } else {
            content.into()
        };
        let mut ui = UserInterface::build(
            dialog_in_window::<()>(content, kept),
            Size::new(400.0, 300.0),
            Cache::new(),
            &mut renderer,
        );
        let (_, statuses) = ui.update(
            &keys,
            mouse::Cursor::Available(Point::new(200.0, 150.0)),
            &mut renderer,
            &mut clipboard::Null,
            &mut Vec::new(),
        );
        statuses
    };
    for kept in [InWindow::Hidden, InWindow::Opening, InWindow::Shown] {
        assert_eq!(
            statuses(true, kept),
            [Status::Captured; 3],
            "{kept:?}: a key left a modal dialog"
        );
    }
    assert_eq!(statuses(false, InWindow::Hidden), [Status::Ignored; 3]);
}

/// A scrolling popover — as the account-usage and phone popovers use in
/// the window — dismisses on Escape (whether a control inside its
/// scrollable body holds keyboard focus or not) and closes on a mouse or
/// touch press outside its anchor and surface, without closing on clicks
/// inside its body.
#[test]
fn scrolling_popover_dismisses_on_escape_and_outside_press() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, mouse, touch};

    let mut renderer = headless_renderer();
    let opener = widget::Id::new("account.chip.codex");
    let refresh = widget::Id::new("account.refresh.codex");
    let build = || {
        let body = widget::container(popover_scroll(
            widget::column::with_children(vec![
                widget::button::text("Refresh")
                    .id(refresh.clone())
                    .on_press(Closed::Typed)
                    .width(120)
                    .height(30)
                    .into(),
                iced::widget::Space::new().width(120).height(80).into(),
            ])
            .spacing(space::XS),
            widget::Id::new("account-popover-codex"),
            120.0,
            SCROLLING_FRAME,
        ))
        .width(160);
        scrolling_popover(
            widget::button::custom(iced::widget::Space::new().width(60).height(24))
                .id(opener.clone())
                .padding(0)
                .on_press(Closed::Typed),
            Some(body.into()),
            widget::popover::Position::Top,
            Close::new(Closed::Outside, opener.clone(), Closed::Dismissed),
        )
    };
    let scene = || {
        widget::container(build())
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(iced::Alignment::Start)
            .align_y(iced::Alignment::End)
    };

    for focused in [false, true] {
        let mut ui = UserInterface::build(
            scene(),
            Size::new(400.0, 300.0),
            Cache::new(),
            &mut renderer,
        );
        if focused {
            let mut op =
                cosmic::iced::advanced::widget::operation::focusable::focus(refresh.clone());
            ui.operate(&renderer, &mut op);
        }
        let mut messages = Vec::new();
        let _ = ui.update(
            &[escape()],
            mouse::Cursor::Available(Point::new(350.0, 40.0)),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert_eq!(
            messages,
            vec![Closed::Dismissed(opener.clone())],
            "Escape dismisses scrolling_popover (focused={focused})"
        );
    }

    // Outside mouse and touch presses close it; a press inside its surface does not.
    for (label, at, event, expected) in [
        (
            "outside mouse press",
            Point::new(350.0, 40.0),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            vec![Closed::Outside],
        ),
        (
            "outside touch press",
            Point::new(350.0, 40.0),
            Event::Touch(touch::Event::FingerPressed {
                id: touch::Finger(1),
                position: Point::new(350.0, 40.0),
            }),
            vec![Closed::Outside],
        ),
        (
            "inside surface press",
            Point::new(80.0, 220.0),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            vec![],
        ),
    ] {
        let mut ui = UserInterface::build(
            scene(),
            Size::new(400.0, 300.0),
            Cache::new(),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: at }),
                event,
            ],
            mouse::Cursor::Available(at),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert_eq!(messages, expected, "{label}");
    }
}

/// Both `popover_surface` and `scrolling_popover_surface` — the Wayland
/// surface frames used by chrome popups such as the account-usage popover
/// — dismiss on Escape whether a child button holds focus or nothing does.
#[test]
fn surface_popover_frames_dismiss_on_escape_with_or_without_focus() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Point, Size, mouse};

    let mut renderer = headless_renderer();
    let opener = widget::Id::new("account.chip.codex");
    let refresh = widget::Id::new("account.refresh.codex");

    for scrolling in [false, true] {
        for focused in [false, true] {
            let button = widget::button::text("Refresh")
                .id(refresh.clone())
                .on_press(Closed::Typed)
                .width(120)
                .height(30);
            let close = Close::new(Closed::Outside, opener.clone(), Closed::Dismissed);
            let element = if scrolling {
                let body = widget::container(popover_scroll(
                    button,
                    widget::Id::new("account-popover-codex"),
                    120.0,
                    SCROLLING_FRAME,
                ))
                .width(160);
                scrolling_popover_surface(body, close, 1.0)
            } else {
                popover_surface(button, close, 1.0)
            };
            let mut ui = UserInterface::build(
                element,
                Size::new(200.0, 200.0),
                Cache::new(),
                &mut renderer,
            );
            if focused {
                let mut op =
                    cosmic::iced::advanced::widget::operation::focusable::focus(refresh.clone());
                ui.operate(&renderer, &mut op);
            }
            let mut messages = Vec::new();
            let _ = ui.update(
                &[escape()],
                mouse::Cursor::Available(Point::new(100.0, 100.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(
                messages,
                vec![Closed::Dismissed(opener.clone())],
                "Escape dismisses surface frame (scrolling={scrolling}, focused={focused})"
            );
        }
    }
}

/// A pane is not passed a press that a widget before it, such as the
/// sidebar, took, as a layer beneath another isn't. The press closes what is
/// open in the pane all the same, once, and does what it would.
#[test]
fn a_press_the_popovers_pane_never_sees_closes_it() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, mouse};

    #[derive(Clone, Debug, PartialEq)]
    enum Pressed {
        Beside,
        Chosen,
        Closed,
        Placed,
    }

    let close = || {
        Close::new(Pressed::Closed, widget::Id::new("opener"), |_| {
            Pressed::Closed
        })
    };
    let anchor = || iced::widget::Space::new().width(20).height(20);
    let choice = || {
        widget::button::custom(iced::widget::Space::new().width(60).height(20))
            .on_press(Pressed::Chosen)
    };
    type Build<'a> = Box<dyn Fn(bool) -> Element<'static, Pressed> + 'a>;
    let kinds: [(&str, Build<'_>); 6] = [
        (
            "a popover",
            Box::new(|open| {
                popover(
                    anchor(),
                    open.then(|| choice().into()),
                    widget::popover::Position::Bottom,
                    close(),
                )
            }),
        ),
        (
            "a popover placed by its anchor",
            Box::new(|open| {
                scrolling_popover(
                    anchor(),
                    open.then(|| choice().into()),
                    widget::popover::Position::Bottom,
                    close().placed_by_anchor([widget::Id::new("toggle")]),
                )
            }),
        ),
        (
            "a menu",
            Box::new(|open| {
                popover_menu(
                    anchor(),
                    open.then(|| vec![menu_item("Copy", None, Some(Pressed::Chosen))]),
                    widget::popover::Position::Point(Point::ORIGIN),
                    close(),
                )
            }),
        ),
        (
            "a popover drawn as its own surface",
            Box::new(|open| {
                surface_popover(
                    anchor(),
                    open.then(|| {
                        Box::new(|_| Pressed::Placed) as Box<dyn Fn(iced::Rectangle) -> Pressed>
                    }),
                    close(),
                )
            }),
        ),
        (
            "a menu drawn as its own surface",
            Box::new(|open| menu_anchor(anchor(), open.then_some(Pressed::Closed))),
        ),
        (
            "the composer's menu",
            Box::new(|open| {
                crate::interaction::composer_popover(
                    anchor(),
                    open.then(|| choice().into()),
                    widget::Id::new("composer"),
                    Pressed::Closed,
                )
            }),
        ),
    ];
    let beside = Point::new(370.0, 280.0);
    let mut renderer = headless_renderer();
    for (kind, build) in kinds {
        for open in [true, false] {
            let element = iced::widget::stack![
                // The base fills the window, as it sizes the layer over it.
                widget::container(build(open))
                    .padding(100)
                    .width(iced::Length::Fill)
                    .height(iced::Length::Fill),
                widget::container(
                    widget::button::custom(iced::widget::Space::new().width(60).height(40))
                        .padding(0)
                        .on_press(Pressed::Beside),
                )
                .align_right(400)
                .align_bottom(300),
            ];
            let mut ui = UserInterface::build(
                element,
                Size::new(400.0, 300.0),
                Cache::new(),
                &mut renderer,
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                &[
                    Event::Mouse(mouse::Event::CursorMoved { position: beside }),
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                ],
                mouse::Cursor::Available(beside),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            messages.retain(|message| *message != Pressed::Placed);
            let expected: &[Pressed] = if open {
                &[Pressed::Closed, Pressed::Beside]
            } else {
                &[Pressed::Beside]
            };
            assert_eq!(messages, expected, "{kind}, open: {open}");
        }
    }
}

/// Only the part of an anchor in view is spared: a press on what covers the
/// rest, as the sidebar covers a pane scrolled beneath it, closes the
/// popover, and one on the toggle still in view is the toggle's.
#[test]
fn a_press_on_what_covers_a_scrolled_anchor_closes_its_popover() {
    use cosmic::iced::advanced::{clipboard, widget::operation};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, mouse};

    #[derive(Clone, Debug, PartialEq)]
    enum Pressed {
        Covering,
        Toggled,
        Closed,
    }

    let strip = widget::Id::new("strip");
    let toggle = widget::Id::new("toggle");
    let mut renderer = headless_renderer();
    // The strip shows 300 of a 500 wide footer to the right of a 100 wide
    // sidebar, scrolled to the footer's end, where its toggle is. A chip in
    // the footer that opens a picker of its own is wholly beneath the sidebar.
    for (chip, at, expected) in [
        (
            true,
            Point::new(30.0, 220.0),
            [Pressed::Closed, Pressed::Covering].as_slice(),
        ),
        (
            false,
            Point::new(50.0, 220.0),
            [Pressed::Closed, Pressed::Covering].as_slice(),
        ),
        (false, Point::new(380.0, 220.0), &[Pressed::Toggled]),
        (false, Point::new(200.0, 220.0), &[Pressed::Closed]),
    ] {
        let content = || iced::widget::Space::new().width(80).height(40).into();
        let footer = widget::row::with_children(vec![
            iced::widget::Space::new().width(100).height(40).into(),
            popover(
                iced::widget::Space::new().width(60).height(40),
                chip.then(content),
                widget::popover::Position::Top,
                Close::new(Pressed::Closed, widget::Id::new("chip"), |_| {
                    Pressed::Closed
                }),
            ),
            iced::widget::Space::new().width(280).height(40).into(),
            widget::button::custom(iced::widget::Space::new().width(60).height(40))
                .padding(0)
                .id(toggle.clone())
                .on_press(Pressed::Toggled)
                .into(),
        ]);
        let picker = scrolling_popover(
            footer,
            (!chip).then(content),
            widget::popover::Position::Top,
            Close::new(Pressed::Closed, toggle.clone(), |_| Pressed::Closed)
                .placed_by_anchor([toggle.clone()]),
        );
        let element = iced::widget::stack![
            widget::container(
                cosmic::widget::scrollable::horizontal(picker)
                    .id(strip.clone())
                    .width(300),
            )
            .padding(iced::Padding::ZERO.left(100).top(200)),
            widget::button::custom(iced::widget::Space::new().width(100).height(300))
                .padding(0)
                .on_press(Pressed::Covering),
        ];
        let mut ui = UserInterface::build(
            element,
            Size::new(400.0, 300.0),
            Cache::new(),
            &mut renderer,
        );
        ui.operate(
            &renderer,
            &mut operation::scrollable::snap_to::<()>(
                strip.clone(),
                operation::scrollable::RelativeOffset {
                    x: Some(1.0),
                    y: None,
                },
            ),
        );
        let mut messages = Vec::new();
        for events in [
            vec![Event::Mouse(mouse::Event::CursorMoved { position: at })],
            vec![
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ],
        ] {
            let _ = ui.update(
                &events,
                mouse::Cursor::Available(at),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
        }
        assert_eq!(messages, expected, "press at {at:?}, chip: {chip}");
    }
}

#[test]
fn popover_surface_style_matches_elevated_without_shadow() {
    use cosmic::iced::widget::container::Catalog;
    for theme in [
        cosmic::Theme::dark(),
        cosmic::Theme::light(),
        cosmic::Theme::dark_hc(),
        cosmic::Theme::light_hc(),
    ] {
        let surface = popover_surface_style(&theme);
        let elevated = theme.style(&design::elevated());
        assert_eq!(surface.background, elevated.background);
        assert_eq!(surface.text_color, elevated.text_color);
        assert_eq!(surface.icon_color, elevated.icon_color);
        assert_eq!(surface.border, elevated.border);
        assert_eq!(surface.border.color, design::elevated_border(&theme));
        assert_eq!(surface.shadow, iced::Shadow::default());
    }
}

/// A list that scrolls between parts that stay begins and ends where they do,
/// and is scrolled by a bar at the frame, beside the rows rather than on them.
#[test]
fn a_popovers_list_shares_its_edges_with_the_parts_around_it() {
    use crate::ui_controls::{accessibility_probe::control_bounds, list_row};
    const WIDTH: f32 = 296.0;
    for inset in [SCROLLING_FRAME, space::L] {
        for count in [2, 40] {
            let rows = (0..count)
                .map(|index| list_row(None, format!("Row {index}")).on_press(()).into())
                .collect::<Vec<Element<'_, ()>>>();
            let named = |name: &'static str| list_row(None, name).on_press(());
            let body = popover_parts(
                widget::column::with_children(vec![
                    popover_part(named("Above"), inset),
                    popover_list(
                        widget::column::with_children(rows),
                        widget::Id::new("rows"),
                        200.0,
                        inset,
                    ),
                    popover_part(named("Below"), inset),
                ]),
                WIDTH,
                inset,
            );
            let bounds = control_bounds(body, 900.0);
            let edges = |name: &str| {
                let (_, control) = bounds.iter().find(|(found, _)| found == name).unwrap();
                (control.x, control.x + control.width)
            };
            let above = edges("Above");
            assert_eq!(
                above,
                (inset - SCROLLING_PADDING, inset - SCROLLING_PADDING + WIDTH)
            );
            assert_eq!(edges("Row 0"), above, "{count} rows, {inset} in");
            assert_eq!(edges("Below"), above);
            let frame = popover_parts_width(WIDTH, inset) - SCROLLING_PADDING;
            assert!(
                frame - above.1 >= design::SCROLLBAR_GUTTER - SCROLLING_PADDING,
                "the bar has its room"
            );
        }
    }
}
