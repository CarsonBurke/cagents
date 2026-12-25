//! Keep the footprint of content that may be swapped for something larger,
//! without drawing or announcing the alternatives.

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Operation, Tree},
};
use cosmic::iced::{
    Event, Length, Point, Rectangle, Size, Vector,
    alignment::{Horizontal, Vertical},
    mouse,
};
use cosmic::{Element, Renderer, Theme};

/// `current`, in a box as large as the largest of it and `alternatives`,
/// placed horizontally by `align` and centered vertically. Neighbors keep
/// their place when `current` later becomes one of the alternatives.
///
/// For passive content such as labels: `current` is drawn and announced,
/// but receives no input events, cursor or overlays.
pub fn reserved<'a, Message: 'a>(
    current: impl Into<Element<'a, Message>>,
    alternatives: impl IntoIterator<Item = Element<'a, Message>>,
    align: Horizontal,
) -> Element<'a, Message> {
    Element::new(Reserved {
        labels: std::iter::once(current.into())
            .chain(alternatives)
            .collect(),
        align,
        align_y: Vertical::Center,
        width_only: false,
        live: false,
    })
}

/// `current`, live and interactive, at the left of a box as large as the
/// largest of it and `states`, placed vertically by `align_y`. Content that
/// changes between these states, such as a notice whose wording follows a
/// connection, keeps one footprint, so what sits around it doesn't move when
/// it changes.
///
/// `states` take part in layout only, and are never drawn, announced or
/// operated.
pub fn reserving<'a, Message: 'a>(
    current: impl Into<Element<'a, Message>>,
    states: impl IntoIterator<Item = Element<'a, Message>>,
    align_y: Vertical,
) -> Element<'a, Message> {
    Element::new(Reserved {
        labels: std::iter::once(current.into()).chain(states).collect(),
        align: Horizontal::Left,
        align_y,
        width_only: false,
        live: true,
    })
}

/// As [`reserving`], but keeps only the width of `states` and is as tall as
/// `current`. For words with something right beneath them: where a narrow
/// place wraps another state's words onto more lines, those lines' room would
/// read as a gap.
pub fn reserving_width<'a, Message: 'a>(
    current: impl Into<Element<'a, Message>>,
    states: impl IntoIterator<Item = Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Reserved {
        labels: std::iter::once(current.into()).chain(states).collect(),
        align: Horizontal::Left,
        align_y: Vertical::Top,
        width_only: true,
        live: true,
    })
}

struct Reserved<'a, Message> {
    // Only the first label is visible and accessible. The others participate
    // in layout with their own cached text state, never as transparent text.
    labels: Vec<Element<'a, Message>>,
    align: Horizontal,
    align_y: Vertical,
    /// The other labels keep their width, not their height.
    width_only: bool,
    /// The first label takes input, the cursor and overlays: content that is
    /// used, not only read.
    live: bool,
}

impl<'a, Message> Reserved<'a, Message> {
    /// The visible label's layout.
    fn current<'b>(layout: Layout<'b>) -> Layout<'b> {
        layout
            .children()
            .next()
            .expect("the visible label is laid out")
            .with_virtual_offset(layout.virtual_offset())
    }
}

