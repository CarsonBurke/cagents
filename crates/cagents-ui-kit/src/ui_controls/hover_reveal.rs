//! Whether the pointer is over a row, for actions that show over the row's
//! end only then, or while one of them has keyboard focus.
//!
//! A list row's trailing marks, such as its checks glyph and number, give
//! way to actions, such as opening the row in a browser, the way a mail
//! list swaps a message's date for its actions. The row is wrapped in a
//! [`region`], and its [`row_end`](super::row_end) shares that region, so
//! hovering anywhere on the row reveals the actions, not only hovering the
//! row's end itself.
//!
//! The actions stay in the focus order, just after their row, and in the
//! accessibility tree while they are hidden, so the keyboard reaches them
//! the same way the pointer does and focusing one reveals them.

use std::{cell::Cell, rc::Rc};

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{self, Operation, Tree, operation, tree},
};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector, mouse, touch};
use cosmic::{Element, Renderer, Theme};

#[derive(Default)]
struct RegionFlags {
    hovered: Cell<bool>,
    /// Whether hover-revealed actions have been painted for at least one frame
    /// and may therefore accept a pointer press. Prevents a first touch tap on
    /// an unhovered row from firing a hidden action in the same event batch.
    actions_live: Cell<bool>,
    pressable: Cell<bool>,
    /// Whether one of the controls inside has keyboard focus, for a
    /// [`lit_region`].
    focused: Cell<bool>,
}

/// Whether the pointer is over a row, shared by the row's [`region`] and
/// the [`row_end`](super::row_end) inside it. The region writes it before its content sees
/// each event and each draw, so the reveal reads it in the same pass.
#[derive(Clone)]
pub struct Region(Rc<RegionFlags>);

impl Default for Region {
    fn default() -> Self {
        Self(Rc::new(RegionFlags {
            hovered: Cell::new(false),
            actions_live: Cell::new(false),
            pressable: Cell::new(true),
            focused: Cell::new(false),
        }))
    }
}

impl Region {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the pointer was over the region at its last event or draw.
    pub(super) fn hovered(&self) -> bool {
        self.0.hovered.get()
    }

    /// Whether the person is on the row, with the pointer or, in a
    /// [`lit_region`], the keyboard.
    pub(super) fn lit(&self) -> bool {
        self.0.hovered.get() || self.0.focused.get()
    }

    #[cfg(test)]
    pub(super) fn set_lit(&self, lit: bool) {
        self.0.focused.set(lit);
    }

    /// Whether hover-revealed controls have been shown for at least a frame
    /// and may therefore accept a pointer press.
    pub(super) fn actions_live(&self) -> bool {
        self.0.actions_live.get()
    }

    /// Whether the row itself presses like a button (`region`) rather than
    /// keeping a flat hover fill (`filled_region`).
    pub(super) fn pressable(&self) -> bool {
        self.0.pressable.get()
    }
}

/// `content`, whose bounds reveal the actions of the [`row_end`](super::row_end)s
/// built with `region`.
pub fn region<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    region: &Region,
) -> Element<'a, Message> {
    region.0.pressable.set(true);
    Element::new(HoverRegion {
        content: content.into(),
        hovered: region.clone(),
        fill: None,
        follows_focus: false,
    })
}

/// [`region`] that also knows when the row or a control in it has keyboard
/// focus, for a control that stands out while the person is on its row, such
/// as a [`Button`](super::button::Button) that is
/// [`primary_while_lit`](super::button::Button::primary_while_lit).
pub fn lit_region<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    region: &Region,
) -> Element<'a, Message> {
    region.0.pressable.set(true);
    Element::new(HoverRegion {
        content: content.into(),
        hovered: region.clone(),
        fill: None,
        follows_focus: true,
    })
}

