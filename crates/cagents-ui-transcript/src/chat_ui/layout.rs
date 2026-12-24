//! One reading column, determined by available space rather than its contents.
use crate::design::{self, space};
use cosmic::Element;
use cosmic::iced::{self, Length};

/// The conversation's readable width, including its symmetric inset.
pub const READING_COLUMN: f32 = design::READABLE_MEASURE + 2.0 * space::M;

use iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer,
    widget::{Operation, Tree},
};
use iced::{Event, Point, Rectangle, Size, Vector};

pub fn pane<'a, Message: 'a>(
    body: Element<'a, Message>,
    footer: Element<'a, Message>,
) -> Element<'a, Message> {
    Element::new(Pane {
        children: [body, footer],
        arrangement: Arrangement::Filled,
    })
}

/// As [`pane`], for a `body` only as tall as what it holds, with the last of
/// its children, the composer, in the middle of the pane. The footer follows
/// it directly.
pub fn centred_pane<'a, Message: 'a>(
    body: Element<'a, Message>,
    footer: Element<'a, Message>,
) -> Element<'a, Message> {
    Element::new(Pane {
        children: [body, footer],
        arrangement: Arrangement::Centred,
    })
}

/// As [`pane`], for a `body` only as tall as what it holds, in a pane only as
/// tall as both: a composer shown over something else rather than in a pane
/// of its own.
pub fn fitted_pane<'a, Message: 'a>(
    body: Element<'a, Message>,
    footer: Element<'a, Message>,
) -> Element<'a, Message> {
    Element::new(Pane {
        children: [body, footer],
        arrangement: Arrangement::Fitted,
    })
}

/// How a pane gives its height to the body and the footer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Arrangement {
    /// The body takes all the footer leaves.
    Filled,
    /// The body is as tall as what it holds, its last child in the middle.
    Centred,
    /// The pane is as tall as the two.
    Fitted,
}

struct Pane<'a, Message> {
    arrangement: Arrangement,
    children: [Element<'a, Message>; 2],
}

impl<Message> Pane<'_, Message> {
    fn height(&self) -> Length {
        match self.arrangement {
            Arrangement::Filled | Arrangement::Centred => Length::Fill,
            Arrangement::Fitted => Length::Shrink,
        }
    }
}

