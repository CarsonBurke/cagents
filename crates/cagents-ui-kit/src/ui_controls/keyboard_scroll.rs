//! A scrolled reading surface the keyboard can page through.
//!
//! [`iced`'s scrollable](cosmic::iced::widget::scrollable) answers only the
//! pointer. Wrapped in [`keyboard_scroll`], it can take keyboard focus,
//! from the application or from a press inside it, and while it has it the
//! arrow keys, Page Up and Page Down, Space, Home and End scroll it, as they
//! do a page in a browser. A read-only document, such as a rendered Markdown
//! preview, has no caret for those keys to move otherwise.
//!
//! A control inside, such as a link that Tab came to, leaves it the keys it
//! has no use for itself, besides Space, which presses the control. A text
//! field keeps them all.
//!
//! It is not a Tab stop: nothing draws its focus, so Tab moving onto it
//! would look like Tab doing nothing. Applications focus it by its id where
//! the reader arrives at the document. A page the reader arrives beside,
//! with the keyboard left elsewhere, is a [`keyboard_page`]: Tab stops on it
//! where nothing in it could scroll it instead, and it outlines itself then.

use cosmic::iced::advanced::{
    Clipboard, Layout, Renderer as _, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use cosmic::iced::{Border, Color, Event, Length, Rectangle, Size, Vector, keyboard, mouse};
use cosmic::{Element, Renderer, Theme};

use crate::design;
use crate::input_trace::EditorMarker;

/// How far an arrow key scrolls, in logical pixels: about two lines of body
/// text, as a browser steps.
const LINE_STEP: f32 = 40.0;

/// `scrollable`, which must be the content's outermost scrollable, made
/// focusable as `id`. It publishes nothing as it scrolls: pair it with
/// [`crate::interaction::track_scroll_y`] when the caller needs the live
/// offset.
pub fn keyboard_scroll<'a, Message: 'a>(
    scrollable: impl Into<Element<'a, Message>>,
    id: Id,
) -> Element<'a, Message> {
    Element::new(KeyboardScroll {
        content: scrollable.into(),
        id: Some(id),
        page: None,
    })
}

/// Let a focused control page through the scrollable around it. The
/// scrollable itself never takes focus, even on a click between controls.
pub fn scroll_with_controls<'a, Message: 'a>(
    scrollable: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(KeyboardScroll {
        content: scrollable.into(),
        id: None,
        page: None,
    })
}

/// [`keyboard_scroll`], where Tab stops on the page itself while there is more
/// of it than shows and nothing in it takes the keyboard. `label` names it to
/// a screen reader.
pub fn keyboard_page<'a, Message: 'a>(
    scrollable: impl Into<Element<'a, Message>>,
    id: Id,
    label: &'static str,
) -> Element<'a, Message> {
    Element::new(KeyboardScroll {
        content: scrollable.into(),
        id: Some(id),
        page: Some(label),
    })
}

/// Turns the page of the scrollable `id` forward or back, for keys that belong
/// to something else, such as a text field beneath it.
pub fn turn_page<Message: Send + 'static>(id: Id, forward: bool) -> cosmic::iced::Task<Message> {
    cosmic::iced::advanced::widget::operate(TurnPage { id, forward }).discard()
}

struct TurnPage {
    id: Id,
    forward: bool,
}

impl Operation for TurnPage {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        _translation: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        if id == Some(&self.id) {
            let page = page_step(bounds.height);
            let y = if self.forward { page } else { -page };
            state.scroll_by(
                operation::scrollable::AbsoluteOffset { x: 0.0, y },
                bounds,
                content,
            );
        }
    }
}

/// How far a page turns in a view `height` tall. It keeps a line of what was
/// on screen, so the reader does not lose their place across the turn.
fn page_step(height: f32) -> f32 {
    (height - LINE_STEP).max(LINE_STEP)
}

struct KeyboardScroll<'a, Message> {
    content: Element<'a, Message>,
    /// None when only the controls inside may take the keyboard.
    id: Option<Id>,
    /// The name of one that Tab can stop on.
    page: Option<&'static str>,
}

#[derive(Default)]
struct State {
    focused: bool,
    /// Whether Tab stops here, as last laid out.
    tab_stop: bool,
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
        self.tab_stop
    }
}

