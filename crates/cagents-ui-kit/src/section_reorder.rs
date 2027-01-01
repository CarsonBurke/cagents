//! A vertical list of blocks the reader reorders by dragging a block's grip,
//! or, with the grip focused, by Alt+Up and Alt+Down.
//!
//! Only a finished move reaches the application, as the block that moved and
//! the block it now goes before; pointer motion draws a marker where the block
//! would land and changes nothing else. A press anywhere but on a [`grip`]
//! reaches the blocks as usual.
//!
//! The list may hold the scrollable its blocks scroll in, beneath a fixed
//! header that stays above it (see [`scrolled`]). Grips and blocks are then
//! found where they are drawn, scrolled or not, and a drag near the
//! scrollable's edges scrolls it.

use crate::design;
use cosmic::iced::advanced::Renderer as _;
use cosmic::iced::advanced::widget::operation::scrollable::AbsoluteOffset;
use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use cosmic::iced::{Event, Length, Point, Rectangle, Size, Vector, keyboard, mouse, window};
use cosmic::{Element, Renderer, Theme};

/// How far the pointer travels from its press before a drag begins, so a
/// click on a grip moves nothing.
const THRESHOLD: f32 = 4.0;
/// How near a scrollable's top or bottom edge a drag scrolls it...
const EDGE: f32 = 32.0;
/// ...by at most this much a frame.
const EDGE_STEP: f32 = 12.0;

/// `blocks`, stacked, each movable by the [`grip`] inside it that names its
/// key. `moved(key, before)` is published when a block moves: `before` is the
/// block it now precedes, or `None` for the end.
pub fn list<'a, K, Message: 'a>(
    blocks: Vec<(K, Element<'a, Message>)>,
    enabled: bool,
    moved: impl Fn(K, Option<K>) -> Message + 'a,
) -> Element<'a, Message>
where
    K: Copy + PartialEq + std::hash::Hash + Send + 'static,
{
    scrolled(None, blocks, enabled, moved, |content| content)
}

/// As [`list`], beneath `header`, which `wrap` leaves out of the scrollable
/// it places the blocks in. The header is not a block: it never moves, and
/// nothing is dropped above it, so whatever it holds stays where the reader
/// left it while the blocks below scroll and move.
pub fn scrolled<'a, K, Message: 'a>(
    header: Option<Element<'a, Message>>,
    blocks: Vec<(K, Element<'a, Message>)>,
    enabled: bool,
    moved: impl Fn(K, Option<K>) -> Message + 'a,
    wrap: impl FnOnce(Element<'a, Message>) -> Element<'a, Message>,
) -> Element<'a, Message>
where
    K: Copy + PartialEq + std::hash::Hash + Send + 'static,
{
    let mut keys = Vec::with_capacity(blocks.len());
    let mut column = cosmic::iced::widget::Column::with_capacity(2).width(Length::Fill);
    // The scrollable keeps its place among the column's children whether
    // there is a header or not, so it keeps its scroll and the blocks' state.
    let slot: Element<'a, Message> = header.unwrap_or_else(|| {
        cosmic::iced::widget::Space::new()
            .width(Length::Fixed(0.0))
            .height(Length::Fixed(0.0))
            .into()
    });
    column = column.push(cosmic::iced::widget::container(slot).width(Length::Fill));
    let mut rest = Vec::with_capacity(blocks.len());
    for (key, block) in blocks {
        keys.push(key);
        rest.push((identity(key), marked(block, Mark::Block(key))));
    }
    // Keyed, so each block's state follows it when the order changes.
    column = column.push(wrap(crate::interaction::keyed_list_rows(rest)));
    Element::new(Reorder {
        content: column.into(),
        keys,
        enabled,
        moved: Box::new(moved),
    })
}

/// The row identity a block keeps wherever it moves.
fn identity<K: std::hash::Hash>(key: K) -> [u8; 32] {
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
    let mut identity = [0; 32];
    identity[..8].copy_from_slice(
        &BuildHasherDefault::<DefaultHasher>::default()
            .hash_one(key)
            .to_le_bytes(),
    );
    identity
}

/// Marks `content` as the grip that moves the block keyed `key`.
pub fn grip<'a, K, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    key: K,
) -> Element<'a, Message>
where
    K: Copy + PartialEq + Send + 'static,
{
    marked(content.into(), Mark::Grip(key))
}

