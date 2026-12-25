//! Scrolling a page under a drag that is held past its top or bottom.

use cosmic::iced::advanced::widget::operation::Scrollable;
use cosmic::iced::advanced::widget::{Id, Operation, Tree, tree};
use cosmic::iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use cosmic::iced::{Event, Length, Point, Rectangle, Size, Vector, window};
use cosmic::{Element, Renderer, Theme};

use super::document::{edge_delta, edge_step, scroll_first};
use super::{Frame, ScopeState};

/// How much of what follows the selected text comes into view with its end,
/// which a fade or a scrollbar at the page's edge would otherwise cover.
const MARGIN: f32 = crate::design::space::XL;

/// Wraps the scrollable of a page whose text is selected in
/// [`scope`](super::scope)s, and scrolls it while a drag that selects is held
/// past its top or bottom, until the end of that scope's text is in view.
///
/// It goes around the outermost scrollable. Those inside, such as a wide
/// table's, are left where they are.
pub fn drag_scroll<'a, Message: 'a>(
    scrollable: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(DragScroll {
        content: scrollable.into(),
        from_end: false,
    })
}

/// [`drag_scroll`] for a scrollable anchored to its end, as a conversation is.
pub fn drag_scroll_from_end<'a, Message: 'a>(
    scrollable: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(DragScroll {
        content: scrollable.into(),
        from_end: true,
    })
}

struct DragScroll<'a, Message> {
    content: Element<'a, Message>,
    /// Whether the scrollable is anchored to its end.
    from_end: bool,
}

#[derive(Default)]
struct State {
    /// Whether the press that is held began a selection in here.
    dragging: bool,
    /// Where the drag has reached.
    pointer: Option<Point>,
    /// When a drag held past an edge scrolls next.
    next_scroll: Option<std::time::Instant>,
}

/// Finds the scope a drag is selecting in, and where on screen it is.
#[derive(Default)]
struct Dragged {
    frame: Frame,
    bounds: Option<Rectangle>,
}

impl Operation for Dragged {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        if self.bounds.is_none() {
            let saved = self.frame.enter();
            operate(self);
            self.frame.offset = saved;
        }
    }

    fn container(&mut self, _id: Option<&Id>, _bounds: Rectangle) {
        self.frame.entering = Vector::ZERO;
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        _content_bounds: Rectangle,
        translation: Vector,
        _state: &mut dyn Scrollable,
    ) {
        self.frame.entering = translation;
    }

    fn custom(&mut self, _id: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        if self.bounds.is_none()
            && state
                .downcast_ref::<ScopeState>()
                .is_some_and(|scope| scope.dragging)
        {
            self.bounds = Some(self.frame.bounds(bounds));
        }
    }
}

impl<Message> DragScroll<'_, Message> {
    fn dragged(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
    ) -> Option<Rectangle> {
        let mut find = Dragged::default();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut find);
        find.bounds
    }

    /// Scrolls `down`, or up when negative, as far as the scope a drag is
    /// selecting in reaches past the `visible` page. Past that there is
    /// nothing more to select, and a page that builds only what is on screen
    /// would drop the scope, and the selection with it. Returns whether it
    /// moved.
    fn scroll(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        visible: Rectangle,
        down: f32,
    ) -> bool {
        let Some(scope) = self.dragged(tree, layout, renderer) else {
            return false;
        };
        let above = scope.y - MARGIN - visible.y;
        let below = scope.y + scope.height + MARGIN - visible.y - visible.height;
        let down = down.clamp(above.min(0.0), below.max(0.0));
        scroll_first(
            &mut self.content,
            &mut tree.children[0],
            layout,
            renderer,
            self.from_end,
            |_| Vector::new(0.0, down),
        )
    }
}

impl<Message> Widget<Message, Theme, Renderer> for DragScroll<'_, Message> {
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

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        mut cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let visible = layout.bounds().intersection(viewport).unwrap_or_default();
        let pressed = matches!(
            event,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
        );
        let state = tree.state.downcast_mut::<State>();
        if pressed
            || matches!(
                event,
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
                    // A release outside the window may never arrive.
                    | Event::Window(window::Event::Unfocused)
            )
        {
            *state = State::default();
        }
        let mut delta = 0.0;
        if state.dragging {
            if let Some(point) = cursor.land().position() {
                state.pointer = Some(point);
            } else if let Some(point) = state.pointer {
                // Outside the window, the drag is still where it left.
                cursor = mouse::Cursor::Levitating(point);
            }
            delta = state
                .pointer
                .map_or(0.0, |point| edge_delta(point, visible));
        }
        // Scrolled before the content sees the frame, so that it mounts what
        // came into view and the scope selects up to it.
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            let step = edge_step(&mut state.next_scroll, delta, *now);
            let moved = step.is_some_and(|down| self.scroll(tree, layout, renderer, visible, down));
            if moved || (delta != 0.0 && step.is_none()) {
                shell.request_redraw();
            }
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
        if pressed && cursor.is_over(visible) {
            let dragging = self.dragged(tree, layout, renderer).is_some();
            tree.state.downcast_mut::<State>().dragging = dragging;
        } else if delta != 0.0 && matches!(event, Event::Mouse(mouse::Event::CursorMoved { .. })) {
            shell.request_redraw();
        }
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

