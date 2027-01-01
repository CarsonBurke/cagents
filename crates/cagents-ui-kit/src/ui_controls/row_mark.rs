//! The checkbox that selects a list row, at the row's leading edge.
//!
//! Its [`tile`] shows while the pointer is over the row, while the keyboard is
//! on the mark, for as long as the row, or some of its group, is checked, and
//! wherever the list says. So a long list isn't a column of empty boxes. What
//! the row is, such as its branch's icon, stays above the tile, and nothing
//! moves as the tile comes and goes. Assistive technology always finds a
//! checkbox there.
//!
//! What a press has to hit is not the tile but the row's leading edge, from
//! its top to its bottom. Held, the press goes on down the list and reaches
//! row after row: wrap the list in [`mark_sweep`] and give each of its marks
//! the same [`MarkSweep`].

use std::{borrow::Cow, cell::Cell, rc::Rc};

use cosmic::{
    Element, Renderer, Theme,
    iced::{
        Event, Length, Point, Rectangle, Size, Vector,
        advanced::{
            Clipboard, Layout, Shell, Widget,
            clipboard::DndDestinationRectangles,
            layout, mouse, overlay, renderer,
            widget::{Id, Operation, Tree, tree},
        },
        touch,
    },
};
use iced_accessibility::{
    A11yTree, IdEq,
    accesskit::{Action, ActionRequest},
};

use super::{
    checkbox::{
        self, CheckState, Focus,
        tile::{self, Access, Look, Motion, Place, Pointer},
    },
    hover_reveal::Region,
};
use crate::design;

/// The checkbox `name` in `state`, shown where the module says. It fills its
/// row's height, so the row needs one.
///
/// `name` says what is selected, such as "Select <title>", and stays the same
/// whether or not it is: the state is announced beside it.
pub fn row_mark<'a, Message: 'a>(
    state: impl Into<CheckState>,
    name: impl Into<Cow<'a, str>>,
) -> RowMark<'a, Message> {
    RowMark {
        id: Id::unique(),
        stop: false,
        glyph: cosmic::widget::Space::new().into(),
        glyph_center: None,
        state: state.into(),
        name: name.into(),
        on_press: None,
        region: None,
        sweep: None,
        tile_center: None,
        shown: false,
        width: design::PRIMARY_CONTROL_SIZE,
    }
}

pub struct RowMark<'a, Message> {
    id: Id,
    /// Whether the keyboard stops on it.
    stop: bool,
    glyph: Element<'a, Message>,
    glyph_center: Option<f32>,
    state: CheckState,
    name: Cow<'a, str>,
    on_press: Option<Message>,
    region: Option<Region>,
    sweep: Option<(MarkSweep, Message)>,
    tile_center: Option<f32>,
    shown: bool,
    width: f32,
}

impl<'a, Message> RowMark<'a, Message> {
    /// Shows the tile while the pointer is anywhere over the row wrapped in
    /// `region`. Without one, only pointing at the mark itself does.
    pub fn region(mut self, region: &Region) -> Self {
        self.region = Some(region.clone());
        self
    }

    /// Puts the tile beneath `glyph`, which says what the row is, in a row of
    /// two lines: how far below the row's top each is centred. Without a glyph
    /// the tile is in the middle of the row.
    pub fn beneath(
        mut self,
        glyph: impl Into<Element<'a, Message>>,
        glyph_center: f32,
        tile_center: f32,
    ) -> Self {
        self.glyph = glyph.into();
        self.glyph_center = Some(glyph_center);
        self.tile_center = Some(tile_center);
        self
    }

    /// Shows the tile wherever the pointer is: while rows are being selected,
    /// or for a group that is there to be selected whole.
    pub fn shown(mut self, shown: bool) -> Self {
        self.shown = shown;
        self
    }

    /// How much of the row's leading edge is the mark's.
    pub fn width(mut self, width: f32) -> Self {
        self.width = width;
        self
    }

    /// The message sent as the mouse button goes down on it, so a drag can go
    /// on from there, or as a tap lifts.
    pub fn on_press(self, message: Message) -> Self {
        self.on_press_maybe(Some(message))
    }

