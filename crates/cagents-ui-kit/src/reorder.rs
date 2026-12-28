//! Local pointer reordering inside native horizontal scrollables.
//!
//! Layout, cursor and viewport all stay in the scrollable's content coordinates.
//! Only a completed drop reaches the application; pointer motion never mutates
//! its order or clones its editor/terminal state.

use crate::input_trace::HIGHLIGHT_DWELL;
use crate::{
    design,
    model::{CardId, ChannelId},
};
use cosmic::iced::advanced::Renderer as _;
use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, tree},
};
use cosmic::iced::{
    Event, Length, Point, Rectangle, Size, Vector, keyboard, mouse, time::Instant, window,
};
use cosmic::{Element, Renderer, Theme};

const THRESHOLD: f32 = 6.0;
/// The accent's share of the ground under the channel a drop would land in.
const CHANNEL_TARGET_WASH: f32 = 0.2;

/// The channel a drop would land in is shown by its fill; only a high-contrast
/// theme draws an edge around it, in ink.
fn channel_target_edge(theme: &Theme) -> cosmic::iced::Border {
    let high_contrast = theme.cosmic().is_high_contrast;
    cosmic::iced::Border {
        color: design::focused_edge(theme, cosmic::iced::Color::TRANSPARENT),
        width: if high_contrast { 1.0 } else { 0.0 },
        radius: theme.cosmic().corner_radii.radius_s.into(),
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Item {
    pub id: CardId,
    pub start: f32,
    pub width: f32,
}

/// The destination after removing `source`, expressed by a stable successor.
pub fn destination(order: &[CardId], source: CardId, before: Option<CardId>) -> Option<usize> {
    let from = order.iter().position(|id| *id == source)?;
    let to = match before {
        Some(id) if id == source => return None,
        Some(id) => order.iter().position(|candidate| *candidate == id)?,
        None => order.len(),
    };
    Some(to - usize::from(from < to))
}

/// Marks the title region. Buttons beside it stay native, and so do those
/// drawn over it that `cover_handle` marks.
pub fn handle<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    id: CardId,
) -> Element<'a, Message> {
    Element::new(Reorder {
        content: content.into(),
        kind: Kind::Handle(id),
    })
}

/// Wrap content *inside* its horizontal scrollable. Alt mode lets a pane be
/// dragged from anywhere; tab mode starts only at a marked title handle.
pub fn strip<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    items: Vec<Item>,
    alt: bool,
    enabled: bool,
    scroll: Option<Box<dyn Fn(f32) -> Message + 'a>>,
    select: impl Fn(CardId) -> Message + 'a,
    dropped: impl Fn(CardId, Option<CardId>) -> Message + 'a,
) -> Element<'a, Message> {
    Element::new(Reorder {
        content: content.into(),
        kind: Kind::Strip {
            items,
            alt,
            enabled,
            scroll,
            select: Box::new(select),
            dropped: Box::new(dropped),
        },
    })
}

/// A sidebar channel can receive an existing pane without becoming a drag source.
pub fn channel_target<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    channel: ChannelId,
    enabled: bool,
) -> Element<'a, Message> {
    Element::new(Reorder {
        content: content.into(),
        kind: Kind::ChannelTarget { channel, enabled },
    })
}

/// Observe tab drags across the entire native surface, keeping ordinary strip
/// reordering local until a valid channel actually receives the release.
pub fn channel_scope<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    source_strip: Id,
    generation: u64,
    enabled: bool,
    allowed: impl Fn(CardId, ChannelId) -> bool + 'a,
    dropped: impl Fn(CardId, ChannelId) -> Message + 'a,
) -> Element<'a, Message> {
    Element::new(Reorder {
        content: content.into(),
        kind: Kind::ChannelScope {
            source_strip,
            generation,
            enabled,
            allowed: Box::new(allowed),
            dropped: Box::new(dropped),
        },
    })
}

enum Kind<'a, Message> {
    Handle(CardId),
    ChannelTarget {
        channel: ChannelId,
        enabled: bool,
    },
    ChannelScope {
        source_strip: Id,
        generation: u64,
        enabled: bool,
        allowed: Box<dyn Fn(CardId, ChannelId) -> bool + 'a>,
        dropped: Box<dyn Fn(CardId, ChannelId) -> Message + 'a>,
    },
    Strip {
        items: Vec<Item>,
        alt: bool,
        enabled: bool,
        scroll: Option<Box<dyn Fn(f32) -> Message + 'a>>,
        select: Box<dyn Fn(CardId) -> Message + 'a>,
        dropped: Box<dyn Fn(CardId, Option<CardId>) -> Message + 'a>,
    },
}
struct Reorder<'a, Message> {
    content: Element<'a, Message>,
    kind: Kind<'a, Message>,
}
#[derive(Default)]
struct State {
    modifiers: keyboard::Modifiers,
    drag: Option<Drag>,
    suppress_release: bool,
    channel_drag: Option<ChannelDrag>,
    channel_targeted: bool,
    /// The channel a moved drag is over and since when; it is highlighted
    /// once the drag has stayed there for [`HIGHLIGHT_DWELL`].
    channel_candidate: Option<Settling<ChannelId>>,
}

/// Where a moved drag would land, which is marked only once the drag has
/// stayed on it for [`HIGHLIGHT_DWELL`]: sweeping across the strip draws no
/// trail of markers, while a release lands wherever it is at once.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Settling<T> {
    target: T,
    since: Instant,
}

impl<T: PartialEq + Copy> Settling<T> {
    /// Follows `target`, restarting the dwell when it changes. Returns when
    /// the mark is due, for a redraw then.
    fn follow(slot: &mut Option<Self>, target: T, now: Instant) -> Option<Instant> {
        match slot {
            Some(settling) if settling.target == target => None,
            _ => {
                *slot = Some(Self { target, since: now });
                Some(now + HIGHLIGHT_DWELL)
            }
        }
    }

    fn settled(slot: &Option<Self>, now: Instant) -> Option<T> {
        slot.filter(|settling| now >= settling.since + HIGHLIGHT_DWELL)
            .map(|settling| settling.target)
    }
}
struct ChannelDrag {
    source: CardId,
    origin: Point,
    generation: u64,
    moved: bool,
}
struct ChannelTarget {
    channel: ChannelId,
    enabled: bool,
    highlighted: bool,
}
struct WindowHandle(CardId);
/// Something drawn over a pane's handle that takes its own presses.
struct HandleCover(CardId);
struct WindowHandleCover(CardId);
struct ChannelDropBlocker;

/// Keeps a press inside `layout` from starting a drag by the handle of `id`
/// beneath it, such as one on the close button a tab shows over the end of
/// its title. A strip looks for its handles before its content sees the
/// press, so what covers one has to say so, after the handle in the same
/// operation.
pub(crate) fn cover_handle(operation: &mut dyn Operation, layout: Layout<'_>, id: CardId) {
    operation.custom(None, layout.bounds(), &mut HandleCover(id));
    operation.custom(
        None,
        layout.bounds() - layout.virtual_offset(),
        &mut WindowHandleCover(id),
    );
}

