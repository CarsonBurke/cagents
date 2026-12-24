//! A scrolled reading surface the keyboard can page through.
//!
//! [`iced`'s scrollable](cosmic::iced::widget::scrollable) answers only the
//! pointer. Wrapped in [`keyboard_scroll`], it can take keyboard focus,
//! from the application or from a press inside it, and while it has it the
//! arrow keys, Page Up and Page Down, Space, Home and End scroll it, as they
//! do a page in a browser. A read-only document, such as a rendered Markdown
//! preview, has no caret for those keys to move otherwise.
//!
//! It is not a Tab stop: nothing draws its focus, so Tab moving onto it
//! would look like Tab doing nothing. Applications focus it by its id where
//! the reader arrives at the document.

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector, keyboard, mouse};
use cosmic::{Element, Renderer, Theme};

/// How far an arrow key scrolls, in logical pixels: about two lines of body
/// text, as a browser steps.
const LINE_STEP: f32 = 40.0;

/// `scrollable`, which must be the content's outermost scrollable, made
/// focusable as `id`. Each keyboard scroll reports the new vertical offset
/// through `on_scroll`, as the scrollable's own `on_scroll` does for the
/// pointer, so a caller that retains the offset keeps it current.
pub fn keyboard_scroll<'a, Message: 'a>(
    scrollable: impl Into<Element<'a, Message>>,
    id: Id,
    on_scroll: impl Fn(f32) -> Message + 'a,
) -> Element<'a, Message> {
    Element::new(KeyboardScroll {
        content: scrollable.into(),
        id,
        on_scroll: Some(Box::new(on_scroll)),
    })
}

/// Like [`keyboard_scroll`], without publishing a message on each scroll
/// step. Pair with [`crate::interaction::track_scroll_y`] when the caller
/// still needs the live offset without rebuilding the view on every step.
pub fn keyboard_scroll_unreported<'a, Message: 'a>(
    scrollable: impl Into<Element<'a, Message>>,
    id: Id,
) -> Element<'a, Message> {
    Element::new(KeyboardScroll {
        content: scrollable.into(),
        id,
        on_scroll: None,
    })
}

struct KeyboardScroll<'a, Message> {
    content: Element<'a, Message>,
    id: Id,
    on_scroll: Option<Box<dyn Fn(f32) -> Message + 'a>>,
}

#[derive(Default)]
struct State {
    focused: bool,
}

impl operation::Focusable for State {
    fn is_focused(&self) -> bool {
        self.focused
    }

    fn focus(&mut self) {
        self.focused = true;
    }

    fn unfocus(&mut self) {
        self.focused = false;
    }

    fn is_focus_stop(&self) -> bool {
        false
    }
}

/// What a key asks of the scrolled document.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Motion {
    /// Down by this many lines, or up when negative.
    Lines(f32),
    /// Right by this many lines, or left when negative.
    Across(f32),
    /// Down by this many viewports, or up when negative.
    Pages(f32),
    Start,
    End,
}

impl Motion {
    fn of(key: &keyboard::Key, modifiers: keyboard::Modifiers) -> Option<Self> {
        use keyboard::{Key, key::Named};
        // Chords belong to the application: Ctrl+Home, Alt+Left and the like
        // are its shortcuts, never a scroll.
        if modifiers.control() || modifiers.alt() || modifiers.logo() {
            return None;
        }
        // Space is a character, not a named key.
        if let Key::Character(character) = key
            && character.as_str() == " "
        {
            return Some(Self::Pages(if modifiers.shift() { -1.0 } else { 1.0 }));
        }
        let Key::Named(named) = key else {
            return None;
        };
        Some(match named {
            Named::ArrowDown => Self::Lines(1.0),
            Named::ArrowUp => Self::Lines(-1.0),
            Named::ArrowRight => Self::Across(1.0),
            Named::ArrowLeft => Self::Across(-1.0),
            Named::PageDown => Self::Pages(1.0),
            Named::PageUp => Self::Pages(-1.0),
            Named::Home => Self::Start,
            Named::End => Self::End,
            _ => return None,
        })
    }
}

