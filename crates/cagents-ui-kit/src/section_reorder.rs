//! A vertical list of blocks the reader reorders by dragging a block's grip,
//! or, with the grip focused, by Alt+Up and Alt+Down.
//!
//! Only a finished move reaches the application, as the block that moved and
//! the block it now goes before; pointer motion draws a marker where the block
//! would land and changes nothing else. A press anywhere but on a [`grip`]
//! reaches the blocks as usual.

use crate::design;
use cosmic::iced::advanced::Renderer as _;
use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use cosmic::iced::{Event, Length, Point, Rectangle, Size, Vector, keyboard, mouse, window};
use cosmic::{Element, Renderer, Theme};

/// How far the pointer travels from its press before a drag begins, so a
/// click on a grip moves nothing.
const THRESHOLD: f32 = 4.0;

/// `blocks`, stacked, each movable by the [`grip`] inside it that names its
/// key. `moved(key, before)` is published when a block moves: `before` is the
/// block it now precedes, or `None` for the end.
pub fn list<'a, K, Message: 'a>(
    blocks: Vec<(K, Element<'a, Message>)>,
    enabled: bool,
    moved: impl Fn(K, Option<K>) -> Message + 'a,
) -> Element<'a, Message>
where
    K: Copy + PartialEq + Send + 'static,
{
    let (keys, children): (Vec<K>, Vec<Element<'a, Message>>) = blocks.into_iter().unzip();
    Element::new(Reorder {
        content: cosmic::iced::widget::Column::with_children(children)
            .width(Length::Fill)
            .into(),
        keys,
        enabled,
        moved: Box::new(moved),
    })
}

/// Marks `content` as the grip that moves the block keyed `key`.
pub fn grip<'a, K, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    key: K,
) -> Element<'a, Message>
where
    K: Copy + PartialEq + Send + 'static,
{
    Element::new(Grip {
        content: content.into(),
        key,
    })
}

/// Where moving `source` one place up or down among `order` puts it: the
/// block it then precedes. `None` when it can't move that way.
pub fn step<K: Copy + PartialEq>(order: &[K], source: K, up: bool) -> Option<Option<K>> {
    let from = order.iter().position(|key| *key == source)?;
    if up {
        let to = from.checked_sub(1)?;
        Some(Some(order[to]))
    } else {
        (from + 1 < order.len()).then(|| order.get(from + 2).copied())
    }
}

/// Moves `source` to just before `before` in `order`, or to its end, keeping
/// every other key's order. Keys `order` lacks leave it as it is.
pub fn apply<K: Copy + PartialEq>(order: &mut Vec<K>, source: K, before: Option<K>) {
    if before == Some(source) {
        return;
    }
    let Some(from) = order.iter().position(|key| *key == source) else {
        return;
    };
    if before.is_some_and(|before| !order.contains(&before)) {
        return;
    }
    order.remove(from);
    let to = before
        .and_then(|before| order.iter().position(|key| *key == before))
        .unwrap_or(order.len());
    order.insert(to, source);
}

struct Reorder<'a, K, Message> {
    content: Element<'a, Message>,
    keys: Vec<K>,
    enabled: bool,
    moved: Box<dyn Fn(K, Option<K>) -> Message + 'a>,
}

struct Drag<K> {
    source: K,
    origin: Point,
    position: Point,
    moved: bool,
}

struct State<K> {
    drag: Option<Drag<K>>,
    modifiers: keyboard::Modifiers,
}

struct GripMark<K>(K);

/// The grip under a point, and the grip holding keyboard focus.
struct Find<K> {
    point: Option<Point>,
    under: Option<K>,
    grips: Vec<(K, Rectangle)>,
    focused: Vec<Rectangle>,
}

impl<K: Copy + Send + 'static> Operation for Find<K> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn focusable(
        &mut self,
        _: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if state.is_focused() {
            self.focused.push(bounds);
        }
    }

    fn custom(&mut self, _: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(GripMark(key)) = state.downcast_ref::<GripMark<K>>() {
            if self.point.is_some_and(|point| bounds.contains(point)) {
                self.under = Some(*key);
            }
            self.grips.push((*key, bounds));
        }
    }
}

