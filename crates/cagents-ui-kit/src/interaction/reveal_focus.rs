//! Scroll a scrollable so the control that takes focus inside it is in view.
use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use cosmic::iced::time::{Duration, Instant};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector, keyboard, mouse, touch, window};
use cosmic::{Element, Renderer, Theme};

use crate::sticky_tree::RevealInset;

/// How many frames after a key the reveal waits for focus to move: the app
/// may answer the key by focusing a control a frame or two later.
const SETTLE_FRAMES: u8 = 3;

/// How long after a key the reveal waits for focus to move at most, since
/// an idle window draws no frames to count.
const SETTLE_TIME: Duration = Duration::from_millis(250);

/// `content`, a scrollable, scrolled just far enough to show a control that
/// the keyboard moves focus to inside it, by Tab, an arrow key or a shortcut
/// the app answers by focusing a control, clear of the fades at its edges.
/// Inside a [`focus_group`] the whole group shows, so a field comes with its
/// label and the line under it; of one group in another, the outer. Focus
/// taken by the pointer never scrolls: the person is looking at what they
/// clicked, and a person who scrolls the focused control away keeps the view
/// they chose.
///
/// Tab brings what it reaches into view wherever it is, through
/// [`reveal_focused`], so only a scrollable whose focus other keys or the app
/// move needs this. The scrollables nested in `content`, such as a list in a
/// dialog, scroll with it.
pub fn reveal_focus<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Marked {
        content: content.into(),
        role: Role::Reveal,
        id: None,
    })
}

/// `content`, a control with the label and notes that belong to it, which show
/// together when the control is scrolled to for taking focus. Of a group
/// taller than the view, the control and what is below it show, if they fit.
/// A group in another shows alone where the outer one doesn't fit.
pub fn focus_group<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Marked {
        content: content.into(),
        role: Role::Group,
        id: None,
    })
}

/// A [`focus_group`] that [`reveal_group`] finds by `id`.
pub fn named_focus_group<'a, Message: 'a>(
    id: Id,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Marked {
        content: content.into(),
        role: Role::Group,
        id: Some(id),
    })
}

/// `content`, a scrollable whose owner decides where it is scrolled to, such as
/// the workspace's panes and the camera over them: no reveal moves it, only
/// what is inside it.
pub fn holds_place<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Marked {
        content: content.into(),
        role: Role::Placed,
        id: None,
    })
}

/// A wrapper that marks its content for [`FindFocus`].
struct Marked<'a, Message> {
    content: Element<'a, Message>,
    role: Role,
    /// What [`reveal_group`] knows a group by.
    id: Option<Id>,
}

/// What a [`Marked`] wrapper says about its content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    /// A scrollable that reveals focus within itself.
    Reveal,
    /// A control and the text about it, revealed together.
    Group,
    /// A scrollable its owner places.
    Placed,
}

/// Where focus stood when the last key arrived.
#[derive(Default)]
struct State {
    /// The control focused before the last key was handled, by its place
    /// among the controls that can take focus. Most controls are given a
    /// new id each time the view is built, and a key rebuilds it, so the
    /// place is what stays the same while focus does.
    before: Option<usize>,
    /// Frames left to wait for the last key to move focus.
    settling: u8,
    /// When the wait for the last key ends regardless.
    until: Option<Instant>,
}

impl State {
    /// Whether a key's move is still awaited at `now`.
    fn settling(&self, now: Instant) -> bool {
        self.settling > 0 && self.until.is_some_and(|until| now < until)
    }

    fn settle(&mut self) {
        self.settling = 0;
        self.until = None;
    }
}

/// A region the walk is inside.
enum Frame {
    Scrollable(View),
    /// A [`focus_group`].
    Group(Rectangle),
}

/// A scrollable the walk is inside.
struct View {
    /// Its place among the scrollables of the walk.
    index: usize,
    bounds: Rectangle,
    content: Size,
    offset: Vector,
    /// Whether the walk has passed a control Tab stops at in it.
    passed: bool,
    /// Whether its owner places it, so it stays where it is.
    placed: bool,
    /// The pinned headers around the scrollable itself, set aside while the
    /// walk is inside it.
    around: Vec<RevealInset>,
}

/// A scrollable to scroll, by its place in the walk, and the offset from its
/// start to scroll it to.
struct Move {
    index: usize,
    offset: Vector,
}

/// Finds what has the keyboard focus, and what every scrollable around it has
/// to scroll to for it to be in view. As a whole operation, scrolls them so.
#[derive(Default)]
struct FindFocus {
    /// How many scrollables the walk has passed.
    scrollables: usize,
    /// How many controls that can take focus the walk has passed.
    passed: usize,
    /// The focused control's place among those.
    focused: Option<usize>,
    moves: Vec<Move>,
    /// The regions enclosing the widgets being visited, outermost first.
    frames: Vec<Frame>,
    /// A region was just visited; the next traversal enters it.
    entering: Option<Frame>,
    /// The next scrollable is one its owner places.
    placed: bool,
    /// The headers that pin over what is being visited, within the innermost
    /// scrollable.
    insets: Vec<RevealInset>,
    /// The group to show, rather than what has the focus.
    group: Option<Wanted>,
}

/// A group [`reveal_group`] or [`reveal_group_in_view`] shows.
struct Wanted {
    id: Id,
    /// The group in it that shows where all of it is higher than the view.
    last: Id,
    /// How high its view was when it is only to stay in view.
    was: Option<f32>,
    /// The group, while the walk is inside it.
    found: Option<Found>,
}

/// The [`Wanted`] group as the walk found it.
struct Found {
    /// How many regions enclose it.
    depth: usize,
    bounds: Rectangle,
    last: Option<Rectangle>,
    /// Whether something in it has the keyboard.
    focused: bool,
}

