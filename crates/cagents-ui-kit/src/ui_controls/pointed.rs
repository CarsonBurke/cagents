//! A list's row that the pointer chooses by moving onto it.
//!
//! In a picker the pointer moves the row Enter takes, as the arrows do. A
//! picker can open, or scroll by key, beneath a pointer nobody touched, and a
//! surface tells what is on it of that pointer as though it had moved. Were
//! the row under it chosen then, Enter would take one the person never chose.

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, tree},
};
use cosmic::iced::{Event, Length, Point, Rectangle, Size, Vector, mouse, touch};
use cosmic::{Element, Renderer, Theme};

/// Where a widget last heard of the pointer, to tell one that moves from one
/// that rests.
#[derive(Default)]
pub(super) struct Pointer(Option<Point>);

impl Pointer {
    /// Whether `event` moves the pointer from where it was last heard of. The
    /// first word of it only says where it rests.
    pub(super) fn moved(&mut self, event: &Event) -> bool {
        let (Event::Mouse(mouse::Event::CursorMoved { position })
        | Event::Touch(touch::Event::FingerMoved { position, .. })) = event
        else {
            return false;
        };
        self.0
            .replace(*position)
            .is_some_and(|rested| rested != *position)
    }
}

/// `row`, which sends `message` each time the pointer moves over it. Give a
/// row that is chosen already none.
pub fn pointed<'a, Message: Clone + 'a>(
    row: impl Into<Element<'a, Message>>,
    message: Option<Message>,
) -> Element<'a, Message> {
    Element::new(Pointed {
        row: row.into(),
        message,
    })
}

struct Pointed<'a, Message> {
    row: Element<'a, Message>,
    message: Option<Message>,
}

impl<Message: Clone> Widget<Message, Theme, Renderer> for Pointed<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Pointer>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(Pointer::default())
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
        // A row hears of the pointer wherever it is, so one that comes from
        // beside it has moved by the time it is over it.
        if tree.state.downcast_mut::<Pointer>().moved(event)
            && let Some(message) = &self.message
            && cursor
                .position_over(layout.bounds())
                .is_some_and(|at| viewport.contains(at))
        {
            shell.publish(message.clone());
        }
        self.row.as_widget_mut().update(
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

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.row)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.row));
    }

    fn size(&self) -> Size<Length> {
        self.row.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.row.as_widget().size_hint()
    }

    // Only the row owns its named state: two of one name in the tree lose it.
    fn id(&self) -> Option<Id> {
        None
    }

    fn set_id(&mut self, id: Id) {
        self.row.as_widget_mut().set_id(id);
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.row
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
        self.row
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.row.as_widget().mouse_interaction(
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
        self.row.as_widget().draw(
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
        self.row.as_widget_mut().overlay(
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
        self.row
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
        self.row
            .as_widget()
            .drag_destinations(&tree.children[0], layout, renderer, destinations);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::accessibility_probe::headless_renderer;
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::widget::Space;

    /// A row that has a name keeps it to itself, as each window's rebuild
    /// takes the named state out of the tree by name.
    #[test]
    fn a_named_row_is_named_once_in_the_tree() {
        let row: Element<'_, ()> = pointed(
            cosmic::widget::button::custom(Space::new()).id(Id::new("row")),
            None,
        );
        let mut tree = Tree::new(&row);
        assert_eq!(tree.take_all_named().keys().collect::<Vec<_>>(), ["row"]);
    }

    /// A list that opens beneath the pointer chooses nothing by it, and one
    /// the pointer comes to from outside chooses the first row it reaches.
    #[test]
    fn a_row_is_chosen_by_a_pointer_that_moves_and_not_by_one_that_rests() {
        let renderer = headless_renderer();
        let view = Rectangle::with_size(Size::new(100.0, 100.0));
        let list = || {
            cosmic::widget::column::with_children((0..3).map(|index| {
                pointed(
                    Space::new().width(Length::Fill).height(20.0),
                    (index != 1).then_some(index),
                )
            }))
        };
        let send = |list: &mut Element<'_, usize>, tree: &mut Tree, y: f32| {
            let node = list.as_widget_mut().layout(
                tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, view.size()),
            );
            let position = Point::new(10.0, y);
            let mut messages = Vec::new();
            list.as_widget_mut().update(
                tree,
                &Event::Mouse(mouse::Event::CursorMoved { position }),
                Layout::new(&node),
                mouse::Cursor::Available(position),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &view,
            );
            messages
        };
        let mut open: Element<'_, usize> = list().into();
        let mut tree = Tree::new(&open);
        assert!(send(&mut open, &mut tree, 50.0).is_empty(), "it rests");
        assert!(
            send(&mut open, &mut tree, 50.0).is_empty(),
            "and still does"
        );
        assert_eq!(send(&mut open, &mut tree, 51.0), [2]);
        assert_eq!(send(&mut open, &mut tree, 10.0), [0]);
        assert!(
            send(&mut open, &mut tree, 30.0).is_empty(),
            "chosen already"
        );

        let mut tree = Tree::new(&open);
        assert!(send(&mut open, &mut tree, 90.0).is_empty(), "outside it");
        assert_eq!(send(&mut open, &mut tree, 10.0), [0]);
    }
}
