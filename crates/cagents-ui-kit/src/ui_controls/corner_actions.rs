//! Top-right pane corner actions that stay hidden at rest and fade in when the
//! pointer enters the pane's top band or when one of the controls takes
//! keyboard focus. The last of them may show at rest instead; see [`Resting`].
//!
//! Nothing reserves room for these controls at rest and nothing shifts when
//! they appear. The controls remain in the focus order and accessibility tree
//! while hidden so keyboard traversal and assistive technology reach them the
//! same way the pointer does, revealing the group immediately on focus.

use std::{cell::Cell, rc::Rc, time::Instant};

use cosmic::iced::advanced::{
    Clipboard, Layout, Renderer as _, Shell, Widget, image, layout, overlay, renderer, svg,
    widget::{Operation, Tree, operation, tree},
};
use cosmic::iced::{
    Animation, Border, Color, Event, Length, Padding, Point, Rectangle, Size, Vector,
    core::animation::reduced_motion, mouse, touch, window,
};
use cosmic::{Element, Renderer, Theme, widget};

use crate::{design, interaction::HOVER_DURATION};

/// Shared fade alpha (`0.0..=1.0`) driven by [`corner_actions`] during draw so
/// icons inside the revealed group fade smoothly on the GPU without rebuilding
/// the view tree or re-rasterizing symbolic SVGs.
#[derive(Clone, Debug)]
pub struct Fade(Rc<Cell<f32>>);

impl Default for Fade {
    fn default() -> Self {
        Self(Rc::new(Cell::new(1.0)))
    }
}

impl Fade {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current opacity in `0.0..=1.0`.
    pub fn get(&self) -> f32 {
        self.0.get()
    }

    pub(crate) fn set(&self, alpha: f32) {
        self.0.set(alpha.clamp(0.0, 1.0));
    }
}

/// An icon drawn with live GPU opacity read from [`Fade`], keeping symbolic
/// SVG recolor alpha constant (`1.0`) so animating opacity never invalidates
/// the vector rasterization cache.
pub(crate) fn faded_icon<'a, Message: 'a>(
    handle: widget::icon::Handle,
    size: u16,
    fade: Fade,
) -> Element<'a, Message> {
    Element::new(FadedIcon { handle, size, fade })
}

struct FadedIcon {
    handle: widget::icon::Handle,
    size: u16,
    fade: Fade,
}

impl<Message> Widget<Message, Theme, Renderer> for FadedIcon {
    fn size(&self) -> Size<Length> {
        let side = Length::Fixed(f32::from(self.size));
        Size::new(side, side)
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        _limits: &layout::Limits,
    ) -> layout::Node {
        let side = f32::from(self.size);
        layout::Node::new(Size::new(side, side))
    }

    fn draw(
        &self,
        _tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let opacity = (self.fade.get() * style.icon_color.a).clamp(0.0, 1.0);
        if opacity <= 0.0 {
            return;
        }
        let bounds = layout.bounds();
        match &self.handle.data {
            widget::icon::Data::Svg(handle) => {
                let mut svg = svg::Svg::new(handle.clone()).opacity(opacity);
                if self.handle.symbolic {
                    // Keep RGB tint opaque so the SVG cache key stays constant
                    // across fade frames; GPU instance opacity handles fading.
                    svg = svg.color(Color {
                        a: 1.0,
                        ..style.icon_color
                    });
                }
                svg::Renderer::draw_svg(renderer, svg, bounds, *viewport);
            }
            widget::icon::Data::Image(handle) => {
                image::Renderer::draw_image(
                    renderer,
                    image::Image {
                        handle: handle.clone(),
                        filter_method: image::FilterMethod::Linear,
                        rotation: cosmic::iced::Radians(0.0),
                        border_radius: [0.0; 4].into(),
                        opacity,
                        snap: true,
                    },
                    bounds,
                    *viewport,
                );
            }
        }
    }
}

/// What of the actions shows while the pointer and the keyboard are elsewhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resting {
    /// None of them.
    Hidden,
    /// The last, in the corner itself: the actions are a row, whose last
    /// child doesn't read the [`Fade`].
    Last,
}