impl<Message> Widget<Message, cosmic::Theme, cosmic::Renderer> for Pane<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(&mut self.children);
    }
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, self.height())
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        // The footer is laid out at the reading column's exact width. A
        // permission request, resumed conversation or wider status label must
        // never move the column. The footer's flex row wraps within that room.
        //
        // The body spans the pane so the transcript's scroll viewport, and its
        // scrollbar, reach the pane edge. The body's own children keep
        // everything else, including the transcript's rows, centered in the
        // same reading column.
        let pane = limits.max().width.max(0.0);
        let width = pane.min(READING_COLUMN);
        let mut footer = self.children[1].as_widget_mut().layout(
            &mut tree.children[1],
            renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, limits.max().height)),
        );
        let body_height = (limits.max().height - footer.size().height - space::S).max(0.0);
        let body = self.children[0].as_widget_mut().layout(
            &mut tree.children[0],
            renderer,
            &layout::Limits::new(
                Size::new(
                    pane,
                    if self.arrangement == Arrangement::Filled {
                        body_height
                    } else {
                        0.0
                    },
                ),
                Size::new(pane, body_height),
            ),
        );
        // The composer's middle is the pane's, as far as what stands over
        // and under it leaves room.
        let top = if self.arrangement == Arrangement::Centred {
            let middle = body
                .children()
                .last()
                .map_or(body.size().height / 2.0, |last| last.bounds().center_y());
            (limits.max().height / 2.0 - middle)
                .min(body_height - body.size().height)
                .max(0.0)
                .round()
        } else {
            0.0
        };
        let body = body.move_to(Point::new(0.0, top));
        let foot = top + body.size().height + space::S;
        let size = limits.resolve(
            Length::Fill,
            self.height(),
            Size::new(pane, foot + footer.size().height),
        );
        footer.move_to_mut(Point::new((size.width - width) / 2.0, foot));
        layout::Node::with_children(size, vec![body, footer])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.traverse(&mut |operation| {
            for ((child, state), child_layout) in self
                .children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(layout.children())
            {
                child.as_widget_mut().operate(
                    state,
                    child_layout.with_virtual_offset(layout.virtual_offset()),
                    renderer,
                    operation,
                );
            }
        });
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
        for ((child, state), child_layout) in self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .zip(layout.children())
        {
            child.as_widget_mut().update(
                state,
                event,
                child_layout.with_virtual_offset(layout.virtual_offset()),
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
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
        for ((child, state), child_layout) in self
            .children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
        {
            child.as_widget().draw(
                state,
                renderer,
                theme,
                style,
                child_layout.with_virtual_offset(layout.virtual_offset()),
                cursor,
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
        renderer: &cosmic::Renderer,
    ) -> mouse::Interaction {
        self.children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .map(|((child, state), child_layout)| {
                child.as_widget().mouse_interaction(
                    state,
                    child_layout.with_virtual_offset(layout.virtual_offset()),
                    cursor,
                    viewport,
                    renderer,
                )
            })
            .max()
            .unwrap_or_default()
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &cosmic::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, cosmic::Theme, cosmic::Renderer>> {
        overlay::from_children(
            &mut self.children,
            tree,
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
        iced_accessibility::A11yTree::join(
            self.children
                .iter()
                .zip(&tree.children)
                .zip(layout.children())
                .map(|((child, state), child_layout)| {
                    child.as_widget().a11y_nodes(
                        child_layout.with_virtual_offset(layout.virtual_offset()),
                        state,
                        cursor,
                    )
                }),
        )
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        destinations: &mut iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        for ((child, state), child_layout) in self
            .children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
        {
            child.as_widget().drag_destinations(
                state,
                child_layout.with_virtual_offset(layout.virtual_offset()),
                renderer,
                destinations,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::widget;

    type Message = ();

    #[test]
    fn contents_do_not_change_the_reading_column_and_the_body_spans_the_pane() {
        let renderer = crate::tests::headless_renderer();
        for available in [280.0_f32, 600.0, 956.0, 1440.0] {
            let expected = available.min(READING_COLUMN);
            for footer_width in [0.0, 150.25, 900.0, 3000.0] {
                let footer = widget::flex_row(vec![
                    widget::Space::new().width(footer_width).height(20).into(),
                    widget::Space::new().width(150).height(20).into(),
                ])
                .spacing(10)
                .into();
                let mut element = pane::<Message>(
                    widget::Space::new()
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .into(),
                    footer,
                );
                let mut tree = Tree::new(&element);
                let node = element.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(available, 600.0)),
                );
                let body = &node.children()[0];
                let footer = &node.children()[1];
                assert_eq!(body.size().width, available);
                assert_eq!(body.bounds().x, 0.0);
                assert_eq!(footer.bounds().x, (available - expected) / 2.0);
                assert!(footer.size().width <= expected);
                assert_eq!(footer.bounds().y + footer.size().height, 600.0);
            }
        }
    }

    #[test]
    fn a_centred_composer_holds_the_middle_until_it_runs_out_of_room() {
        let renderer = crate::tests::headless_renderer();
        let block = |height: f32| -> Element<'static, Message> {
            widget::Space::new()
                .width(Length::Fill)
                .height(height)
                .into()
        };
        for (composer, over, expected) in [
            // The middle of the composer is the middle of the pane.
            (100.0, 30.0, 250.0),
            // Too tall for that, it keeps its footer in the pane.
            (555.0, 10.0, 600.0 - 20.0 - space::S - 555.0),
        ] {
            let mut element = centred_pane::<Message>(
                widget::column::with_children(vec![block(over), block(composer)])
                    .width(Length::Fill)
                    .into(),
                block(20.0),
            );
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(900.0, 600.0)),
            );
            let body = &node.children()[0];
            let footer = &node.children()[1];
            let top = body.bounds().y + body.children()[1].bounds().y;
            assert_eq!(top, expected);
            assert_eq!(footer.bounds().y, top + composer + space::S);
            assert!(footer.bounds().y + footer.size().height <= 600.0);
        }
    }

    #[test]
    fn a_fitted_composer_takes_only_its_own_height() {
        let renderer = crate::tests::headless_renderer();
        let block = |height: f32| -> Element<'static, Message> {
            widget::Space::new()
                .width(Length::Fill)
                .height(height)
                .into()
        };
        let mut element = fitted_pane::<Message>(
            widget::column::with_children(vec![block(30.0), block(100.0)])
                .width(Length::Fill)
                .into(),
            block(20.0),
        );
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(900.0, 600.0)),
        );
        assert_eq!(node.size(), Size::new(900.0, 130.0 + space::S + 20.0));
        assert_eq!(node.children()[0].bounds().y, 0.0);
    }
}