impl FindFocus {
    fn group(id: Id, last: Id, was: Option<f32>) -> Self {
        Self {
            group: Some(Wanted {
                id,
                last,
                was,
                found: None,
            }),
            ..Self::default()
        }
    }

    /// Shows the group the walk has just left, if it is the wanted one.
    fn left_group(&mut self) {
        let depth = self.frames.len();
        let Some(wanted) = &mut self.group else {
            return;
        };
        let Some(found) = wanted.found.take_if(|found| found.depth == depth) else {
            return;
        };
        let was = wanted.was;
        let Some(view) = self.frames.iter().rev().find_map(|frame| match frame {
            Frame::Scrollable(view) => Some(view),
            Frame::Group(_) => None,
        }) else {
            return;
        };
        // What a view this high is to show of it.
        let part = |height: f32| match found.last {
            Some(last) if found.bounds.height > height => last,
            _ => found.bounds,
        };
        if let Some(was) = was {
            let span = |part: Rectangle| {
                let top = part.y - view.bounds.y - view.offset.y;
                (top, top + part.height)
            };
            let (top, bottom) = span(part(was));
            let whole = top >= -0.5 && bottom <= was + 0.5;
            let (top, bottom) = span(found.bounds);
            let some = bottom > 0.0 && top < was;
            if !whole && !(found.focused && some) {
                return;
            }
        }
        let shown = part(view.bounds.height);
        self.reveal(shown);
    }

    /// What shows a control at `control`: each scrollable around it, from the
    /// innermost out, scrolled to it by way of what is in view of the ones
    /// inside. The outermost [`focus_group`] that fits a view shows with the
    /// control, or else what the innermost has from the control on; and so
    /// does a nested scrollable that fits.
    fn reveal(&mut self, control: Rectangle) {
        // Each scrollable lays its content out from its own corner, unscrolled,
        // so what it shows of the control places it in the next one out.
        let mut region = control;
        let mut nested = None::<Rectangle>;
        let mut groups = Vec::new();
        let mut insets = &self.insets;
        for frame in self.frames.iter().rev() {
            let view = match frame {
                Frame::Group(bounds) => {
                    groups.push(*bounds);
                    continue;
                }
                Frame::Scrollable(view) => view,
            };
            let around: Vec<Rectangle> = std::mem::take(&mut groups);
            let below = around.first().map(|group| Rectangle {
                height: group.y + group.height - region.y,
                ..region
            });
            let shown = around
                .into_iter()
                .rev()
                .chain(nested)
                .chain(below)
                .find(|bounds| bounds.height <= view.bounds.height)
                .unwrap_or(region);
            let across = nested
                .filter(|bounds| bounds.width <= view.bounds.width)
                .unwrap_or(region);
            let pinned = insets
                .iter()
                .any(|inset| matches!(inset, RevealInset::Pinned));
            let inset = insets
                .iter()
                .map(|inset| match inset {
                    RevealInset::Enter(height) => *height,
                    RevealInset::Pinned | RevealInset::Exit => 0.0,
                })
                .sum();
            let mut offset = view.offset;
            if !pinned && !view.placed {
                offset.y = reveal_offset(
                    shown.y - view.bounds.y,
                    shown.height,
                    inset,
                    view.bounds.height,
                    view.content.height,
                    view.offset.y,
                );
                // What leads up to the first control, such as a dialog's
                // title, comes back with it.
                let end = shown.y + shown.height - view.bounds.y;
                if offset.y < view.offset.y
                    && !view.passed
                    && end + super::OVERFLOW_FADE <= view.bounds.height
                {
                    offset.y = 0.0;
                }
            }
            if !view.placed {
                offset.x = reveal_offset(
                    across.x - view.bounds.x,
                    across.width,
                    0.0,
                    view.bounds.width,
                    view.content.width,
                    view.offset.x,
                );
            }
            let by = offset - view.offset;
            if by.x.abs() > 0.5 || by.y.abs() > 0.5 {
                self.moves.push(Move {
                    index: view.index,
                    offset,
                });
            }
            region = visible(region - offset, view.bounds);
            nested = Some(view.bounds);
            insets = &view.around;
        }
    }
}

/// The part of `region` inside `view`, or the edge of `view` it is nearest.
fn visible(region: Rectangle, view: Rectangle) -> Rectangle {
    let span = |start: f32, length: f32, from: f32, room: f32| {
        let end = (start + length).clamp(from, from + room);
        let start = start.clamp(from, from + room);
        (start, end - start)
    };
    let (x, width) = span(region.x, region.width, view.x, view.width);
    let (y, height) = span(region.y, region.height, view.y, view.height);
    Rectangle {
        x,
        y,
        width,
        height,
    }
}

/// The scroll offset that brings `start..start + length` of `content` into
/// view, clear of the edges' fades and of `inset` at the view's start, which
/// something pinned there covers. What is longer than the view shows its
/// start, unless it already fills the view.
fn reveal_offset(
    start: f32,
    length: f32,
    inset: f32,
    view: f32,
    content: f32,
    current: f32,
) -> f32 {
    if content <= view {
        return current;
    }
    let inset = inset.min((view - length).max(0.0));
    if length >= view - inset && start <= current + inset && start + length >= current + view {
        return current;
    }
    super::selection_offset(
        start - inset,
        length.min(view) + inset,
        view,
        content,
        current,
    )
}

