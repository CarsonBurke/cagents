//! Reusable, accessible pane splitter.
//!
//! The widget owns only transient gesture state. Pane width and persistence
//! remain with the caller, so the same splitter can resize either edge without
//! duplicating event handling or performing I/O from the view.

use std::borrow::Cow;

use cosmic::iced::advanced::Renderer as _;
use cosmic::{
    Element, Renderer, Theme,
    iced::{
        Border, Color, Event, Length, Rectangle, Shadow, Size,
        advanced::{
            Clipboard, Layout, Shell, Widget, layout, mouse, renderer,
            widget::{Operation, Tree, operation, tree},
        },
        id::Id,
        keyboard, window,
    },
};

use crate::input_trace::HIGHLIGHT_DWELL;

/// Only the shared rule participates in layout; the pointer target overlaps it.
pub const WIDTH: f32 = crate::design::BORDER_WIDTH;
const HIT_WIDTH: f32 = 8.0;
pub const KEYBOARD_STEP: f32 = 16.0;
/// How much further than where it closed a pane is dragged before it opens
/// again, so a pointer resting there doesn't open and close it.
const REOPEN_TRAVEL: f32 = 16.0;

/// The pane edge occupied by the splitter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    /// The splitter is after the pane; moving right grows the pane.
    Trailing,
    /// The splitter is before the pane; moving left grows the pane.
    Leading,
}

/// How dragging a pane well past its narrowest closes it; see
/// [`Splitter::closes`].
struct Closing<'a, Message> {
    closed: bool,
    /// How wide the closed pane is drawn.
    closed_width: f32,
    /// The pane closes once the pointer asks for less than this.
    below: f32,
    on_close: Box<dyn Fn(bool) -> Message + 'a>,
}

pub struct Splitter<'a, Message> {
    width: f32,
    default_width: f32,
    min: f32,
    max: f32,
    edge: Edge,
    modal_open: bool,
    /// Whether it draws its rule while nothing hovers, focuses or drags it.
    rule_at_rest: bool,
    hit_width: f32,
    /// Whether the pointer is taken past the rule only, not before it.
    hit_after: bool,
    id: Id,
    label: Cow<'a, str>,
    on_resize: Box<dyn Fn(f32) -> Message + 'a>,
    on_finish: Box<dyn Fn() -> Message + 'a>,
    closing: Option<Closing<'a, Message>>,
}