impl<Message> Widget<Message, Theme, Renderer> for Reserved<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        self.labels.iter().map(Tree::new).collect()
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(&mut self.labels);
    }

    fn size(&self) -> Size<Length> {
        let shrink = Size::new(Length::Shrink, Length::Shrink);
        if !self.live {
            return shrink;
        }
        // Content that fills its row, as a notice's wrapping text does,
        // fills it here too, so its container shares room as it would.
        self.labels.iter().fold(shrink, |size, label| {
            let label = label.as_widget().size();
            Size::new(
                size.width.enclose(label.width),
                size.height.enclose(label.height),
            )
        })
    }

    fn id(&self) -> Option<cosmic::widget::Id> {
        self.live.then(|| self.labels[0].as_widget().id()).flatten()
    }

    fn set_id(&mut self, id: cosmic::widget::Id) {
        if self.live {
            self.labels[0].as_widget_mut().set_id(id);
        }
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let nodes: Vec<_> = self
            .labels
            .iter_mut()
            .zip(&mut tree.children)
            .map(|(label, state)| {
                label
                    .as_widget_mut()
                    .layout(state, renderer, &limits.loose())
            })
            .collect();
        let mut largest = nodes.iter().fold(Size::ZERO, |largest, node| {
            Size::new(
                largest.width.max(node.size().width),
                largest.height.max(node.size().height),
            )
        });
        if self.width_only {
            largest.height = nodes[0].size().height;
        }
        let mut current = nodes
            .into_iter()
            .next()
            .expect("the current label is present");
        let length = self.size();
        let size = limits.resolve(length.width, length.height, largest);
        let room = size.width - current.size().width;
        let x = match self.align {
            Horizontal::Left => 0.0,
            Horizontal::Center => room / 2.0,
            Horizontal::Right => room,
        };
        let room_y = size.height - current.size().height;
        let y = match self.align_y {
            Vertical::Top => 0.0,
            Vertical::Center => room_y / 2.0,
            Vertical::Bottom => room_y,
        };
        current.move_to_mut(Point::new(x, y));
        layout::Node::with_children(size, vec![current])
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
        self.labels[0].as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            Self::current(layout),
            cursor,
            viewport,
        );
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.labels[0].as_widget_mut().operate(
            &mut tree.children[0],
            Self::current(layout),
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
        if self.live {
            self.labels[0].as_widget_mut().update(
                &mut tree.children[0],
                event,
                Self::current(layout),
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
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
        if !self.live {
            return mouse::Interaction::default();
        }
        self.labels[0].as_widget().mouse_interaction(
            &tree.children[0],
            Self::current(layout),
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        if !self.live {
            return None;
        }
        self.labels[0].as_widget_mut().overlay(
            &mut tree.children[0],
            Self::current(layout),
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
        dnd_rectangles: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        if self.live {
            self.labels[0].as_widget().drag_destinations(
                &tree.children[0],
                Self::current(layout),
                renderer,
                dnd_rectangles,
            );
        }
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.labels[0]
            .as_widget()
            .a11y_nodes(Self::current(layout), &tree.children[0], cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::widget::operation;
    use cosmic::widget::{Space, button};

    /// The bounds of each focusable widget, in focus order.
    struct Focusables(Vec<Rectangle>);

    impl Operation for Focusables {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }

        fn focusable(
            &mut self,
            _id: Option<&cosmic::widget::Id>,
            bounds: Rectangle,
            _state: &mut dyn operation::Focusable,
        ) {
            self.0.push(bounds);
        }
    }

    #[test]
    fn reserving_keeps_the_largest_state_and_operates_only_the_current_one() {
        let small = || button::custom(Space::new().width(40).height(10)).on_press(());
        let mut content = reserving::<()>(
            small(),
            [small().into(), Space::new().width(100).height(50).into()],
            Vertical::Top,
        );
        let renderer = super::super::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(&content);
        let node = content.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(300.0, 300.0)),
        );
        assert_eq!(node.size(), Size::new(100.0, 50.0));
        let mut found = Focusables(Vec::new());
        content
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut found);
        let [current] = found.0[..] else {
            panic!("only the current button: {:?}", found.0);
        };
        // At the top left, at its own size.
        let mut alone: Element<'_, ()> = small().into();
        let mut alone_tree = Tree::new(&alone);
        let natural = alone
            .as_widget_mut()
            .layout(
                &mut alone_tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(300.0, 300.0)),
            )
            .size();
        assert_eq!(current, Rectangle::new(Point::ORIGIN, natural));

        // A press on the current button reaches it. Each event gets its own
        // shell, as in the runtime, so the press's capture doesn't carry over.
        let mut messages = Vec::new();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(300.0, 300.0));
        let cursor = mouse::Cursor::Available(Point::new(20.0, 5.0));
        for event in [
            mouse::Event::ButtonPressed(mouse::Button::Left),
            mouse::Event::ButtonReleased(mouse::Button::Left),
        ] {
            let mut shell = Shell::new(&mut messages);
            content.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(event),
                Layout::new(&node),
                cursor,
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut shell,
                &viewport,
            );
        }
        assert_eq!(messages, [()]);
    }
}