impl<T: 'static> Operation<T> for FindFocus {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        let entering = self.entering.take();
        let entered = entering.is_some();
        if let Some(mut frame) = entering {
            if let Frame::Scrollable(view) = &mut frame {
                view.around = std::mem::take(&mut self.insets);
            }
            self.frames.push(frame);
        }
        operate(self);
        if entered {
            match self.frames.pop() {
                Some(Frame::Scrollable(view)) => self.insets = view.around,
                Some(Frame::Group(_)) => self.left_group(),
                None => {}
            }
        }
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        translation: Vector,
        _state: &mut dyn operation::Scrollable,
    ) {
        self.entering = Some(Frame::Scrollable(View {
            index: self.scrollables,
            bounds,
            content: content.size(),
            offset: translation,
            passed: false,
            placed: std::mem::take(&mut self.placed),
            around: Vec::new(),
        }));
        self.scrollables += 1;
    }

    fn custom(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(role) = state.downcast_ref::<Role>() {
            match role {
                Role::Group => {
                    if let Some(wanted) = &mut self.group {
                        if id == Some(&wanted.id) {
                            wanted.found = Some(Found {
                                depth: self.frames.len(),
                                bounds,
                                last: None,
                                focused: false,
                            });
                        } else if id == Some(&wanted.last)
                            && let Some(found) = &mut wanted.found
                        {
                            found.last = Some(bounds);
                        }
                    }
                    self.entering = Some(Frame::Group(bounds));
                }
                Role::Placed => self.placed = true,
                Role::Reveal => {}
            }
        } else if let Some(inset) = state.downcast_ref::<RevealInset>() {
            match inset {
                RevealInset::Exit => {
                    self.insets.pop();
                }
                inset => self.insets.push(*inset),
            }
        }
    }

    fn focusable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if state.is_focused() {
            self.focused.get_or_insert(self.passed);
            match &mut self.group {
                None => self.reveal(bounds),
                Some(wanted) => {
                    if let Some(found) = &mut wanted.found {
                        found.focused = true;
                    }
                }
            }
        }
        self.passed += 1;
        if state.is_focus_stop() {
            for frame in &mut self.frames {
                if let Frame::Scrollable(view) = frame {
                    view.passed = true;
                }
            }
        }
    }

    fn finish(&self) -> operation::Outcome<T> {
        ScrollTo::new(&self.moves).map_or(operation::Outcome::None, |scroll| {
            operation::Outcome::Chain(Box::new(scroll))
        })
    }
}

/// Makes each of its moves.
struct ScrollTo {
    moves: Vec<(usize, Vector)>,
    /// How many scrollables the walk has passed.
    scrollables: usize,
    /// A scrollable was half-way, where its offset reads the same from either
    /// end, so it may have been scrolled the wrong way. A second walk sees.
    unsure: bool,
}

impl ScrollTo {
    fn new(moves: &[Move]) -> Option<Self> {
        (!moves.is_empty()).then(|| Self {
            moves: moves.iter().map(|step| (step.index, step.offset)).collect(),
            scrollables: 0,
            unsure: false,
        })
    }

    /// The walk to follow this one, if it has to be.
    fn again(&self) -> Option<Self> {
        self.unsure.then(|| Self {
            moves: self.moves.clone(),
            scrollables: 0,
            unsure: false,
        })
    }
}

impl<T: 'static> Operation<T> for ScrollTo {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        operate(self);
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        translation: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        let index = self.scrollables;
        self.scrollables += 1;
        let Some((_, target)) = self.moves.iter().find(|(at, _)| *at == index) else {
            return;
        };
        let by = *target - translation;
        let Some(anchored) = state.absolute_offset(bounds, content) else {
            return;
        };
        // An offset counts from the end the scrollable is anchored to.
        let mut axis = |by: f32, anchored: f32, start: f32, travel: f32| {
            if by.abs() <= 0.5 {
                return 0.0;
            }
            let from_start = (anchored - start).abs() <= 1.0;
            self.unsure |= from_start && (travel - anchored - start).abs() <= 1.0;
            if from_start { by } else { -by }
        };
        let by = operation::scrollable::AbsoluteOffset {
            x: axis(
                by.x,
                anchored.x,
                translation.x,
                content.width - bounds.width,
            ),
            y: axis(
                by.y,
                anchored.y,
                translation.y,
                content.height - bounds.height,
            ),
        };
        if by.x != 0.0 || by.y != 0.0 {
            state.scroll_by(by, bounds, content);
        }
    }

    fn finish(&self) -> operation::Outcome<T> {
        self.again().map_or(operation::Outcome::None, |scroll| {
            operation::Outcome::Chain(Box::new(scroll))
        })
    }
}

/// Scrolls whatever has to scroll, in any of the application's surfaces, for
/// the control with the keyboard focus to be in view: after the application
/// has moved the focus for a key. Every scrollable around the control takes
/// part, so one list in another needs nothing of its own.
pub fn reveal_focused<T: Send + 'static>() -> cosmic::iced::Task<T> {
    cosmic::iced::advanced::widget::operate(revealing_focused::<T>())
}

/// Scrolls whatever has to scroll for the [`named_focus_group`] `id` to be in
/// view, with the groups around it that fit: after it has grown under a
/// person who is at it. Where it is higher than the view, the group `last` in
/// it shows instead, such as the buttons one of which was just pressed.
pub fn reveal_group<T: Send + 'static>(id: Id, last: Id) -> cosmic::iced::Task<T> {
    cosmic::iced::advanced::widget::operate(FindFocus::group(id, last, None))
}

/// [`reveal_group`] after its view, which was `was` high, has got lower
/// without the person doing anything. They may have scrolled on, so only what
/// showed whole then does again, or what shows in part and has the keyboard.
pub fn reveal_group_in_view<T: Send + 'static>(
    id: Id,
    last: Id,
    was: f32,
) -> cosmic::iced::Task<T> {
    cosmic::iced::advanced::widget::operate(FindFocus::group(id, last, Some(was)))
}

/// Gives the keyboard to the control `target` and scrolls to it, unless
/// another control has it: for one that comes some time after it was asked for,
/// when the person may have gone on to something else.
pub fn focus_if_free<T: Send + 'static>(target: Id) -> cosmic::iced::Task<T> {
    cosmic::iced::advanced::widget::operate(FocusIfFree {
        target,
        taken: false,
        look: true,
    })
}