impl<K: Copy> Find<K> {
    fn focused_grip(&self) -> Option<K> {
        self.grips
            .iter()
            .find(|(_, grip)| {
                self.focused
                    .iter()
                    .any(|focused| grip.contains(focused.center()))
            })
            .map(|(key, _)| *key)
    }
}

impl<K: Copy + PartialEq + Send + 'static, Message> Reorder<'_, K, Message> {
    fn find(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        point: Option<Point>,
    ) -> Find<K> {
        let mut find = Find {
            point,
            under: None,
            grips: Vec::new(),
            focused: Vec::new(),
        };
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut find);
        find
    }

    /// The block a block dropped at `y` goes before, skipping `source`.
    fn before(&self, layout: Layout<'_>, source: K, y: f32) -> Option<K> {
        self.keys
            .iter()
            .zip(layout.children())
            .filter(|(key, _)| **key != source)
            .find(|(_, block)| y < block.bounds().center_y())
            .map(|(key, _)| *key)
    }

    /// Whether moving `source` before `before` changes the order.
    fn changes(&self, source: K, before: Option<K>) -> bool {
        let mut order = self.keys.clone();
        apply(&mut order, source, before);
        order != self.keys
    }
}

impl<K, Message> Widget<Message, Theme, Renderer> for Reorder<'_, K, Message>
where
    K: Copy + PartialEq + Send + 'static,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State<K>>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::<K> {
            drag: None,
            modifiers: keyboard::Modifiers::empty(),
        })
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        // A block that went away mid-drag ends the drag.
        let state = tree.state.downcast_mut::<State<K>>();
        if !self.enabled
            || state
                .drag
                .as_ref()
                .is_some_and(|drag| !self.keys.contains(&drag.source))
        {
            state.drag = None;
        }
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
        if let Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) = event {
            tree.state.downcast_mut::<State<K>>().modifiers = *modifiers;
        }
        let cancel = !self.enabled
            || matches!(event, Event::Window(window::Event::Unfocused))
            || matches!(
                event,
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    ..
                })
            );
        if cancel && tree.state.downcast_mut::<State<K>>().drag.take().is_some() {
            shell.capture_event();
            shell.request_redraw();
            return;
        }
        // Alt+Up and Alt+Down move the block whose grip has focus.
        if self.enabled
            && let Event::Keyboard(keyboard::Event::KeyPressed {
                key:
                    keyboard::Key::Named(
                        named @ (keyboard::key::Named::ArrowUp | keyboard::key::Named::ArrowDown),
                    ),
                modifiers,
                ..
            }) = event
            && modifiers.alt()
            && !modifiers.control()
            && !modifiers.shift()
            && !shell.is_event_captured()
            && let Some(source) = self.find(tree, layout, renderer, None).focused_grip()
        {
            let up = *named == keyboard::key::Named::ArrowUp;
            if let Some(before) = step(&self.keys, source, up) {
                shell.publish((self.moved)(source, before));
            }
            // The keys are the grip's, even at the end of the list.
            shell.capture_event();
            return;
        }
        if self.enabled
            && !shell.is_event_captured()
            && matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            )
            && let Some(point) = cursor
                .position()
                .filter(|point| viewport.contains(*point) && layout.bounds().contains(*point))
            && let Some(source) = self.find(tree, layout, renderer, Some(point)).under
        {
            tree.state.downcast_mut::<State<K>>().drag = Some(Drag {
                source,
                origin: point,
                position: point,
                moved: false,
            });
            // The grip's own press would focus it; let it, so the keyboard
            // can carry on from where the pointer left off.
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
            shell.capture_event();
            return;
        }
        let state = tree.state.downcast_mut::<State<K>>();
        if let Some(drag) = state.drag.as_mut() {
            if let Some(point) = cursor.position() {
                drag.position = point;
                drag.moved |= point.distance(drag.origin) >= THRESHOLD;
            }
            match event {
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                    let drag = state.drag.take().expect("a drag");
                    if drag.moved {
                        let before = self.before(layout, drag.source, drag.position.y);
                        if self.changes(drag.source, before) {
                            shell.publish((self.moved)(drag.source, before));
                        }
                    }
                    // The grip saw the press. A click is its own, which
                    // focuses it for the keyboard; a drag's release ends it
                    // unpressed.
                    self.content.as_widget_mut().update(
                        &mut tree.children[0],
                        event,
                        layout,
                        if drag.moved {
                            mouse::Cursor::Unavailable
                        } else {
                            cursor
                        },
                        renderer,
                        clipboard,
                        shell,
                        viewport,
                    );
                    shell.capture_event();
                    shell.request_redraw();
                    return;
                }
                Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                    shell.capture_event();
                    shell.request_redraw();
                    return;
                }
                _ => {}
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
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        if tree.state.downcast_ref::<State<K>>().drag.is_some() {
            return mouse::Interaction::Grabbing;
        }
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
        let Some(drag) = tree
            .state
            .downcast_ref::<State<K>>()
            .drag
            .as_ref()
            .filter(|drag| drag.moved)
        else {
            return;
        };
        let Some(clipped) = layout.bounds().intersection(viewport) else {
            return;
        };
        let accent = design::accent_color(theme);
        let blocks: Vec<(K, Rectangle)> = self
            .keys
            .iter()
            .copied()
            .zip(layout.children().map(|block| block.bounds()))
            .collect();
        let before = self.before(layout, drag.source, drag.position.y);
        let lands = self.changes(drag.source, before);
        renderer.with_layer(clipped, |renderer| {
            if let Some((_, source)) = blocks.iter().find(|(key, _)| *key == drag.source) {
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: *source,
                        border: cosmic::iced::Border {
                            radius: theme.cosmic().corner_radii.radius_s.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    accent.scale_alpha(0.10),
                );
            }
            if !lands {
                return;
            }
            let y = before
                .and_then(|before| blocks.iter().find(|(key, _)| *key == before))
                .map_or_else(
                    || {
                        blocks
                            .last()
                            .map_or(layout.bounds().y, |(_, last)| last.y + last.height)
                    },
                    |(_, block)| block.y,
                );
            let bounds = layout.bounds();
            renderer.fill_quad(
                renderer::Quad {
                    bounds: Rectangle {
                        x: bounds.x + design::space::XS,
                        y: (y - 1.0)
                            .clamp(clipped.y, (clipped.y + clipped.height - 2.0).max(clipped.y)),
                        width: (bounds.width - 2.0 * design::space::XS).max(0.0),
                        height: 2.0,
                    },
                    border: cosmic::iced::Border {
                        radius: 1.0.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                accent,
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

struct Grip<'a, K, Message> {
    content: Element<'a, Message>,
    key: K,
}

impl<K, Message> Widget<Message, Theme, Renderer> for Grip<'_, K, Message>
where
    K: Copy + PartialEq + Send + 'static,
{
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
        operation.custom(None, layout.bounds(), &mut GripMark(self.key));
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
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        let _ = (tree, viewport);
        if cursor.is_over(layout.bounds()) {
            mouse::Interaction::Grab
        } else {
            mouse::Interaction::None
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::clipboard;
    use cosmic::widget;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Key {
        A,
        B,
        C,
    }

    #[derive(Debug, Clone, PartialEq)]
    enum Action {
        Moved(Key, Option<Key>),
        Pressed,
    }

    #[test]
    fn applying_a_move_keeps_the_others_in_order() {
        let mut order = vec![Key::A, Key::B, Key::C];
        apply(&mut order, Key::A, None);
        assert_eq!(order, [Key::B, Key::C, Key::A]);
        apply(&mut order, Key::A, Some(Key::B));
        assert_eq!(order, [Key::A, Key::B, Key::C]);
        apply(&mut order, Key::C, Some(Key::B));
        assert_eq!(order, [Key::A, Key::C, Key::B]);
        // Before itself, or a key it doesn't hold, moves nothing.
        apply(&mut order, Key::C, Some(Key::C));
        assert_eq!(order, [Key::A, Key::C, Key::B]);
    }

    #[test]
    fn a_step_names_the_block_it_then_precedes() {
        let order = [Key::A, Key::B, Key::C];
        assert_eq!(step(&order, Key::A, true), None, "the first can't go up");
        assert_eq!(step(&order, Key::B, true), Some(Some(Key::A)));
        assert_eq!(step(&order, Key::A, false), Some(Some(Key::C)));
        assert_eq!(step(&order, Key::B, false), Some(None), "to the end");
        assert_eq!(step(&order, Key::C, false), None, "the last can't go down");
        for (source, up) in [(Key::B, true), (Key::A, false), (Key::B, false)] {
            let mut moved = order.to_vec();
            apply(&mut moved, source, step(&order, source, up).unwrap());
            let from = order.iter().position(|key| *key == source).unwrap();
            let to = moved.iter().position(|key| *key == source).unwrap();
            assert_eq!(to as isize - from as isize, if up { -1 } else { 1 });
        }
    }

    struct Surface {
        element: Element<'static, Action>,
        tree: Tree,
        renderer: Renderer,
        node: layout::Node,
    }

    /// Three 40-pixel blocks, each with a 20-pixel grip at its left and a
    /// button filling the rest.
    fn surface() -> Surface {
        let block = |key: Key| -> (Key, Element<'static, Action>) {
            (
                key,
                widget::row::with_children(vec![
                    grip(
                        widget::button::custom(widget::Space::new())
                            .width(20)
                            .height(40)
                            .on_press(Action::Pressed),
                        key,
                    ),
                    widget::button::custom(widget::Space::new())
                        .width(Length::Fill)
                        .height(40)
                        .on_press(Action::Pressed)
                        .into(),
                ])
                .into(),
            )
        };
        let mut element = list(
            vec![block(Key::A), block(Key::B), block(Key::C)],
            true,
            Action::Moved,
        );
        let renderer = super::super::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(200.0, 120.0)),
        );
        Surface {
            element,
            tree,
            renderer,
            node,
        }
    }

    impl Surface {
        fn event(&mut self, event: Event, at: Point) -> Vec<Action> {
            let mut messages = Vec::new();
            self.element.as_widget_mut().update(
                &mut self.tree,
                &event,
                Layout::new(&self.node),
                mouse::Cursor::Available(at),
                &self.renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &Rectangle::with_size(Size::new(200.0, 120.0)),
            );
            messages
        }

        fn drag(&mut self, from: Point, to: Point) -> Vec<Action> {
            let mut messages = self.event(
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                from,
            );
            messages
                .extend(self.event(Event::Mouse(mouse::Event::CursorMoved { position: to }), to));
            messages.extend(self.event(
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                to,
            ));
            messages
        }
    }

    #[test]
    fn dragging_a_grip_moves_its_block_where_it_is_dropped() {
        let mut surface = surface();
        assert_eq!(
            surface.drag(Point::new(10.0, 20.0), Point::new(10.0, 110.0)),
            vec![Action::Moved(Key::A, None)],
            "past the last block's middle, to the end"
        );
        assert_eq!(
            surface.drag(Point::new(10.0, 100.0), Point::new(10.0, 5.0)),
            vec![Action::Moved(Key::C, Some(Key::A))],
            "above the first block's middle, to the start"
        );
        assert_eq!(
            surface.drag(Point::new(10.0, 20.0), Point::new(10.0, 50.0)),
            Vec::new(),
            "dropped where it was, nothing moves"
        );
    }

    #[test]
    fn a_press_beside_the_grip_or_a_click_on_it_moves_nothing() {
        let mut surface = surface();
        assert_eq!(
            surface.drag(Point::new(100.0, 20.0), Point::new(120.0, 30.0)),
            vec![Action::Pressed],
            "the block's own button keeps its press"
        );
        let clicked = surface.drag(Point::new(10.0, 20.0), Point::new(11.0, 21.0));
        assert_eq!(clicked, vec![Action::Pressed], "a click is the grip's own");
        let dragged = surface.drag(Point::new(10.0, 20.0), Point::new(10.0, 110.0));
        assert!(
            !dragged.contains(&Action::Pressed),
            "a drag's release presses nothing: {dragged:?}"
        );
    }
}
