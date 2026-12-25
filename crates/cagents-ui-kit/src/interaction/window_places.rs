//! How far the window's lists are scrolled and which control has the keyboard,
//! for the window's next process.
//!
//! Widgets keep both by themselves and tell nobody, and most of the window
//! needs no more. One wrapper around it looks at all of them once either may
//! have changed, and puts those of a new process as the last one had them. A
//! list or control takes part by having an id that is the same in every
//! process: one with a name, which says as well what it is of where that can
//! change.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    rc::Rc,
    time::{Duration, Instant},
};

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, input_method, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector, keyboard, mouse, touch, window};
use cosmic::{Element, Renderer, Theme};
use iced_accessibility::id::Internal;

/// How long after a list was scrolled or the keyboard moved it is looked at.
const LOOK_AFTER: Duration = Duration::from_millis(50);
/// How soon it is looked at what is left, when the view was made anew.
const LOOK_AGAIN_AFTER: Duration = Duration::from_secs(1);
/// How long a list may take to appear and still be scrolled to its place, or a
/// control and still be given the keyboard: what is in it may have to be read,
/// or asked for over the network.
const APPEARS_WITHIN: Duration = Duration::from_secs(30);
/// How long the window may take to open again all that was open, each of which
/// takes the keyboard for itself.
const OPENS_WITHIN: Duration = Duration::from_secs(2);

/// How far down each list is, by its name. One at its top isn't among them.
pub type Scrolled = BTreeMap<String, f32>;

/// What of the window the widgets alone know. Another version may read it.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Places {
    pub scrolled: Scrolled,
    /// The control with the keyboard, by its name.
    pub focused: Option<String>,
}

/// What the last process had, for as long as this one has yet to put it back.
#[derive(Clone, Debug, Default)]
pub struct OwedPlaces(Rc<RefCell<Owed>>);

#[derive(Debug, Default)]
struct Owed {
    lists: HashMap<String, OwedList>,
    /// Given the keyboard when it appears, and again whenever the window moves
    /// it while it opens.
    focused: Option<String>,
    given: bool,
}

#[derive(Clone, Copy, Debug)]
struct OwedList {
    offset: f32,
    /// Whether the list has appeared.
    found: bool,
    /// The person has used the window since, so where the list is now is what
    /// they made of it. If it is still at its end and short of the place, more
    /// of it may be on its way.
    released: bool,
}

impl OwedPlaces {
    pub fn left(places: Places) -> Self {
        let owed = |offset| OwedList {
            offset,
            found: false,
            released: false,
        };
        Self(Rc::new(RefCell::new(Owed {
            lists: (places.scrolled.into_iter())
                .filter(|(_, offset)| offset.is_finite() && *offset > 0.0)
                .map(|(name, offset)| (name, owed(offset)))
                .collect(),
            focused: places.focused,
            given: false,
        })))
    }

    /// Leaves the lists that have appeared to the person, and the keyboard
    /// where they have it.
    fn release(&self) {
        let mut owed = self.0.borrow_mut();
        for list in owed.lists.values_mut() {
            list.released |= list.found;
        }
        owed.focused = None;
    }

    /// Leaves all of them, and forgets those that never appeared, as when
    /// another page opens whose lists may share their names.
    pub fn give_up(&self) {
        let mut owed = self.0.borrow_mut();
        owed.lists.retain(|_, list| {
            list.released = true;
            list.found
        });
        owed.focused = None;
    }

    /// Whether any carried list has yet to appear.
    pub fn has_unfound(&self) -> bool {
        self.0.borrow().lists.values().any(|list| !list.found)
    }

    fn owes(&self) -> bool {
        let owed = self.0.borrow();
        owed.focused.is_some() || owed.lists.values().any(|list| !list.released)
    }
}

/// `content`, which begins as `owed` has it. `report` is told what it has
/// come to when that has changed. `skips` says which scrollables, by name, keep
/// their place some other way, with all that is in them.
pub fn window_places<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    owed: &OwedPlaces,
    skips: fn(&str) -> bool,
    report: impl Fn(&Places) + 'a,
) -> Element<'a, Message> {
    Element::new(WindowPlaces {
        content: content.into(),
        owed: owed.clone(),
        skips,
        report: Box::new(report),
    })
}