/// Overlays optional top-right `actions` on `content` without reserving space.
///
/// What `resting` leaves out stays invisible at rest and fades in over [`HOVER_DURATION`] when
/// the pointer enters the top `band_height` logical pixels of the pane (or the
/// group itself), or reveals immediately when a control inside `actions` holds
/// keyboard focus. Passing `None` keeps the same widget tree shape around
/// `content` so adding or removing actions never remounts `content`.
pub fn corner_actions<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    actions: Option<Element<'a, Message>>,
    resting: Resting,
    fade: Fade,
    band_height: f32,
    inset: Padding,
) -> Element<'a, Message> {
    let has_actions = actions.is_some();
    Element::new(CornerActions {
        children: [
            content.into(),
            actions.unwrap_or_else(|| widget::Space::new().into()),
        ],
        has_actions,
        resting,
        fade,
        band_height: band_height.max(0.0),
        inset,
    })
}

const CONTENT: usize = 0;
const ACTIONS: usize = 1;

struct CornerActions<'a, Message> {
    children: [Element<'a, Message>; 2],
    has_actions: bool,
    resting: Resting,
    fade: Fade,
    band_height: f32,
    inset: Padding,
}

struct State {
    focused: bool,
    fade_anim: Animation<bool>,
    /// Monotonic high-water timestamp so synthetic `RedrawRequested(t)` frames
    /// in tests never jump backwards on a following input event.
    last_now: Cell<Option<Instant>>,
    /// Whether the revealed group has been painted for at least one frame,
    /// preventing a blind touch tap from activating a hidden control.
    shown_frame: Cell<bool>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            focused: false,
            fade_anim: Animation::new(false).duration(HOVER_DURATION),
            last_now: Cell::new(None),
            shown_frame: Cell::new(false),
        }
    }
}

impl State {
    fn monotonic_now(&self, raw: Instant) -> Instant {
        let now = match self.last_now.get() {
            Some(prev) if prev > raw => prev,
            _ => raw,
        };
        self.last_now.set(Some(now));
        now
    }
}

impl<Message> CornerActions<'_, Message> {
    fn trigger_band(&self, bounds: Rectangle) -> Rectangle {
        Rectangle {
            height: self.band_height.min(bounds.height),
            ..bounds
        }
    }

    /// Where the action that shows at rest is, of those laid out in `layout`.
    fn resting_bounds(&self, layout: Layout<'_>) -> Option<Rectangle> {
        if !self.has_actions || self.resting == Resting::Hidden {
            return None;
        }
        let actions = nth(layout, ACTIONS);
        let last = actions.children().next_back()?;
        Some(last.with_virtual_offset(actions.virtual_offset()).bounds())
    }

    fn current_alpha(&self, state: &State, now: Instant) -> f32 {
        if !self.has_actions {
            return 0.0;
        }
        if state.focused {
            1.0
        } else {
            state.fade_anim.interpolate(0.0, 1.0, now).clamp(0.0, 1.0)
        }
    }

    fn actions_focused(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
    ) -> bool {
        if !self.has_actions {
            return false;
        }
        let mut count = operation::focusable::count();
        self.children[ACTIONS].as_widget_mut().operate(
            &mut tree.children[ACTIONS],
            nth(layout, ACTIONS),
            renderer,
            &mut operation::black_box(&mut count),
        );
        match count.finish() {
            operation::Outcome::Some(count) => count.focused.is_some(),
            _ => false,
        }
    }
}