/// Applies a [`Motion`] to the first scrollable it meets, and only that one:
/// a code block's own horizontal scrollbar sits inside it.
struct Scroll {
    motion: Motion,
    /// The scrollable was met, whether or not it could move that way.
    met: bool,
    /// The vertical offset the scrollable reports once it has moved.
    moved: Option<f32>,
}

impl Operation for Scroll {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        if !self.met {
            operate(self);
        }
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        _translation: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        if std::mem::replace(&mut self.met, true) {
            return;
        }
        let by = |x, y| Some(operation::scrollable::AbsoluteOffset { x, y });
        let step = match self.motion {
            Motion::Lines(lines) => by(0.0, lines * LINE_STEP),
            // Nothing to see across: the key stays the application's.
            Motion::Across(_) if content.width <= bounds.width => return,
            Motion::Across(lines) => by(lines * LINE_STEP, 0.0),
            // A page keeps a line of what was on screen, so the reader
            // does not lose their place across the turn.
            Motion::Pages(pages) => by(0.0, pages * (bounds.height - LINE_STEP).max(LINE_STEP)),
            Motion::Start => {
                state.scroll_to(operation::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(0.0),
                });
                None
            }
            Motion::End => {
                state.snap_to(operation::scrollable::RelativeOffset {
                    x: None,
                    y: Some(1.0),
                });
                None
            }
        };
        if let Some(step) = step {
            state.scroll_by(step, bounds, content);
        }
        self.moved = Some(
            state
                .absolute_offset(bounds, content)
                .map_or(0.0, |offset| offset.y),
        );
    }
}