/// [`region`] for a row that is not itself a button, such as a waiting
/// message whose actions are all it offers: while the pointer is over it, it
/// is drawn in `fill`'s hovered colour with corners of `radius`, the colour
/// the actions its [`row_end`](super::row_end) reveals are drawn on, so the
/// row and its actions read as one.
pub fn filled_region<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    region: &Region,
    fill: super::RowFill,
    radius: f32,
) -> Element<'a, Message> {
    region.0.pressable.set(false);
    Element::new(HoverRegion {
        content: content.into(),
        hovered: region.clone(),
        fill: Some((fill, radius)),
        follows_focus: false,
    })
}

struct HoverRegion<'a, Message> {
    content: Element<'a, Message>,
    hovered: Region,
    fill: Option<(super::RowFill, f32)>,
    /// Whether it asks at each redraw if the keyboard is inside.
    follows_focus: bool,
}

#[derive(Default)]
struct RegionState {
    hovered: bool,
    /// Whether a control inside had keyboard focus at the last redraw.
    focused: bool,
    /// Whether the hovered state has been painted for at least one frame.
    /// Persists in widget tree state across `view()` rebuilds and resets as
    /// soon as the pointer leaves the region.
    shown_frame: Cell<bool>,
}

impl<Message> HoverRegion<'_, Message> {
    fn sync(&self, hovered: bool, actions_live: bool, focused: bool) {
        self.hovered.0.hovered.set(hovered);
        self.hovered.0.focused.set(focused);
        self.hovered.0.actions_live.set(actions_live);
        self.hovered.0.pressable.set(self.fill.is_none());
    }
}

impl<Message> Widget<Message, Theme, Renderer> for HoverRegion<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<RegionState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(RegionState::default())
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
        // A row's button names its own focus after its content's, which
        // would put the action before the row it acts on. The row comes
        // first, then what is inside it.
        for part in [Part::Own, Part::Inside] {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                child(layout),
                renderer,
                &mut Split { operation, part },
            );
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
        let hovered = cursor.is_over(layout.bounds()) && cursor.is_over(*viewport);
        if self.follows_focus
            && matches!(
                event,
                Event::Window(cosmic::iced::window::Event::RedrawRequested(_))
            )
        {
            let focused = holds_focus(
                &mut self.content,
                &mut tree.children[0],
                child(layout),
                renderer,
            );
            tree.state.downcast_mut::<RegionState>().focused = focused;
        }
        let state = tree.state.downcast_mut::<RegionState>();
        if !hovered {
            state.shown_frame.set(false);
        } else if matches!(
            event,
            Event::Window(cosmic::iced::window::Event::RedrawRequested(_))
        ) && state.hovered
        {
            state.shown_frame.set(true);
        }
        if state.hovered != hovered {
            state.hovered = hovered;
            shell.request_redraw();
        }
        self.sync(hovered, hovered && state.shown_frame.get(), state.focused);
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            child(layout),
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
            child(layout),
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
        let hovered = cursor.is_over(layout.bounds()) && cursor.is_over(*viewport);
        let state = tree.state.downcast_ref::<RegionState>();
        state.shown_frame.set(hovered);
        self.sync(hovered, hovered, state.focused);
        if let Some((fill, radius)) = self.fill.filter(|_| hovered) {
            use cosmic::iced::advanced::Renderer as _;
            renderer.fill_quad(
                renderer::Quad {
                    bounds: layout.bounds(),
                    border: cosmic::iced::Border {
                        radius: radius.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                fill.color(theme, true, false),
            );
        }
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            child(layout),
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
            child(layout),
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
            .a11y_nodes(child(layout), &tree.children[0], cursor)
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
            child(layout),
            renderer,
            destinations,
        );
    }
}

/// Whether a control in `content` has keyboard focus.
fn holds_focus<Message>(
    content: &mut Element<'_, Message>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
) -> bool {
    let mut count = operation::focusable::count();
    content.as_widget_mut().operate(
        tree,
        layout,
        renderer,
        &mut operation::black_box(&mut count),
    );
    matches!(count.finish(), operation::Outcome::Some(count) if count.focused.is_some())
}