/// Sticky headers cover scrolled member rows; the covered channel is not a target.
pub(crate) fn block_channel_drop(operation: &mut dyn Operation, bounds: Rectangle) {
    operation.custom(None, bounds, &mut ChannelDropBlocker);
}

struct ChannelHit {
    point: Point,
    source_strip: Id,
    strip_bounds: Option<Rectangle>,
    source: Option<CardId>,
    target: Option<ChannelId>,
    target_viewport: Option<Rectangle>,
    blocked: bool,
}
impl Operation for ChannelHit {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        _: Rectangle,
        _: Vector,
        _: &mut dyn cosmic::iced::advanced::widget::operation::Scrollable,
    ) {
        if id == Some(&self.source_strip) {
            self.strip_bounds = Some(bounds);
        }
        if id == Some(&Id::new("sidebar.projects.scroll")) {
            self.target_viewport = Some(bounds);
        }
    }
    fn custom(&mut self, _: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        if !bounds.contains(self.point) {
            return;
        }
        if let Some(handle) = state.downcast_ref::<WindowHandle>() {
            self.source = Some(handle.0);
        }
        if let Some(cover) = state.downcast_ref::<WindowHandleCover>() {
            self.source = self.source.filter(|source| *source != cover.0);
        }
        if state.is::<ChannelDropBlocker>() {
            self.blocked = true;
        }
        if let Some(target) = state
            .downcast_ref::<ChannelTarget>()
            .filter(|target| target.enabled)
        {
            self.target = Some(target.channel);
        }
    }
}
struct HighlightChannel(Option<ChannelId>);
impl Operation for HighlightChannel {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(target) = state.downcast_mut::<ChannelTarget>() {
            target.highlighted = target.enabled && self.0 == Some(target.channel);
        }
    }
}
struct Drag {
    source: CardId,
    origin: Point,
    position: Point,
    moved: bool,
    order: Vec<CardId>,
    /// The successor the insertion marker is settling on.
    marker: Option<Settling<Option<CardId>>>,
    /// The successor whose marker the next frame draws, once settled.
    marked: Option<Option<CardId>>,
}
impl Drag {
    /// Where the insertion line is drawn in the strip: nowhere until the drag
    /// has settled, nor beside the tab's own place, where a drop moves nothing.
    fn line(&self, items: &[Item]) -> Option<f32> {
        let successor = self.marked?;
        if destination(&self.order, self.source, successor)
            == self.order.iter().position(|id| *id == self.source)
        {
            return None;
        }
        match successor {
            Some(id) => items
                .iter()
                .find(|item| item.id == id)
                .map(|item| item.start),
            None => items.last().map(|item| item.start + item.width),
        }
    }
}
struct Handle(CardId);
struct Hit {
    point: Point,
    found: Option<CardId>,
}
impl Operation for Hit {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn custom(&mut self, _: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        if !bounds.contains(self.point) {
            return;
        }
        if let Some(handle) = state.downcast_ref::<Handle>() {
            self.found = Some(handle.0);
        }
        if let Some(cover) = state.downcast_ref::<HandleCover>() {
            self.found = self.found.filter(|found| *found != cover.0);
        }
    }
}

fn before(items: &[Item], source: CardId, x: f32) -> Option<CardId> {
    items
        .iter()
        .find(|item| item.id != source && x < item.start + item.width / 2.0)
        .map(|item| item.id)
}

thread_local! {
    /// Set while a channel scope that is cancelling its gesture diffs its
    /// content; see [`diff_retained`].
    static CANCELLING_CHANNEL_GESTURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `diff` with the channel gesture cancelled if `cancel` is set or an
/// enclosing scope already cancelled it, restoring the enclosing value after,
/// even when `diff` unwinds.
fn cancelling_channel_gesture<T>(cancel: bool, diff: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            CANCELLING_CHANNEL_GESTURE.set(self.0);
        }
    }
    let outer = CANCELLING_CHANNEL_GESTURE.get();
    let _restore = Restore(outer);
    CANCELLING_CHANNEL_GESTURE.set(outer || cancel);
    diff()
}

/// A cancelled channel gesture is cleared from every tree under its scope,
/// during the scope's diff, since a modal may keep the base from seeing
/// another event. A widget that keeps a child Tree out of its tree children,
/// where that walk cannot reach it, calls this from its own `diff` for that
/// Tree, whether or not it rebuilds it.
pub(crate) fn diff_retained(tree: &mut Tree) {
    if CANCELLING_CHANNEL_GESTURE.get() {
        clear_channel_gesture(tree);
    }
}

/// Hooks for tests of widgets that hold channel targets.
#[cfg(test)]
pub(crate) mod channel_gesture_tests {
    use super::*;

    /// Highlights a channel's targets, as a settled drag does.
    pub(crate) fn highlight(channel: ChannelId) -> impl Operation {
        HighlightChannel(Some(channel))
    }

    /// Counts the highlighted channel targets it reaches.
    #[derive(Default)]
    pub(crate) struct Highlighted(pub(crate) usize);
    impl Operation for Highlighted {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
            if let Some(target) = state.downcast_ref::<ChannelTarget>() {
                self.0 += usize::from(target.highlighted);
            }
        }
    }

    /// Runs `diff` as a channel scope cancelling its gesture runs it.
    pub(crate) fn cancelling<T>(diff: impl FnOnce() -> T) -> T {
        super::cancelling_channel_gesture(true, diff)
    }
}

fn clear_channel_gesture(tree: &mut Tree) {
    if tree.tag == tree::Tag::of::<State>() {
        let state = tree.state.downcast_mut::<State>();
        state.channel_drag = None;
        state.channel_targeted = false;
        state.channel_candidate = None;
        state.suppress_release |= state.drag.take().is_some();
    }
    for child in &mut tree.children {
        clear_channel_gesture(child);
    }
}