/// The [`grip`] at `point` beneath `content`, for a list that runs its own
/// drag.
pub(crate) fn grip_at<K: Copy + Send + 'static, Message>(
    content: &mut Element<'_, Message>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
    point: Point,
) -> Option<K> {
    let mut find = Find::new(Some(point));
    content
        .as_widget_mut()
        .operate(tree, layout, renderer, &mut find);
    find.under
}

/// The [`grip`] beneath `content` that has the keyboard.
pub(crate) fn focused_grip<K: Copy + Send + 'static, Message>(
    content: &mut Element<'_, Message>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
) -> Option<K> {
    let mut find = Find::new(None);
    content
        .as_widget_mut()
        .operate(tree, layout, renderer, &mut find);
    find.focused_grip()
}

fn marked<'a, K, Message: 'a>(content: Element<'a, Message>, mark: Mark<K>) -> Element<'a, Message>
where
    K: Copy + PartialEq + Send + 'static,
{
    Element::new(Marked { content, mark })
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
    /// Where the blocks were drawn when last found, for drawing the drag.
    blocks: Vec<Placed<K>>,
    /// The scrollable the blocks scroll in, which the drag scrolls near its
    /// edges.
    scroll: Option<Scroll>,
}

/// The scrollable the blocks scroll in: its ID, where it is drawn, and how
/// far it is scrolled.
#[derive(Clone)]
struct Scroll {
    id: Id,
    bounds: Rectangle,
    translation: Vector,
}

struct State<K> {
    drag: Option<Drag<K>>,
}

/// A block where it is drawn, and the part of the window it shows in.
#[derive(Clone, Copy)]
struct Placed<K> {
    key: K,
    bounds: Rectangle,
    clip: Option<Rectangle>,
}

impl<K> Placed<K> {
    fn shown(&self) -> Rectangle {
        self.clip
            .map_or(Some(self.bounds), |clip| self.bounds.intersection(&clip))
            .unwrap_or(Rectangle::new(self.bounds.position(), Size::ZERO))
    }
}

#[derive(Clone, Copy)]
enum Mark<K> {
    Grip(K),
    Block(K),
}

/// The grips, blocks and focused controls beneath the list, where they are
/// drawn: a scrollable lays out its content unscrolled, so each found inside
/// one is moved by its scroll and shown only within it.
struct Find<K> {
    point: Option<Point>,
    /// From layout to the window, by the scrollables entered.
    offset: Vector,
    /// The innermost scrollable's part of the window.
    clip: Option<Rectangle>,
    /// A scrollable's scroll and bounds, until its content is entered.
    entering: Option<(Vector, Rectangle)>,
    scroll: Option<Scroll>,
    under: Option<K>,
    grips: Vec<(K, Rectangle)>,
    blocks: Vec<Placed<K>>,
    focused: Vec<Rectangle>,
}

impl<K> Find<K> {
    fn new(point: Option<Point>) -> Self {
        Self {
            point,
            offset: Vector::ZERO,
            clip: None,
            entering: None,
            scroll: None,
            under: None,
            grips: Vec::new(),
            blocks: Vec::new(),
            focused: Vec::new(),
        }
    }

    fn shown(&self, bounds: Rectangle) -> Rectangle {
        bounds + self.offset
    }
}

impl<K: Copy + Send + 'static> Operation for Find<K> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let outer = (self.offset, self.clip);
        if let Some((translation, bounds)) = self.entering.take() {
            let bounds = self.shown(bounds);
            self.clip = Some(match self.clip {
                Some(clip) => clip
                    .intersection(&bounds)
                    .unwrap_or(Rectangle::new(bounds.position(), Size::ZERO)),
                None => bounds,
            });
            self.offset -= translation;
        }
        operate(self);
        (self.offset, self.clip) = outer;
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        _: Rectangle,
        translation: Vector,
        _: &mut dyn operation::Scrollable,
    ) {
        if self.scroll.is_none()
            && let Some(id) = id
        {
            self.scroll = Some(Scroll {
                id: id.clone(),
                bounds: self.shown(bounds),
                translation,
            });
        }
        self.entering = Some((translation, bounds));
    }

    fn focusable(
        &mut self,
        _: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if state.is_focused() {
            self.focused.push(self.shown(bounds));
        }
    }

    fn custom(&mut self, _: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        let Some(mark) = state.downcast_ref::<Mark<K>>().copied() else {
            return;
        };
        let bounds = self.shown(bounds);
        match mark {
            Mark::Grip(key) => {
                let visible = |point: Point| self.clip.is_none_or(|clip| clip.contains(point));
                if self
                    .point
                    .is_some_and(|point| bounds.contains(point) && visible(point))
                {
                    self.under = Some(key);
                }
                self.grips.push((key, bounds));
            }
            Mark::Block(key) => self.blocks.push(Placed {
                key,
                bounds,
                clip: self.clip,
            }),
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

/// The block a block dropped at `y` goes before, skipping `source`: the
/// first whose shown part's middle is below it. A block scrolled out of
/// sight above is passed over, so the drop lands where the reader sees it.
fn before<K: Copy + PartialEq>(blocks: &[Placed<K>], source: K, y: f32) -> Option<K> {
    blocks
        .iter()
        .filter(|block| block.key != source)
        .filter(|block| {
            block
                .clip
                .is_none_or(|clip| block.bounds.y + block.bounds.height > clip.y)
        })
        .find(|block| y < block.shown().center_y())
        .map(|block| block.key)
}

impl<K: Copy + PartialEq + Send + 'static, Message> Reorder<'_, K, Message> {
    fn find(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        point: Option<Point>,
    ) -> Find<K> {
        let mut find = Find::new(point);
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut find);
        find
    }

    /// Finds the blocks again, where a scroll may have moved them.
    fn place(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) {
        let find = self.find(tree, layout, renderer, None);
        if let Some(drag) = tree.state.downcast_mut::<State<K>>().drag.as_mut() {
            drag.blocks = find.blocks;
            drag.scroll = find.scroll;
        }
    }

    /// Whether moving `source` before `before` changes the order.
    fn changes(&self, source: K, before: Option<K>) -> bool {
        let mut order = self.keys.clone();
        apply(&mut order, source, before);
        order != self.keys
    }

    /// Scrolls the blocks' scrollable while a drag holds the pointer within
    /// its top or bottom edge, finding the blocks again where it moved them.
    /// Whether it scrolled: at its end, or with nothing to scroll, it
    /// doesn't, and asks for no more frames.
    fn scroll_near_edge(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
    ) -> bool {
        let Some(drag) = tree
            .state
            .downcast_ref::<State<K>>()
            .drag
            .as_ref()
            .filter(|drag| drag.moved)
        else {
            return false;
        };
        let Some(Scroll {
            id,
            bounds,
            translation,
        }) = drag.scroll.clone()
        else {
            return false;
        };
        let y = drag.position.y;
        let bottom = bounds.y + bounds.height;
        // Include the fixed header and overshoots above/below the scrollable
        // so dragging quickly toward either end auto-scrolls smoothly.
        let depth = if y < bounds.y + EDGE {
            -(bounds.y + EDGE - y).min(EDGE)
        } else if y > bottom - EDGE {
            (y - (bottom - EDGE)).min(EDGE)
        } else {
            return false;
        };
        if depth < 0.0 && translation.y <= 0.0 {
            return false;
        }
        let mut scroll = operation::scrollable::scroll_by::<()>(
            id,
            AbsoluteOffset {
                x: 0.0,
                y: depth / EDGE * EDGE_STEP,
            },
        );
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut scroll);
        let find = self.find(tree, layout, renderer, None);
        if find
            .scroll
            .as_ref()
            .is_none_or(|scroll| scroll.translation == translation)
        {
            return false;
        }
        if let Some(drag) = tree.state.downcast_mut::<State<K>>().drag.as_mut() {
            drag.blocks = find.blocks;
            drag.scroll = find.scroll;
        }
        true
    }

    /// Bounds of the 2-pixel drop indicator line for an active drag, clamped
    /// to the target block's visible region so it never paints over the fixed
    /// header above a scrolled list.
    fn indicator_bounds(
        &self,
        drag: &Drag<K>,
        layout_bounds: Rectangle,
        clipped: Rectangle,
    ) -> Option<Rectangle> {
        if !drag.moved {
            return None;
        }
        let before = before(&drag.blocks, drag.source, drag.position.y);
        if !self.changes(drag.source, before) {
            return None;
        }
        // Above the block it lands before, or below the last, kept
        // within the part of the window that block shows in.
        let (y, region) =
            match before.and_then(|before| drag.blocks.iter().find(|block| block.key == before)) {
                Some(block) => (block.bounds.y, block.clip),
                None => drag.blocks.last().map_or((layout_bounds.y, None), |last| {
                    (last.bounds.y + last.bounds.height, last.clip)
                }),
            };
        let region = match region {
            Some(region) => region.intersection(&clipped)?,
            None => clipped,
        };
        Some(Rectangle {
            x: layout_bounds.x + design::space::XS,
            y: (y - 1.0).clamp(region.y, (region.y + region.height - 2.0).max(region.y)),
            width: (layout_bounds.width - 2.0 * design::space::XS).max(0.0),
            height: 2.0,
        })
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
        tree::State::new(State::<K> { drag: None })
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
        {
            let find = self.find(tree, layout, renderer, Some(point));
            if let Some(source) = find.under {
                tree.state.downcast_mut::<State<K>>().drag = Some(Drag {
                    source,
                    origin: point,
                    position: point,
                    moved: false,
                    blocks: find.blocks,
                    scroll: find.scroll,
                });
                // The grip's own press would focus it; let it, so the
                // keyboard can carry on from where the pointer left off.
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
                        let before = before(&drag.blocks, drag.source, drag.position.y);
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
                Event::Window(window::Event::RedrawRequested(_)) => {
                    if self.scroll_near_edge(tree, layout, renderer) {
                        shell.request_redraw();
                    }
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
        // A wheel turned mid-drag scrolls the blocks under the pointer.
        if matches!(event, Event::Mouse(mouse::Event::WheelScrolled { .. }))
            && tree.state.downcast_ref::<State<K>>().drag.is_some()
        {
            self.place(tree, layout, renderer);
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
        let indicator = self.indicator_bounds(drag, layout.bounds(), clipped);
        renderer.with_layer(clipped, |renderer| {
            if let Some(source) = drag.blocks.iter().find(|block| block.key == drag.source) {
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: source.shown(),
                        border: cosmic::iced::Border {
                            radius: theme.cosmic().corner_radii.radius_s.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    accent.scale_alpha(0.10),
                );
            }
            if let Some(indicator) = indicator {
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: indicator,
                        border: cosmic::iced::Border {
                            radius: 1.0.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    accent,
                );
            }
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

/// A grip, or a whole block, marked for [`Find`]; otherwise its content.
struct Marked<'a, K, Message> {
    content: Element<'a, Message>,
    mark: Mark<K>,
}

impl<K, Message> Widget<Message, Theme, Renderer> for Marked<'_, K, Message>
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
        operation.custom(None, layout.bounds(), &mut self.mark);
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
        renderer: &Renderer,
    ) -> mouse::Interaction {
        match self.mark {
            Mark::Grip(_) if cursor.is_over(layout.bounds()) => mouse::Interaction::Grab,
            Mark::Grip(_) => mouse::Interaction::None,
            Mark::Block(_) => self.content.as_widget().mouse_interaction(
                &tree.children[0],
                layout,
                cursor,
                viewport,
                renderer,
            ),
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
    use cosmic::iced::advanced::clipboard;
    use cosmic::widget;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

    fn grip_id(key: Key) -> Id {
        Id::new(format!("section_reorder.test.grip.{key:?}"))
    }

    /// A 40-pixel block, with a 20-pixel grip at its left and a button
    /// filling the rest.
    fn block(key: Key) -> (Key, Element<'static, Action>) {
        {
            (
                key,
                widget::row::with_children(vec![
                    grip(
                        widget::button::custom(widget::Space::new())
                            .id(grip_id(key))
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
        }
    }

    /// Three such blocks.
    fn surface() -> Surface {
        Surface::new(list(
            vec![block(Key::A), block(Key::B), block(Key::C)],
            true,
            Action::Moved,
        ))
    }

    /// A 40-pixel header, then B and C in a 60-pixel scrollable, scrolled
    /// 20 pixels down: B's top half hides under the header, and C shows
    /// from 60 to 100.
    fn scrolled_surface() -> Surface {
        let id = Id::new("section_reorder.test.scroll");
        let header = widget::button::custom(widget::Space::new())
            .width(Length::Fill)
            .height(40)
            .on_press(Action::Pressed)
            .into();
        let mut surface = Surface::new(scrolled(
            Some(header),
            vec![block(Key::B), block(Key::C)],
            true,
            Action::Moved,
            |content| widget::scrollable(content).id(id.clone()).height(60).into(),
        ));
        let mut scroll = operation::scrollable::scroll_to::<()>(
            id,
            AbsoluteOffset {
                x: None,
                y: Some(20.0),
            },
        );
        surface.element.as_widget_mut().operate(
            &mut surface.tree,
            Layout::new(&surface.node),
            &surface.renderer,
            &mut scroll,
        );
        surface
    }

    impl Surface {
        fn new(mut element: Element<'static, Action>) -> Self {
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

        fn event_with_capture(&mut self, event: Event, at: Point) -> (Vec<Action>, bool) {
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            self.element.as_widget_mut().update(
                &mut self.tree,
                &event,
                Layout::new(&self.node),
                mouse::Cursor::Available(at),
                &self.renderer,
                &mut clipboard::Null,
                &mut shell,
                &Rectangle::with_size(Size::new(200.0, 120.0)),
            );
            let captured = shell.is_event_captured();
            (messages, captured)
        }

        fn event(&mut self, event: Event, at: Point) -> Vec<Action> {
            self.event_with_capture(event, at).0
        }

        fn focus(&mut self, id: Id) {
            let mut op = operation::focusable::focus::<()>(id);
            self.element.as_widget_mut().operate(
                &mut self.tree,
                Layout::new(&self.node),
                &self.renderer,
                &mut op,
            );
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

    #[test]
    fn a_scrolled_grip_is_found_where_it_is_drawn() {
        let mut surface = scrolled_surface();
        assert_eq!(
            surface.drag(Point::new(10.0, 65.0), Point::new(10.0, 5.0)),
            vec![Action::Moved(Key::C, Some(Key::B))],
            "C's grip shows at 60 to 100, where B's would unscrolled; over the header, C goes first"
        );
        let mut surface = scrolled_surface();
        assert!(
            !surface
                .drag(Point::new(10.0, 30.0), Point::new(10.0, 99.0))
                .iter()
                .any(|action| matches!(action, Action::Moved(..))),
            "at 30, B's grip is scrolled under the header, which moves nothing"
        );
        let mut surface = scrolled_surface();
        assert_eq!(
            surface.drag(Point::new(10.0, 50.0), Point::new(10.0, 95.0)),
            vec![Action::Moved(Key::B, None)],
            "B, half shown, drops below C's shown middle"
        );
    }

    #[test]
    fn alt_up_on_first_block_under_scrolled_header_captures_without_moving() {
        let mut surface = scrolled_surface();
        surface.focus(grip_id(Key::B));
        let alt_up = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::ArrowUp),
            modified_key: keyboard::Key::Named(keyboard::key::Named::ArrowUp),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::ALT,
            text: None,
            repeat: false,
        });
        let (messages, captured) = surface.event_with_capture(alt_up, Point::ORIGIN);
        assert!(
            messages.is_empty(),
            "Alt+Up on first block under fixed header must not move it above header: {messages:?}"
        );
        assert!(captured, "Alt+Up on a focused grip must capture the key");

        // Alt+Down on that same focused grip moves B after C.
        let alt_down = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::ArrowDown),
            modified_key: keyboard::Key::Named(keyboard::key::Named::ArrowDown),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::ALT,
            text: None,
            repeat: false,
        });
        let (messages, captured) = surface.event_with_capture(alt_down, Point::ORIGIN);
        assert_eq!(messages, vec![Action::Moved(Key::B, None)]);
        assert!(captured);
    }

    #[test]
    fn dragging_over_scrolled_header_clamps_indicator_to_scrollable_and_autoscrolls_to_top() {
        let id = Id::new("section_reorder.test.scroll.three");
        // 40-pixel fixed header, then A (0..40), B (40..80), C (80..120) inside
        // a 60-pixel scrollable at y=40..100, scrolled 50px down so A is hidden
        // above the header (y=-10..30), B shows at 40..70, and C shows at 70..100.
        let header: Element<'static, Action> = widget::button::custom(widget::Space::new())
            .width(Length::Fill)
            .height(40)
            .on_press(Action::Pressed)
            .into();
        let rest = [Key::A, Key::B, Key::C]
            .into_iter()
            .map(|key| (identity(key), marked(block(key).1, Mark::Block(key))))
            .collect();
        let mut reorder = Reorder {
            content: widget::column::with_children(vec![
                widget::container(header).width(Length::Fill).into(),
                widget::scrollable(crate::interaction::keyed_list_rows(rest))
                    .id(id.clone())
                    .height(60)
                    .into(),
            ])
            .into(),
            keys: vec![Key::A, Key::B, Key::C],
            enabled: true,
            moved: Box::new(Action::Moved),
        };
        let renderer = super::super::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(&reorder as &dyn Widget<Action, Theme, Renderer>);
        let node = reorder.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(200.0, 120.0)),
        );
        let mut scroll = operation::scrollable::scroll_to::<()>(
            id,
            AbsoluteOffset {
                x: None,
                y: Some(50.0),
            },
        );
        reorder.operate(&mut tree, Layout::new(&node), &renderer, &mut scroll);

        let viewport = Rectangle::with_size(Size::new(200.0, 120.0));
        let send = |reorder: &mut Reorder<'static, Key, Action>,
                    tree: &mut Tree,
                    event: Event,
                    at: Point| {
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            reorder.update(
                tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(at),
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &viewport,
            );
            messages
        };

        // Start dragging C's grip (at y=80) up over the fixed header (y=5).
        assert!(
            send(
                &mut reorder,
                &mut tree,
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Point::new(10.0, 80.0),
            )
            .is_empty()
        );
        assert!(
            send(
                &mut reorder,
                &mut tree,
                Event::Mouse(mouse::Event::CursorMoved {
                    position: Point::new(10.0, 5.0),
                }),
                Point::new(10.0, 5.0),
            )
            .is_empty()
        );

        // Before auto-scroll finishes, the drop indicator stays clamped to the
        // top edge of the scrollable (y = 40.0), never painting over the header.
        let drag = tree
            .state
            .downcast_ref::<State<Key>>()
            .drag
            .as_ref()
            .expect("active drag");
        let indicator = reorder
            .indicator_bounds(drag, Layout::new(&node).bounds(), viewport)
            .expect("drop indicator present");
        assert_eq!(
            indicator.y, 40.0,
            "indicator must clamp to scrollable top, not header: {indicator:?}"
        );

        // Redraw frames while holding over the header auto-scroll all the way
        // back to y = 0.0, bringing A back into view.
        let redraw = Event::Window(window::Event::RedrawRequested(
            cosmic::iced::time::Instant::now(),
        ));
        for _ in 0..10 {
            let _ = send(
                &mut reorder,
                &mut tree,
                redraw.clone(),
                Point::new(10.0, 5.0),
            );
        }
        let drag = tree
            .state
            .downcast_ref::<State<Key>>()
            .drag
            .as_ref()
            .expect("active drag");
        assert_eq!(
            drag.scroll.as_ref().unwrap().translation.y,
            0.0,
            "dragging over header must auto-scroll scrollable back to top"
        );
        let indicator = reorder
            .indicator_bounds(drag, Layout::new(&node).bounds(), viewport)
            .expect("drop indicator present at top");
        assert_eq!(indicator.y, 40.0);

        // Releasing now drops C before A (visible at top), not off-screen.
        let dropped = send(
            &mut reorder,
            &mut tree,
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            Point::new(10.0, 5.0),
        );
        assert_eq!(dropped, vec![Action::Moved(Key::C, Some(Key::A))]);
    }

    #[test]
    fn tall_header_drag_skips_hidden_block_until_autoscroll_reveals_it() {
        let id = Id::new("section_reorder.test.scroll.tall_header");
        // 100-pixel fixed header above a 60-pixel scrollable (y=100..160),
        // scrolled 50px down so A sits at y=50..90 (hidden above clip y=100),
        // B sits at y=90..130 (clipped to 100..130), and C sits at y=130..170.
        let header: Element<'static, Action> = widget::button::custom(widget::Space::new())
            .width(Length::Fill)
            .height(100)
            .on_press(Action::Pressed)
            .into();
        let rest = [Key::A, Key::B, Key::C]
            .into_iter()
            .map(|key| (identity(key), marked(block(key).1, Mark::Block(key))))
            .collect();
        let mut reorder = Reorder {
            content: widget::column::with_children(vec![
                widget::container(header).width(Length::Fill).into(),
                widget::scrollable(crate::interaction::keyed_list_rows(rest))
                    .id(id.clone())
                    .height(60)
                    .into(),
            ])
            .into(),
            keys: vec![Key::A, Key::B, Key::C],
            enabled: true,
            moved: Box::new(Action::Moved),
        };
        let renderer = super::super::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::with_size(Size::new(200.0, 180.0));
        let mut tree = Tree::new(&reorder as &dyn Widget<Action, Theme, Renderer>);
        let node = reorder.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut scroll = operation::scrollable::scroll_to::<()>(
            id,
            AbsoluteOffset {
                x: None,
                y: Some(50.0),
            },
        );
        reorder.operate(&mut tree, Layout::new(&node), &renderer, &mut scroll);

        let send = |reorder: &mut Reorder<'static, Key, Action>,
                    tree: &mut Tree,
                    event: Event,
                    at: Point| {
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            reorder.update(
                tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(at),
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &viewport,
            );
            messages
        };

        // Drag C (y=145) over the tall header (y=30 < A.bounds.y = 50):
        // before() must skip hidden A and target visible B, not off-screen A.
        assert!(
            send(
                &mut reorder,
                &mut tree,
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Point::new(10.0, 145.0),
            )
            .is_empty()
        );
        assert!(
            send(
                &mut reorder,
                &mut tree,
                Event::Mouse(mouse::Event::CursorMoved {
                    position: Point::new(10.0, 30.0),
                }),
                Point::new(10.0, 30.0),
            )
            .is_empty()
        );
        let drag = tree
            .state
            .downcast_ref::<State<Key>>()
            .drag
            .as_ref()
            .expect("active drag");
        assert_eq!(
            before(&drag.blocks, drag.source, drag.position.y),
            Some(Key::B),
            "before() must pass over hidden A even when pointer y < A.bounds.y"
        );
        let indicator = reorder
            .indicator_bounds(drag, Layout::new(&node).bounds(), viewport)
            .expect("indicator present");
        assert_eq!(indicator.y, 100.0);

        // Once auto-scroll brings A into view, before() switches to Some(Key::A).
        let redraw = Event::Window(window::Event::RedrawRequested(
            cosmic::iced::time::Instant::now(),
        ));
        for _ in 0..10 {
            let _ = send(
                &mut reorder,
                &mut tree,
                redraw.clone(),
                Point::new(10.0, 30.0),
            );
        }
        let dropped = send(
            &mut reorder,
            &mut tree,
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            Point::new(10.0, 30.0),
        );
        assert_eq!(dropped, vec![Action::Moved(Key::C, Some(Key::A))]);
    }
}