/// `content`, drawn only while the pointer is over `region` or one of its
/// controls has keyboard focus, such as a section header's grip and search.
/// Hidden, it keeps its place, so nothing beside it moves as it comes and
/// goes, and it stays in the focus order and the accessibility tree.
pub fn reveal<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    region: &Region,
) -> Element<'a, Message> {
    Element::new(Reveal {
        content: content.into(),
        hovered: region.clone(),
    })
}

struct Reveal<'a, Message> {
    content: Element<'a, Message>,
    hovered: Region,
}

#[derive(Default)]
struct RevealState {
    /// Whether one of its controls had keyboard focus at the last redraw.
    focused: bool,
}

impl<Message> Reveal<'_, Message> {
    fn shown(&self, tree: &Tree) -> bool {
        self.hovered.hovered() || tree.state.downcast_ref::<RevealState>().focused
    }
}

impl<Message> Widget<Message, Theme, Renderer> for Reveal<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<RevealState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(RevealState::default())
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
            child(layout),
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
        if matches!(
            event,
            Event::Window(cosmic::iced::window::Event::RedrawRequested(_))
        ) {
            let focused = holds_focus(
                &mut self.content,
                &mut tree.children[0],
                child(layout),
                renderer,
            );
            tree.state.downcast_mut::<RevealState>().focused = focused;
        }
        // Hidden, it answers the keyboard, which reaches it only through
        // focus, but not the pointer. Revealed by hover, it does not take a
        // pointer press until it has been shown for at least a frame.
        let pointer = matches!(event, Event::Mouse(_) | Event::Touch(_));
        let press = matches!(
            event,
            Event::Mouse(mouse::Event::ButtonPressed(_))
                | Event::Touch(touch::Event::FingerPressed { .. })
        );
        let live = self.hovered.actions_live() || tree.state.downcast_ref::<RevealState>().focused;
        let cursor = if !pointer || (self.shown(tree) && (!press || live)) {
            cursor
        } else {
            mouse::Cursor::Unavailable
        };
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            child(layout),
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
        if !self.shown(tree) {
            return mouse::Interaction::None;
        }
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            child(layout),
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
        if !self.shown(tree) {
            return;
        }
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            child(layout),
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
            child(layout),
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
            .a11y_nodes(child(layout), &tree.children[0], cursor)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Part {
    /// The widget's own calls, without descending into it.
    Own,
    /// Only what is inside the widget.
    Inside,
}

/// One [`Part`] of an operation over a widget.
struct Split<'a, 'b> {
    operation: &'a mut (dyn Operation + 'b),
    part: Part,
}

impl Split<'_, '_> {
    fn own(&self) -> bool {
        self.part == Part::Own
    }
}

impl Operation for Split<'_, '_> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        if !self.own() {
            self.operation.traverse(operate);
        }
    }

    fn container(&mut self, id: Option<&widget::Id>, bounds: Rectangle) {
        if self.own() {
            self.operation.container(id, bounds);
        }
    }

    fn scrollable(
        &mut self,
        id: Option<&widget::Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        if self.own() {
            self.operation
                .scrollable(id, bounds, content_bounds, translation, state);
        }
    }

    fn focusable(
        &mut self,
        id: Option<&widget::Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if self.own() {
            self.operation.focusable(id, bounds, state);
        }
    }

    fn text_input(
        &mut self,
        id: Option<&widget::Id>,
        bounds: Rectangle,
        state: &mut dyn operation::TextInput,
    ) {
        if self.own() {
            self.operation.text_input(id, bounds, state);
        }
    }

    fn text(&mut self, id: Option<&widget::Id>, bounds: Rectangle, text: &str) {
        if self.own() {
            self.operation.text(id, bounds, text);
        }
    }

    fn custom(
        &mut self,
        id: Option<&widget::Id>,
        bounds: Rectangle,
        state: &mut dyn std::any::Any,
    ) {
        if self.own() {
            self.operation.custom(id, bounds, state);
        }
    }
}