impl<Message> Widget<Message, Theme, Renderer> for Reorder<'_, Message> {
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
        let state = tree.state.downcast_mut::<State>();
        if let Kind::Strip { items, enabled, .. } = &self.kind
            && (!enabled
                || state.drag.as_ref().is_some_and(|drag| {
                    !items
                        .iter()
                        .map(|item| item.id)
                        .eq(drag.order.iter().copied())
                }))
        {
            state.suppress_release |= state.drag.take().is_some();
        }
        let cancel_channel = matches!(&self.kind, Kind::ChannelScope { generation, enabled, .. }
            if !enabled || state.channel_drag.as_ref().is_some_and(|drag| drag.generation != *generation));
        cancelling_channel_gesture(cancel_channel, || {
            tree.diff_children(std::slice::from_mut(&mut self.content));
        });
        if cancel_channel {
            // A modal overlay can consume release without updating the base tree.
            clear_channel_gesture(tree);
        }
    }
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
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
        if let Kind::Handle(id) = self.kind {
            operation.custom(None, layout.bounds(), &mut Handle(id));
            operation.custom(
                None,
                layout.bounds() - layout.virtual_offset(),
                &mut WindowHandle(id),
            );
        }
        if let Kind::ChannelTarget { channel, enabled } = self.kind {
            let state = tree.state.downcast_mut::<State>();
            let mut target = ChannelTarget {
                channel,
                enabled,
                highlighted: state.channel_targeted,
            };
            operation.custom(None, layout.bounds() - layout.virtual_offset(), &mut target);
            state.channel_targeted = target.highlighted;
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
        if let Kind::ChannelScope {
            source_strip,
            generation,
            enabled,
            allowed,
            dropped,
        } = &self.kind
        {
            let mut drag = tree.state.downcast_mut::<State>().channel_drag.take();
            let was_dragging = drag.is_some();
            let cancel = !enabled
                || drag
                    .as_ref()
                    .is_some_and(|drag| drag.generation != *generation)
                || matches!(event, Event::Window(window::Event::Unfocused))
                || matches!(
                    event,
                    Event::Keyboard(keyboard::Event::KeyPressed {
                        key: keyboard::Key::Named(keyboard::key::Named::Escape),
                        ..
                    })
                );
            if cancel {
                drag = None;
            }
            let observe = drag.is_some()
                || (*enabled
                    && matches!(
                        event,
                        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                    ));
            let mut hit = observe
                .then(|| cursor.position())
                .flatten()
                .map(|point| ChannelHit {
                    point,
                    source_strip: source_strip.clone(),
                    strip_bounds: None,
                    source: None,
                    target: None,
                    target_viewport: None,
                    blocked: false,
                });
            if let Some(hit) = hit.as_mut() {
                self.content
                    .as_widget_mut()
                    .operate(&mut tree.children[0], layout, renderer, hit);
            }
            if *enabled
                && !shell.is_event_captured()
                && matches!(
                    event,
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                )
                && let Some(hit) = hit.as_ref()
                && hit
                    .strip_bounds
                    .is_some_and(|bounds| bounds.contains(hit.point))
                && let Some(source) = hit.source
            {
                drag = Some(ChannelDrag {
                    source,
                    origin: hit.point,
                    generation: *generation,
                    moved: false,
                });
            }
            if let (Some(drag), Some(hit)) = (drag.as_mut(), hit.as_ref()) {
                drag.moved |= drag.origin.distance(hit.point) >= THRESHOLD;
            }
            let destination = drag.as_ref().filter(|drag| drag.moved).and_then(|drag| {
                hit.as_ref()
                    .filter(|hit| {
                        !hit.blocked
                            && hit
                                .target_viewport
                                .is_none_or(|bounds| bounds.contains(hit.point))
                    })
                    .and_then(|hit| hit.target)
                    .filter(|channel| allowed(drag.source, *channel))
            });
            let candidate = &mut tree.state.downcast_mut::<State>().channel_candidate;
            let highlighted = match destination {
                Some(channel) => {
                    let now = match event {
                        Event::Window(window::Event::RedrawRequested(now)) => *now,
                        _ => Instant::now(),
                    };
                    if let Some(due) = Settling::follow(candidate, channel, now) {
                        shell.request_redraw_at(due);
                    }
                    Settling::settled(candidate, now)
                }
                None => candidate.take().and(None),
            };
            if drag.is_some() || was_dragging {
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    &mut HighlightChannel(highlighted),
                );
            }
            if matches!(
                event,
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
            ) {
                if let Some((drag, channel)) = drag.take().zip(destination) {
                    // Cancel the source strip's held press before dispatching
                    // the transfer; no adjacent tab or close button may fire.
                    self.content.as_widget_mut().update(
                        &mut tree.children[0],
                        event,
                        layout,
                        mouse::Cursor::Unavailable,
                        renderer,
                        clipboard,
                        shell,
                        viewport,
                    );
                    self.content.as_widget_mut().operate(
                        &mut tree.children[0],
                        layout,
                        renderer,
                        &mut HighlightChannel(None),
                    );
                    shell.publish(dropped(drag.source, channel));
                    shell.capture_event();
                    shell.request_redraw();
                    return;
                }
                drag = None;
            }
            if ((drag.is_some() || was_dragging)
                && matches!(
                    event,
                    Event::Mouse(
                        mouse::Event::CursorMoved { .. }
                            | mouse::Event::ButtonPressed(_)
                            | mouse::Event::ButtonReleased(_)
                    )
                ))
                || (cancel && was_dragging)
            {
                shell.request_redraw();
            }
            tree.state.downcast_mut::<State>().channel_drag = drag;
        }
        if let Kind::Strip {
            items,
            alt,
            enabled,
            scroll,
            select,
            dropped,
        } = &self.kind
        {
            let state = tree.state.downcast_mut::<State>();
            if let Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) = event {
                state.modifiers = *modifiers;
            }
            if matches!(event, Event::Window(window::Event::Unfocused)) {
                state.modifiers = keyboard::Modifiers::empty();
            }
            let cancel = !enabled
                || matches!(event, Event::Window(window::Event::Unfocused))
                || matches!(
                    event,
                    Event::Keyboard(keyboard::Event::KeyPressed {
                        key: keyboard::Key::Named(keyboard::key::Named::Escape),
                        ..
                    })
                )
                || (*alt && !state.modifiers.alt());
            if cancel && state.drag.take().is_some() {
                state.suppress_release = true;
                shell.request_redraw();
            }
            if matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            ) {
                state.suppress_release = false;
            }
            if matches!(
                event,
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
            ) && std::mem::take(&mut state.suppress_release)
            {
                shell.capture_event();
                return;
            }
            let clipped = layout.bounds().intersection(viewport);
            // A tab dragged past the last one onto the control pinned after
            // the tabs, which lies outside their scrollable, is still over
            // the strip.
            let pinned = if *alt {
                0.0
            } else {
                crate::tab_strip::PINNED_WIDTH
            };
            let dragged = cursor.land().position().filter(|point| {
                clipped.is_some_and(|bounds| {
                    Rectangle {
                        width: bounds.width + pinned,
                        ..bounds
                    }
                    .contains(*point)
                })
            });
            // Dropped there it goes last, whichever tabs are scrolled beneath
            // that end of the strip.
            let successor = |drag: &Drag| {
                let past = !*alt
                    && clipped.is_some_and(|bounds| drag.position.x >= bounds.x + bounds.width);
                if past {
                    None
                } else {
                    before(items, drag.source, drag.position.x - layout.bounds().x)
                }
            };
            if !cancel
                && !shell.is_event_captured()
                && matches!(
                    event,
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                )
                && let Some(point) = cursor
                    .position()
                    .filter(|point| clipped.is_some_and(|bounds| bounds.contains(*point)))
            {
                let source = if *alt {
                    let x = point.x - layout.bounds().x;
                    items
                        .iter()
                        .find(|item| x >= item.start && x <= item.start + item.width)
                        .map(|item| item.id)
                } else {
                    let mut hit = Hit { point, found: None };
                    self.content.as_widget_mut().operate(
                        &mut tree.children[0],
                        layout,
                        renderer,
                        &mut hit,
                    );
                    hit.found
                        .filter(|id| items.iter().any(|item| item.id == *id))
                };
                if let Some(source) = source {
                    state.drag = Some(Drag {
                        source,
                        origin: point,
                        position: point,
                        moved: false,
                        order: items.iter().map(|item| item.id).collect(),
                        marker: None,
                        marked: None,
                    });
                    shell.capture_event();
                    return;
                }
            }
            if let Some(drag) = state.drag.as_mut() {
                if let Some(point) = dragged {
                    drag.position = point;
                    drag.moved |= point.distance(drag.origin) >= THRESHOLD;
                }
                if dragged.is_none() {
                    // A release out here moves nothing, so nothing is marked.
                    if drag.marker.take().is_some() {
                        drag.marked = None;
                        shell.request_redraw();
                    }
                } else if drag.moved {
                    let now = match event {
                        Event::Window(window::Event::RedrawRequested(now)) => *now,
                        _ => Instant::now(),
                    };
                    let successor = successor(drag);
                    if let Some(due) = Settling::follow(&mut drag.marker, successor, now) {
                        shell.request_redraw_at(due);
                    }
                    drag.marked = Settling::settled(&drag.marker, now);
                }
                if matches!(
                    event,
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
                ) {
                    let drag = state.drag.take().unwrap();
                    if dragged.is_some() {
                        if drag.moved {
                            let successor = successor(&drag);
                            if destination(&drag.order, drag.source, successor)
                                != drag.order.iter().position(|id| *id == drag.source)
                            {
                                shell.publish(dropped(drag.source, successor));
                            }
                        } else {
                            shell.publish(select(drag.source));
                        }
                    }
                    shell.capture_event();
                    shell.request_redraw();
                    return;
                }
                if matches!(event, Event::Mouse(mouse::Event::CursorMoved { .. })) {
                    shell.capture_event();
                    shell.request_redraw();
                    return;
                }
                // A wheel while held must reach the enclosing scrollable so
                // users can move to tabs beyond the visible strip.
                if let Event::Mouse(mouse::Event::WheelScrolled { delta }) = event {
                    if let Some(scroll) = scroll {
                        let (x, y, scale) = match *delta {
                            mouse::ScrollDelta::Lines { x, y } => (x, y, 60.0),
                            mouse::ScrollDelta::Pixels { x, y } => (x, y, 1.0),
                        };
                        let movement = if x == 0.0 { y } else { x } * scale;
                        let offset = viewport.x - layout.bounds().x;
                        let maximum = (layout.bounds().width - viewport.width).max(0.0);
                        shell.publish(scroll((offset - movement).clamp(0.0, maximum)));
                        shell.capture_event();
                    }
                    return;
                }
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
        if tree
            .state
            .downcast_ref::<State>()
            .channel_drag
            .as_ref()
            .is_some_and(|drag| drag.moved)
        {
            return mouse::Interaction::Grabbing;
        }
        if tree
            .state
            .downcast_ref::<State>()
            .drag
            .as_ref()
            .is_some_and(|drag| drag.moved)
        {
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
        if matches!(self.kind, Kind::ChannelTarget { .. })
            && tree.state.downcast_ref::<State>().channel_targeted
            && let Some(bounds) = layout.bounds().intersection(viewport)
        {
            renderer.fill_quad(
                renderer::Quad {
                    bounds,
                    border: channel_target_edge(theme),
                    ..Default::default()
                },
                design::accent_color(theme).scale_alpha(CHANNEL_TARGET_WASH),
            );
        }
        if let Kind::Strip { items, .. } = &self.kind
            && let Some(drag) = tree
                .state
                .downcast_ref::<State>()
                .drag
                .as_ref()
                .filter(|drag| drag.moved)
            && let Some(clipped) = layout.bounds().intersection(viewport)
        {
            let bounds = layout.bounds();
            let accent = design::accent_color(theme);
            renderer.with_layer(clipped, |renderer| {
                if let Some(source) = items.iter().find(|item| item.id == drag.source) {
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds: Rectangle {
                                x: bounds.x + source.start,
                                y: bounds.y,
                                width: source.width,
                                height: bounds.height.min(design::PRIMARY_CONTROL_SIZE),
                            },
                            ..Default::default()
                        },
                        accent.scale_alpha(0.15),
                    );
                }
                if let Some(x) = drag.line(items) {
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds: Rectangle {
                                x: (bounds.x + x - 1.0).clamp(
                                    clipped.x,
                                    (clipped.x + clipped.width - 2.0).max(clipped.x),
                                ),
                                y: bounds.y,
                                width: 2.0,
                                height: bounds.height,
                            },
                            ..Default::default()
                        },
                        accent,
                    );
                }
            });
        }
    }
    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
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
    /// Fills mark a drop's channel and the current find match. Neither is
    /// outlined, except in ink where the theme asks for high contrast.
    #[test]
    fn a_marked_place_has_no_accent_outline() {
        for (theme, high_contrast) in [
            (super::Theme::dark(), false),
            (super::Theme::light(), false),
            (super::Theme::dark_hc(), true),
            (super::Theme::light_hc(), true),
        ] {
            let accent = crate::design::accent_color(&theme);
            for edge in [
                super::channel_target_edge(&theme),
                crate::text_selection::find_mark(&theme, true).1,
            ] {
                assert_eq!(edge.width > 0.0, high_contrast);
                assert_ne!(edge.color, accent);
            }
        }
    }

    use super::*;
    use cosmic::{
        iced::{
            Font, Pixels,
            advanced::{clipboard, renderer::Headless},
        },
        widget,
    };

    #[derive(Debug, Clone, PartialEq)]
    enum Action {
        Select(CardId),
        Close(CardId),
        Drop(CardId, Option<CardId>),
        Scroll(f32),
        Move(CardId, ChannelId),
    }

    /// Keeps its child's Tree in its own state, out of the tree children, as
    /// the sidebar's cached project list does.
    struct Retained<'a>(Element<'a, Action>);
    impl Widget<Action, Theme, Renderer> for Retained<'_> {
        fn tag(&self) -> tree::Tag {
            tree::Tag::of::<Tree>()
        }
        fn state(&self) -> tree::State {
            tree::State::new(Tree::new(&self.0))
        }
        fn children(&self) -> Vec<Tree> {
            Vec::new()
        }
        fn diff(&mut self, tree: &mut Tree) {
            let child = tree.state.downcast_mut::<Tree>();
            child.diff(self.0.as_widget_mut());
            diff_retained(child);
        }
        fn size(&self) -> Size<Length> {
            self.0.as_widget().size()
        }
        fn layout(
            &mut self,
            tree: &mut Tree,
            renderer: &Renderer,
            limits: &layout::Limits,
        ) -> layout::Node {
            let child = tree.state.downcast_mut::<Tree>();
            self.0.as_widget_mut().layout(child, renderer, limits)
        }
        fn operate(
            &mut self,
            tree: &mut Tree,
            layout: Layout<'_>,
            renderer: &Renderer,
            operation: &mut dyn Operation,
        ) {
            let child = tree.state.downcast_mut::<Tree>();
            self.0
                .as_widget_mut()
                .operate(child, layout, renderer, operation);
        }
        fn update(
            &mut self,
            tree: &mut Tree,
            event: &Event,
            layout: Layout<'_>,
            cursor: mouse::Cursor,
            renderer: &Renderer,
            clipboard: &mut dyn Clipboard,
            shell: &mut Shell<'_, Action>,
            viewport: &Rectangle,
        ) {
            let child = tree.state.downcast_mut::<Tree>();
            self.0.as_widget_mut().update(
                child, event, layout, cursor, renderer, clipboard, shell, viewport,
            );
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
            let child = tree.state.downcast_ref::<Tree>();
            self.0
                .as_widget()
                .draw(child, renderer, theme, style, layout, cursor, viewport);
        }
    }

    fn tabs(ids: &[CardId], alt: bool) -> Element<'static, Action> {
        let row = widget::row::with_children(ids.iter().map(|&id| {
            crate::tab_strip::middle_click_close(
                widget::row::with_children(vec![
                    handle(
                        widget::button::custom(cosmic::iced::widget::Space::new())
                            .width(60)
                            .height(30)
                            .padding(0)
                            .on_press(Action::Select(id)),
                        id,
                    ),
                    widget::button::custom(cosmic::iced::widget::Space::new())
                        .width(20)
                        .height(30)
                        .padding(0)
                        .on_press(Action::Close(id))
                        .into(),
                ]),
                Action::Close(id),
            )
        }))
        .height(30);
        let content = strip(
            row,
            ids.iter()
                .enumerate()
                .map(|(index, &id)| Item {
                    id,
                    start: index as f32 * 80.0,
                    width: 80.0,
                })
                .collect(),
            alt,
            true,
            alt.then(|| Box::new(Action::Scroll) as Box<dyn Fn(f32) -> Action>),
            Action::Select,
            Action::Drop,
        );
        crate::interaction::horizontal_wheel(
            widget::scrollable::horizontal(content)
                .id(widget::Id::new("reorder.test"))
                .direction(cosmic::iced::widget::scrollable::Direction::Horizontal(
                    cosmic::iced::widget::scrollable::Scrollbar::hidden(),
                ))
                .width(160)
                .height(30),
        )
    }

    struct Surface {
        element: Element<'static, Action>,
        tree: Tree,
        renderer: Renderer,
        node: layout::Node,
    }
    impl Surface {
        fn new(ids: &[CardId], alt: bool) -> Self {
            let renderer = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(Renderer::new(
                    Font::default(),
                    Pixels(14.0),
                    Some("tiny-skia"),
                ))
                .unwrap();
            let mut element = tabs(ids, alt);
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(160.0, 30.0)),
            );
            Self {
                element,
                tree,
                renderer,
                node,
            }
        }
        fn event(&mut self, event: Event, x: f32) -> Vec<Action> {
            let mut messages = Vec::new();
            self.element.as_widget_mut().update(
                &mut self.tree,
                &event,
                Layout::new(&self.node),
                mouse::Cursor::Available(Point::new(x, 15.0)),
                &self.renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &Rectangle::with_size(self.node.size()),
            );
            messages
        }
        fn scroll(&mut self, x: f32) {
            self.element.as_widget_mut().operate(
                &mut self.tree,
                Layout::new(&self.node),
                &self.renderer,
                &mut cosmic::iced::advanced::widget::operation::scrollable::scroll_to::<()>(
                    widget::Id::new("reorder.test"),
                    cosmic::iced::widget::scrollable::AbsoluteOffset {
                        x: Some(x),
                        y: Some(0.0),
                    },
                ),
            );
        }
        fn press(&mut self, x: f32) -> Vec<Action> {
            self.event(
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                x,
            )
        }
        fn moved(&mut self, x: f32) -> Vec<Action> {
            self.event(
                Event::Mouse(mouse::Event::CursorMoved {
                    position: Point::new(x, 15.0),
                }),
                x,
            )
        }
        fn release(&mut self, x: f32) -> Vec<Action> {
            self.event(
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                x,
            )
        }
    }

    fn marked(tree: &Tree) -> Option<Option<CardId>> {
        if tree.tag == tree::Tag::of::<State>()
            && let Some(drag) = tree.state.downcast_ref::<State>().drag.as_ref()
        {
            return drag.marked;
        }
        tree.children.iter().find_map(marked)
    }

    #[test]
    fn the_insertion_marker_waits_for_the_drag_to_rest_but_the_drop_does_not() {
        let ids = [CardId::new(), CardId::new()];
        let mut surface = Surface::new(&ids, false);
        let redraw = |surface: &mut Surface, at, x| {
            surface.event(Event::Window(window::Event::RedrawRequested(at)), x)
        };
        assert!(surface.press(10.0).is_empty());
        assert!(surface.moved(100.0).is_empty());
        assert!(surface.moved(150.0).is_empty());
        assert_eq!(marked(&surface.tree), None, "sweeping draws no marker");
        redraw(&mut surface, Instant::now() + HIGHLIGHT_DWELL, 150.0);
        assert_eq!(
            marked(&surface.tree),
            Some(None),
            "resting at the end marks the end"
        );
        assert!(surface.moved(10.0).is_empty());
        assert_eq!(
            marked(&surface.tree),
            None,
            "a new place hides the old marker until the drag rests there"
        );
        assert!(surface.moved(150.0).is_empty());
        assert_eq!(
            surface.release(150.0),
            vec![Action::Drop(ids[0], None)],
            "an unsettled drag still drops where it is"
        );
    }

    #[test]
    fn the_insertion_line_shows_only_where_a_drop_would_move_the_tab() {
        fn line(tree: &Tree, items: &[Item]) -> Option<f32> {
            if tree.tag == tree::Tag::of::<State>()
                && let Some(drag) = tree.state.downcast_ref::<State>().drag.as_ref()
            {
                return drag.line(items);
            }
            tree.children.iter().find_map(|child| line(child, items))
        }
        let ids = [CardId::new(), CardId::new()];
        let items = [0, 1].map(|index| Item {
            id: ids[index],
            start: index as f32 * 80.0,
            width: 80.0,
        });
        let mut surface = Surface::new(&ids, false);
        // After each move: what the frame then draws, and what one draws once
        // the drag has rested there.
        let rest = |surface: &mut Surface, x| {
            assert!(surface.moved(x).is_empty());
            let sweeping = line(&surface.tree, &items);
            surface.event(
                Event::Window(window::Event::RedrawRequested(
                    Instant::now() + HIGHLIGHT_DWELL,
                )),
                x,
            );
            (sweeping, line(&surface.tree, &items))
        };
        assert!(surface.press(10.0).is_empty());
        assert_eq!(rest(&mut surface, 100.0), (None, None), "its own place");
        assert_eq!(rest(&mut surface, 150.0), (None, Some(160.0)), "the end");
        assert_eq!(rest(&mut surface, 400.0), (None, None), "off the strip");
        assert_eq!(rest(&mut surface, 150.0), (None, Some(160.0)), "back on it");
        assert_eq!(surface.release(150.0), vec![Action::Drop(ids[0], None)]);
    }

    #[test]
    fn dropping_a_tab_on_a_channel_transfers_without_selecting_or_reordering() {
        for (allowed, scroll) in [(false, 0.0), (true, 0.0), (true, 80.0)] {
            let ids = [CardId::new(), CardId::new(), CardId::new(), CardId::new()];
            let channel = ChannelId::new();
            let mut surface = Surface::new(&ids, false);
            let target = channel_target(
                widget::button::custom(widget::Space::new())
                    .width(120)
                    .height(30)
                    .on_press(Action::Select(ids[1])),
                channel,
                true,
            );
            surface.element = channel_scope(
                widget::row::with_children(vec![target, tabs(&ids, false)]),
                widget::Id::new("reorder.test"),
                1,
                true,
                move |_, _| allowed,
                Action::Move,
            );
            surface.tree = Tree::new(surface.element.as_widget());
            surface.node = surface.element.as_widget_mut().layout(
                &mut surface.tree,
                &surface.renderer,
                &layout::Limits::new(Size::ZERO, Size::new(280.0, 30.0)),
            );
            surface.scroll(scroll);
            assert!(surface.press(130.0).is_empty());
            assert!(surface.moved(20.0).is_empty());
            let moved = if scroll > 0.0 { ids[1] } else { ids[0] };
            assert_eq!(
                surface.release(20.0),
                if allowed {
                    vec![Action::Move(moved, channel)]
                } else {
                    vec![]
                }
            );
            assert!(
                surface.release(130.0).is_empty(),
                "the original held tab press was cancelled"
            );
        }
    }

    const CHANNEL: f32 = 120.0;

    /// Tabs drawn as the title bar's are, each with its close button over the
    /// end of the title it is dragged by, beside a channel that takes tabs.
    fn covered_tabs(ids: &[CardId], channel: ChannelId) -> Element<'static, Action> {
        use crate::ui_controls::{hover_reveal, row_end};

        let row = widget::row::with_children(ids.iter().map(|&id| {
            let region = hover_reveal::Region::new();
            let title = handle(
                widget::button::custom(cosmic::iced::widget::Space::new())
                    .width(80)
                    .height(30)
                    .padding(0)
                    .on_press(Action::Select(id)),
                id,
            );
            let close = widget::button::custom(cosmic::iced::widget::Space::new())
                .width(20)
                .height(30)
                .padding(0)
                .on_press(Action::Close(id));
            widget::container(hover_reveal::region(
                row_end(title, None)
                    .height(Length::Fill)
                    .tab_actions(close, &region, id, false, true),
                &region,
            ))
            .width(80)
            .into()
        }))
        .height(30);
        let items = ids
            .iter()
            .enumerate()
            .map(|(index, &id)| Item {
                id,
                start: index as f32 * 80.0,
                width: 80.0,
            })
            .collect();
        let tabs = widget::scrollable::horizontal(strip(
            row,
            items,
            false,
            true,
            None,
            Action::Select,
            Action::Drop,
        ))
        .id(widget::Id::new("reorder.test"))
        .width(160)
        .height(30);
        let target = channel_target(
            widget::Space::new().width(CHANNEL).height(30),
            channel,
            true,
        );
        widget::row::with_children(vec![target, tabs.into()]).into()
    }

    impl Surface {
        /// `content` in a scope whose channels take any tab.
        fn scoped(content: Element<'static, Action>) -> Self {
            let mut surface = Self::new(&[], false);
            surface.element = channel_scope(
                content,
                widget::Id::new("reorder.test"),
                1,
                true,
                |_, _| true,
                Action::Move,
            );
            surface.tree = Tree::new(surface.element.as_widget());
            surface.node = surface.element.as_widget_mut().layout(
                &mut surface.tree,
                &surface.renderer,
                &layout::Limits::new(Size::ZERO, Size::new(280.0, 200.0)),
            );
            surface
        }

        /// Rests at `from`, where a frame shows a tab's button, then drags to
        /// `to`.
        fn dragged(&mut self, from: f32, to: f32) -> Vec<Action> {
            use cosmic::iced::advanced::Renderer as _;

            let extent = Rectangle::with_size(self.node.size());
            self.moved(from);
            self.renderer.reset(extent);
            self.element.as_widget().draw(
                &self.tree,
                &mut self.renderer,
                &Theme::dark(),
                &renderer::Style::default(),
                Layout::new(&self.node),
                mouse::Cursor::Available(Point::new(from, 15.0)),
                &extent,
            );
            let mut actions = self.press(from);
            actions.extend(self.moved(to));
            actions.extend(self.release(to));
            actions
        }
    }

    #[test]
    fn a_button_drawn_over_a_handle_takes_no_part_in_a_drag() {
        let ids = [CardId::new(), CardId::new()];
        let channel = ChannelId::new();
        let mut surface = Surface::scoped(covered_tabs(&ids, channel));
        let (title, close) = (CHANNEL + 10.0, CHANNEL + 70.0);
        let (second, over_channel) = (CHANNEL + 150.0, 20.0);
        assert_eq!(surface.dragged(close, close), [Action::Close(ids[0])]);
        assert_eq!(surface.dragged(close, over_channel), []);
        assert_eq!(surface.dragged(close, second), []);
        assert_eq!(surface.dragged(title, title), [Action::Select(ids[0])]);
        assert_eq!(
            surface.dragged(title, over_channel),
            [Action::Move(ids[0], channel)]
        );
        assert_eq!(surface.dragged(title, second), [Action::Drop(ids[0], None)]);
    }

    /// A list under the tabs that has scrolled leaves its first rows, unseen,
    /// where the tabs are, and their buttons over a tab's title.
    #[test]
    fn a_button_scrolled_out_of_view_covers_no_tab() {
        use crate::ui_controls::{RowFill, hover_reveal, row_end};

        let ids = [CardId::new(), CardId::new()];
        let channel = ChannelId::new();
        let title = CHANNEL + 20.0;
        let list = widget::scrollable::vertical(widget::column::with_children((0..6).map(|_| {
            let region = hover_reveal::Region::new();
            hover_reveal::region(
                row_end(widget::Space::new().width(Length::Fill).height(30), None).actions(
                    widget::button::custom(cosmic::iced::widget::Space::new())
                        .width(20)
                        .height(30)
                        .padding(0)
                        .on_press(Action::Scroll(0.0)),
                    &region,
                    RowFill {
                        ground: design::base,
                        selected: false,
                    },
                ),
                &region,
            )
        })))
        .id(widget::Id::new("list"))
        .width(title + 10.0)
        .height(60);
        let mut surface = Surface::scoped(
            widget::column::with_children(vec![covered_tabs(&ids, channel), list.into()]).into(),
        );
        for (offset, place) in [(0.0, "in view"), (30.0, "over the tabs")] {
            surface.element.as_widget_mut().operate(
                &mut surface.tree,
                Layout::new(&surface.node),
                &surface.renderer,
                &mut cosmic::iced::advanced::widget::operation::scrollable::scroll_to::<()>(
                    widget::Id::new("list"),
                    cosmic::iced::widget::scrollable::AbsoluteOffset {
                        x: Some(0.0),
                        y: Some(offset),
                    },
                ),
            );
            assert_eq!(
                surface.dragged(title, 20.0),
                [Action::Move(ids[0], channel)],
                "with the first row {place}"
            );
        }
    }

    #[test]
    fn changing_workspaces_cancels_a_retained_channel_drag() {
        let ids = [CardId::new(), CardId::new()];
        let channel = ChannelId::new();
        let make = |generation| {
            let target = channel_target(
                widget::button::custom(widget::Space::new())
                    .width(120)
                    .height(30)
                    .on_press(Action::Select(ids[1])),
                channel,
                true,
            );
            channel_scope(
                widget::row::with_children(vec![target, tabs(&ids, false)]),
                widget::Id::new("reorder.test"),
                generation,
                true,
                |_, _| true,
                Action::Move,
            )
        };
        let mut surface = Surface::new(&ids, false);
        surface.element = make(1);
        surface.tree = Tree::new(surface.element.as_widget());
        surface.node = surface.element.as_widget_mut().layout(
            &mut surface.tree,
            &surface.renderer,
            &layout::Limits::new(Size::ZERO, Size::new(280.0, 30.0)),
        );
        assert!(surface.press(130.0).is_empty());
        assert!(surface.moved(20.0).is_empty());
        surface.element = make(2);
        surface.tree.diff(surface.element.as_widget_mut());
        surface.node = surface.element.as_widget_mut().layout(
            &mut surface.tree,
            &surface.renderer,
            &layout::Limits::new(Size::ZERO, Size::new(280.0, 30.0)),
        );
        assert!(
            surface.release(20.0).is_empty(),
            "a stale drag must never move the prior workspace's pane"
        );
    }

    #[test]
    fn queued_pointer_events_keep_their_targets_across_view_rebuilds() {
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};

        let ids = [CardId::new(), CardId::new()];
        let mut renderer = Surface::new(&ids, false).renderer;
        let moved = |x| {
            Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(x, 15.0),
            })
        };
        let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let release = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));

        for rebuild in [false, true] {
            let mut ui = UserInterface::build(
                tabs(&ids, false),
                Size::new(160.0, 30.0),
                Cache::new(),
                &mut renderer,
            );
            let mut messages = Vec::new();
            let events = if rebuild {
                let _ = ui.update(
                    &[moved(10.0)],
                    mouse::Cursor::Available(Point::new(10.0, 15.0)),
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut messages,
                );
                ui = UserInterface::build(
                    tabs(&ids, false),
                    Size::new(160.0, 30.0),
                    ui.into_cache(),
                    &mut renderer,
                );
                // Winit may redraw at the batch's final pointer position before
                // draining the queued press/move/release at AboutToWait.
                let _ = ui.update(
                    &[Event::Window(cosmic::iced::window::Event::RedrawRequested(
                        std::time::Instant::now(),
                    ))],
                    mouse::Cursor::Available(Point::new(150.0, 15.0)),
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut messages,
                );
                vec![press.clone(), moved(150.0), release.clone()]
            } else {
                vec![moved(10.0), press.clone(), moved(150.0), release.clone()]
            };
            let (_, statuses) = ui.update(
                &events,
                mouse::Cursor::Available(Point::new(150.0, 15.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(statuses.len(), events.len());
            assert_eq!(
                messages,
                vec![Action::Drop(ids[0], None)],
                "rebuild={rebuild}"
            );
        }

        // A complete click must also retain its target when the pointer moves
        // elsewhere before the window dispatches the pending input.
        let mut ui = UserInterface::build(
            tabs(&ids, false),
            Size::new(160.0, 30.0),
            Cache::new(),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let _ = ui.update(
            &[moved(70.0), press, release, moved(150.0)],
            mouse::Cursor::Available(Point::new(150.0, 15.0)),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert_eq!(messages, vec![Action::Close(ids[0])]);

        // Leaving the window after a completed click must not erase that
        // click's position; a release after leaving must not close anything.
        for (events, expected) in [
            (
                vec![
                    moved(70.0),
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::CursorLeft),
                ],
                vec![Action::Close(ids[0])],
            ),
            (
                vec![
                    moved(70.0),
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::CursorLeft),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                ],
                vec![],
            ),
        ] {
            let mut ui = UserInterface::build(
                tabs(&ids, false),
                Size::new(160.0, 30.0),
                Cache::new(),
                &mut renderer,
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                &events,
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(messages, expected);
            messages.clear();
            ui = UserInterface::build(
                tabs(&ids, false),
                Size::new(160.0, 30.0),
                ui.into_cache(),
                &mut renderer,
            );
            // Wayland can retain a stale backend position after CursorLeft.
            let _ = ui.update(
                &[
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                ],
                mouse::Cursor::Available(Point::new(70.0, 15.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert!(messages.is_empty());

            // Some backends report enter without a separate motion. Recover
            // the supplied position at the enter itself, after the cached
            // leave has already protected the preceding stale click.
            ui = UserInterface::build(
                tabs(&ids, false),
                Size::new(160.0, 30.0),
                ui.into_cache(),
                &mut renderer,
            );
            let _ = ui.update(
                &[
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::CursorEntered),
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                ],
                mouse::Cursor::Available(Point::new(70.0, 15.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(messages, vec![Action::Close(ids[0])]);
        }
    }

    #[test]
    fn clicks_below_threshold_select_and_close_controls_do_not_arm_a_drag() {
        let ids = [CardId::new(), CardId::new(), CardId::new()];
        let mut surface = Surface::new(&ids, false);
        assert!(surface.press(10.0).is_empty());
        assert!(surface.moved(14.0).is_empty());
        assert_eq!(surface.release(14.0), vec![Action::Select(ids[0])]);
        assert!(surface.press(70.0).is_empty());
        assert_eq!(surface.release(70.0), vec![Action::Close(ids[0])]);
        assert!(surface.press(70.0).is_empty());
        assert!(surface.moved(140.0).is_empty());
        assert!(surface.release(140.0).is_empty());
        assert_eq!(
            surface.event(
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Middle)),
                10.0
            ),
            vec![Action::Close(ids[0])]
        );
    }

    #[test]
    fn scrolled_drag_uses_content_coordinates_and_wheel_reaches_offscreen_tabs() {
        let ids = [CardId::new(), CardId::new(), CardId::new(), CardId::new()];
        let mut surface = Surface::new(&ids, false);
        surface.scroll(80.0);
        assert!(surface.press(10.0).is_empty());
        assert!(surface.moved(20.0).is_empty());
        assert!(
            surface
                .event(
                    Event::Mouse(mouse::Event::WheelScrolled {
                        delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -80.0 }
                    }),
                    20.0
                )
                .is_empty()
        );
        assert!(surface.moved(140.0).is_empty());
        assert_eq!(surface.release(140.0), vec![Action::Drop(ids[1], None)]);
    }

    #[test]
    fn alt_pane_drag_reserves_content_only_with_alt_and_scrolls_while_held() {
        let ids = [CardId::new(), CardId::new(), CardId::new(), CardId::new()];
        let mut surface = Surface::new(&ids, true);
        assert!(surface.press(70.0).is_empty());
        assert_eq!(surface.release(70.0), vec![Action::Close(ids[0])]);
        surface.event(
            Event::Keyboard(keyboard::Event::ModifiersChanged(keyboard::Modifiers::ALT)),
            70.0,
        );
        assert!(surface.press(70.0).is_empty());
        assert!(surface.moved(80.0).is_empty());
        assert_eq!(
            surface.event(
                Event::Mouse(mouse::Event::WheelScrolled {
                    delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -80.0 }
                }),
                80.0
            ),
            vec![Action::Scroll(80.0)]
        );
        surface.scroll(80.0);
        assert_eq!(
            surface.release(140.0),
            vec![Action::Drop(ids[0], Some(ids[3]))]
        );
    }

    #[test]
    fn blur_escape_modifier_release_and_removed_targets_cancel_drag() {
        let ids = [CardId::new(), CardId::new(), CardId::new()];
        let escape = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        for cancel in [Event::Window(window::Event::Unfocused), escape] {
            let mut surface = Surface::new(&ids, false);
            surface.press(10.0);
            surface.moved(140.0);
            assert!(surface.event(cancel, 140.0).is_empty());
            assert!(surface.release(140.0).is_empty());
        }
        let mut surface = Surface::new(&ids, true);
        surface.event(
            Event::Keyboard(keyboard::Event::ModifiersChanged(keyboard::Modifiers::ALT)),
            10.0,
        );
        surface.press(10.0);
        surface.moved(140.0);
        surface.event(
            Event::Keyboard(keyboard::Event::ModifiersChanged(
                keyboard::Modifiers::empty(),
            )),
            140.0,
        );
        assert!(surface.release(140.0).is_empty());
        surface.event(
            Event::Keyboard(keyboard::Event::ModifiersChanged(keyboard::Modifiers::ALT)),
            70.0,
        );
        surface.press(70.0);
        surface.event(Event::Window(window::Event::Unfocused), 70.0);
        // Alt can be released in another window without this widget seeing a
        // modifier event. A fresh plain press must reach the native control.
        assert!(surface.press(70.0).is_empty());
        assert_eq!(surface.release(70.0), vec![Action::Close(ids[0])]);
        let mut surface = Surface::new(&ids, false);
        surface.press(10.0);
        surface.moved(140.0);
        let mut replacement = tabs(&ids[..2], false);
        surface.tree.diff(replacement.as_widget_mut());
        surface.element = replacement;
        assert!(surface.release(140.0).is_empty());
    }

    #[test]
    fn modal_captured_release_cannot_resume_a_channel_drag_after_view_diff() {
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        struct Highlights(usize);
        impl Operation for Highlights {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
                if let Some(target) = state.downcast_ref::<ChannelTarget>() {
                    self.0 += usize::from(target.highlighted);
                }
            }
        }
        let ids = [CardId::new(), CardId::new()];
        let channel = ChannelId::new();
        let make = |generation, modal: bool, retained: bool| {
            let target = channel_target(
                widget::button::custom(widget::Space::new())
                    .width(120)
                    .height(30)
                    .on_press(Action::Select(ids[1])),
                channel,
                true,
            );
            let target = if retained {
                Element::new(Retained(target))
            } else {
                target
            };
            let base = channel_scope(
                widget::row::with_children(vec![target, tabs(&ids, false)]),
                Id::new("reorder.test"),
                generation,
                !modal,
                |_, _| true,
                Action::Move,
            );
            let popover = widget::popover(base).id(Id::new("reorder.modal"));
            let popover = if modal {
                popover
                    .modal(true)
                    .popup(widget::Space::new().width(10).height(10))
            } else {
                popover
            };
            Element::from(popover)
        };
        let moved = |x| {
            Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(x, 15.0),
            })
        };
        let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let release = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
        let mut renderer = Surface::new(&ids, false).renderer;
        for (modal, retained) in [(true, false), (false, false), (true, true), (false, true)] {
            let mut ui = UserInterface::build(
                make(1, false, retained),
                Size::new(280.0, 30.0),
                Cache::new(),
                &mut renderer,
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                &[moved(130.0), press.clone(), moved(20.0)],
                mouse::Cursor::Available(Point::new(20.0, 15.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert!(messages.is_empty());
            let mut highlighted = Highlights(0);
            ui.operate(&renderer, &mut highlighted);
            assert_eq!(
                highlighted.0, 0,
                "a drag passing over a channel does not highlight it yet"
            );
            let _ = ui.update(
                &[Event::Window(window::Event::RedrawRequested(
                    Instant::now() + HIGHLIGHT_DWELL,
                ))],
                mouse::Cursor::Available(Point::new(20.0, 15.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            let mut highlighted = Highlights(0);
            ui.operate(&renderer, &mut highlighted);
            assert_eq!(
                highlighted.0, 1,
                "the actual native drag settled on its channel target"
            );
            let generation = if modal { 1 } else { 2 };
            ui = UserInterface::build(
                make(generation, modal, retained),
                Size::new(280.0, 30.0),
                ui.into_cache(),
                &mut renderer,
            );
            let mut highlighted = Highlights(0);
            ui.operate(&renderer, &mut highlighted);
            assert_eq!(
                highlighted.0, 0,
                "diff must clear highlights before any base event"
            );
            let (_, statuses) = ui.update(
                std::slice::from_ref(&release),
                mouse::Cursor::Available(Point::new(20.0, 15.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            if modal {
                assert_eq!(statuses, vec![cosmic::iced::event::Status::Captured]);
            }
            assert!(messages.is_empty());
            ui = UserInterface::build(
                make(generation, false, retained),
                Size::new(280.0, 30.0),
                ui.into_cache(),
                &mut renderer,
            );
            let _ = ui.update(
                &[press.clone(), release.clone()],
                mouse::Cursor::Available(Point::new(20.0, 15.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(
                messages,
                vec![Action::Select(ids[1])],
                "a new channel click cannot reuse the old pane drag"
            );
            messages.clear();
            let _ = ui.update(
                &[moved(130.0), press.clone(), moved(20.0), release.clone()],
                mouse::Cursor::Available(Point::new(20.0, 15.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(
                messages,
                vec![Action::Move(ids[0], channel)],
                "a fresh drag still works"
            );
        }
    }
}
