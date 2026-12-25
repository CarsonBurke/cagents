//! What has the keyboard while a pane's image viewer is open, when none of
//! the viewer's own commands does: the image.

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector, mouse, touch};
use cosmic::{Element, Renderer, Theme};
use iced_accessibility::{
    A11yNode, A11yTree,
    accesskit::{Action, Node, Rect, Role},
};

/// `viewer`, the whole of a pane's image viewer, holding the keyboard as
/// `id` for the image it shows, which a screen reader hears as `name`.
///
/// It comes before what is in it, so Tab goes from the image to the viewer's
/// commands and Shift+Tab comes back from them. It answers no key itself:
/// the pane does, and what is typed goes to its composer.
///
/// The image keeps the keyboard through a press in the viewer, such as a drag
/// of it, and loses it to one outside. A press never gives it the keyboard.
///
/// It draws nothing either. The viewer shows that the image has the keyboard,
/// around the image rather than around all of itself.
pub(super) fn image_holder<'a, Message: 'a>(
    id: Id,
    name: String,
    viewer: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(ImageHolder {
        id,
        name,
        viewer: viewer.into(),
    })
}

struct ImageHolder<'a, Message> {
    id: Id,
    name: String,
    viewer: Element<'a, Message>,
}

#[derive(Default)]
struct State {
    focused: bool,
}

impl operation::Focusable for State {
    fn is_focused(&self) -> bool {
        self.focused
    }

    fn focus(&mut self) {
        self.focused = true;
    }

    fn unfocus(&mut self) {
        self.focused = false;
    }
}

impl<Message> Widget<Message, Theme, Renderer> for ImageHolder<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    // The image's node keeps the identity its focus is read by as each view
    // is diffed into the last.
    fn id(&self) -> Option<Id> {
        Some(self.id.clone())
    }

    fn set_id(&mut self, id: Id) {
        self.id = id;
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.viewer)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.viewer));
    }

    fn size(&self) -> Size<Length> {
        self.viewer.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.viewer.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.viewer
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
        operation.focusable(
            Some(&self.id),
            layout.bounds(),
            tree.state.downcast_mut::<State>(),
        );
        self.viewer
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
        // A press elsewhere takes the keyboard there, as from any control.
        if matches!(
            event,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                | Event::Touch(touch::Event::FingerPressed { .. })
        ) && !cursor.is_over(layout.bounds())
        {
            tree.state.downcast_mut::<State>().focused = false;
        }
        self.viewer.as_widget_mut().update(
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
        self.viewer.as_widget().mouse_interaction(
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
        self.viewer.as_widget().draw(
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
        self.viewer.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }

    fn a11y_nodes(&self, layout: Layout<'_>, tree: &Tree, cursor: mouse::Cursor) -> A11yTree {
        let viewer = self
            .viewer
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor);
        let bounds = layout.bounds() - layout.virtual_offset();
        let mut node = Node::new(Role::Group);
        node.set_label(self.name.as_str());
        node.add_action(Action::Focus);
        node.set_bounds(Rect::new(
            f64::from(bounds.x),
            f64::from(bounds.y),
            f64::from(bounds.x + bounds.width),
            f64::from(bounds.y + bounds.height),
        ));
        A11yTree::node_with_child_tree(A11yNode::new(node, self.id.clone()), viewer)
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.viewer.as_widget().drag_destinations(
            &tree.children[0],
            layout,
            renderer,
            destinations,
        );
    }
}