impl<Message> Widget<Message, Theme, Renderer> for CornerActions<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(&mut self.children);
        if !self.has_actions {
            let state = tree.state.downcast_mut::<State>();
            state.focused = false;
            state.fade_anim = Animation::new(false).duration(HOVER_DURATION);
            state.shown_frame.set(false);
        }
    }

    fn size(&self) -> Size<Length> {
        self.children[CONTENT].as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.children[CONTENT].as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let [content, actions] = &mut self.children;
        let [content_tree, actions_tree] = &mut tree.children[..] else {
            unreachable!("two children");
        };
        let content_node = content
            .as_widget_mut()
            .layout(content_tree, renderer, limits);
        let size = content_node.size();
        let avail = Size::new(
            (size.width - self.inset.x()).max(0.0),
            (size.height - self.inset.y()).max(0.0),
        );
        let actions_node = actions.as_widget_mut().layout(
            actions_tree,
            renderer,
            &layout::Limits::new(Size::ZERO, avail),
        );
        let actions_size = actions_node.size();
        let x = (size.width - self.inset.right - actions_size.width).max(self.inset.left);
        let y = self.inset.top;
        layout::Node::with_children(
            size,
            vec![content_node, actions_node.move_to(Point::new(x, y))],
        )
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.traverse(&mut |operation| {
            self.children[CONTENT].as_widget_mut().operate(
                &mut tree.children[CONTENT],
                nth(layout, CONTENT),
                renderer,
                operation,
            );
            if self.has_actions {
                self.children[ACTIONS].as_widget_mut().operate(
                    &mut tree.children[ACTIONS],
                    nth(layout, ACTIONS),
                    renderer,
                    operation,
                );
            }
        });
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
        if self.has_actions
            && matches!(
                event,
                Event::Window(window::Event::RedrawRequested(_))
                    | Event::Keyboard(_)
                    | Event::A11y(..)
                    | Event::Mouse(mouse::Event::ButtonPressed(_))
                    | Event::Touch(touch::Event::FingerPressed { .. })
            )
        {
            let focused = self.actions_focused(tree, layout, renderer);
            let state = tree.state.downcast_mut::<State>();
            if state.focused != focused {
                state.focused = focused;
                shell.request_redraw();
            }
        }

        let raw_now = match event {
            Event::Window(window::Event::RedrawRequested(now)) => *now,
            _ => Instant::now(),
        };
        let bounds = layout.bounds();
        let band = self.trigger_band(bounds);
        let pill = nth(layout, ACTIONS).bounds();
        let over_band = cursor.is_over(band) && cursor.is_over(*viewport);
        let over_pill = self.has_actions
            && pill.width > 0.0
            && cursor.is_over(pill)
            && cursor.is_over(*viewport);
        let over_resting = over_pill
            && self
                .resting_bounds(layout)
                .is_some_and(|bounds| cursor.is_over(bounds));

        let (alpha, focused, live) = {
            let state = tree.state.downcast_mut::<State>();
            let now = state.monotonic_now(raw_now);
            let want_shown = self.has_actions && (over_band || over_pill || state.focused);
            if state.focused {
                if !state.fade_anim.value() || state.fade_anim.is_animating(now) {
                    state.fade_anim = Animation::new(true).duration(HOVER_DURATION);
                    shell.request_redraw();
                }
            } else if reduced_motion() {
                if state.fade_anim.value() != want_shown || state.fade_anim.is_animating(now) {
                    state.fade_anim = Animation::new(want_shown).duration(HOVER_DURATION);
                    shell.request_redraw();
                }
            } else if state.fade_anim.value() != want_shown {
                state.fade_anim.go_mut(want_shown, now);
                shell.request_redraw();
            }
            if state.fade_anim.is_animating(now) {
                shell.request_redraw();
            }
            let alpha = self.current_alpha(state, now);
            if alpha <= 0.0 {
                state.shown_frame.set(false);
            } else if matches!(event, Event::Window(window::Event::RedrawRequested(_))) {
                state.shown_frame.set(true);
            }
            (
                alpha,
                state.focused,
                state.shown_frame.get() || state.focused,
            )
        };
        self.fade.set(alpha);

        let visible = alpha > 0.0;
        let on_actions = over_resting || (visible && live && over_pill);
        let pointer = matches!(event, Event::Mouse(_) | Event::Touch(_));
        let redraw = matches!(event, Event::Window(window::Event::RedrawRequested(_)));

        let was_captured = shell.is_event_captured();
        if self.has_actions {
            let actions_cursor = if (!pointer && !redraw) || on_actions {
                cursor
            } else {
                mouse::Cursor::Unavailable
            };
            self.children[ACTIONS].as_widget_mut().update(
                &mut tree.children[ACTIONS],
                event,
                nth(layout, ACTIONS),
                actions_cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
        }
        let captured_by_actions = !was_captured && shell.is_event_captured();

        if !captured_by_actions {
            let content_cursor = if on_actions {
                mouse::Cursor::Unavailable
            } else {
                cursor
            };
            self.children[CONTENT].as_widget_mut().update(
                &mut tree.children[CONTENT],
                event,
                nth(layout, CONTENT),
                content_cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
        }

        // Re-check focus if a keyboard or press event moved focus into or out
        // of the corner controls within this event dispatch.
        if self.has_actions
            && matches!(
                event,
                Event::Keyboard(_)
                    | Event::Mouse(mouse::Event::ButtonPressed(_))
                    | Event::Touch(touch::Event::FingerPressed { .. })
            )
        {
            let now_focused = self.actions_focused(tree, layout, renderer);
            if now_focused != focused {
                let state = tree.state.downcast_mut::<State>();
                state.focused = now_focused;
                if now_focused {
                    state.fade_anim = Animation::new(true).duration(HOVER_DURATION);
                    self.fade.set(1.0);
                }
                shell.request_redraw();
            }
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
        let state = tree.state.downcast_ref::<State>();
        let pill = nth(layout, ACTIONS).bounds();
        let over_pill = self.has_actions
            && pill.width > 0.0
            && cursor.is_over(pill)
            && cursor.is_over(*viewport);
        let over_resting = self
            .resting_bounds(layout)
            .is_some_and(|bounds| cursor.is_over(bounds) && cursor.is_over(*viewport));
        if over_resting || (over_pill && (state.focused || self.fade.get() > 0.0)) {
            return self.children[ACTIONS].as_widget().mouse_interaction(
                &tree.children[ACTIONS],
                nth(layout, ACTIONS),
                cursor,
                viewport,
                renderer,
            );
        }
        self.children[CONTENT].as_widget().mouse_interaction(
            &tree.children[CONTENT],
            nth(layout, CONTENT),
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
        let state = tree.state.downcast_ref::<State>();
        let now = state.monotonic_now(Instant::now());
        let alpha = self.current_alpha(state, now);
        self.fade.set(alpha);

        let pill = nth(layout, ACTIONS).bounds();
        let visible = alpha > 0.0;
        let over_pill = self.has_actions
            && pill.width > 0.0
            && cursor.is_over(pill)
            && cursor.is_over(*viewport);
        let resting = self.resting_bounds(layout);
        let over_resting =
            resting.is_some_and(|bounds| cursor.is_over(bounds) && cursor.is_over(*viewport));
        let content_cursor = if over_resting || (visible && over_pill) {
            mouse::Cursor::Unavailable
        } else {
            cursor
        };

        self.children[CONTENT].as_widget().draw(
            &tree.children[CONTENT],
            renderer,
            theme,
            style,
            nth(layout, CONTENT),
            content_cursor,
            viewport,
        );

        state.shown_frame.set(self.has_actions && visible);
        // At rest, only the action that shows then is drawn, on a surface of
        // its own that the others' grows from.
        let (surface, clip) = if self.has_actions && visible {
            (pill, *viewport)
        } else if let Some(resting) = resting
            && let Some(clip) = resting.intersection(viewport)
        {
            (resting, clip)
        } else {
            return;
        };

        renderer.with_layer(clip, |renderer| {
            let mut fill = |bounds: Rectangle, alpha: f32| {
                let mut bg: Color = theme.cosmic().bg_color().into();
                bg.a *= alpha;
                renderer.fill_quad(
                    renderer::Quad {
                        bounds,
                        border: Border {
                            color: design::muted_icon_color(theme).scale_alpha(0.30 * alpha),
                            width: design::BORDER_WIDTH,
                            radius: design::RADIUS_S.into(),
                        },
                        ..Default::default()
                    },
                    bg,
                );
            };
            match resting {
                // Alone in the group, or alone in view.
                Some(resting) if surface == resting => fill(resting, 1.0),
                Some(resting) => {
                    fill(resting, 1.0 - alpha);
                    fill(surface, alpha);
                }
                None => fill(surface, alpha),
            }
            let actions_cursor = if over_resting || (over_pill && alpha >= 0.99) {
                cursor
            } else {
                mouse::Cursor::Unavailable
            };
            self.children[ACTIONS].as_widget().draw(
                &tree.children[ACTIONS],
                renderer,
                theme,
                style,
                nth(layout, ACTIONS),
                actions_cursor,
                viewport,
            );
        });
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let state = tree.state.downcast_ref::<State>();
        let revealed = self.has_actions
            && (self.resting == Resting::Last || state.focused || state.fade_anim.value());
        if revealed {
            overlay::from_children(
                &mut self.children,
                tree,
                layout,
                renderer,
                viewport,
                translation,
            )
        } else {
            self.children[CONTENT].as_widget_mut().overlay(
                &mut tree.children[CONTENT],
                nth(layout, CONTENT),
                renderer,
                viewport,
                translation,
            )
        }
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        let mut nodes = vec![self.children[CONTENT].as_widget().a11y_nodes(
            nth(layout, CONTENT),
            &tree.children[CONTENT],
            cursor,
        )];
        if self.has_actions {
            nodes.push(self.children[ACTIONS].as_widget().a11y_nodes(
                nth(layout, ACTIONS),
                &tree.children[ACTIONS],
                cursor,
            ));
        }
        iced_accessibility::A11yTree::join(nodes.into_iter())
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.children[CONTENT].as_widget().drag_destinations(
            &tree.children[CONTENT],
            nth(layout, CONTENT),
            renderer,
            destinations,
        );
    }
}

fn nth(layout: Layout<'_>, index: usize) -> Layout<'_> {
    layout
        .children()
        .nth(index)
        .expect("laid out child")
        .with_virtual_offset(layout.virtual_offset())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::{clipboard, widget::operation::focusable};
    use std::time::Duration;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Msg {
        Content,
        Hidden,
        Action,
    }

    fn sample(fade: Fade) -> (Element<'static, Msg>, widget::Id) {
        let action_id = widget::Id::new("corner.action");
        let content = widget::button::custom(
            widget::Space::new()
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .on_press(Msg::Content);
        let action =
            crate::ui_controls::icon_button(crate::ui_controls::Icon::SplitPanel, "Toggle")
                .id(action_id.clone())
                .fade(fade.clone())
                .on_press(Msg::Action);
        (
            corner_actions(
                content,
                Some(action.into()),
                Resting::Hidden,
                fade,
                56.0,
                Padding::ZERO.top(12.0).right(12.0),
            ),
            action_id,
        )
    }

    #[test]
    fn hidden_at_rest_reveals_on_top_band_hover_and_keeps_focus_access() {
        let fade = Fade::new();
        let (mut element, action_id) = sample(fade.clone());
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let size = Size::new(400.0, 300.0);
        let viewport = Rectangle::with_size(size);
        let mut tree = Tree::new(&element);
        let node =
            element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &layout::Limits::new(size, size));
        let layout = Layout::new(&node);
        let pill = nth(layout, ACTIONS).bounds();
        assert_eq!(pill.y, 12.0);
        assert_eq!(pill.x, 400.0 - 12.0 - design::PRIMARY_CONTROL_SIZE);

        let mut messages = Vec::new();
        let send = |element: &mut Element<'static, Msg>,
                    tree: &mut Tree,
                    event: Event,
                    cursor: mouse::Cursor,
                    messages: &mut Vec<Msg>| {
            let mut shell = Shell::new(messages);
            element.as_widget_mut().update(
                tree,
                &event,
                layout,
                cursor,
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &viewport,
            );
        };

        // At rest (pointer in lower half of pane), actions stay hidden and a
        // click over the hidden pill coordinates passes through to content.
        let on_pill = Point::new(pill.center_x(), pill.center_y());
        let outside = Point::new(200.0, 200.0);
        send(
            &mut element,
            &mut tree,
            Event::Mouse(mouse::Event::CursorMoved { position: outside }),
            mouse::Cursor::Available(outside),
            &mut messages,
        );
        assert_eq!(fade.get(), 0.0);
        send(
            &mut element,
            &mut tree,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            mouse::Cursor::Available(on_pill),
            &mut messages,
        );
        send(
            &mut element,
            &mut tree,
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            mouse::Cursor::Available(on_pill),
            &mut messages,
        );
        assert_eq!(messages, [Msg::Content]);
        messages.clear();

        // Moving into the top band starts the fade-in; after HOVER_DURATION it
        // reaches full opacity and accepts presses.
        let in_band = Point::new(80.0, 20.0);
        send(
            &mut element,
            &mut tree,
            Event::Mouse(mouse::Event::CursorMoved { position: in_band }),
            mouse::Cursor::Available(in_band),
            &mut messages,
        );
        let settled = Instant::now() + HOVER_DURATION + Duration::from_millis(20);
        send(
            &mut element,
            &mut tree,
            Event::Window(window::Event::RedrawRequested(settled)),
            mouse::Cursor::Available(in_band),
            &mut messages,
        );
        assert_eq!(fade.get(), 1.0);

        messages.clear();
        send(
            &mut element,
            &mut tree,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            mouse::Cursor::Available(on_pill),
            &mut messages,
        );
        send(
            &mut element,
            &mut tree,
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            mouse::Cursor::Available(on_pill),
            &mut messages,
        );
        assert_eq!(messages, [Msg::Action]);

        // Leaving the top band hides the actions again; focusing via keyboard
        // reveals them immediately even while the pointer is elsewhere.
        send(
            &mut element,
            &mut tree,
            Event::Mouse(mouse::Event::CursorMoved { position: outside }),
            mouse::Cursor::Available(outside),
            &mut messages,
        );
        let gone = settled + HOVER_DURATION + Duration::from_millis(20);
        send(
            &mut element,
            &mut tree,
            Event::Window(window::Event::RedrawRequested(gone)),
            mouse::Cursor::Available(outside),
            &mut messages,
        );
        assert_eq!(fade.get(), 0.0);

        element.as_widget_mut().operate(
            &mut tree,
            layout,
            &renderer,
            &mut focusable::focus::<()>(action_id),
        );
        let after_focus = gone + Duration::from_millis(1);
        send(
            &mut element,
            &mut tree,
            Event::Window(window::Event::RedrawRequested(after_focus)),
            mouse::Cursor::Available(outside),
            &mut messages,
        );
        assert_eq!(fade.get(), 1.0);
    }

    /// At rest the last action takes presses while the one before it, out of
    /// sight, leaves them to the content.
    #[test]
    fn the_last_action_can_stay_at_rest() {
        let fade = Fade::new();
        let content = widget::button::custom(
            widget::Space::new()
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .on_press(Msg::Content);
        let hidden = crate::ui_controls::icon_button(crate::ui_controls::Icon::Repeat, "Swap")
            .fade(fade.clone())
            .on_press(Msg::Hidden);
        let resting =
            crate::ui_controls::icon_button(crate::ui_controls::Icon::SplitPanel, "Toggle")
                .on_press(Msg::Action);
        let mut element: Element<'static, Msg> = corner_actions(
            content,
            Some(widget::row::with_children(vec![hidden.into(), resting.into()]).into()),
            Resting::Last,
            fade.clone(),
            56.0,
            Padding::ZERO.top(12.0).right(12.0),
        );
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let size = Size::new(400.0, 300.0);
        let mut tree = Tree::new(&element);
        let node =
            element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &layout::Limits::new(size, size));
        let layout = Layout::new(&node);
        let actions = nth(layout, ACTIONS);
        let mut centers = actions.children().map(|action| action.bounds().center());
        let (hidden, resting) = (centers.next().unwrap(), centers.next().unwrap());
        // The first press comes before the pointer was ever in the pane.
        let mut press = |at: Point| {
            let mut messages = Vec::new();
            for event in [
                mouse::Event::ButtonPressed(mouse::Button::Left),
                mouse::Event::ButtonReleased(mouse::Button::Left),
            ] {
                element.as_widget_mut().update(
                    &mut tree,
                    &Event::Mouse(event),
                    layout,
                    mouse::Cursor::Available(at),
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &Rectangle::with_size(size),
                );
            }
            messages
        };
        assert_eq!(press(hidden), [Msg::Content]);
        assert_eq!(press(resting), [Msg::Action]);
    }
}
