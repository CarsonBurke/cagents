//! One current row in a menu, whichever of the pointer and the keyboard last
//! moved it.
//!
//! A menu's rows are filled where the keyboard is
//! ([`crate::sidebar::menu_row_style`]) and where the pointer is. Left to
//! themselves, a row the keyboard opened on and another under the pointer
//! would both be filled, and Enter would take a different row from the one
//! a click would. A native menu has one current row that both move; so does
//! a list in [`pointer_moves_focus`]: while the keyboard is on one of its
//! rows, the pointer coming over another takes the keyboard there, and once
//! a key moves the keyboard on, the row the pointer rests on stops showing
//! its hover until the pointer moves again.

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use cosmic::iced::{Event, Length, Point, Rectangle, Size, Vector, keyboard, mouse};
use cosmic::{Element, Renderer, Theme};

use super::pointed::Pointer;

/// `rows`, a menu's or a picker's rows, whose keyboard focus the pointer
/// moves while one of them has it: the row the pointer comes over takes it
/// from the others. With the keyboard elsewhere the pointer moves nothing,
/// so hovering a menu never takes the keyboard from a field outside it.
///
/// A row spans the list, or nearly: a narrower control among the rows, such
/// as a checkbox, an inline button or a row's own pop-out, is left to the
/// keyboard, so hovering it never rings it. While a select among the rows has
/// its menu open, the pointer moves nothing: taking the keyboard would close
/// that menu as the pointer crossed a row on its way there. Nor does the pointer take the
/// keyboard to a row that can't be pressed, where no row would show it.
///
/// A list that opens beneath a resting pointer keeps the keyboard where it
/// opened, and the row under the pointer shows nothing until that moves.
///
/// Whichever last moved, the pointer or the keyboard, is the one the rows
/// show: after a key, the row under a resting pointer is drawn as though the
/// pointer were away, so the keyboard's row is the only one filled.
///
/// Wrap the rows inside any scrollable they scroll in, so the pointer and the
/// rows are measured in the same place.
pub fn pointer_moves_focus<'a, Message: 'a>(
    rows: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(PointerFocus {
        content: rows.into(),
    })
}

struct PointerFocus<'a, Message> {
    content: Element<'a, Message>,
}

/// Whether a key other than a modifier has been pressed since the pointer
/// last moved, or it has yet to move since the list opened, and where it is.
struct Driver {
    keyboard: bool,
    pointer: Pointer,
}

/// Every focusable control in order: its bounds and whether the keyboard
/// stops on it, and which control has the keyboard.
#[derive(Default)]
struct Probe {
    controls: Vec<(Rectangle, bool)>,
    focused: Option<usize>,
    /// Whether a select among them has its menu open.
    choosing: bool,
}

/// How much of the list's width a control spans to count as one of its rows.
const ROW_SHARE: f32 = 0.75;

impl Operation for Probe {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn focusable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if state.is_focused() {
            self.focused = Some(self.controls.len());
        }
        self.controls.push((bounds, state.is_focus_stop()));
    }

    // A select reports its state this way while its menu is open.
    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn std::any::Any) {
        self.choosing |= state.is::<super::select::State>();
    }
}

/// Gives the keyboard to the control at `target`, in [`Probe`]'s order, and
/// takes it from the rest.
struct Retarget {
    target: usize,
    index: usize,
}

impl Operation for Retarget {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn focusable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if self.index == self.target {
            state.focus();
        } else {
            state.unfocus();
        }
        self.index += 1;
    }
}

impl<Message> PointerFocus<'_, Message> {
    /// Moves the keyboard to the control under `position`, if another of the
    /// rows has it. Whether it moved.
    fn follow(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        position: Point,
    ) -> bool {
        let mut probe = Probe::default();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut probe);
        let Some(focused) = probe.focused.filter(|_| !probe.choosing) else {
            return false;
        };
        // A row reports what is inside it before itself, so the last
        // control under the pointer is the outermost: the row.
        let width = layout.bounds().width * ROW_SHARE;
        let Some(target) = probe.controls.iter().rposition(|(bounds, stop)| {
            *stop && bounds.width >= width && bounds.contains(position)
        }) else {
            return false;
        };
        if target == focused {
            return false;
        }
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            layout,
            renderer,
            &mut Retarget { target, index: 0 },
        );
        true
    }
}