impl<Message> Widget<Message, Theme, Renderer> for KeyboardScroll<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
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
        operation.focusable(
            Some(&self.id),
            layout.bounds(),
            tree.state.downcast_mut::<State>(),
        );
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
        // A press anywhere on the document gives it the keyboard, even one a
        // link or a code block's scrollbar takes; one elsewhere takes it away.
        if let Event::Mouse(mouse::Event::ButtonPressed(_)) = event {
            let inside = cursor
                .position()
                .is_some_and(|at| layout.bounds().contains(at) && viewport.contains(at));
            tree.state.downcast_mut::<State>().focused = inside;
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
        let Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. }) = event else {
            return;
        };
        if !tree.state.downcast_ref::<State>().focused || shell.is_event_captured() {
            return;
        }
        let Some(motion) = Motion::of(key, *modifiers) else {
            return;
        };
        let mut scroll = Scroll {
            motion,
            met: false,
            moved: None,
        };
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut scroll);
        if let Some(offset) = scroll.moved {
            if let Some(on_scroll) = &self.on_scroll {
                shell.publish(on_scroll(offset));
            }
            shell.capture_event();
            shell.request_redraw();
        }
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
    use keyboard::{Key, Modifiers, key::Named};

    #[test]
    fn reading_keys_scroll_and_chords_stay_the_applications() {
        let none = Modifiers::empty();
        let key = Key::Named;
        assert_eq!(
            Motion::of(&key(Named::PageDown), none),
            Some(Motion::Pages(1.0))
        );
        assert_eq!(
            Motion::of(&key(Named::PageUp), none),
            Some(Motion::Pages(-1.0))
        );
        assert_eq!(
            Motion::of(&key(Named::ArrowDown), none),
            Some(Motion::Lines(1.0))
        );
        assert_eq!(
            Motion::of(&key(Named::ArrowUp), none),
            Some(Motion::Lines(-1.0))
        );
        assert_eq!(
            Motion::of(&Key::Character(" ".into()), none),
            Some(Motion::Pages(1.0))
        );
        assert_eq!(
            Motion::of(&Key::Character(" ".into()), Modifiers::SHIFT),
            Some(Motion::Pages(-1.0))
        );
        assert_eq!(
            Motion::of(&key(Named::ArrowRight), none),
            Some(Motion::Across(1.0))
        );
        assert_eq!(
            Motion::of(&key(Named::ArrowLeft), none),
            Some(Motion::Across(-1.0))
        );
        assert_eq!(Motion::of(&key(Named::Home), none), Some(Motion::Start));
        assert_eq!(Motion::of(&key(Named::End), none), Some(Motion::End));
        for chord in [Modifiers::CTRL, Modifiers::ALT, Modifiers::LOGO] {
            assert_eq!(Motion::of(&key(Named::Home), chord), None);
            assert_eq!(Motion::of(&key(Named::PageDown), chord), None);
        }
        assert_eq!(Motion::of(&key(Named::Tab), none), None);
        assert_eq!(Motion::of(&Key::Character("j".into()), none), None);
    }

    /// Drives a focused document through the keys a reader pages with, and
    /// checks it ignores them once a press elsewhere has taken focus away.
    #[test]
    fn a_focused_document_pages_and_an_unfocused_one_does_not() {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, widget::Tree};
        use cosmic::iced::{Point, Rectangle, Size, widget};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::with_size(Size::new(200.0, 100.0));
        let mut element: Element<'_, f32> = keyboard_scroll(
            widget::scrollable(widget::Space::new().width(200).height(1000)).height(100),
            Id::new("document"),
            |offset| offset,
        );
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut send = |tree: &mut Tree, event: Event, at: Point| {
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(at),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            messages
        };
        let press = |key| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(key),
                modified_key: Key::Named(key),
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: Modifiers::empty(),
                text: None,
                repeat: false,
            })
        };
        let inside = Point::new(50.0, 50.0);
        let click = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));

        // Not focused yet: the keys are the application's.
        assert!(send(&mut tree, press(Named::PageDown), inside).is_empty());
        send(&mut tree, click.clone(), inside);
        assert_eq!(
            send(&mut tree, press(Named::PageDown), inside),
            [100.0 - LINE_STEP]
        );
        assert_eq!(send(&mut tree, press(Named::ArrowDown), inside), [100.0]);
        // It fits across, so these stay the application's.
        assert!(send(&mut tree, press(Named::ArrowRight), inside).is_empty());
        assert_eq!(send(&mut tree, press(Named::End), inside), [900.0]);
        assert_eq!(
            send(&mut tree, press(Named::PageUp), inside),
            [900.0 - 100.0 + LINE_STEP]
        );
        assert_eq!(send(&mut tree, press(Named::Home), inside), [0.0]);

        send(&mut tree, click, Point::new(50.0, 150.0));
        assert!(send(&mut tree, press(Named::PageDown), inside).is_empty());
    }

    #[test]
    fn unreported_keyboard_scroll_updates_tracked_offset_without_messages() {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, widget::Tree};
        use cosmic::iced::{Point, Rectangle, Size, widget};
        use std::cell::Cell;

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::with_size(Size::new(200.0, 100.0));
        let seen = Cell::new(None);
        let mut element: Element<'_, ()> = crate::interaction::track_scroll_y(
            keyboard_scroll_unreported(
                widget::scrollable(widget::Space::new().width(200).height(1000)).height(100),
                Id::new("document"),
            ),
            &seen,
        );
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut send = |event: Event, at: Point| {
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(at),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            assert!(messages.is_empty(), "expected zero scroll messages");
        };
        let press = |key| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(key),
                modified_key: Key::Named(key),
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: Modifiers::empty(),
                text: None,
                repeat: false,
            })
        };
        let inside = Point::new(50.0, 50.0);
        send(
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            inside,
        );
        assert_eq!(seen.get(), Some(0.0));
        send(press(Named::PageDown), inside);
        assert_eq!(seen.get(), Some(100.0 - LINE_STEP));
        send(press(Named::ArrowDown), inside);
        assert_eq!(seen.get(), Some(100.0));
        send(press(Named::End), inside);
        assert_eq!(seen.get(), Some(900.0));
        send(press(Named::PageUp), inside);
        assert_eq!(seen.get(), Some(900.0 - 100.0 + LINE_STEP));
        send(press(Named::Home), inside);
        assert_eq!(seen.get(), Some(0.0));
    }
}
