//! Controls that answer one question, grouped under it for assistive
//! technology.

use std::borrow::Cow;

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget,
    clipboard::DndDestinationRectangles,
    layout, overlay, renderer,
    widget::{Operation, Tree, tree},
};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector, mouse};
use cosmic::{Element, Renderer, Theme};
use iced_accessibility::{
    A11yNode, A11yTree,
    accesskit::{Node, Rect, Role},
};

/// How many of a group's controls can be chosen at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answers {
    One,
    Several,
}

/// `content`, the controls that answer the question `name`, as a group a
/// screen reader names on the way into it. An answer such as "Yes" says
/// nothing by itself, and the question drawn above it is no stop for Tab.
///
/// It draws nothing and takes no focus.
pub fn named_group<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    name: impl Into<Cow<'a, str>>,
    answers: Answers,
) -> Element<'a, Message> {
    Element::new(NamedGroup {
        content: content.into(),
        name: name.into(),
        answers,
    })
}

struct NamedGroup<'a, Message> {
    content: Element<'a, Message>,
    name: Cow<'a, str>,
    answers: Answers,
}

impl<Message> Widget<Message, Theme, Renderer> for NamedGroup<'_, Message> {
    // The accessible node keeps one identity across frames.
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<iced_accessibility::Id>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(iced_accessibility::Id::unique())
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
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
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
            layout,
            renderer,
            destinations,
        );
    }

    fn a11y_nodes(&self, layout: Layout<'_>, tree: &Tree, cursor: mouse::Cursor) -> A11yTree {
        let content = self
            .content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor);
        let bounds = layout.bounds() - layout.virtual_offset();
        let mut node = Node::new(match self.answers {
            Answers::One => Role::RadioGroup,
            Answers::Several => Role::Group,
        });
        node.set_label(self.name.as_ref());
        node.set_bounds(Rect::new(
            f64::from(bounds.x),
            f64::from(bounds.y),
            f64::from(bounds.x + bounds.width),
            f64::from(bounds.y + bounds.height),
        ));
        A11yTree::node_with_child_tree(
            A11yNode::new(
                node,
                tree.state.downcast_ref::<iced_accessibility::Id>().clone(),
            ),
            content,
        )
    }
}