impl<Message> Widget<Message, Theme, Renderer> for PointerFocus<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Driver>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(Driver {
            keyboard: true,
            pointer: Pointer::default(),
        })
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn id(&self) -> Option<Id> {
        self.content.as_widget().id()
    }

    fn set_id(&mut self, id: Id) {
        self.content.as_widget_mut().set_id(id);
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let driver = tree.state.downcast_mut::<Driver>();
        // A list that opens beneath the pointer leaves the keyboard where it
        // opened, until the pointer moves.
        let moved = driver.pointer.moved(event);
        match event {
            // A modifier alone moves nothing, and is often held for a
            // click on the row under the pointer.
            Event::Keyboard(keyboard::Event::KeyPressed { key, .. })
                if !matches!(
                    key,
                    keyboard::Key::Named(
                        keyboard::key::Named::Shift
                            | keyboard::key::Named::Control
                            | keyboard::key::Named::Alt
                            | keyboard::key::Named::Super
                            | keyboard::key::Named::Meta
                    )
                ) =>
            {
                driver.keyboard = true;
            }
            _ if moved => {
                // The hover a key hid shows again.
                if std::mem::take(&mut driver.keyboard) {
                    shell.request_redraw();
                }
                if let Some(position) = cursor.position_over(layout.bounds())
                    && viewport.contains(position)
                    && self.follow(tree, layout, renderer, position)
                {
                    shell.request_redraw();
                }
            }
            _ => {}
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let cursor = if tree.state.downcast_ref::<Driver>().keyboard {
            mouse::Cursor::Unavailable
        } else {
            cursor
        };
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            layout,
            renderer,
            destinations,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::accessibility_probe::headless_renderer;
    use cosmic::iced::advanced::clipboard;
    use cosmic::widget;

    /// Which control has the keyboard, by its ID.
    struct Focused(Option<Id>);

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
                self.0 = id.cloned();
            }
        }
    }

    /// While the keyboard is on a row, the pointer coming over another takes
    /// it there, so one row is current; with the keyboard outside the rows,
    /// the pointer leaves it where it is.
    #[test]
    fn the_pointer_moves_the_keyboard_only_between_rows_that_hold_it() {
        let renderer = headless_renderer();
        let rows = ["first", "second", "third"].map(Id::new);
        let row = |id: &Id| -> Element<'static, ()> {
            widget::button::custom(widget::text("Row"))
                .id(id.clone())
                .height(30.0)
                .width(Length::Fill)
                .on_press(())
                .into()
        };
        let mut element = pointer_moves_focus(widget::column::with_children(
            rows.iter().map(row).chain([
                widget::button::custom(widget::text("Unavailable"))
                    .height(30.0)
                    .width(Length::Fill)
                    .into(),
                widget::button::custom(widget::text("Inline"))
                    .height(30.0)
                    .width(40.0)
                    .on_press(())
                    .into(),
            ]),
        ));
        let mut tree = Tree::new(&element);
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(200.0, 200.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let focus = |element: &mut Element<'static, ()>, tree: &mut Tree, id: Option<&Id>| {
            element.as_widget_mut().operate(
                tree,
                Layout::new(&node),
                &renderer,
                &mut Retarget {
                    target: id.map_or(usize::MAX, |id| {
                        rows.iter().position(|row| row == id).unwrap()
                    }),
                    index: 0,
                },
            );
        };
        let move_to = |element: &mut Element<'static, ()>, tree: &mut Tree, y: f32| {
            let position = Point::new(100.0, y);
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                tree,
                &Event::Mouse(mouse::Event::CursorMoved { position }),
                Layout::new(&node),
                mouse::Cursor::Available(position),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            assert!(messages.is_empty(), "moving the pointer presses nothing");
            let mut focused = Focused(None);
            element
                .as_widget_mut()
                .operate(tree, Layout::new(&node), &renderer, &mut focused);
            focused.0
        };

        focus(&mut element, &mut tree, Some(&rows[0]));
        assert_eq!(
            move_to(&mut element, &mut tree, 74.0),
            Some(rows[0].clone()),
            "the list opened beneath it"
        );
        assert_eq!(
            move_to(&mut element, &mut tree, 75.0),
            Some(rows[2].clone())
        );
        assert_eq!(
            move_to(&mut element, &mut tree, 45.0),
            Some(rows[1].clone())
        );
        // Off the rows, the row the keyboard is on stays current; so it
        // does over a row that can't be pressed, and over a narrow control.
        for y in [185.0, 105.0, 135.0] {
            assert_eq!(
                move_to(&mut element, &mut tree, y),
                Some(rows[1].clone()),
                "at {y}"
            );
        }

        focus(&mut element, &mut tree, None);
        assert_eq!(move_to(&mut element, &mut tree, 15.0), None);

        // A narrow control gives the keyboard up to a row as another row does.
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut Retarget {
                target: 4,
                index: 0,
            },
        );
        assert_eq!(
            move_to(&mut element, &mut tree, 46.0),
            Some(rows[1].clone())
        );
    }

    /// A select among the rows keeps the keyboard while its menu is open, and
    /// gives it up to a row once that closes.
    #[test]
    fn the_pointer_leaves_the_keyboard_with_an_open_select() {
        use crate::ui_controls::select;
        let renderer = headless_renderer();
        let mut element: Element<'static, usize> =
            pointer_moves_focus(widget::column::with_children(vec![
                widget::button::custom(widget::text("Row"))
                    .height(30.0)
                    .width(Length::Fill)
                    .on_press(0)
                    .into(),
                select::select(vec!["Auto", "Work"], Some(0), |index| index).into(),
            ]));
        let mut tree = Tree::new(&element);
        element.as_widget_mut().diff(&mut tree);
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 200.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut Retarget {
                target: 1,
                index: 0,
            },
        );
        for (open, x, focused) in [(true, 10.0, 1), (true, 11.0, 1), (false, 12.0, 0)] {
            let select = &mut tree.children[0].children[1];
            let state = select.state.downcast_mut::<select::State>();
            if open {
                state.open(2, Some(0));
            } else {
                state.close();
            }
            let position = Point::new(x, 15.0);
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(mouse::Event::CursorMoved { position }),
                Layout::new(&node),
                mouse::Cursor::Available(position),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
                &viewport,
            );
            let mut probe = Probe::default();
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut probe);
            assert_eq!(probe.focused, Some(focused), "open: {open}");
        }
    }

    /// A key hides the hover of the row the pointer rests on, so the
    /// keyboard's row is the one lit; the pointer moving shows it again.
    #[test]
    fn a_key_hides_the_resting_pointer_until_it_moves() {
        let renderer = headless_renderer();
        let mut element: Element<'static, ()> = pointer_moves_focus(
            widget::button::custom(widget::text("Row"))
                .width(Length::Fill)
                .on_press(()),
        );
        let mut tree = Tree::new(&element);
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(200.0, 200.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let position = Point::new(10.0, 10.0);
        let mut send = |event: Event| {
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(position),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            tree.state.downcast_ref::<Driver>().keyboard
        };
        let press = |named| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(named),
                modified_key: keyboard::Key::Named(named),
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            })
        };
        let at = |x| {
            Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(x, 10.0),
            })
        };

        assert!(send(at(10.0)), "the list opened beneath it");
        assert!(!send(at(11.0)), "moving, the pointer drives");
        assert!(
            !send(press(keyboard::key::Named::Shift)),
            "a modifier held for a click leaves the pointer driving"
        );
        assert!(
            send(press(keyboard::key::Named::ArrowDown)),
            "a key takes over from the resting pointer"
        );
        assert!(!send(at(12.0)), "moving the pointer gives it back");
    }
}