    /// [`Self::on_press`], or for `None` a mark that can't be pressed, whose
    /// tile is disabled where it shows at all.
    pub fn on_press_maybe(mut self, message: Option<Message>) -> Self {
        self.on_press = message;
        self
    }

    /// The message sent each time a drag that began on another mark of
    /// `sweep`'s list reaches this row, however far the pointer has strayed
    /// to the side.
    ///
    /// A quick pointer skips rows, and they aren't told. Take the message to
    /// mean that the drag now goes from the row it began on to this one, not
    /// that this row alone was passed.
    pub fn sweep(mut self, sweep: &MarkSweep, message: Message) -> Self {
        self.sweep = Some((sweep.clone(), message));
        self
    }

    /// Makes it a Tab stop. Leave it off where the list has a key that
    /// selects the row the keyboard is on.
    pub fn id(mut self, id: Id) -> Self {
        self.id = id;
        self.stop = true;
        self
    }

    fn access(&self) -> Access {
        if self.on_press.is_some() {
            Access::Ready
        } else {
            Access::Disabled
        }
    }

    /// The tile it shows, if any.
    fn look(&self, state: &State, bounds: Rectangle, cursor: mouse::Cursor) -> Option<Look> {
        let access = self.access();
        let points = access == Access::Ready && (state.tapped || !state.touched);
        let over = points && cursor.is_over(bounds);
        let hovered = points && self.region.as_ref().is_some_and(Region::hovered);
        let checked = self.state != CheckState::Unchecked;
        let shown = self.shown || over || hovered || checked || state.focus.held();
        shown.then_some(Look {
            state: self.state,
            access,
            pointer: if over { Pointer::Over } else { Pointer::Away },
            quiet: false,
        })
    }

    /// Handles `event`, but for a drag that reaches the row and what the
    /// event changes about its look.
    fn handle(
        &self,
        state: &mut State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
        shell: &mut Shell<'_, Message>,
    ) where
        Message: Clone,
    {
        checkbox::touched(&mut state.touched, event);
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                state.focus.put_away(shell);
                if let Some(message) = &self.on_press
                    && cursor.is_over(bounds)
                {
                    shell.publish(message.clone());
                    shell.capture_event();
                    if let Some((sweep, _)) = &self.sweep {
                        sweep.0.held.set(true);
                        // The drag is on this row already.
                        state.reached = true;
                    }
                }
            }
            Event::Touch(touch::Event::FingerPressed { .. }) => {
                state.focus.put_away(shell);
                if self.on_press.is_some() && cursor.is_over(bounds) {
                    state.tapped = true;
                    shell.capture_event();
                }
            }
            Event::Touch(touch::Event::FingerLifted { .. }) => {
                if std::mem::take(&mut state.tapped)
                    && let Some(message) = &self.on_press
                {
                    if cursor.is_over(bounds) {
                        shell.publish(message.clone());
                    }
                    shell.capture_event();
                }
            }
            Event::Touch(touch::Event::FingerLost { .. }) => state.tapped = false,
            Event::Keyboard(_) if state.focus.held() => {
                if let Some(message) = &self.on_press
                    && let Some(first) = checkbox::toggle_key(event)
                {
                    if first {
                        shell.publish(message.clone());
                    }
                    shell.capture_event();
                }
            }
            Event::A11y(id, ActionRequest { action, .. }) if IdEq::eq(id, &self.id) => {
                if *action == Action::Click
                    && let Some(message) = &self.on_press
                {
                    shell.publish(message.clone());
                }
                shell.capture_event();
            }
            _ => {}
        }
    }

    /// Tells the list once each time its drag reaches this row.
    fn follow_drag(&self, state: &mut State, bounds: Rectangle, shell: &mut Shell<'_, Message>)
    where
        Message: Clone,
    {
        let Some((sweep, message)) = &self.sweep else {
            return;
        };
        if !sweep.0.held.get() || self.on_press.is_none() {
            state.reached = false;
        } else if let Some(y) = sweep.0.at.get() {
            let here = bounds.y <= y && y < bounds.y + bounds.height;
            if here && !state.reached {
                shell.publish(message.clone());
            }
            state.reached = here;
        }
    }
}

