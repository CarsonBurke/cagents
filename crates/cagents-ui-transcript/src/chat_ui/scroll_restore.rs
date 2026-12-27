//! Restore a file-list viewport when its narrow review branch mounts again.
//! Widget operations run against the mounted UI, which may still show details
//! when Back is handled. First layout is the point where both the new list and
//! its content bounds exist; restoration here does not depend on task timing.
use cosmic::Element;
use cosmic::iced::{
    self, Event, Length, Rectangle, Size, Vector,
    advanced::{
        Clipboard, Layout, Shell, Widget,
        clipboard::DndDestinationRectangles,
        layout, mouse, overlay, renderer,
        widget::{Id, Operation, Tree, operation, tree},
    },
};
use std::cell::Cell;

pub fn on_mount<'a, Message: 'a>(
    content: Element<'a, Message>,
    id: Id,
    offset: &'a Cell<f32>,
) -> Element<'a, Message> {
    Element::new(Restore {
        content,
        id,
        offset,
    })
}

struct Restore<'a, Message> {
    content: Element<'a, Message>,
    id: Id,
    offset: &'a Cell<f32>,
}

struct RestoreState {
    pending: bool,
    last_offset: Option<f32>,
}

struct ScrollOffset<'a> {
    id: &'a Id,
    y: Option<f32>,
}

impl Operation for ScrollOffset<'_> {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        if self.y.is_none() {
            visit(self);
        }
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        _content: Rectangle,
        translation: Vector,
        _state: &mut dyn operation::Scrollable,
    ) {
        if id == Some(self.id) {
            self.y.get_or_insert(translation.y);
        }
    }
}

impl<Message> Widget<Message, cosmic::Theme, cosmic::Renderer> for Restore<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<RestoreState>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(RestoreState {
            pending: true,
            last_offset: None,
        })
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.children[0].diff(self.content.as_widget_mut());
    }
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        let state = tree.state.downcast_mut::<RestoreState>();
        if state.pending {
            let mut operation = iced::advanced::widget::operation::scrollable::scroll_to::<()>(
                self.id.clone(),
                iced::widget::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(self.offset.get()),
                },
            );
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                Layout::new(&node),
                renderer,
                &mut operation,
            );
            let mut found = ScrollOffset {
                id: &self.id,
                y: None,
            };
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                Layout::new(&node),
                renderer,
                &mut found,
            );
            state.last_offset = found.y;
            state.pending = false;
        }
        node
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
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
        renderer: &cosmic::Renderer,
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
        let state = tree.state.downcast_mut::<RestoreState>();
        if state.pending {
            return;
        }
        let mut found = ScrollOffset {
            id: &self.id,
            y: None,
        };
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut found);
        let Some(offset) = found.y else {
            return;
        };
        let last = state.last_offset.replace(offset);
        if last.is_none_or(|last| last != offset) {
            self.offset.set(offset);
        }
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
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
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &cosmic::Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>> {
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
        renderer: &cosmic::Renderer,
        rectangles: &mut DndDestinationRectangles,
    ) {
        self.content
            .as_widget()
            .drag_destinations(&tree.children[0], layout, renderer, rectangles);
    }
}