/// Drags over a page drawn without a window, for the pages' own tests.
#[cfg(test)]
pub(crate) mod probe {
    use std::time::{Duration, Instant};

    use cosmic::iced::advanced::clipboard;

    use super::*;

    /// The page's height, in a window that goes on beneath it.
    pub(crate) const HEIGHT: f32 = 600.0;

    pub(crate) struct Dragging {
        renderer: Renderer,
        tree: Option<Tree>,
        start: Instant,
        frames: u32,
        primary: Primary,
    }

    /// What a page shows after an event.
    pub(crate) struct Shown {
        /// Whether it asked for another frame at once.
        pub again: bool,
        /// How far down the page is scrolled.
        pub page: f32,
        /// Whether a scrollable inside it, such as a wide table's, is scrolled.
        pub inside: bool,
    }

    /// The text last selected.
    #[derive(Default)]
    struct Primary(String);

    impl Clipboard for Primary {
        fn read_text(&self, _: clipboard::Kind, reply: Box<dyn FnOnce(Option<String>) + Send>) {
            reply(None);
        }

        fn write(&mut self, _: clipboard::Kind, contents: String) {
            self.0 = contents;
        }
    }

    /// How much of each scrollable is out of view, and how far it is scrolled.
    struct Scrolled(Vec<(f32, Vector)>);

    impl Operation for Scrolled {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }

        fn scrollable(
            &mut self,
            _id: Option<&Id>,
            bounds: Rectangle,
            content: Rectangle,
            translation: Vector,
            _state: &mut dyn Scrollable,
        ) {
            self.0.push((content.height - bounds.height, translation));
        }
    }

    impl Dragging {
        pub(crate) fn new() -> Self {
            Self {
                renderer: crate::ui_controls::accessibility_probe::headless_renderer(),
                tree: None,
                start: Instant::now(),
                frames: 0,
                primary: Primary::default(),
            }
        }

        pub(crate) fn selected(&self) -> &str {
            &self.primary.0
        }

        pub(crate) fn send<Message>(
            &mut self,
            mut page: Element<'_, Message>,
            event: Event,
            pointer: Point,
        ) -> Shown {
            let tree = self.tree.get_or_insert_with(|| Tree::new(page.as_widget()));
            tree.diff(page.as_widget_mut());
            let limits = layout::Limits::new(Size::ZERO, Size::new(900.0, HEIGHT));
            let node = page.as_widget_mut().layout(tree, &self.renderer, &limits);
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            page.as_widget_mut().update(
                tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(pointer),
                &self.renderer,
                &mut self.primary,
                &mut shell,
                &Rectangle::new(Point::ORIGIN, Size::new(900.0, HEIGHT + 200.0)),
            );
            let again = shell.redraw_request() == window::RedrawRequest::NextFrame;
            let mut scrolled = Scrolled(Vec::new());
            page.as_widget_mut()
                .operate(tree, Layout::new(&node), &self.renderer, &mut scrolled);
            scrolled.0.sort_by(|a, b| b.0.total_cmp(&a.0));
            Shown {
                again,
                page: scrolled.0[0].1.y,
                inside: scrolled.0[1..]
                    .iter()
                    .any(|(_, translation)| *translation != Vector::ZERO),
            }
        }

        pub(crate) fn redraw<Message>(
            &mut self,
            page: Element<'_, Message>,
            pointer: Point,
        ) -> Shown {
            self.frames += 1;
            let now = self.start + Duration::from_millis(16) * self.frames;
            self.send(
                page,
                Event::Window(window::Event::RedrawRequested(now)),
                pointer,
            )
        }

        /// Draws the page for as long as it asks for frames.
        pub(crate) fn settle<'a, Message>(
            &mut self,
            page: impl Fn() -> Element<'a, Message>,
            pointer: Point,
        ) -> Shown {
            for _ in 0..2_000 {
                let shown = self.redraw(page(), pointer);
                if !shown.again {
                    return shown;
                }
            }
            panic!("the page never stops asking for frames");
        }

        /// Presses at `from` and moves to `to`, with the button held.
        pub(crate) fn hold<'a, Message>(
            &mut self,
            page: impl Fn() -> Element<'a, Message>,
            from: Point,
            to: Point,
        ) {
            let press = mouse::Event::ButtonPressed(mouse::Button::Left);
            self.send(page(), Event::Mouse(press), from);
            let moved = mouse::Event::CursorMoved { position: to };
            self.send(page(), Event::Mouse(moved), to);
        }

        pub(crate) fn release<Message>(&mut self, page: Element<'_, Message>, at: Point) {
            let release = mouse::Event::ButtonReleased(mouse::Button::Left);
            self.send(page, Event::Mouse(release), at);
        }
    }
}