#[derive(Default)]
struct State {
    focus: Focus,
    /// Whether a finger went down on it and hasn't lifted.
    tapped: bool,
    touched: bool,
    /// Whether the list's drag is on this row.
    reached: bool,
    motion: Motion,
}

const GLYPH: usize = 0;
const TILE: usize = 1;

impl<Message: Clone> Widget<Message, Theme, Renderer> for RowMark<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.glyph)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.glyph));
    }

    fn id(&self) -> Option<Id> {
        Some(self.id.clone())
    }

    fn set_id(&mut self, id: Id) {
        self.id = id;
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(self.width), Length::Fill)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let glyph = self.glyph.as_widget_mut().layout(
            &mut tree.children[GLYPH],
            renderer,
            &limits.loose().max_width(self.width),
        );
        let tile = layout::Node::new(Size::new(tile::SIZE, tile::SIZE));
        let own = Size::new(self.width, glyph.size().height.max(tile::SIZE));
        let size = limits.resolve(self.width, Length::Fill, own);
        let centered = |node: layout::Node, y: Option<f32>| {
            let Size { width, height } = node.size();
            let center = Point::new(size.width / 2.0, y.unwrap_or(size.height / 2.0));
            node.move_to(center - Vector::new(width / 2.0, height / 2.0))
        };
        layout::Node::with_children(
            size,
            vec![
                centered(glyph, self.glyph_center),
                centered(tile, self.tile_center),
            ],
        )
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if self.stop {
            let state = tree.state.downcast_mut::<State>();
            let ready = self.access() == Access::Ready;
            state
                .focus
                .offer(ready, &self.id, layout.bounds(), operation);
        }
        operation.traverse(&mut |operation| {
            self.glyph.as_widget_mut().operate(
                &mut tree.children[GLYPH],
                nth(layout, GLYPH),
                renderer,
                operation,
            );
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
        // The pointer is the mark's; its glyph is only looked at.
        self.glyph.as_widget_mut().update(
            &mut tree.children[GLYPH],
            event,
            nth(layout, GLYPH),
            mouse::Cursor::Unavailable,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        let state = tree.state.downcast_mut::<State>();
        let bounds = layout.bounds();
        self.handle(state, event, bounds, cursor, shell);
        self.follow_drag(state, bounds, shell);
        let look = self.look(state, bounds, cursor);
        state.motion.follow(look, event, shell);
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        if self.on_press.is_some() && cursor.is_over(layout.bounds()) {
            mouse::Interaction::Pointer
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
        let state = tree.state.downcast_ref::<State>();
        self.glyph.as_widget().draw(
            &tree.children[GLYPH],
            renderer,
            theme,
            style,
            nth(layout, GLYPH),
            mouse::Cursor::Unavailable,
            viewport,
        );
        let Some(look) = self.look(state, layout.bounds(), cursor) else {
            return;
        };
        tile::draw(
            renderer,
            theme,
            Place {
                bounds: nth(layout, TILE).bounds(),
                offset: layout.virtual_offset(),
                scale: style.scale_factor as f32,
            },
            look,
            &state.motion,
            state.focus.held(),
            viewport,
        );
    }

    fn a11y_nodes(&self, layout: Layout<'_>, tree: &Tree, _cursor: mouse::Cursor) -> A11yTree {
        let mut node = checkbox::announced(
            self.state,
            self.access(),
            layout.bounds() - layout.virtual_offset(),
        );
        node.set_label(&*self.name);
        if !self.stop {
            node.remove_action(Action::Focus);
        }
        A11yTree::join(
            [
                A11yTree::leaf(node, self.id.clone()),
                self.glyph.as_widget().a11y_nodes(
                    nth(layout, GLYPH),
                    &tree.children[GLYPH],
                    mouse::Cursor::Unavailable,
                ),
            ]
            .into_iter(),
        )
    }
}

impl<'a, Message: Clone + 'a> From<RowMark<'a, Message>> for Element<'a, Message> {
    fn from(mark: RowMark<'a, Message>) -> Self {
        Self::new(mark)
    }
}

/// A drag down the marks of one list, which [`mark_sweep`] around the list and
/// the marks in it share. Make a new one with each view, as with a [`Region`]:
/// the drag itself is kept by the list's widget.
#[derive(Clone, Default)]
pub struct MarkSweep(Rc<Drag>);

#[derive(Default)]
struct Drag {
    /// Whether the mouse button is still down since a press on one of the
    /// marks. The mark sets it, and the list's widget ends it.
    held: Cell<bool>,
    /// How far down the pointer is, in what scrolls, as its last event said.
    at: Cell<Option<f32>>,
}

impl MarkSweep {
    pub fn new() -> Self {
        Self::default()
    }
}

/// `content`, a list whose marks were built with `sweep`: a press on one of
/// them, held, reaches the others as the pointer passes. Wrap what scrolls
/// rather than its scrollable, so both measure from the same place.
///
/// Past either end of the rows in view the drag stays on the first or the
/// last of them, and moves on as they scroll.
pub fn mark_sweep<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    sweep: &MarkSweep,
) -> SweptMarks<'a, Message> {
    SweptMarks {
        content: content.into(),
        sweep: sweep.clone(),
        on_end: None,
    }
}