impl<'a, Message: 'a> Splitter<'a, Message> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: Id,
        label: impl Into<Cow<'a, str>>,
        width: f32,
        min: f32,
        max: f32,
        edge: Edge,
        modal_open: bool,
        on_resize: impl Fn(f32) -> Message + 'a,
        on_finish: impl Fn() -> Message + 'a,
    ) -> Self {
        debug_assert!(min.is_finite() && max.is_finite() && min <= max);
        Self {
            width: clamp(width, min, max),
            default_width: clamp(width, min, max),
            min,
            max,
            edge,
            modal_open,
            rule_at_rest: true,
            hit_width: HIT_WIDTH,
            hit_after: false,
            id,
            label: label.into(),
            on_resize: Box::new(on_resize),
            on_finish: Box::new(on_finish),
            closing: None,
        }
    }

    /// Lets a drag close the pane and open it again. Dragged past its
    /// narrowest, the pane stays that wide until the pointer asks for less
    /// than `below`, then closes, and dragged back it opens, all in one
    /// gesture. `on_close` is told which. Closing first puts back the width
    /// the pane had when the drag began, so that is the width it reopens
    /// with.
    ///
    /// `closed` says whether it is closed now, drawn `closed_width` wide; the
    /// splitter's own width is then the one it reopens with. The keyboard
    /// opens a closed pane but never closes one: it stops at the narrowest.
    pub fn closes(
        mut self,
        closed: bool,
        closed_width: f32,
        below: f32,
        on_close: impl Fn(bool) -> Message + 'a,
    ) -> Self {
        debug_assert!(closed_width < below && below + REOPEN_TRAVEL <= self.min);
        self.closing = Some(Closing {
            closed,
            closed_width,
            below,
            on_close: Box::new(on_close),
        });
        self
    }

    /// Draws nothing at rest, for an edge the surfaces either side already
    /// tell apart by their fills. Hovering, focusing or dragging it still
    /// shows where it is.
    pub fn quiet(mut self) -> Self {
        self.rule_at_rest = false;
        self
    }

    /// Takes the pointer across a gap this wide, if that is more than usual.
    pub fn across(mut self, gap: f32) -> Self {
        self.hit_width = gap.max(HIT_WIDTH);
        self
    }

    /// Takes the pointer on the rule and past it, leaving what comes before
    /// it, such as a scrollbar, its own presses.
    pub fn after_rule(mut self) -> Self {
        self.hit_after = true;
        self
    }

    pub fn default_width(mut self, width: f32) -> Self {
        self.default_width = clamp(width, self.min, self.max);
        self
    }

    fn hit_bounds(&self, bounds: Rectangle) -> Rectangle {
        Rectangle {
            x: if self.hit_after {
                bounds.x
            } else {
                bounds.center_x() - self.hit_width / 2.0
            },
            width: self.hit_width,
            ..bounds
        }
    }

    fn resize(&self, width: f32) -> Message {
        (self.on_resize)(clamp(width, self.min, self.max))
    }

    /// Whether the pane is closed now.
    fn is_closed(&self) -> bool {
        self.closing.as_ref().is_some_and(|closing| closing.closed)
    }

    /// Opens the pane, or closes it, if it can be.
    fn set_closed(&self, closed: bool, shell: &mut Shell<'_, Message>) {
        if let Some(closing) = &self.closing {
            shell.publish((closing.on_close)(closed));
        }
    }

    /// Resizes to `width` for the keyboard or an accessibility action, which
    /// open a closed pane instead of growing it.
    fn step(&self, delta: f32, shell: &mut Shell<'_, Message>) {
        if !self.is_closed() {
            shell.publish(self.resize(self.width + delta));
        } else if delta > 0.0 {
            self.set_closed(false, shell);
        }
    }

    /// Takes a drag that now asks for `width`, closing the pane or opening it
    /// again on the way.
    fn drag_to(&self, drag: &mut ResizeOrigin, width: f32, shell: &mut Shell<'_, Message>) {
        if let Some(closing) = &self.closing {
            if !drag.closed && width < closing.below {
                drag.closed = true;
                shell.publish(self.resize(drag.width));
                self.set_closed(true, shell);
                return;
            }
            if drag.closed {
                if width < closing.below + REOPEN_TRAVEL {
                    return;
                }
                drag.closed = false;
                self.set_closed(false, shell);
            }
        }
        shell.publish(self.resize(width));
    }

    fn pointer_delta(self_edge: Edge, start: f32, current: f32) -> f32 {
        match self_edge {
            Edge::Trailing => current - start,
            Edge::Leading => start - current,
        }
    }

    /// Applies one event to the resize gesture, keyboard focus and
    /// accessibility actions.
    fn handle(
        &self,
        state: &mut SplitterState,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
        shell: &mut Shell<'_, Message>,
    ) {
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) if !self.modal_open => {
                // A press only drags. Taking the keyboard would leave the
                // arrow keys here while letters still went to the composer.
                state.is_focused = false;
                if let Some(position) = cursor.position_over(bounds) {
                    crate::input_trace::mark_press_on_resize_handle();
                    let now = std::time::Instant::now();
                    if state.last_click.take().is_some_and(|previous| {
                        now.duration_since(previous) <= std::time::Duration::from_millis(400)
                    }) {
                        state.drag = None;
                        if self.is_closed() {
                            self.set_closed(false, shell);
                        }
                        shell.publish(self.resize(self.default_width));
                        shell.publish((self.on_finish)());
                        shell.capture_event();
                        return;
                    }
                    state.last_click = Some(now);
                    let closed = self.closing.as_ref().filter(|closing| closing.closed);
                    state.drag = Some(ResizeOrigin {
                        pointer_x: position.x,
                        drawn: closed.map_or(self.width, |closing| closing.closed_width),
                        width: self.width,
                        began_closed: closed.is_some(),
                        closed: closed.is_some(),
                    });
                    shell.capture_event();
                }
            }
            Event::Mouse(mouse::Event::CursorMoved { position }) => {
                if let Some(width) = state.dragged_width(self.edge, position.x)
                    && let Some(drag) = &mut state.drag
                {
                    state.last_click = None;
                    self.drag_to(drag, width, shell);
                    shell.capture_event();
                }
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                if state.finish_drag() {
                    shell.publish((self.on_finish)());
                    shell.capture_event();
                }
            }
            Event::Window(window::Event::Unfocused) => {
                let dragging = state.finish_drag();
                let keyboard_gesture = state.finish_keyboard_gesture(true);
                if dragging || keyboard_gesture {
                    shell.publish((self.on_finish)());
                }
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Escape),
                ..
            }) if state.drag.is_some() => {
                let origin = state.drag.take().expect("active resize gesture");
                shell.publish(self.resize(origin.width));
                if origin.closed != origin.began_closed {
                    self.set_closed(origin.began_closed, shell);
                }
                shell.publish((self.on_finish)());
                shell.capture_event();
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                modifiers,
                repeat: _,
                ..
            }) if state.is_focused && !self.modal_open && !chorded(*modifiers) => {
                if let Some(delta) = state.keyboard_resize(self.keyboard_delta(key)) {
                    self.step(delta, shell);
                    shell.capture_event();
                }
            }
            Event::Keyboard(keyboard::Event::KeyReleased { key, .. }) if state.keyboard_gesture => {
                if state.finish_keyboard_gesture(self.keyboard_delta(key).is_some()) {
                    shell.publish((self.on_finish)());
                    shell.capture_event();
                }
            }
            Event::A11y(id, request) if *id == self.id => {
                use iced_accessibility::accesskit::Action;
                match request.action {
                    Action::Focus => state.is_focused = true,
                    Action::Blur => state.is_focused = false,
                    Action::Increment if !self.modal_open => {
                        self.step(KEYBOARD_STEP, shell);
                        shell.publish((self.on_finish)());
                    }
                    Action::Decrement if !self.modal_open => {
                        self.step(-KEYBOARD_STEP, shell);
                        shell.publish((self.on_finish)());
                    }
                    _ => {}
                }
                shell.capture_event();
            }
            _ => {}
        }
    }

    fn keyboard_delta(&self, key: &keyboard::Key) -> Option<f32> {
        let physical = match key {
            keyboard::Key::Named(keyboard::key::Named::ArrowLeft) => -KEYBOARD_STEP,
            keyboard::Key::Named(keyboard::key::Named::ArrowRight) => KEYBOARD_STEP,
            _ => return None,
        };
        Some(match self.edge {
            Edge::Trailing => physical,
            Edge::Leading => -physical,
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct ResizeOrigin {
    pointer_x: f32,
    /// How wide the pane was drawn, which the pointer's travel adds to.
    drawn: f32,
    /// How wide the pane was, or would be once open.
    width: f32,
    began_closed: bool,
    /// Whether the drag has the pane closed now.
    closed: bool,
}

#[derive(Debug, Default)]
struct SplitterState {
    drag: Option<ResizeOrigin>,
    /// Since when the pointer has been over the hit target, or `None` while
    /// it is elsewhere. The rule is repainted when this starts, ends, or has
    /// lasted [`HIGHLIGHT_DWELL`], not on every pointer move.
    hovered_since: Option<std::time::Instant>,
    /// Whether the pointer has rested on the hit target for
    /// [`HIGHLIGHT_DWELL`]: only then does the rule light up and the resize
    /// cursor appear. A press resizes at once either way.
    hover_shown: bool,
    /// Whether this handle last reported the pointer to be over it.
    marked: bool,
    is_focused: bool,
    keyboard_gesture: bool,
    last_click: Option<std::time::Instant>,
}

impl SplitterState {
    fn dragged_width(&self, edge: Edge, pointer_x: f32) -> Option<f32> {
        self.drag.map(|origin| {
            origin.drawn + Splitter::<()>::pointer_delta(edge, origin.pointer_x, pointer_x)
        })
    }

    fn finish_drag(&mut self) -> bool {
        self.drag.take().is_some()
    }

    fn keyboard_resize(&mut self, delta: Option<f32>) -> Option<f32> {
        if delta.is_some() {
            self.keyboard_gesture = true;
        }
        delta
    }

    fn finish_keyboard_gesture(&mut self, resize_key: bool) -> bool {
        resize_key && std::mem::take(&mut self.keyboard_gesture)
    }
}

impl operation::Focusable for SplitterState {
    fn is_focused(&self) -> bool {
        self.is_focused
    }

    fn focus(&mut self) {
        self.is_focused = true;
    }

    fn unfocus(&mut self) {
        self.is_focused = false;
    }
}

fn clamp(width: f32, min: f32, max: f32) -> f32 {
    if width.is_finite() {
        width.clamp(min, max)
    } else {
        min
    }
}

fn chorded(modifiers: keyboard::Modifiers) -> bool {
    modifiers.control() || modifiers.alt() || modifiers.shift() || modifiers.logo()
}

impl<'view, Message: 'view> Widget<Message, Theme, Renderer> for Splitter<'view, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<SplitterState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(SplitterState::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(WIDTH), Length::Fill)
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::atomic(limits, WIDTH, Length::Fill)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.focusable(
            Some(&self.id),
            layout.bounds(),
            tree.state.downcast_mut::<SplitterState>(),
        );
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let bounds = self.hit_bounds(layout.bounds());
        let state = tree.state.downcast_mut::<SplitterState>();
        let hovered = !self.modal_open && cursor.is_over(bounds);
        match event {
            Event::Mouse(mouse::Event::CursorMoved { .. } | mouse::Event::CursorLeft) => {
                state.marked = hovered;
                if hovered {
                    crate::input_trace::mark_on_resize_handle();
                    if state.hovered_since.is_none() {
                        let now = std::time::Instant::now();
                        state.hovered_since = Some(now);
                        shell.request_redraw_at(now + HIGHLIGHT_DWELL);
                    }
                } else if state.hovered_since.take().is_some()
                    && std::mem::take(&mut state.hover_shown)
                {
                    shell.request_redraw();
                }
            }
            // The frame about to be drawn paints from the cursor, so record
            // what it will show: a splitter that moved under a still pointer
            // is then repainted when the pointer leaves it.
            Event::Window(window::Event::RedrawRequested(now)) => {
                if hovered {
                    crate::input_trace::mark_on_resize_handle();
                } else if state.marked {
                    crate::input_trace::unmark_on_resize_handle();
                }
                state.marked = hovered;
                if !hovered {
                    state.hovered_since = None;
                    state.hover_shown = false;
                } else if let Some(since) = state.hovered_since {
                    let due = since + HIGHLIGHT_DWELL;
                    state.hover_shown = *now >= due;
                    if !state.hover_shown {
                        shell.request_redraw_at(due);
                    }
                }
            }
            _ => {}
        }
        let was_focused = state.is_focused;
        self.handle(state, event, bounds, cursor, shell);
        if state.is_focused != was_focused {
            shell.request_redraw();
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        let state = tree.state.downcast_ref::<SplitterState>();
        if state.drag.is_some()
            || (!self.modal_open
                && state.hover_shown
                && cursor.is_over(self.hit_bounds(layout.bounds())))
        {
            mouse::Interaction::ResizingHorizontally
        } else {
            mouse::Interaction::default()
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
        if !layout.bounds().intersects(viewport) {
            return;
        }
        let scale = style.scale_factor as f32;
        let mut bounds = crate::separator::physical_bounds(
            layout.bounds(),
            layout.virtual_offset(),
            scale,
            crate::separator::Axis::Vertical,
            self.edge == Edge::Trailing,
        );
        // The same rule every separator paints (`design::rule`): the
        // component-level divider and pre-compositing against the window
        // background both rendered a brighter, stronger line than every
        // sibling border.
        let state = tree.state.downcast_ref::<SplitterState>();
        let active = !self.modal_open
            && (state.drag.is_some()
                || (state.hover_shown && cursor.is_over(self.hit_bounds(layout.bounds()))));
        let keyboard_focused = state.is_focused && !crate::interaction::pointer_pressed_last();
        let color: Color = if active || keyboard_focused {
            crate::design::focus_edge(theme)
        } else if self.rule_at_rest {
            crate::design::rule(theme)
        } else {
            return;
        };
        if active {
            bounds.x -= 1.0;
            bounds.width = 3.0;
        }
        renderer.fill_quad(
            renderer::Quad {
                bounds,
                border: Border::default(),
                shadow: Shadow::default(),
                snap: false,
            },
            cosmic::iced::Background::Color(color),
        );
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        _state: &Tree,
        _cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        use iced_accessibility::accesskit::{Action, Node, Rect, Role};

        let Rectangle {
            x,
            y,
            width,
            height,
        } = layout.bounds() - layout.virtual_offset();
        let mut node = Node::new(Role::Splitter);
        node.add_action(Action::Focus);
        node.add_action(Action::Increment);
        node.add_action(Action::Decrement);
        node.set_bounds(Rect::new(
            f64::from(x),
            f64::from(y),
            f64::from(x + width),
            f64::from(y + height),
        ));
        node.set_label(self.label.as_ref());
        node.set_numeric_value(f64::from(self.width));
        node.set_min_numeric_value(f64::from(self.min));
        node.set_max_numeric_value(f64::from(self.max));
        node.set_numeric_value_step(f64::from(KEYBOARD_STEP));
        iced_accessibility::A11yTree::leaf(node, self.id.clone())
    }

    fn id(&self) -> Option<Id> {
        Some(self.id.clone())
    }

    fn set_id(&mut self, id: Id) {
        self.id = id;
    }
}

impl<'a, Message: 'a> From<Splitter<'a, Message>> for Element<'a, Message> {
    fn from(splitter: Splitter<'a, Message>) -> Self {
        Self::new(splitter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::{
        Font, Pixels, Point,
        advanced::{Layout, clipboard, layout, mouse, renderer::Headless, widget::Tree},
    };
    use iced_accessibility::accesskit::{Action, Role};

    #[test]
    fn fractional_scroll_keeps_a_complete_separator_pixel_inside_the_pane_clip() {
        let mut renderer = headless_renderer();
        let theme = Theme::default();
        for scale in [1.0_f32, 1.25, 1.5, 2.0] {
            for offset in [0.125, 0.5, 0.875] {
                let mut splitter = element(Edge::Trailing);
                let mut tree = Tree::new(&splitter);
                let node = splitter
                    .as_widget_mut()
                    .layout(
                        &mut tree,
                        &renderer,
                        &layout::Limits::new(Size::ZERO, Size::new(WIDTH, 80.0)),
                    )
                    .move_to(Point::new(220.0 - WIDTH, 0.0));
                let viewport =
                    Rectangle::new(Point::new(offset, 0.0), Size::new(220.0 - offset, 80.0));
                renderer.reset(Rectangle::with_size(Size::new(400.0, 80.0)));
                renderer.with_layer(
                    Rectangle::with_size(Size::new(220.0 - offset, 80.0)),
                    |renderer| {
                        renderer.with_translation(
                            cosmic::iced::Vector::new(-offset, 0.0),
                            |renderer| {
                                splitter.as_widget().draw(
                                    &tree,
                                    renderer,
                                    &theme,
                                    &renderer::Style {
                                        scale_factor: scale as f64,
                                        ..Default::default()
                                    },
                                    Layout::new(&node).with_virtual_offset(
                                        cosmic::iced::Vector::new(offset, 0.0),
                                    ),
                                    mouse::Cursor::Unavailable,
                                    &viewport,
                                )
                            },
                        )
                    },
                );
                let size = Size::new((400.0 * scale) as u32, (80.0 * scale) as u32);
                let pixels =
                    renderer.screenshot(size, scale, cosmic::iced::Color::from_rgb(1.0, 0.0, 1.0));
                let x = ((220.0 - offset) * scale).floor() as usize - 1;
                let y = (40.0 * scale) as usize;
                let pixel = (y * size.width as usize + x) * 4;
                assert_ne!(
                    &pixels[pixel..pixel + 3],
                    &[255, 0, 255],
                    "scale={scale}, offset={offset}"
                );
            }
        }
    }

    #[derive(Debug, Clone, PartialEq)]
    enum Message {
        Resize(f32),
        Closed(bool),
        Finished,
    }

    /// A pane that closes to a 50 pixel rail, and what its splitter told it.
    struct ClosingPane {
        width: f32,
        closed: bool,
        tree: Tree,
        renderer: Renderer,
    }

    impl ClosingPane {
        fn new(width: f32, closed: bool) -> Self {
            Self {
                width,
                closed,
                tree: Tree::new(Self::splitter(width, closed)),
                renderer: headless_renderer(),
            }
        }

        fn splitter(width: f32, closed: bool) -> Element<'static, Message> {
            Splitter::new(
                Id::new("test.splitter"),
                "Resize test pane",
                width,
                180.0,
                420.0,
                Edge::Trailing,
                false,
                Message::Resize,
                || Message::Finished,
            )
            .default_width(260.0)
            .closes(closed, 50.0, 110.0, Message::Closed)
            .into()
        }

        /// Sends one event with the pointer at `x`, and applies what the
        /// splitter publishes as the app does.
        fn send(&mut self, event: &Event, x: f32) -> Vec<Message> {
            let size = Size::new(WIDTH, 480.0);
            let mut element = Self::splitter(self.width, self.closed);
            element.as_widget_mut().diff(&mut self.tree);
            let node = element.as_widget_mut().layout(
                &mut self.tree,
                &self.renderer,
                &layout::Limits::new(Size::ZERO, size),
            );
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut self.tree,
                event,
                Layout::new(&node),
                mouse::Cursor::Available(Point::new(x, 120.0)),
                &self.renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &Rectangle::with_size(size),
            );
            for message in &messages {
                match message {
                    Message::Resize(width) => self.width = *width,
                    Message::Closed(closed) => self.closed = *closed,
                    Message::Finished => {}
                }
            }
            messages
        }

        fn press(&mut self) {
            self.send(
                &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                0.0,
            );
        }

        fn drag(&mut self, x: f32) -> Vec<Message> {
            self.send(
                &Event::Mouse(mouse::Event::CursorMoved {
                    position: Point::new(x, 120.0),
                }),
                x,
            )
        }

        fn release(&mut self, x: f32) -> Vec<Message> {
            self.send(
                &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                x,
            )
        }
    }

    #[test]
    fn a_drag_past_the_narrowest_closes_the_pane_and_one_back_opens_it() {
        let mut pane = ClosingPane::new(300.0, false);
        pane.press();
        assert_eq!(pane.drag(-100.0), vec![Message::Resize(200.0)]);
        // Past the narrowest it holds there until the pointer is well past.
        assert_eq!(pane.drag(-185.0), vec![Message::Resize(180.0)]);
        assert_eq!(
            pane.drag(-195.0),
            vec![Message::Resize(300.0), Message::Closed(true)],
            "closed, it keeps the width it had to reopen with"
        );
        assert_eq!(pane.drag(-185.0), Vec::new(), "a small move back keeps it");
        assert_eq!(
            pane.drag(-170.0),
            vec![Message::Closed(false), Message::Resize(180.0)]
        );
        assert_eq!(pane.drag(-20.0), vec![Message::Resize(280.0)]);
        assert_eq!(pane.release(-20.0), vec![Message::Finished]);
        assert_eq!((pane.width, pane.closed), (280.0, false));
    }

    #[test]
    fn a_closed_pane_is_dragged_open_from_its_rail() {
        let mut pane = ClosingPane::new(300.0, true);
        pane.press();
        assert_eq!(pane.drag(40.0), Vec::new());
        assert_eq!(
            pane.drag(150.0),
            vec![Message::Closed(false), Message::Resize(200.0)]
        );
        // Closed again in the same drag, it reopens with the width it had.
        pane.drag(10.0);
        assert_eq!(pane.release(10.0), vec![Message::Finished]);
        assert_eq!((pane.width, pane.closed), (300.0, true));
    }

    #[test]
    fn escape_undoes_a_drag_that_closed_the_pane() {
        let escape = keyboard::Key::Named(keyboard::key::Named::Escape);
        let escape = Event::Keyboard(keyboard::Event::KeyPressed {
            key: escape.clone(),
            modified_key: escape,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        for closed in [false, true] {
            let mut pane = ClosingPane::new(300.0, closed);
            pane.press();
            pane.drag(if closed { 200.0 } else { -260.0 });
            assert_ne!(pane.closed, closed);
            pane.send(&escape, 0.0);
            assert_eq!((pane.width, pane.closed), (300.0, closed));
        }
    }

    #[test]
    fn the_keyboard_and_a_double_click_open_a_closed_pane() {
        let mut pane = ClosingPane::new(300.0, true);
        pane.tree.state.downcast_mut::<SplitterState>().is_focused = true;
        assert_eq!(
            pane.send(&arrow_event(Some(false)), 0.0),
            vec![Message::Closed(false)]
        );
        let mut pane = ClosingPane::new(300.0, true);
        pane.press();
        pane.release(0.0);
        pane.press();
        assert_eq!((pane.width, pane.closed), (260.0, false));
    }

    fn element(edge: Edge) -> Element<'static, Message> {
        Splitter::new(
            Id::new("test.splitter"),
            "Resize test pane",
            360.0,
            320.0,
            420.0,
            edge,
            false,
            Message::Resize,
            || Message::Finished,
        )
        .into()
    }

    fn headless_renderer() -> Renderer {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(<Renderer as Headless>::new(
                Font::DEFAULT,
                Pixels::from(16),
                Some("tiny-skia"),
            ))
            .expect("create a headless splitter renderer")
    }

    fn arrow_event(repeat: Option<bool>) -> Event {
        let key = keyboard::Key::Named(keyboard::key::Named::ArrowRight);
        let physical_key = keyboard::key::Physical::Code(keyboard::key::Code::ArrowRight);
        let event = match repeat {
            Some(repeat) => keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key,
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat,
            },
            None => keyboard::Event::KeyReleased {
                key: key.clone(),
                modified_key: key,
                physical_key,
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
            },
        };
        Event::Keyboard(event)
    }

    fn dispatch_event(
        width: f32,
        event: &Event,
        cursor: mouse::Cursor,
        tree: &mut Tree,
        renderer: &Renderer,
    ) -> Vec<Message> {
        let size = Size::new(WIDTH, 480.0);
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        let viewport = Rectangle::with_size(size);

        // Rebuild the widget with the width the application accepted from the
        // preceding event while preserving its real tree state across repeats.
        let mut element: Element<'static, Message> = Splitter::new(
            Id::new("test.splitter"),
            "Resize test pane",
            width,
            320.0,
            420.0,
            Edge::Trailing,
            false,
            Message::Resize,
            || Message::Finished,
        )
        .into();
        element.as_widget_mut().diff(tree);
        let node =
            element
                .as_widget_mut()
                .layout(tree, renderer, &layout::Limits::new(Size::ZERO, size));
        element.as_widget_mut().update(
            tree,
            event,
            Layout::new(&node),
            cursor,
            renderer,
            &mut clipboard,
            &mut shell,
            &viewport,
        );
        messages
    }

    #[test]
    fn pointer_travel_grows_the_pane_from_either_edge() {
        assert_eq!(
            Splitter::<Message>::pointer_delta(Edge::Trailing, 600.0, 640.0),
            40.0
        );
        assert_eq!(
            Splitter::<Message>::pointer_delta(Edge::Leading, 600.0, 560.0),
            40.0
        );
    }

    #[test]
    fn pointer_drag_tracks_one_origin_and_finishes_once() {
        let mut state = SplitterState {
            drag: Some(ResizeOrigin {
                pointer_x: 600.0,
                drawn: 360.0,
                width: 360.0,
                began_closed: false,
                closed: false,
            }),
            ..SplitterState::default()
        };
        assert_eq!(state.dragged_width(Edge::Leading, 560.0), Some(400.0));
        assert_eq!(state.dragged_width(Edge::Leading, 640.0), Some(320.0));
        assert_eq!(state.dragged_width(Edge::Leading, 600.0), Some(360.0));
        assert!(state.finish_drag());
        assert!(!state.finish_drag());
        assert_eq!(state.dragged_width(Edge::Leading, 560.0), None);
    }

    #[test]
    fn keyboard_direction_tracks_the_physical_splitter_edge() {
        let trailing = Splitter::new(
            Id::new("trailing"),
            "trailing",
            360.0,
            320.0,
            420.0,
            Edge::Trailing,
            false,
            Message::Resize,
            || Message::Finished,
        );
        let leading = Splitter::new(
            Id::new("leading"),
            "leading",
            360.0,
            320.0,
            420.0,
            Edge::Leading,
            false,
            Message::Resize,
            || Message::Finished,
        );
        let right = keyboard::Key::Named(keyboard::key::Named::ArrowRight);
        assert_eq!(trailing.keyboard_delta(&right), Some(KEYBOARD_STEP));
        assert_eq!(leading.keyboard_delta(&right), Some(-KEYBOARD_STEP));
    }

    #[test]
    fn single_and_repeated_keyboard_gestures_publish_each_resize_and_finish_once_at_release() {
        let renderer = headless_renderer();
        for repeats in [0, 3] {
            let initial = element(Edge::Trailing);
            let mut tree = Tree::new(&initial);
            tree.state.downcast_mut::<SplitterState>().is_focused = true;
            let mut width = 360.0;
            let mut resize_publications = 0;
            let mut finish_publications = 0;

            for event in std::iter::once(arrow_event(Some(false)))
                .chain((0..repeats).map(|_| arrow_event(Some(true))))
            {
                let messages = dispatch_event(
                    width,
                    &event,
                    mouse::Cursor::Unavailable,
                    &mut tree,
                    &renderer,
                );
                assert_eq!(messages.len(), 1, "every press must publish one resize");
                match &messages[0] {
                    Message::Resize(next) => {
                        width = *next;
                        resize_publications += 1;
                    }
                    other => panic!("keyboard resize published {other:?} before key release"),
                }
            }

            for message in dispatch_event(
                width,
                &arrow_event(None),
                mouse::Cursor::Unavailable,
                &mut tree,
                &renderer,
            ) {
                match message {
                    Message::Finished => finish_publications += 1,
                    other => panic!("key release published an extra {other:?}"),
                }
            }
            finish_publications += dispatch_event(
                width,
                &arrow_event(None),
                mouse::Cursor::Unavailable,
                &mut tree,
                &renderer,
            )
            .into_iter()
            .filter(|message| matches!(message, Message::Finished))
            .count();

            assert_eq!(resize_publications, repeats + 1);
            assert_eq!(finish_publications, 1);
            assert_eq!(
                width,
                (360.0 + KEYBOARD_STEP * (repeats + 1) as f32).min(420.0)
            );
        }
    }

    #[test]
    fn pointer_drag_widget_events_publish_live_resizes_and_one_finish() {
        let renderer = headless_renderer();
        let initial = element(Edge::Trailing);
        let mut tree = Tree::new(&initial);
        let mut width = 360.0;
        let start = Point::new(2.0, 120.0);

        assert!(
            dispatch_event(
                width,
                &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                mouse::Cursor::Available(start),
                &mut tree,
                &renderer,
            )
            .is_empty()
        );

        let moved = dispatch_event(
            width,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(50.0, 120.0),
            }),
            mouse::Cursor::Available(Point::new(50.0, 120.0)),
            &mut tree,
            &renderer,
        );
        assert_eq!(moved, vec![Message::Resize(408.0)]);
        width = 408.0;

        assert_eq!(
            dispatch_event(
                width,
                &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                mouse::Cursor::Available(Point::new(50.0, 120.0)),
                &mut tree,
                &renderer,
            ),
            vec![Message::Finished]
        );
        assert!(
            dispatch_event(
                width,
                &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                mouse::Cursor::Available(Point::new(50.0, 120.0)),
                &mut tree,
                &renderer,
            )
            .is_empty()
        );
    }

    /// Pressed, it would otherwise hold the arrow keys while letters still
    /// went to the composer beside it.
    #[test]
    fn dragging_leaves_the_arrow_keys_to_the_pane() {
        let renderer = headless_renderer();
        let mut tree = Tree::new(element(Edge::Trailing));
        // Reached with Tab, a press lets go of it too.
        tree.state.downcast_mut::<SplitterState>().is_focused = true;
        let cursor = mouse::Cursor::Available(Point::new(2.0, 120.0));
        for event in [
            mouse::Event::ButtonPressed(mouse::Button::Left),
            mouse::Event::ButtonReleased(mouse::Button::Left),
        ] {
            dispatch_event(360.0, &Event::Mouse(event), cursor, &mut tree, &renderer);
        }
        assert!(
            dispatch_event(
                360.0,
                &arrow_event(Some(false)),
                cursor,
                &mut tree,
                &renderer
            )
            .is_empty()
        );
    }

    fn interaction(tree: &Tree, cursor: mouse::Cursor, renderer: &Renderer) -> mouse::Interaction {
        let size = Size::new(WIDTH, 480.0);
        let mut element = element(Edge::Trailing);
        let mut layout_tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut layout_tree,
            renderer,
            &layout::Limits::new(Size::ZERO, size),
        );
        element.as_widget().mouse_interaction(
            tree,
            Layout::new(&node),
            cursor,
            &Rectangle::with_size(size),
            renderer,
        )
    }

    #[test]
    fn passing_over_the_handle_shows_nothing_until_the_pointer_rests() {
        let renderer = headless_renderer();
        let initial = element(Edge::Trailing);
        let mut tree = Tree::new(&initial);
        let over = mouse::Cursor::Available(Point::new(2.0, 120.0));
        let entered = std::time::Instant::now();
        dispatch_event(
            360.0,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(2.0, 120.0),
            }),
            over,
            &mut tree,
            &renderer,
        );
        assert!(crate::input_trace::on_resize_handle());
        dispatch_event(
            360.0,
            &Event::Window(window::Event::RedrawRequested(entered)),
            over,
            &mut tree,
            &renderer,
        );
        assert_eq!(
            interaction(&tree, over, &renderer),
            mouse::Interaction::default(),
            "no resize cursor while passing over"
        );
        dispatch_event(
            360.0,
            &Event::Window(window::Event::RedrawRequested(
                entered + HIGHLIGHT_DWELL + std::time::Duration::from_millis(10),
            )),
            over,
            &mut tree,
            &renderer,
        );
        assert_eq!(
            interaction(&tree, over, &renderer),
            mouse::Interaction::ResizingHorizontally
        );

        // Pressing straight away still begins resizing.
        let mut tree = Tree::new(&initial);
        dispatch_event(
            360.0,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            over,
            &mut tree,
            &renderer,
        );
        assert_eq!(
            dispatch_event(
                360.0,
                &Event::Mouse(mouse::Event::CursorMoved {
                    position: Point::new(12.0, 120.0),
                }),
                mouse::Cursor::Available(Point::new(12.0, 120.0)),
                &mut tree,
                &renderer,
            ),
            vec![Message::Resize(370.0)]
        );
        assert_eq!(
            interaction(
                &tree,
                mouse::Cursor::Available(Point::new(12.0, 120.0)),
                &renderer
            ),
            mouse::Interaction::ResizingHorizontally
        );
    }

    #[test]
    fn splitter_exposes_focus_and_numeric_accessibility_actions() {
        let element = element(Edge::Leading);
        assert_eq!(
            element.as_widget().id().map(|id| id.to_string()),
            Some("test.splitter".into())
        );
        let tree = Tree::new(&element);
        let bounds = Size::new(WIDTH, 480.0);
        let node = layout::Node::with_children(bounds, vec![layout::Node::new(bounds)]);
        let accessible =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let node = accessible.root()[0].node();
        assert_eq!(node.role(), Role::Splitter);
        assert_eq!(node.label(), Some("Resize test pane"));
        assert_eq!(node.numeric_value(), Some(360.0));
        assert_eq!(node.min_numeric_value(), Some(320.0));
        assert_eq!(node.max_numeric_value(), Some(420.0));
        assert!(node.supports_action(Action::Increment));
        assert!(node.supports_action(Action::Decrement));
    }
}