/// `content`, drawn outside [`window_places`] (such as a dialog or popup
/// surface), whose input still lets `owed` know the person has moved on.
pub fn watch_places_input<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    owed: &OwedPlaces,
) -> Element<'a, Message> {
    Element::new(WatchPlacesInput {
        content: content.into(),
        owed: owed.clone(),
    })
}

struct WindowPlaces<'a, Message> {
    content: Element<'a, Message>,
    owed: OwedPlaces,
    skips: fn(&str) -> bool,
    report: Box<dyn Fn(&Places) + 'a>,
}

#[derive(Default)]
struct State {
    /// When the first frame was, which places are owed since.
    opened: Option<Instant>,
    /// Something owed may have appeared, or been scrolled by the window
    /// itself, since it was last put back.
    places_due: bool,
    /// When to look at what there is.
    look_at: Option<Instant>,
    looked_at: Option<Instant>,
    told: Option<Places>,
}

impl State {
    fn look_by(&mut self, at: Instant) {
        self.look_at = Some(self.look_at.map_or(at, |due| due.min(at)));
    }
}

fn name(id: Option<&Id>) -> Option<&str> {
    match &id?.0 {
        Internal::Custom(_, name) => Some(name),
        _ => None,
    }
}

/// What [`Visit`] comes by.
enum Seen<'a> {
    Scrollable {
        name: &'a str,
        bounds: Rectangle,
        content: Rectangle,
        state: &'a mut dyn operation::Scrollable,
    },
    Focusable {
        name: Option<&'a str>,
        state: &'a mut dyn operation::Focusable,
    },
}

/// Goes through the scrollables with a name, in and outside others, and the
/// controls.
struct Visit<'a, F> {
    skips: fn(&str) -> bool,
    /// The next descent is into one that is skipped.
    skipping: bool,
    see: &'a mut F,
}

impl<F: FnMut(Seen<'_>) + Send> Operation for Visit<'_, F> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        if !std::mem::take(&mut self.skipping) {
            operate(self);
        }
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        _translation: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        if let Some(name) = name(id) {
            self.skipping = (self.skips)(name);
            if !self.skipping {
                (self.see)(Seen::Scrollable {
                    name,
                    bounds,
                    content,
                    state,
                });
            }
        }
    }

    fn focusable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        let name = name(id);
        (self.see)(Seen::Focusable { name, state });
    }
}