/// Finds whether the first scrollable has more than it shows and nothing in
/// it for Tab to stop on.
#[derive(Default)]
struct FindReach {
    overflows: Option<bool>,
    control: bool,
}

impl Operation for FindReach {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        if self.overflows != Some(false) && !self.control {
            operate(self);
        }
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        _translation: Vector,
        _state: &mut dyn operation::Scrollable,
    ) {
        // Give or take a rounded pixel.
        self.overflows
            .get_or_insert(content.height > bounds.height + 0.5);
    }

    fn focusable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        // A selection in chat text registers without an id. Other text is a
        // stop only where asked.
        self.control |= id.is_some() && state.is_focus_stop();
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

/// What inside the document has the keyboard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Inside {
    #[default]
    Nothing,
    Control,
    /// Its keys move a caret, even one that has nowhere left to go.
    Field,
}

/// Finds what inside the document has the keyboard.
#[derive(Default)]
struct FindInside {
    inside: Inside,
    /// Whether the control walked last has it. A field reports itself as a
    /// control first.
    last: bool,
}

impl FindInside {
    fn field(&mut self) {
        if self.last {
            self.inside = Inside::Field;
        }
    }
}

impl Operation for FindInside {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn focusable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        // Text pressed to select it is no control. The document has the
        // keyboard with it.
        self.last = id.is_some() && state.is_control() && state.is_focused();
        if self.last {
            self.inside = Inside::Control;
        }
    }

    fn text_input(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        _state: &mut dyn operation::TextInput,
    ) {
        self.field();
    }

    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn std::any::Any) {
        if state.is::<EditorMarker>() {
            self.field();
        }
    }
}