/// Looks for a focused control, and focuses its own on a second walk.
struct FocusIfFree {
    target: Id,
    /// Another control has the keyboard.
    taken: bool,
    look: bool,
}

impl<T: 'static> Operation<T> for FocusIfFree {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        operate(self);
    }

    fn focusable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        let own = id == Some(&self.target);
        if self.look {
            self.taken |= state.is_focused() && !own;
        } else if own {
            state.focus();
        }
    }

    fn finish(&self) -> operation::Outcome<T> {
        if self.taken {
            operation::Outcome::None
        } else if self.look {
            operation::Outcome::Chain(Box::new(Self {
                target: self.target.clone(),
                taken: false,
                look: false,
            }))
        } else {
            operation::Outcome::Chain(Box::new(FindFocus::default()))
        }
    }
}

/// [`reveal_focused`] as an operation, for one that moved the focus to end
/// in.
pub(crate) fn revealing_focused<T: 'static>() -> impl Operation<T> {
    FindFocus::default()
}

/// Scrolls what is inside `content` as [`reveal_focused`] does, for a widget
/// that has moved the focus itself. Whether anything scrolled, which leaves
/// the layout to be done again.
pub(super) fn reveal_focused_in<Message>(
    content: &mut Element<'_, Message>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
) -> bool {
    let mut find = FindFocus::default();
    content
        .as_widget_mut()
        .operate(tree, layout, renderer, &mut find);
    scroll_to(content, tree, layout, renderer, &find.moves)
}

fn scroll_to<Message>(
    content: &mut Element<'_, Message>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
    moves: &[Move],
) -> bool {
    let mut scroll = ScrollTo::new(moves);
    let scrolls = scroll.is_some();
    while let Some(mut walk) = scroll {
        content
            .as_widget_mut()
            .operate(tree, layout, renderer, &mut walk);
        scroll = walk.again();
    }
    scrolls
}

impl<Message> Marked<'_, Message> {
    fn find(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) -> FindFocus {
        let mut find = FindFocus::default();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut find);
        find
    }

    /// Whether focus moved since the last key arrived; if so, scrolls to
    /// what it moved to.
    fn reveal(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        shell: &mut Shell<'_, Message>,
    ) -> bool {
        let find = self.find(tree, layout, renderer);
        let state = tree.state.downcast_mut::<State>();
        if state.before == find.focused {
            return false;
        }
        state.before = find.focused;
        if scroll_to(
            &mut self.content,
            &mut tree.children[0],
            layout,
            renderer,
            &find.moves,
        ) {
            shell.invalidate_layout();
            shell.request_redraw();
        }
        true
    }
}