impl<Message> WindowPlaces<'_, Message> {
    fn visit(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        mut see: impl FnMut(Seen<'_>) + Send,
    ) {
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            layout,
            renderer,
            &mut Visit {
                skips: self.skips,
                skipping: false,
                see: &mut see,
            },
        );
    }

    /// Scrolls the lists that have appeared to where they are owed to be, and
    /// gives the keyboard to the control that is owed it.
    fn put_back(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        opening: bool,
    ) {
        let owed = self.owed.clone();
        let mut owed = owed.0.borrow_mut();
        let owed = &mut *owed;
        if owed.given && !opening {
            owed.focused = None;
        }
        let mut wants_keyboard = None;
        self.visit(tree, layout, renderer, |seen| match seen {
            Seen::Focusable { name, state } => {
                if name.is_some() && name == owed.focused.as_deref() {
                    wants_keyboard = Some(!state.is_focused());
                }
            }
            Seen::Scrollable {
                name,
                bounds,
                content,
                state,
            } => {
                let Some(owed) = owed.lists.get_mut(name).filter(|owed| !owed.released) else {
                    return;
                };
                owed.found = true;
                let at = state.absolute_offset(bounds, content);
                if at.is_none_or(|at| at.y != owed.offset) {
                    // Kept by a list that isn't as long yet, until it is.
                    state.scroll_to(operation::scrollable::AbsoluteOffset {
                        x: None,
                        y: Some(owed.offset),
                    });
                }
            }
        });
        let Some(wants_keyboard) = wants_keyboard else {
            return;
        };
        owed.given = true;
        if wants_keyboard && let Some(name) = owed.focused.clone() {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut operation::focusable::focus::<()>(Id::new(name)),
            );
        }
        if !opening {
            owed.focused = None;
        }
    }

    fn look(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) -> Places {
        let owed = self.owed.clone();
        let mut owed = owed.0.borrow_mut();
        let owed = &mut *owed;
        // One that has yet to appear is no less wanted by the next process.
        let mut places = Places {
            scrolled: (owed.lists.iter())
                .filter(|(_, list)| !list.found)
                .map(|(name, list)| (name.clone(), list.offset))
                .collect(),
            focused: owed.focused.clone(),
        };
        self.visit(tree, layout, renderer, |seen| match seen {
            Seen::Focusable { name, state } => {
                if state.is_focused() && state.is_control() && places.focused.is_none() {
                    places.focused = name.map(str::to_owned);
                }
            }
            Seen::Scrollable {
                name,
                bounds,
                content,
                state,
            } => {
                // Where a wheel is still taking it.
                let at = state.target_offset(bounds, content).map_or(0.0, |at| at.y);
                let end = (content.height - bounds.height).max(0.0);
                let offset = match owed.lists.get(name) {
                    Some(list) if at >= end && list.offset > end => list.offset,
                    Some(list) if list.released => {
                        owed.lists.remove(name);
                        at
                    }
                    _ => at,
                };
                if offset > 0.0 {
                    places.scrolled.insert(name.to_owned(), offset);
                }
            }
        });
        places
    }
}

/// Whether the person does something with `event` that a list or the keyboard
/// could move by.
fn uses(event: &Event) -> bool {
    match event {
        // Without a word, an input method says only that it is there.
        Event::InputMethod(input_method::Event::Preedit(text, _)) => !text.is_empty(),
        // Held for what comes next.
        event if super::is_modifier_press(event) => false,
        event => matches!(
            event,
            Event::Keyboard(keyboard::Event::KeyPressed { .. })
                | Event::InputMethod(input_method::Event::Commit(_))
                | Event::Mouse(
                    mouse::Event::WheelScrolled { .. }
                        | mouse::Event::ButtonPressed(_)
                        | mouse::Event::ButtonReleased(_)
                )
                | Event::Touch(
                    touch::Event::FingerPressed { .. } | touch::Event::FingerLifted { .. }
                )
        ),
    }
}

/// Whether a list or the keyboard may have moved once `event` was handled. A
/// key that types moves neither.
fn may_move(event: &Event) -> bool {
    uses(event)
        && match event {
            Event::Keyboard(keyboard::Event::KeyPressed { text, .. }) => {
                (text.as_ref()).is_none_or(|text| text.chars().all(char::is_control))
            }
            Event::InputMethod(_) => false,
            _ => true,
        }
}