/// A list whose marks a drag can go down, built with [`mark_sweep`].
pub struct SweptMarks<'a, Message> {
    content: Element<'a, Message>,
    sweep: MarkSweep,
    on_end: Option<Message>,
}

impl<Message> SweptMarks<'_, Message> {
    /// The message sent once the button that pressed a mark is let go,
    /// wherever the pointer is by then and whether or not it moved.
    pub fn on_end(mut self, message: Message) -> Self {
        self.on_end = Some(message);
        self
    }

    /// How far down the pointer is, kept to the rows in view.
    fn at(bounds: Rectangle, cursor: mouse::Cursor, viewport: &Rectangle) -> Option<f32> {
        // Over anything else, a scrollable says the pointer isn't on its
        // content, but still where it is.
        let pointer = cursor.land().position()?;
        let rows = bounds.intersection(viewport)?;
        // The last row ends where the next would begin.
        let last = (rows.y + rows.height - 1.0).max(rows.y);
        Some(pointer.y.clamp(rows.y, last))
    }
}

/// Whether a drag down the list's marks is under way.
#[derive(Default)]
struct Held(bool);

impl<Message: Clone> Widget<Message, Theme, Renderer> for SweptMarks<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Held>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(Held::default())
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
        let content = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        layout::Node::with_children(content.size(), vec![content])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            nth(layout, 0),
            renderer,
            operation,
        );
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
        let drag = &self.sweep.0;
        let held = &mut tree.state.downcast_mut::<Held>().0;
        // A press while one is held means its release went elsewhere.
        let pressed = matches!(
            event,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
        );
        let lost = pressed && std::mem::take(held);
        drag.held.set(*held);
        drag.at.set(Self::at(layout.bounds(), cursor, viewport));
        if lost && let Some(message) = &self.on_end {
            shell.publish(message.clone());
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            nth(layout, 0),
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        let ended = matches!(
            event,
            Event::Mouse(
                mouse::Event::ButtonReleased(mouse::Button::Left) | mouse::Event::CursorLeft
            )
        );
        if ended
            && drag.held.take()
            && let Some(message) = &self.on_end
        {
            shell.publish(message.clone());
        }
        *held = drag.held.get();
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
            nth(layout, 0),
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
            nth(layout, 0),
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
            nth(layout, 0),
            renderer,
            viewport,
            translation,
        )
    }

    fn a11y_nodes(&self, layout: Layout<'_>, tree: &Tree, cursor: mouse::Cursor) -> A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(nth(layout, 0), &tree.children[0], cursor)
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            nth(layout, 0),
            renderer,
            destinations,
        );
    }
}

impl<'a, Message: Clone + 'a> From<SweptMarks<'a, Message>> for Element<'a, Message> {
    fn from(list: SweptMarks<'a, Message>) -> Self {
        Self::new(list)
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
mod tests;