/// Applies a [`Motion`] to the first scrollable it meets, and only that one:
/// a code block's own horizontal scrollbar sits inside it.
struct Scroll {
    motion: Motion,
    /// A control leaves a key to the surrounding page when all of its
    /// own content is already in view.
    only_overflow: bool,
    /// The scrollable was met, whether or not it could move that way.
    met: bool,
    /// The key was the document's, whether or not it was already there.
    taken: bool,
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
        if self.only_overflow
            && !matches!(self.motion, Motion::Across(_))
            && content.height <= bounds.height + 0.5
        {
            return;
        }
        let by = |x, y| Some(operation::scrollable::AbsoluteOffset { x, y });
        let step = match self.motion {
            Motion::Lines(lines) => by(0.0, lines * LINE_STEP),
            // Nothing to see across: the key stays the application's.
            Motion::Across(_) if content.width <= bounds.width => return,
            Motion::Across(lines) => by(lines * LINE_STEP, 0.0),
            Motion::Pages(pages) => by(0.0, pages * page_step(bounds.height)),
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
        self.taken = true;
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
        let node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        if self.page.is_some() {
            let mut reach = FindReach::default();
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                Layout::new(&node),
                renderer,
                &mut reach,
            );
            tree.state.downcast_mut::<State>().tab_stop =
                reach.overflows == Some(true) && !reach.control;
        }
        node
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if let Some(id) = &self.id {
            operation.focusable(
                Some(id),
                layout.bounds(),
                tree.state.downcast_mut::<State>(),
            );
        }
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
        if self.id.is_some()
            && let Event::Mouse(mouse::Event::ButtonPressed(_)) = event
        {
            let inside = cursor
                .position()
                .is_some_and(|at| layout.bounds().contains(at) && viewport.contains(at));
            let state = tree.state.downcast_mut::<State>();
            if state.focused != inside && state.tab_stop {
                // For its outline.
                shell.request_redraw();
            }
            state.focused = inside;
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
        if shell.is_event_captured() {
            return;
        }
        let Some(motion) = Motion::of(key, *modifiers) else {
            return;
        };
        let mut find = FindInside::default();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut find);
        let scrolls = match find.inside {
            Inside::Nothing => self.id.is_some() && tree.state.downcast_ref::<State>().focused,
            // Of the keys that scroll only Space is a character.
            Inside::Control => matches!(key, keyboard::Key::Named(_)),
            Inside::Field => false,
        };
        if !scrolls {
            return;
        }
        let mut scroll = Scroll {
            motion,
            only_overflow: self.id.is_none(),
            met: false,
            taken: false,
        };
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut scroll);
        if scroll.taken {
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
        let state = tree.state.downcast_ref::<State>();
        if state.focused && state.tab_stop && !crate::interaction::pointer_pressed_last() {
            // Over the page, whose own backgrounds would cover it.
            renderer.with_layer(*viewport, |renderer| {
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: layout.bounds(),
                        border: Border {
                            color: design::focus_edge(theme),
                            width: design::BORDER_WIDTH,
                            radius: design::RADIUS_XS.into(),
                        },
                        ..Default::default()
                    },
                    Color::TRANSPARENT,
                );
            });
        }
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
        use iced_accessibility::accesskit::{Action, Node, Rect, Role};
        use iced_accessibility::{A11yNode, A11yTree};

        let content = self
            .content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor);
        let (Some(label), Some(id)) = (self.page, &self.id) else {
            return content;
        };
        let bounds = layout.bounds() - layout.virtual_offset();
        let mut node = Node::new(Role::Document);
        node.set_label(label);
        node.set_read_only();
        if tree.state.downcast_ref::<State>().tab_stop {
            node.add_action(Action::Focus);
        }
        node.set_bounds(Rect::new(
            f64::from(bounds.x),
            f64::from(bounds.y),
            f64::from(bounds.x + bounds.width),
            f64::from(bounds.y + bounds.height),
        ));
        A11yTree::node_with_child_tree(A11yNode::new(node, id.clone()), content)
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

    /// Text pressed to select it takes the keyboard for its selection to be
    /// copied, and leaves the document the keys that scroll.
    #[test]
    fn a_document_pages_once_its_text_is_pressed() {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Point, widget};
        use std::cell::Cell;

        /// Whether text has the keyboard.
        #[derive(Default)]
        struct TextFocused(bool);

        impl Operation for TextFocused {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }

            fn focusable(
                &mut self,
                _id: Option<&Id>,
                _bounds: Rectangle,
                state: &mut dyn operation::Focusable,
            ) {
                self.0 |= !state.is_control() && state.is_focused();
            }
        }

        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let seen = Cell::new(None);
        let content: Element<'_, ()> = cosmic::widget::column::with_children(vec![
            cosmic::widget::selectable_text("Words to copy").into(),
            widget::Space::new().width(200).height(1000).into(),
        ])
        .into();
        let mut ui = UserInterface::build(
            crate::interaction::track_scroll_y(
                keyboard_scroll(widget::scrollable(content).height(100), Id::new("document")),
                &seen,
            ),
            Size::new(200.0, 100.0),
            Cache::new(),
            &mut renderer,
        );
        // Of the keys that scroll, a control has a use for Space.
        let space = Key::Character(" ".into());
        for event in [
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            Event::Keyboard(keyboard::Event::KeyPressed {
                modified_key: space.clone(),
                key: space,
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: Modifiers::empty(),
                text: None,
                repeat: false,
            }),
        ] {
            let _ = ui.update(
                &[event],
                mouse::Cursor::Available(Point::new(5.0, 5.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            );
        }
        let mut text = TextFocused::default();
        ui.operate(&renderer, &mut text);
        assert!(text.0, "the text has the keyboard");
        assert_eq!(seen.get(), Some(100.0 - LINE_STEP));
    }

    /// Drives a focused document through the keys a reader pages with, and
    /// checks it ignores them once a press elsewhere has taken focus away.
    #[test]
    fn a_focused_document_pages_and_an_unfocused_one_does_not() {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, widget::Tree};
        use cosmic::iced::{Point, Rectangle, Size, widget};
        use std::cell::Cell;

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::with_size(Size::new(200.0, 100.0));
        let seen = Cell::new(None);
        let mut element: Element<'_, ()> = crate::interaction::track_scroll_y(
            keyboard_scroll(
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
        // Whether the document took the event, and where it is scrolled to.
        let mut send = |event: Event, at: Point| {
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(at),
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &viewport,
            );
            let taken = shell.is_event_captured();
            assert!(messages.is_empty(), "scrolling publishes nothing");
            (taken, seen.get().unwrap_or(0.0))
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
        assert_eq!(send(press(Named::PageDown), inside), (false, 0.0));
        send(click.clone(), inside);
        let page = 100.0 - LINE_STEP;
        assert_eq!(send(press(Named::PageDown), inside), (true, page));
        assert_eq!(send(press(Named::ArrowDown), inside), (true, 100.0));
        // It fits across, so these stay the application's.
        assert_eq!(send(press(Named::ArrowRight), inside), (false, 100.0));
        assert_eq!(send(press(Named::End), inside), (true, 900.0));
        assert_eq!(send(press(Named::PageUp), inside), (true, 900.0 - page));
        assert_eq!(send(press(Named::Home), inside), (true, 0.0));

        send(click, Point::new(50.0, 150.0));
        assert_eq!(send(press(Named::PageDown), inside), (false, 0.0));
    }

    /// Tab takes the keyboard from the document to what is in it. A link or a
    /// button there has no use for the keys that scroll, besides Space, and a
    /// field has for all of them.
    #[test]
    fn the_keys_a_control_inside_leaves_scroll_and_a_fields_do_not() {
        for controls_only in [false, true] {
            check_control_scrolling(controls_only);
        }
    }

    fn check_control_scrolling(controls_only: bool) {
        use cosmic::iced::advanced::{clipboard, widget::operation::focusable};
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use std::cell::Cell;

        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let seen = Cell::new(None);
        let content: Element<'_, ()> = cosmic::widget::column::with_children(vec![
            cosmic::widget::button::text("Open")
                .id(Id::new("control"))
                .on_press(())
                .into(),
            crate::ui_controls::field::text("Name", "a name")
                .id(Id::new("field"))
                .on_input(|_| ())
                .into(),
        ])
        .into();
        let scroll =
            cosmic::widget::scrollable(cosmic::widget::container(content).height(1000)).height(100);
        let scroll = if controls_only {
            scroll_with_controls(scroll)
        } else {
            keyboard_scroll(scroll, Id::new("document"))
        };
        let mut ui = UserInterface::build(
            crate::interaction::track_scroll_y(scroll, &seen),
            Size::new(200.0, 100.0),
            Cache::new(),
            &mut renderer,
        );
        if controls_only {
            // A click on the terms below the buttons must not move focus
            // to a control whose Escape key would refuse the request.
            let _ = ui.update(
                &[
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                ],
                mouse::Cursor::Available(cosmic::iced::Point::new(5.0, 95.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            );
            let mut find = FindInside::default();
            ui.operate(&renderer, &mut find);
            assert_eq!(find.inside, Inside::Nothing);
        }
        // Where the document is scrolled to once `key` is pressed with the
        // keyboard on `focused`.
        let mut scrolled = |focused: &'static str, key: Key| {
            ui.operate(&renderer, &mut focusable::focus::<()>(Id::new(focused)));
            let mut messages = Vec::new();
            let _ = ui.update(
                &[Event::Keyboard(keyboard::Event::KeyPressed {
                    modified_key: key.clone(),
                    key,
                    physical_key: keyboard::key::Physical::Unidentified(
                        keyboard::key::NativeCode::Unidentified,
                    ),
                    location: keyboard::Location::Standard,
                    modifiers: Modifiers::empty(),
                    text: None,
                    repeat: false,
                })],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert!(messages.is_empty(), "scrolling presses nothing");
            seen.get().unwrap_or(0.0)
        };
        let page = 100.0 - LINE_STEP;
        let mut at = 0.0;
        for (key, offset) in [
            (Named::ArrowDown, LINE_STEP),
            (Named::ArrowUp, 0.0),
            (Named::PageDown, page),
            (Named::PageUp, 0.0),
            (Named::End, 900.0),
            (Named::Home, 0.0),
        ] {
            let key = Key::Named(key);
            for elsewhere in ["another pane's", "field"] {
                assert_eq!(scrolled(elsewhere, key.clone()), at, "{elsewhere}: {key:?}");
            }
            assert_eq!(scrolled("control", key.clone()), offset, "{key:?}");
            at = offset;
        }
        let space = Key::Character(" ".into());
        assert_eq!(scrolled("control", space.clone()), 0.0);
        assert_eq!(
            scrolled("document", space),
            if controls_only { 0.0 } else { page }
        );
    }
}