impl<Message> Widget<Message, Theme, Renderer> for WindowPlaces<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(State {
            places_due: true,
            ..State::default()
        })
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<State>();
        state.places_due = true;
        // Lists and controls may have gone.
        if let Some(looked_at) = state.looked_at {
            state.look_by(looked_at + LOOK_AGAIN_AFTER);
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
        // The window may have scrolled a list, as it does to show the row it
        // moves to, or moved the keyboard.
        let state = tree.state.downcast_mut::<State>();
        state.places_due = true;
        state.look_by(Instant::now() + LOOK_AFTER);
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
        let frame = match event {
            Event::Window(window::Event::RedrawRequested(now)) => Some(*now),
            _ => None,
        };
        // Before the frame is drawn, and before the lists say in it which of
        // their rows they show.
        if let Some(now) = frame {
            let state = tree.state.downcast_mut::<State>();
            let opened = *state.opened.get_or_insert(now);
            state.looked_at.get_or_insert(now);
            if std::mem::take(&mut state.places_due) && self.owed.owes() {
                if now < opened + APPEARS_WITHIN {
                    self.put_back(tree, layout, renderer, now < opened + OPENS_WITHIN);
                } else {
                    self.owed.give_up();
                }
            }
        } else if uses(event) {
            self.owed.release();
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
        if may_move(event) {
            let state = tree.state.downcast_mut::<State>();
            state.look_by(Instant::now() + LOOK_AFTER);
        }
        if let Some(now) = frame
            && tree
                .state
                .downcast_ref::<State>()
                .look_at
                .is_some_and(|due| due <= now)
        {
            let places = self.look(tree, layout, renderer);
            let state = tree.state.downcast_mut::<State>();
            state.look_at = None;
            state.looked_at = Some(now);
            if state.told.as_ref() != Some(&places) {
                (self.report)(&places);
                state.told = Some(places);
            }
        }
        if let Some(due) = tree.state.downcast_ref::<State>().look_at {
            shell.request_redraw_at(due);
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
        let look_at = &mut tree.state.downcast_mut::<State>().look_at;
        let owed = self.owed.clone();
        self.content
            .as_widget_mut()
            .overlay(
                &mut tree.children[0],
                layout,
                renderer,
                viewport,
                translation,
            )
            .map(|content| PlacesOverlay::wrap(content, owed, Some(look_at)))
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

/// Watches events that reach an overlay, and every overlay nested in it: the
/// runtime hands an event to the deepest overlay first and withholds it from
/// the window beneath once the overlay captures it.
struct PlacesOverlay<'a, Message> {
    content: overlay::Element<'a, Message, Theme, Renderer>,
    owed: OwedPlaces,
    look_at: Option<&'a mut Option<Instant>>,
}

impl<'a, Message: 'a> PlacesOverlay<'a, Message> {
    fn wrap(
        content: overlay::Element<'a, Message, Theme, Renderer>,
        owed: OwedPlaces,
        look_at: Option<&'a mut Option<Instant>>,
    ) -> overlay::Element<'a, Message, Theme, Renderer> {
        overlay::Element::new(Box::new(Self {
            content,
            owed,
            look_at,
        }))
    }
}

impl<Message> overlay::Overlay<Message, Theme, Renderer> for PlacesOverlay<'_, Message> {
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> layout::Node {
        self.content.as_overlay_mut().layout(renderer, bounds)
    }

    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) {
        self.content
            .as_overlay()
            .draw(renderer, theme, style, layout, cursor);
    }

    fn operate(&mut self, layout: Layout<'_>, renderer: &Renderer, operation: &mut dyn Operation) {
        self.content
            .as_overlay_mut()
            .operate(layout, renderer, operation);
    }

    fn update(
        &mut self,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) {
        if uses(event) {
            self.owed.release();
        }
        self.content
            .as_overlay_mut()
            .update(event, layout, cursor, renderer, clipboard, shell);
        if may_move(event)
            && let Some(look_at) = self.look_at.as_deref_mut()
        {
            let due = Instant::now() + LOOK_AFTER;
            let due = look_at.map_or(due, |at| at.min(due));
            *look_at = Some(due);
            shell.request_redraw_at(due);
        }
    }

    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content
            .as_overlay()
            .mouse_interaction(layout, cursor, renderer)
    }

    fn overlay<'b>(
        &'b mut self,
        layout: Layout<'b>,
        renderer: &Renderer,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let owed = self.owed.clone();
        let look_at = self.look_at.as_deref_mut();
        self.content
            .as_overlay_mut()
            .overlay(layout, renderer)
            .map(|nested| PlacesOverlay::wrap(nested, owed, look_at))
    }

    fn index(&self) -> f32 {
        self.content.as_overlay().index()
    }
}

struct WatchPlacesInput<'a, Message> {
    content: Element<'a, Message>,
    owed: OwedPlaces,
}

