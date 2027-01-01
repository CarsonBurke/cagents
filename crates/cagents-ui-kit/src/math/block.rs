//! Display math as a block of its own: centered, or scrolled sideways when it
//! is too wide to shrink into its column.

use cosmic::Element;
use cosmic::iced::{self, Length};

use crate::design;

/// The width of the column a block of display math stands in, as its layout
/// last found it.
pub type Room = std::rc::Rc<std::cell::Cell<f32>>;

/// `formula`, laid out for `room`, as a block of its own.
pub fn block<'a, Message: 'a>(
    formula: impl Into<Element<'a, Message>>,
    room: Room,
) -> Element<'a, Message> {
    let line = iced::widget::scrollable(centered(formula.into(), room.clone()))
        .direction(iced::widget::scrollable::Direction::Horizontal(
            design::scrollbar(),
        ))
        .width(Length::Fill);
    measured(line.into(), room)
}

/// `scrollable`, which holds a [`centered`] formula, telling `room` the width
/// it is given: its content is laid out with none.
pub fn measured<'a, Message: 'a>(
    scrollable: Element<'a, Message>,
    room: Room,
) -> Element<'a, Message> {
    Element::new(Block {
        content: scrollable,
        room,
        outer: true,
    })
}

/// `formula` in the middle of `room` when it fits, with nothing to scroll,
/// or else with [`design::SCROLLBAR_GUTTER`] beneath it, so that the
/// scrollbar never covers it.
pub fn centered<'a, Message: 'a>(
    formula: Element<'a, Message>,
    room: Room,
) -> Element<'a, Message> {
    Element::new(Block {
        content: formula,
        room,
        outer: false,
    })
}

/// Either half of a [`block`]: the `outer` one is [`measured`], the other
/// [`centered`].
struct Block<'a, Message> {
    content: Element<'a, Message>,
    room: Room,
    outer: bool,
}

impl<Message> Block<'_, Message> {
    fn child_layout<'l>(&self, layout: iced::advanced::Layout<'l>) -> iced::advanced::Layout<'l> {
        layout
            .children()
            .next()
            .expect("a block has one child")
            .with_virtual_offset(layout.virtual_offset())
    }
}

impl<Message> iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer>
    for Block<'_, Message>
{
    fn size(&self) -> iced::Size<Length> {
        if self.outer {
            iced::Size::new(Length::Fill, Length::Shrink)
        } else {
            iced::Size::new(Length::Shrink, Length::Shrink)
        }
    }

    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::stateless()
    }

    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::None
    }

    fn children(&self) -> Vec<iced::advanced::widget::Tree> {
        vec![iced::advanced::widget::Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut iced::advanced::widget::Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn layout(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        limits: &iced::advanced::layout::Limits,
    ) -> iced::advanced::layout::Node {
        if self.outer {
            self.room.set(limits.max().width);
            let child =
                self.content
                    .as_widget_mut()
                    .layout(&mut tree.children[0], renderer, limits);
            let size = limits.resolve(Length::Fill, Length::Shrink, child.size());
            return iced::advanced::layout::Node::with_children(size, vec![child]);
        }
        let child =
            self.content
                .as_widget_mut()
                .layout(&mut tree.children[0], renderer, &limits.loose());
        let available = self.room.get();
        let size = child.size();
        if !available.is_finite() {
            return iced::advanced::layout::Node::with_children(size, vec![child]);
        }
        if size.width <= available + 0.5 {
            let x = ((available - size.width) / 2.0).max(0.0);
            let moved = child.move_to(iced::Point::new(x, 0.0));
            iced::advanced::layout::Node::with_children(
                iced::Size::new(available, size.height),
                vec![moved],
            )
        } else {
            iced::advanced::layout::Node::with_children(
                iced::Size::new(size.width, size.height + design::SCROLLBAR_GUTTER),
                vec![child],
            )
        }
    }

    fn operate(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn iced::advanced::widget::Operation,
    ) {
        let child = self.child_layout(layout);
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], child, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        event: &iced::Event,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn iced::advanced::Clipboard,
        shell: &mut iced::advanced::Shell<'_, Message>,
        viewport: &iced::Rectangle,
    ) {
        let child = self.child_layout(layout);
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            child,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn draw(
        &self,
        tree: &iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &iced::advanced::renderer::Style,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            self.child_layout(layout),
            cursor,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            self.child_layout(layout),
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<iced::advanced::overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>>
    {
        let child = self.child_layout(layout);
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            child,
            renderer,
            viewport,
            translation,
        )
    }

    fn a11y_nodes(
        &self,
        layout: iced::advanced::Layout<'_>,
        tree: &iced::advanced::widget::Tree,
        cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(self.child_layout(layout), &tree.children[0], cursor)
    }

    fn drag_destinations(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        destinations: &mut iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            self.child_layout(layout),
            renderer,
            destinations,
        );
    }
}