fn child(layout: Layout<'_>) -> Layout<'_> {
    nth(layout, 0)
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
    use cosmic::iced::Point;
    use cosmic::widget;

    /// The bounds of each focusable widget, in focus order.
    struct Focusables(Vec<Rectangle>);

    impl Operation for Focusables {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }

        fn focusable(
            &mut self,
            _id: Option<&widget::Id>,
            bounds: Rectangle,
            _state: &mut dyn operation::Focusable,
        ) {
            self.0.push(bounds);
        }
    }

    /// A row is lit while the pointer or the keyboard is on it, and no longer:
    /// what stands out on it says which row the person is on.
    #[test]
    fn a_row_is_lit_while_the_pointer_or_the_keyboard_is_on_it() {
        use cosmic::iced::advanced::{clipboard, widget::Id};
        let row = Region::new();
        let action = || {
            widget::button::custom(widget::Space::new().width(24).height(24))
                .id(Id::new("action"))
                .on_press(())
        };
        let mut element: Element<'_, ()> = lit_region(action(), &row);
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let size = Size::new(200.0, 40.0);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, size),
        );
        let away = mouse::Cursor::Available(Point::new(190.0, 39.0));
        let over = mouse::Cursor::Available(Point::new(5.0, 5.0));
        let mut redraw = |tree: &mut Tree, cursor| {
            element.as_widget_mut().update(
                tree,
                &Event::Window(cosmic::iced::window::Event::RedrawRequested(
                    std::time::Instant::now(),
                )),
                Layout::new(&node),
                cursor,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
                &Rectangle::with_size(size),
            );
            row.lit()
        };
        assert!(!redraw(&mut tree, away));
        assert!(redraw(&mut tree, over));
        assert!(!redraw(&mut tree, away));
        let mut again: Element<'_, ()> = lit_region(action(), &Region::new());
        again.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut operation::focusable::focus::<()>(Id::new("action")),
        );
        assert!(redraw(&mut tree, away));
        again.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut operation::focusable::unfocus::<()>(),
        );
        assert!(!redraw(&mut tree, away));
    }

    #[test]
    fn the_keyboard_reaches_a_row_before_the_action_inside_it() {
        let shared = Region::new();
        let action =
            cosmic::widget::button::custom(cosmic::widget::Space::new().width(24).height(24))
                .on_press(());
        let row = cosmic::widget::button::custom(Element::from(
            super::super::row_end(
                cosmic::widget::Space::new().width(Length::Fill).height(24),
                Some(cosmic::widget::Space::new().width(48).height(16).into()),
            )
            .actions(
                action,
                &shared,
                super::super::RowFill {
                    ground: |_| cosmic::iced::Color::BLACK,
                    selected: false,
                },
            ),
        ))
        .width(Length::Fill)
        .on_press(());
        let mut content = region::<()>(row, &shared);
        let renderer = super::super::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(&content);
        let node = content.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(200.0, 40.0)),
        );
        let mut found = Focusables(Vec::new());
        content
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut found);
        let [row, action] = found.0[..] else {
            panic!("the row and its action: {:?}", found.0);
        };
        assert_eq!(row.width, 200.0);
        assert!(action.width < row.width, "{action:?}");
    }

    #[test]
    fn the_region_says_whether_the_pointer_is_over_it() {
        let shared = Region::new();
        let content = region::<()>(widget::Space::new().width(100).height(20), &shared);
        let mut content = content;
        let renderer = super::super::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(&content);
        let node = content.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(100.0, 20.0)),
        );
        let layout = Layout::new(&node);
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(100.0, 20.0));
        let moved = Event::Mouse(mouse::Event::CursorMoved {
            position: Point::new(50.0, 10.0),
        });
        for (position, over) in [
            (Point::new(50.0, 10.0), true),
            (Point::new(150.0, 10.0), false),
        ] {
            content.as_widget_mut().update(
                &mut tree,
                &moved,
                layout,
                mouse::Cursor::Available(position),
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut shell,
                &viewport,
            );
            assert_eq!(shared.hovered(), over, "{position:?}");
        }
    }
}