impl<Message> Widget<Message, Theme, Renderer> for WatchPlacesInput<'_, Message> {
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
        if uses(event) {
            self.owed.release();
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
        let owed = self.owed.clone();
        self.content
            .as_widget_mut()
            .overlay(
                &mut tree.children[0],
                layout,
                renderer,
                viewport,
                translation,
            )
            .map(|content| PlacesOverlay::wrap(content, owed, None))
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
    use cosmic::iced::advanced::{clipboard, widget::operation::scrollable};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::widget;

    const VIEW: Size = Size::new(100.0, 100.0);

    /// One process's window, with a list of `rows` rows of 10 beside a
    /// transcript that keeps its own place and, once there are rows, a field.
    struct Window {
        owed: OwedPlaces,
        told: Rc<RefCell<Vec<Places>>>,
        cache: Cache,
        renderer: Renderer,
        now: Instant,
        overlay: Option<bool>,
        show_list: bool,
    }

    impl Window {
        fn open(places: Places) -> Self {
            Self {
                owed: OwedPlaces::left(places),
                told: Rc::default(),
                cache: Cache::new(),
                renderer: crate::ui_controls::accessibility_probe::headless_renderer(),
                now: Instant::now(),
                overlay: None,
                show_list: true,
            }
        }

        fn view(&self, rows: usize) -> Element<'static, ()> {
            let list = |id: &str, rows: usize, inside: Option<Element<'static, ()>>| {
                let rows = (0..rows).map(|_| widget::Space::new().width(10.0).height(10.0).into());
                widget::scrollable(widget::column::with_children(
                    inside.into_iter().chain(rows).collect::<Vec<_>>(),
                ))
                .id(Id::new(id.to_owned()))
                .width(50.0)
                .height(Length::Fill)
            };
            let told = self.told.clone();
            let quote = list("quote", 100, None).height(40.0).into();
            let mut shown = Vec::new();
            if self.show_list {
                shown.push(list("list", rows, None).into());
            } else {
                // Keep a non-Scrollable placeholder at slot 0 so showing the
                // list later starts a fresh Scrollable tree instead of diffing
                // against `transcript`'s `Internal::Set` ID.
                shown.push(widget::Space::new().into());
            }
            shown.push(list("transcript", 100, Some(quote)).into());
            if rows > 0 {
                shown.push(field("other"));
                shown.push(field("field"));
            }
            if let Some(nested) = self.overlay {
                shown.push(Element::new(CapturingOverlay { nested }));
            }
            window_places(
                widget::row::with_children(shown),
                &self.owed,
                |name| name == "transcript",
                move |places| told.borrow_mut().push(places.clone()),
            )
        }

        /// The window as it is with `rows` in the list, once `events` came
        /// and frames have been drawn for a while. Says where the list is.
        fn frames(&mut self, rows: usize, moved: Option<f32>, events: &[Event]) -> f32 {
            let view = self.view(rows);
            let cache = std::mem::take(&mut self.cache);
            let mut ui = UserInterface::build(view, VIEW, cache, &mut self.renderer);
            if let Some(y) = moved {
                ui.operate(
                    &self.renderer,
                    &mut scrollable::scroll_to::<()>(
                        Id::new("list"),
                        scrollable::AbsoluteOffset {
                            x: None,
                            y: Some(y),
                        },
                    ),
                );
            }
            let mut first = None;
            for frame in 0..4 {
                self.now = self.now.max(Instant::now()) + LOOK_AGAIN_AFTER / 3;
                let mut events = if frame == 0 {
                    events.to_vec()
                } else {
                    Vec::new()
                };
                events.push(Event::Window(window::Event::RedrawRequested(self.now)));
                let _ = ui.update(
                    &events,
                    mouse::Cursor::Available(cosmic::iced::Point::new(20.0, 50.0)),
                    &mut self.renderer,
                    &mut clipboard::Null,
                    &mut Vec::new(),
                );
                first.get_or_insert_with(|| offset(&mut ui, &self.renderer));
            }
            let settled = offset(&mut ui, &self.renderer);
            assert_eq!(first, Some(settled), "the list moved after its first frame");
            self.cache = ui.into_cache();
            settled
        }

        fn told(&self) -> Option<f32> {
            let told = self.told.borrow();
            let told = &told.last().expect("told nothing yet").scrolled;
            assert!(told.keys().all(|name| name == "list"), "{told:?}");
            told.get("list").copied()
        }

        fn told_focus(&self) -> Option<String> {
            let told = self.told.borrow();
            told.last().expect("told nothing yet").focused.clone()
        }

        /// Gives the keyboard to `control`, as the window itself does.
        fn focus(&mut self, control: &'static str) {
            let view = self.view(1);
            let cache = std::mem::take(&mut self.cache);
            let mut ui = UserInterface::build(view, VIEW, cache, &mut self.renderer);
            ui.operate(
                &self.renderer,
                &mut operation::focusable::focus::<()>(Id::new(control)),
            );
            self.cache = ui.into_cache();
        }
    }

    fn field(id: &'static str) -> Element<'static, ()> {
        widget::text_input("", "")
            .id(Id::new(id))
            .on_input(|_| ())
            .width(10.0)
            .into()
    }

    fn offset(ui: &mut UserInterface<'_, (), Theme, Renderer>, renderer: &Renderer) -> f32 {
        let mut at = 0.0;
        ui.operate(
            renderer,
            &mut Visit {
                skips: |name| name != "list",
                skipping: false,
                see: &mut |seen: Seen<'_>| {
                    if let Seen::Scrollable {
                        bounds,
                        content,
                        state,
                        ..
                    } = seen
                    {
                        at = state.absolute_offset(bounds, content).unwrap().y;
                    }
                },
            },
        );
        at
    }

    fn left(offset: f32) -> Places {
        Places {
            scrolled: Scrolled::from([("list".to_owned(), offset)]),
            focused: None,
        }
    }

    fn wheel() -> Event {
        Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -30.0 },
        })
    }

    fn click() -> Event {
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
    }

    fn key(named: keyboard::key::Named) -> Event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(named),
            modified_key: keyboard::Key::Named(named),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        })
    }

    /// A child widget whose overlay (optionally nested) captures every press
    /// and key, just as a menu or dialog does.
    struct CapturingOverlay {
        nested: bool,
    }

    struct CapturingLayer {
        nested: bool,
    }

    impl overlay::Overlay<(), Theme, Renderer> for CapturingLayer {
        fn layout(&mut self, _: &Renderer, bounds: Size) -> layout::Node {
            layout::Node::new(bounds)
        }

        fn draw(
            &self,
            _: &mut Renderer,
            _: &Theme,
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
        ) {
        }

        fn update(
            &mut self,
            event: &Event,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Renderer,
            _: &mut dyn Clipboard,
            shell: &mut Shell<'_, ()>,
        ) {
            if matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(_))
                    | Event::Keyboard(keyboard::Event::KeyPressed { .. })
            ) {
                shell.capture_event();
            }
        }

        fn overlay<'a>(
            &'a mut self,
            _: Layout<'a>,
            _: &Renderer,
        ) -> Option<overlay::Element<'a, (), Theme, Renderer>> {
            self.nested
                .then(|| overlay::Element::new(Box::new(CapturingLayer { nested: false })))
        }
    }

    impl Widget<(), Theme, Renderer> for CapturingOverlay {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Shrink, Length::Shrink)
        }

        fn layout(&mut self, _: &mut Tree, _: &Renderer, _: &layout::Limits) -> layout::Node {
            layout::Node::new(Size::ZERO)
        }

        fn draw(
            &self,
            _: &Tree,
            _: &mut Renderer,
            _: &Theme,
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }

        fn overlay<'a>(
            &'a mut self,
            _: &'a mut Tree,
            _: Layout<'a>,
            _: &Renderer,
            _: &Rectangle,
            _: Vector,
        ) -> Option<overlay::Element<'a, (), Theme, Renderer>> {
            Some(overlay::Element::new(Box::new(CapturingLayer {
                nested: self.nested,
            })))
        }
    }

    #[test]
    fn a_list_opens_where_it_was_and_stays_there_until_the_person_moves_it() {
        let mut window = Window::open(left(200.0));
        assert_eq!(window.frames(50, None, &[]).to_bits(), 200.0_f32.to_bits());
        // The window scrolls a list to its top as it fills it.
        assert_eq!(
            window.frames(50, Some(0.0), &[]).to_bits(),
            200.0_f32.to_bits()
        );
        assert_eq!(window.told(), Some(200.0));

        let scrolled = window.frames(50, None, &[wheel()]);
        assert!(scrolled > 200.0, "{scrolled}");
        assert_eq!(window.told(), Some(scrolled));
        // Now it is the window's to scroll.
        assert_eq!(
            window.frames(50, Some(0.0), &[]).to_bits(),
            0.0_f32.to_bits()
        );
        assert_eq!(window.told(), None);
    }

    #[test]
    fn a_list_that_is_still_read_comes_to_its_place_with_its_rows() {
        let mut window = Window::open(left(200.0));
        assert_eq!(window.frames(0, None, &[]).to_bits(), 0.0_f32.to_bits());
        assert_eq!(window.frames(12, None, &[]).to_bits(), 20.0_f32.to_bits());
        // Ended now, the next process still has the whole place.
        assert_eq!(window.told(), Some(200.0));
        assert_eq!(window.frames(50, None, &[]).to_bits(), 200.0_f32.to_bits());
    }

    #[test]
    fn a_click_or_key_before_a_list_appears_keeps_its_carried_place_but_yields_focus() {
        for (used, keeps_focus) in [
            (wheel(), false),
            (key(keyboard::key::Named::Control), true),
            (key(keyboard::key::Named::Enter), false),
            (click(), false),
        ] {
            let mut window = Window::open(Places {
                scrolled: Scrolled::from([("list".to_owned(), 200.0)]),
                focused: Some("field".to_owned()),
            });
            window.show_list = false;
            window.frames(0, None, &[used]);
            {
                let owed = window.owed.0.borrow();
                assert_eq!(owed.lists.get("list").map(|list| list.offset), Some(200.0));
                assert_eq!(
                    owed.focused.as_deref(),
                    keeps_focus.then_some("field"),
                    "focus yielded on user input",
                );
            }
            window.show_list = true;
            assert_eq!(window.frames(50, None, &[]).to_bits(), 200.0_f32.to_bits());
            assert_eq!(
                window.told_focus().as_deref(),
                keeps_focus.then_some("field"),
            );
        }
    }

    #[test]
    fn a_list_that_appears_once_another_page_opens_is_left_alone() {
        let mut window = Window::open(left(200.0));
        window.show_list = false;
        window.frames(0, None, &[]);
        assert!(window.owed.has_unfound());

        window.owed.give_up();
        assert!(!window.owed.has_unfound());
        window.show_list = true;
        assert_eq!(window.frames(50, None, &[]).to_bits(), 0.0_f32.to_bits());
        assert_eq!(
            window.frames(50, Some(30.0), &[]).to_bits(),
            30.0_f32.to_bits(),
        );
    }

    #[test]
    fn an_overlays_press_or_key_stops_a_later_control_taking_the_keyboard() {
        for nested in [false, true] {
            for (event, yields_focus) in [
                (click(), true),
                (key(keyboard::key::Named::Enter), true),
                (key(keyboard::key::Named::Control), false),
            ] {
                let mut window = Window::open(Places {
                    scrolled: Scrolled::from([("page".to_owned(), 200.0)]),
                    focused: Some("field".to_owned()),
                });
                window.overlay = Some(nested);
                window.frames(0, None, &[]);

                let view = window.view(0);
                let cache = std::mem::take(&mut window.cache);
                let mut ui = UserInterface::build(view, VIEW, cache, &mut window.renderer);
                let (_, statuses) = ui.update(
                    &[event],
                    mouse::Cursor::Available(cosmic::iced::Point::new(20.0, 50.0)),
                    &mut window.renderer,
                    &mut clipboard::Null,
                    &mut Vec::new(),
                );
                assert_eq!(statuses, [cosmic::iced::event::Status::Captured]);
                window.cache = ui.into_cache();

                {
                    let owed = window.owed.0.borrow();
                    assert_eq!(owed.lists.get("page").map(|list| list.offset), Some(200.0));
                    assert_eq!(
                        owed.focused.as_deref(),
                        (!yields_focus).then_some("field"),
                        "nested={nested}",
                    );
                }

                window.overlay = None;
                window.now += OPENS_WITHIN;
                window.frames(1, None, &[]);
                assert_eq!(
                    window.told_focus().as_deref(),
                    (!yields_focus).then_some("field"),
                    "nested={nested}",
                );
            }
        }
    }

    #[test]
    fn a_dialog_surface_press_or_key_stops_a_later_control_taking_the_keyboard() {
        for in_overlay in [false, true] {
            for (event, yields_focus) in [
                (click(), true),
                (key(keyboard::key::Named::Enter), true),
                (key(keyboard::key::Named::Control), false),
            ] {
                let mut window = Window::open(Places {
                    scrolled: Scrolled::from([("page".to_owned(), 200.0)]),
                    focused: Some("field".to_owned()),
                });
                window.frames(0, None, &[]);

                let dialog_content: Element<'static, ()> = if in_overlay {
                    Element::new(CapturingOverlay { nested: true })
                } else {
                    widget::Space::new()
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .into()
                };
                let dialog = watch_places_input(dialog_content, &window.owed);
                let mut dialog_ui =
                    UserInterface::build(dialog, VIEW, Cache::new(), &mut window.renderer);
                let (_, statuses) = dialog_ui.update(
                    &[event],
                    mouse::Cursor::Available(cosmic::iced::Point::new(20.0, 50.0)),
                    &mut window.renderer,
                    &mut clipboard::Null,
                    &mut Vec::new(),
                );
                if in_overlay {
                    assert_eq!(statuses, [cosmic::iced::event::Status::Captured]);
                }

                {
                    let owed = window.owed.0.borrow();
                    assert_eq!(owed.lists.get("page").map(|list| list.offset), Some(200.0));
                    assert_eq!(
                        owed.focused.as_deref(),
                        (!yields_focus).then_some("field"),
                        "in_overlay={in_overlay}",
                    );
                }

                window.now += OPENS_WITHIN;
                window.frames(1, None, &[]);
                assert_eq!(
                    window.told_focus().as_deref(),
                    (!yields_focus).then_some("field"),
                    "in_overlay={in_overlay}",
                );
            }
        }
    }

    #[test]
    fn a_control_gets_the_keyboard_back_when_it_appears() {
        let mut window = Window::open(Places {
            scrolled: Scrolled::new(),
            focused: Some("field".to_owned()),
        });
        window.frames(0, None, &[]);
        assert_eq!(window.told_focus().as_deref(), Some("field"));
        window.frames(1, None, &[]);
        assert_eq!(window.told_focus().as_deref(), Some("field"));
        // Once it has opened, the keyboard goes where the window sends it.
        window.now += OPENS_WITHIN;
        window.focus("other");
        window.frames(1, None, &[]);
        assert_eq!(window.told_focus().as_deref(), Some("other"));
    }

    #[test]
    fn what_opens_with_the_window_leaves_the_keyboard_where_it_was() {
        let mut window = Window::open(Places {
            scrolled: Scrolled::new(),
            focused: Some("field".to_owned()),
        });
        window.frames(1, None, &[]);
        window.focus("other");
        window.frames(1, None, &[]);
        assert_eq!(window.told_focus().as_deref(), Some("field"));
    }

    #[test]
    fn a_control_that_appears_after_the_person_went_on_is_not_given_the_keyboard() {
        let mut window = Window::open(Places {
            scrolled: Scrolled::new(),
            focused: Some("field".to_owned()),
        });
        window.frames(0, None, &[wheel()]);
        window.frames(1, None, &[]);
        assert_eq!(window.told_focus(), None);
    }
}