impl<Message> Widget<Message, Theme, Renderer> for Marked<'_, Message> {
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
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let content = &mut self.content;
        let child = &mut tree.children[0];
        match self.role {
            // The scrollable inside is entered by its own traversal.
            Role::Reveal => content
                .as_widget_mut()
                .operate(child, layout, renderer, operation),
            Role::Placed => {
                operation.custom(None, layout.bounds(), &mut Role::Placed);
                content
                    .as_widget_mut()
                    .operate(child, layout, renderer, operation);
            }
            Role::Group => {
                operation.custom(self.id.as_ref(), layout.bounds(), &mut Role::Group);
                operation.traverse(&mut |operation| {
                    content
                        .as_widget_mut()
                        .operate(child, layout, renderer, operation);
                });
            }
        }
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
        if self.role != Role::Reveal {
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
            return;
        }
        // Only the keyboard's moves count: what has focus before a key is
        // the baseline, however it got there, and the first change in the
        // frames that follow, moved by the key itself or by the app's answer
        // to it, is the move. Those frames' layout is the one measured. The
        // pointer ends the wait: what it focuses is the person's own choice.
        let now = Instant::now();
        let key = matches!(event, Event::Keyboard(keyboard::Event::KeyPressed { .. }));
        if matches!(
            event,
            Event::Mouse(mouse::Event::ButtonPressed(_))
                | Event::Touch(touch::Event::FingerPressed { .. })
        ) {
            tree.state.downcast_mut::<State>().settle();
        }
        if key && !tree.state.downcast_ref::<State>().settling(now) {
            let before = self.find(tree, layout, renderer).focused;
            tree.state.downcast_mut::<State>().before = before;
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
        if key {
            let state = tree.state.downcast_mut::<State>();
            state.settling = SETTLE_FRAMES;
            state.until = Some(now + SETTLE_TIME);
        } else if let Event::Window(window::Event::RedrawRequested(at)) = event
            && tree.state.downcast_ref::<State>().settling(*at)
        {
            let moved = self.reveal(tree, layout, renderer, shell);
            let state = tree.state.downcast_mut::<State>();
            if moved {
                state.settle();
            } else {
                state.settling -= 1;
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
    use super::*;
    use cosmic::iced::advanced::{clipboard, widget::operation::focusable};
    use cosmic::iced::{Point, time::Instant};
    use cosmic::widget;

    /// The view's height; its fades take 24 px at each edge.
    const VIEW: f32 = 150.0;

    /// What stands in a row of the page other than a 30 px button.
    #[derive(Clone, Copy)]
    enum Row {
        /// A 30 px scrollable around buttons 100 to 109.
        Nested,
        /// A button under a 20 px caption and over a 20 px note, in a
        /// [`focus_group`].
        Field,
    }

    /// Twenty rows in a [`VIEW`] tall scrollable, button rows unless `rows`
    /// says otherwise.
    struct Harness {
        rows: Vec<(usize, Row)>,
        /// Whether buttons get a new id each build, as cosmic's do unless
        /// given one.
        unique: bool,
        element: Element<'static, ()>,
        tree: Tree,
        node: layout::Node,
        renderer: Renderer,
    }

    fn id(row: usize) -> Id {
        Id::new(format!("row-{row}"))
    }

    fn limits() -> layout::Limits {
        layout::Limits::new(Size::ZERO, Size::new(300.0, VIEW))
    }

    impl Harness {
        fn new(rows: &[(usize, Row)]) -> Self {
            Self::build(rows, false)
        }

        /// Buttons without ids of their own, so each build gives them new
        /// ones.
        fn unnamed() -> Self {
            Self::build(&[], true)
        }

        fn build(rows: &[(usize, Row)], unique: bool) -> Self {
            Self {
                rows: rows.to_vec(),
                unique,
                ..Self::of(Self::view(rows, unique))
            }
        }

        /// The view built afresh, as the app does after each message.
        fn rebuild(&mut self) {
            self.element = Self::view(&self.rows, self.unique);
            self.tree.diff(self.element.as_widget_mut());
            self.node =
                self.element
                    .as_widget_mut()
                    .layout(&mut self.tree, &self.renderer, &limits());
        }

        fn view(rows: &[(usize, Row)], unique: bool) -> Element<'static, ()> {
            let button = |row: usize| -> Element<'static, ()> {
                let button = widget::button::text(format!("Row {row}"));
                if unique { button } else { button.id(id(row)) }
                    .height(30)
                    .on_press(())
                    .into()
            };
            let rows = (0..20)
                .map(|index| {
                    match rows
                        .iter()
                        .find(|(at, _)| *at == index)
                        .map(|(_, row)| *row)
                    {
                        None => button(index),
                        Some(Row::Nested) => widget::scrollable(widget::column::with_children(
                            (100..110).map(button).collect::<Vec<_>>(),
                        ))
                        .height(30)
                        .into(),
                        Some(Row::Field) => focus_group(widget::column::with_children(vec![
                            widget::text("Caption").height(20).into(),
                            button(index),
                            widget::text("Note").height(20).into(),
                        ])),
                    }
                })
                .collect::<Vec<_>>();
            reveal_focus(widget::scrollable(widget::column::with_children(rows)).height(VIEW))
        }

        fn operate(&mut self, operation: &mut dyn Operation) {
            self.element.as_widget_mut().operate(
                &mut self.tree,
                Layout::new(&self.node),
                &self.renderer,
                operation,
            );
        }

        fn event(&mut self, event: Event) {
            let mut messages = Vec::new();
            self.element.as_widget_mut().update(
                &mut self.tree,
                &event,
                Layout::new(&self.node),
                mouse::Cursor::Available(Point::ORIGIN),
                &self.renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &Rectangle::with_size(Size::new(300.0, VIEW)),
            );
        }

        fn focus(&mut self, row: usize) {
            self.operate(&mut focusable::focus::<()>(id(row)));
        }

        /// Focuses the `place`th control that can take focus, whatever its
        /// id.
        fn focus_place(&mut self, place: usize) {
            struct Place(usize);
            impl Operation for Place {
                fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                    operate(self);
                }
                fn focusable(
                    &mut self,
                    _id: Option<&Id>,
                    _bounds: Rectangle,
                    state: &mut dyn operation::Focusable,
                ) {
                    if self.0 == 0 {
                        state.focus();
                    } else {
                        state.unfocus();
                    }
                    self.0 = self.0.wrapping_sub(1);
                }
            }
            self.operate(&mut Place(place));
        }

        fn key(&mut self) {
            self.event(Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Tab),
                modified_key: keyboard::Key::Named(keyboard::key::Named::Tab),
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            }));
        }

        fn frame(&mut self) {
            self.frame_at(Instant::now());
        }

        fn frame_at(&mut self, at: Instant) {
            self.event(Event::Window(window::Event::RedrawRequested(at)));
        }

        /// A key that focuses `row`, answered in the next frame.
        fn tab_to(&mut self, row: usize) -> f32 {
            self.key();
            self.focus(row);
            self.frame();
            self.scrolled()
        }

        /// The outer scrollable's offset.
        fn scrolled(&mut self) -> f32 {
            self.offsets()[0].y
        }

        /// How far each scrollable is scrolled from its start.
        fn offsets(&mut self) -> Vec<Vector> {
            struct Offsets(Vec<Vector>);
            impl Operation for Offsets {
                fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                    operate(self);
                }
                fn scrollable(
                    &mut self,
                    _id: Option<&Id>,
                    _bounds: Rectangle,
                    _content: Rectangle,
                    translation: Vector,
                    _state: &mut dyn operation::Scrollable,
                ) {
                    self.0.push(translation);
                }
            }
            let mut offsets = Offsets(Vec::new());
            self.operate(&mut offsets);
            offsets.0
        }

        /// Focuses `row` as Tab does: with an operation, which
        /// [`reveal_focused`] follows.
        fn step_to(&mut self, row: usize) -> Vec<Vector> {
            self.focus(row);
            self.run(Box::new(revealing_focused::<()>()));
            self.offsets()
        }

        /// `operation` and what it chains to.
        fn run(&mut self, mut operation: Box<dyn Operation>) {
            loop {
                self.operate(operation.as_mut());
                match operation.finish() {
                    operation::Outcome::Chain(next) => operation = next,
                    _ => break,
                }
            }
        }

        /// The window at another height.
        fn resize(&mut self, height: f32) {
            self.node = self.element.as_widget_mut().layout(
                &mut self.tree,
                &self.renderer,
                &layout::Limits::new(Size::ZERO, Size::new(300.0, height)),
            );
        }

        /// `element` in a [`VIEW`] tall window.
        fn of(mut element: Element<'static, ()>) -> Self {
            let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let mut tree = Tree::new(&element);
            let node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits());
            Self {
                rows: Vec::new(),
                unique: false,
                element,
                tree,
                node,
                renderer,
            }
        }
    }

    #[test]
    fn a_control_the_keyboard_focuses_below_the_fold_scrolls_clear_of_the_fade() {
        let mut harness = Harness::new(&[]);
        // Row 10, at 300..330, ends a fade's depth above the bottom edge.
        assert_eq!(harness.tab_to(10), 330.0 + 24.0 - VIEW);
        // Rows 9 and 8, down to 240, are clear of both fades there.
        assert_eq!(harness.tab_to(9), 330.0 + 24.0 - VIEW);
        assert_eq!(harness.tab_to(8), 330.0 + 24.0 - VIEW);
        // Row 7, at 210..240, is under the top fade and comes out of it.
        assert_eq!(harness.tab_to(7), 210.0 - 24.0);
    }

    #[test]
    fn a_control_that_comes_late_takes_the_keyboard_only_if_it_is_free() {
        for (held, focused) in [(None, 12), (Some(3), 3)] {
            let mut harness = Harness::new(&[]);
            if let Some(row) = held {
                harness.focus(row);
            }
            let mut next: Option<Box<dyn Operation>> = Some(Box::new(FocusIfFree {
                target: id(12),
                taken: false,
                look: true,
            }));
            while let Some(mut operation) = next.take() {
                harness.operate(&mut *operation);
                if let operation::Outcome::Chain(chained) = operation.finish() {
                    next = Some(chained);
                }
            }
            let mut find = FindFocus::default();
            harness.operate(&mut find);
            assert_eq!(find.focused, Some(focused));
            assert_eq!(harness.scrolled() > 0.0, held.is_none());
        }
    }

    #[test]
    fn a_control_in_view_but_under_a_fade_comes_out_of_it() {
        let mut harness = Harness::new(&[]);
        // Row 4, at 120..150, is wholly inside the view, under its bottom fade.
        assert_eq!(harness.tab_to(4), 150.0 + 24.0 - VIEW);
    }

    #[test]
    fn a_field_shows_with_its_caption_and_note() {
        let mut harness = Harness::new(&[(10, Row::Field)]);
        // The group spans 300..370: caption, button, note.
        assert_eq!(harness.tab_to(10), 370.0 + 24.0 - VIEW);
        // Coming back up from row 13, the caption above the button shows
        // clear of the top fade too.
        harness.tab_to(13);
        assert_eq!(harness.tab_to(10), 300.0 - 24.0);
    }

    /// Button 0 at 300..340 of a 900 px page, as a box to write in: the line
    /// it is about above it at 260..280, its heading at 280..300 and its
    /// buttons beneath it at 340..370.
    fn page_with_a_box() -> Harness {
        let field = widget::button::text("Field")
            .id(id(0))
            .height(40)
            .on_press(());
        let card = named_focus_group(
            Id::new("box"),
            widget::column::with_children(vec![
                space(200.0, 20.0),
                field.into(),
                named_focus_group(Id::new("buttons"), space(200.0, 30.0)),
            ]),
        );
        let line = focus_group(widget::column::with_children(vec![
            space(200.0, 20.0),
            card,
        ]));
        Harness::of(
            widget::scrollable(widget::column::with_children(vec![
                space(200.0, 260.0),
                line,
                space(200.0, 530.0),
            ]))
            .height(Length::Fill)
            .into(),
        )
    }

    #[test]
    fn a_box_shows_whole_with_its_line_where_both_fit() {
        for (height, offset) in [
            // Line and box, 260..370, clear of the bottom fade.
            (200.0, 370.0 + 24.0 - 200.0),
            (110.0, 260.0),
            // The box alone, 280..370.
            (109.0, 370.0 + 9.5 - 109.0),
            (90.0, 280.0),
            // The field with its buttons, 300..370.
            (89.0, 370.0 + 9.5 - 89.0),
            (70.0, 300.0),
            // The field alone.
            (60.0, 340.0 + 10.0 - 60.0),
        ] {
            let mut harness = page_with_a_box();
            harness.resize(height);
            // A scrollable draws its content on whole pixels.
            assert_eq!(harness.step_to(0)[0].y, f32::round(offset), "{height}");
        }
    }

    /// Scrolls a page with a box to `from`, in a `view` high window, shows the
    /// box, and says where that leaves the page.
    fn show_box(from: f32, view: f32, was: Option<f32>, focused: bool) -> f32 {
        let mut harness = page_with_a_box();
        harness.resize(view);
        if focused {
            harness.focus(0);
        }
        harness.operate(&mut ScrollTo {
            moves: vec![(0, Vector::new(0.0, from))],
            scrollables: 0,
            unsure: false,
        });
        harness.run(Box::new(FindFocus::group(
            Id::new("box"),
            Id::new("buttons"),
            was,
        )));
        harness.scrolled()
    }

    /// Line and box, 260..370, are 110 high, which leaves 20 on either side.
    const WITH_LINE: f32 = 370.0 + 20.0 - VIEW;

    #[test]
    fn a_box_that_grew_shows_without_the_focus() {
        assert_eq!(show_box(0.0, VIEW, None, false), WITH_LINE);
        // Higher than the view, it is its buttons, 340..370, that show.
        assert_eq!(show_box(280.0, 60.0, None, false), 370.0 + 15.0 - 60.0);
    }

    /// An error above it that comes late lowers the view. Someone who has gone
    /// on to read elsewhere stays there.
    #[test]
    fn a_box_stays_in_view_only_where_it_was() {
        for (from, was, focused, shown) in [
            // All of 280..370 was in view, and all but its last pixels.
            (130.0, 240.0, false, WITH_LINE),
            (130.0, 239.0, false, 130.0),
            // Its first pixels are in view, and none are.
            (281.0 - VIEW, VIEW, false, 281.0 - VIEW),
            (281.0 - VIEW, VIEW, true, WITH_LINE),
            (100.0, VIEW, true, 100.0),
        ] {
            assert_eq!(
                show_box(from, VIEW, Some(was), focused),
                shown,
                "{from} {was} {focused}"
            );
        }
        // The buttons of one that never fitted were in view, and were not.
        assert_eq!(show_box(290.0, 60.0, Some(80.0), false), 325.0);
        assert_eq!(show_box(280.0, 60.0, Some(80.0), false), 280.0);
    }

    #[test]
    fn focus_the_pointer_gives_never_scrolls() {
        let mut harness = Harness::new(&[]);
        // A click focuses a row under the bottom fade; no key came first.
        harness.focus(4);
        harness.frame();
        assert_eq!(harness.scrolled(), 0.0);
        // A later key that leaves focus where the click put it moves nothing.
        harness.key();
        harness.frame();
        assert_eq!(harness.scrolled(), 0.0);
    }

    #[test]
    fn focus_inside_a_nested_list_below_the_fold_brings_the_list_into_view() {
        let mut harness = Harness::new(&[(12, Row::Nested)]);
        // The list's viewport is at 360..390.
        assert_eq!(harness.tab_to(105), 390.0 + 24.0 - VIEW);
    }

    #[test]
    fn focus_the_app_moves_a_few_frames_after_the_key_is_revealed() {
        let mut harness = Harness::new(&[]);
        harness.key();
        harness.frame();
        harness.frame();
        harness.focus(10);
        harness.frame();
        assert_eq!(harness.scrolled(), 330.0 + 24.0 - VIEW);
    }

    #[test]
    fn focus_moved_long_after_the_key_is_not_the_keys() {
        let mut harness = Harness::new(&[]);
        harness.key();
        for _ in 0..SETTLE_FRAMES {
            harness.frame();
        }
        harness.focus(10);
        harness.frame();
        assert_eq!(harness.scrolled(), 0.0);
    }

    #[test]
    fn a_rebuilt_view_s_new_ids_are_not_a_focus_move() {
        let mut harness = Harness::unnamed();
        // A click focuses row 4, under the bottom fade; then a key the
        // control keeps, as typing does, rebuilds the view with new ids.
        harness.focus_place(4);
        harness.frame();
        harness.key();
        harness.rebuild();
        harness.frame();
        let mut find = FindFocus::default();
        harness.operate(&mut find);
        assert_eq!(find.focused, Some(4), "the rebuilt row keeps focus");
        assert_eq!(harness.scrolled(), 0.0);
    }

    #[test]
    fn tab_through_a_rebuilt_view_still_reveals() {
        let mut harness = Harness::unnamed();
        harness.key();
        harness.rebuild();
        harness.focus_place(10);
        harness.frame();
        assert_eq!(harness.scrolled(), 330.0 + 24.0 - VIEW);
    }

    #[test]
    fn a_click_after_a_key_that_moved_nothing_doesnt_scroll() {
        let mut harness = Harness::new(&[]);
        harness.key();
        harness.frame();
        harness.event(Event::Mouse(mouse::Event::ButtonPressed(
            mouse::Button::Left,
        )));
        harness.focus(4);
        harness.frame();
        assert_eq!(harness.scrolled(), 0.0);
    }

    #[test]
    fn focus_moved_once_the_wait_has_timed_out_is_not_the_keys() {
        let mut harness = Harness::new(&[]);
        harness.key();
        harness.focus(10);
        harness.frame_at(Instant::now() + SETTLE_TIME);
        assert_eq!(harness.scrolled(), 0.0);
    }

    /// `count` buttons, 30 px tall, from `first` on.
    fn buttons(first: usize, count: usize) -> Vec<Element<'static, ()>> {
        (first..first + count)
            .map(|row| {
                widget::button::text(format!("Row {row}"))
                    .id(id(row))
                    .height(30)
                    .on_press(())
                    .into()
            })
            .collect()
    }

    fn space(width: f32, height: f32) -> Element<'static, ()> {
        cosmic::iced::widget::Space::new()
            .width(width)
            .height(height)
            .into()
    }

    /// Tab moves the focus with an operation, which no list hears of, so
    /// what follows it scrolls the list, whatever that is.
    #[test]
    fn a_step_past_the_view_scrolls_a_list_with_no_wrapper() {
        let list = widget::scrollable(widget::column::with_children(buttons(0, 20))).height(VIEW);
        let mut harness = Harness::of(list.into());
        assert_eq!(harness.step_to(4)[0].y, 150.0 + 24.0 - VIEW);
        assert_eq!(harness.step_to(19)[0].y, 600.0 - VIEW, "flush at the end");
        assert_eq!(harness.step_to(18)[0].y, 600.0 - VIEW, "it is in view");
        assert_eq!(harness.step_to(0)[0].y, 0.0);
    }

    /// A list taller than the page around it: the page shows the row, not
    /// the list's start.
    #[test]
    fn a_row_of_a_nested_list_taller_than_the_view_shows() {
        let list = widget::scrollable(widget::column::with_children(buttons(0, 20))).height(200);
        let page = widget::scrollable(widget::column::with_children(vec![
            space(200.0, 100.0),
            list.into(),
            space(200.0, 300.0),
        ]))
        .height(VIEW);
        let mut harness = Harness::of(page.into());
        // The row is at 270..300 of the list, which scrolls it to the
        // bottom of its view less the fade: 146..176 there, 246..276 of the
        // page.
        let [page, list] = harness.step_to(9)[..] else {
            panic!("a list in a page");
        };
        assert_eq!(list.y, 300.0 + 24.0 - 200.0);
        assert_eq!(page.y, 276.0 + 24.0 - VIEW);
        // The next row along needs only the list to move.
        let [next_page, next_list] = harness.step_to(10)[..] else {
            panic!("a list in a page");
        };
        assert_eq!((next_page.y, next_list.y), (page.y, list.y + 30.0));
    }

    #[test]
    fn a_tab_past_a_strip_s_edge_scrolls_it_across() {
        let tab = |index| {
            widget::button::text(format!("Tab {index}"))
                .id(id(index))
                .width(100)
                .on_press(())
                .into()
        };
        let strip = widget::scrollable(widget::row::with_children(
            (0..10).map(tab).collect::<Vec<_>>(),
        ))
        .direction(cosmic::iced::widget::scrollable::Direction::Horizontal(
            cosmic::iced::widget::scrollable::Scrollbar::hidden(),
        ))
        .width(300);
        let mut harness = Harness::of(strip.into());
        assert_eq!(harness.step_to(1)[0], Vector::ZERO);
        assert_eq!(
            harness.step_to(5)[0],
            Vector::new(600.0 + 24.0 - 300.0, 0.0)
        );
        assert_eq!(harness.step_to(3)[0], Vector::new(300.0 - 24.0, 0.0));
    }

    /// The workspace's camera says where its panes are: a control in one that
    /// is partly off the side scrolls what is in the pane, not the panes.
    #[test]
    fn a_strip_its_owner_places_stays_where_it_is() {
        let list = widget::scrollable(widget::column::with_children(buttons(0, 20))).height(VIEW);
        let panes = widget::scrollable(widget::row::with_children(vec![
            space(250.0, VIEW),
            cosmic::iced::widget::container(list).width(200).into(),
        ]))
        .direction(cosmic::iced::widget::scrollable::Direction::Horizontal(
            cosmic::iced::widget::scrollable::Scrollbar::hidden(),
        ))
        .width(300);
        let mut harness = Harness::of(holds_place(panes));
        let [strip, list] = harness.step_to(9)[..] else {
            panic!("a list in a strip");
        };
        assert_eq!(strip, Vector::ZERO);
        assert_eq!(list.y, 300.0 + 24.0 - VIEW);
    }

    /// A list that keeps to its end counts its offset from there, and at
    /// half-way the offset doesn't say which end it is.
    #[test]
    fn a_list_anchored_to_its_end_scrolls_the_way_it_has_to() {
        let list = widget::scrollable(widget::column::with_children(buttons(0, 20)))
            .height(VIEW)
            .anchor_bottom();
        let mut harness = Harness::of(list.into());
        assert_eq!(harness.offsets()[0].y, 450.0);
        // Half-way, at 225: rows 201..231 clear of the top fade.
        assert_eq!(harness.step_to(8)[0].y, 240.0 - 24.0);
        harness.operate(&mut ScrollTo {
            moves: vec![(0, Vector::new(0.0, 225.0))],
            scrollables: 0,
            unsure: false,
        });
        assert_eq!(harness.offsets()[0].y, 225.0);
        assert_eq!(harness.step_to(14)[0].y, 450.0 + 24.0 - VIEW);
        assert_eq!(harness.step_to(2)[0].y, 60.0 - 24.0);
    }

    #[test]
    fn coming_back_to_the_first_control_shows_what_leads_up_to_it() {
        let mut rows = vec![space(200.0, 60.0)];
        rows.extend(buttons(0, 10));
        let page = widget::scrollable(widget::column::with_children(rows)).height(VIEW);
        let mut harness = Harness::of(page.into());
        harness.step_to(9);
        assert_eq!(harness.step_to(1)[0].y, 90.0 - 24.0);
        assert_eq!(harness.step_to(0)[0].y, 0.0, "the title over it shows");
    }

    /// A text area taller than the view stays as the person has scrolled it.
    #[test]
    fn a_control_that_fills_the_view_does_not_scroll() {
        let tall = widget::button::custom(space(100.0, 400.0))
            .id(id(1))
            .on_press(());
        let mut rows = buttons(0, 1);
        rows.push(tall.into());
        rows.extend(buttons(2, 1));
        let page = widget::scrollable(widget::column::with_children(rows)).height(VIEW);
        let mut harness = Harness::of(page.into());
        harness.operate(&mut ScrollTo {
            moves: vec![(0, Vector::new(0.0, 100.0))],
            scrollables: 0,
            unsure: false,
        });
        assert_eq!(harness.step_to(1)[0].y, 100.0);
    }

    /// Headers pinned over a list's rows are in the way of the rows, and
    /// never have to be scrolled to themselves.
    #[test]
    fn a_row_comes_out_from_under_its_pinned_header() {
        use crate::sticky_tree;
        let mut rows = vec![sticky_tree::Row {
            depth: 0,
            directory: true,
            element: buttons(100, 1).remove(0),
        }];
        rows.extend(buttons(0, 20).into_iter().map(|element| sticky_tree::Row {
            depth: 1,
            directory: false,
            element,
        }));
        let list = widget::scrollable(widget::column::with_children(vec![
            space(200.0, 300.0),
            sticky_tree::rows(rows, 30.0),
        ]))
        .height(VIEW);
        let mut harness = Harness::of(list.into());
        harness.frame();
        // The folder is below the view, unpinned: only as far as it takes.
        assert_eq!(harness.step_to(100)[0].y, 330.0 + 24.0 - VIEW);
        // Row 9 is at 600..630.
        assert_eq!(harness.step_to(9)[0].y, 630.0 + 24.0 - VIEW);
        harness.frame();
        // Row 5, at 480..510, is under the header or its fade there.
        assert_eq!(harness.step_to(5)[0].y, 480.0 - 24.0 - 30.0);
        harness.frame();
        assert_eq!(
            harness.step_to(100)[0].y,
            480.0 - 24.0 - 30.0,
            "the pinned folder is in view already"
        );
    }
}
