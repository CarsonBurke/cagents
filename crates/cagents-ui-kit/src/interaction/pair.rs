//! Two children in reading order with space reserved for the second.

use crate::workspace_widget::ReservedKeys;
use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Operation, Tree, tree},
};
use cosmic::iced::{Event, Length, Point, Rectangle, Size, Vector, mouse};
use cosmic::{Element, Renderer, Theme};

/// `body` above `footer`, both as wide as the space. The footer is laid out
/// first, with the whole height; the body gets what is left. The pair is as
/// tall as its parts, so a short body leaves no gap above the footer.
/// A shrinking column measures its children in order, so a tall body
/// could otherwise push dialog actions out of reach.
pub fn footed<'a, Message: 'a>(
    body: impl Into<Element<'a, Message>>,
    footer: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    footed_reserving(body, footer, 0.0)
}

/// Like [`footed`], but leaves the body at least `room` of the height,
/// up to half the available space. For two scrollable regions where even
/// a tall footer must leave enough of the body to read.
pub fn footed_reserving<'a, Message: 'a>(
    body: impl Into<Element<'a, Message>>,
    footer: impl Into<Element<'a, Message>>,
    room: f32,
) -> Element<'a, Message> {
    Element::new(Pair {
        arrangement: Arrangement::Footer(room),
        children: [body.into(), footer.into()],
    })
}

/// Dock an inspector to the right of a pane. A pane can read raw keys
/// whenever its card is active, even while a field beside it has focus.
pub fn with_inspector<'a, Message: 'a>(
    content: Element<'a, Message>,
    inspector: Element<'a, Message>,
) -> Element<'a, Message> {
    Element::new(Pair {
        arrangement: Arrangement::Inspector,
        children: [content, inspector],
    })
}

enum Arrangement {
    Footer(f32),
    Inspector,
}

struct Pair<'a, Message> {
    arrangement: Arrangement,
    /// The body, then the footer or inspector: the order people read, tab and hear them.
    children: [Element<'a, Message>; 2],
}

impl<Message> Widget<Message, Theme, Renderer> for Pair<'_, Message> {
    fn tag(&self) -> tree::Tag {
        match self.arrangement {
            Arrangement::Footer(_) => tree::Tag::stateless(),
            Arrangement::Inspector => tree::Tag::of::<ReservedKeys>(),
        }
    }

    fn state(&self) -> tree::State {
        match self.arrangement {
            Arrangement::Footer(_) => tree::State::None,
            Arrangement::Inspector => tree::State::new(ReservedKeys::default()),
        }
    }

    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(&mut self.children);
    }

    fn size(&self) -> Size<Length> {
        match self.arrangement {
            Arrangement::Footer(_) => Size::new(Length::Fill, Length::Shrink),
            Arrangement::Inspector => Size::new(Length::Fill, Length::Fill),
        }
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let Arrangement::Footer(room) = self.arrangement else {
            return layout::flex::resolve(
                layout::flex::Axis::Horizontal,
                renderer,
                limits,
                Length::Fill,
                Length::Fill,
                cosmic::iced::Padding::ZERO,
                0.0,
                cosmic::iced::Alignment::Start,
                &mut self.children,
                &mut tree.children,
            );
        };
        let limits = limits.width(Length::Fill).height(Length::Shrink);
        let max = limits.max();
        let [body, footer] = &mut self.children;
        let [body_tree, footer_tree] = &mut tree.children[..] else {
            unreachable!("a pair has two children");
        };
        let reserve = room.max(0.0).min(max.height / 2.0);
        let (body, mut footer) = if reserve > 0.0 {
            let probe_limits = layout::Limits::with_compression(
                Size::ZERO,
                Size::new(max.width, reserve),
                limits.compression(),
            );
            let probe = body
                .as_widget_mut()
                .layout(body_tree, renderer, &probe_limits);
            let reserved = probe.size().height.min(reserve);
            let footer_limits = layout::Limits::with_compression(
                Size::ZERO,
                Size::new(max.width, (max.height - reserved).max(0.0)),
                limits.compression(),
            );
            let footer = footer
                .as_widget_mut()
                .layout(footer_tree, renderer, &footer_limits);
            let body_max = (max.height - footer.size().height).max(0.0);
            let body = if body_max > reserved + 0.5 {
                let body_limits = layout::Limits::with_compression(
                    Size::ZERO,
                    Size::new(max.width, body_max),
                    limits.compression(),
                );
                body.as_widget_mut()
                    .layout(body_tree, renderer, &body_limits)
            } else {
                probe
            };
            (body, footer)
        } else {
            let footer_limits = layout::Limits::with_compression(
                Size::ZERO,
                Size::new(max.width, max.height),
                limits.compression(),
            );
            let footer = footer
                .as_widget_mut()
                .layout(footer_tree, renderer, &footer_limits);
            let body_limits = layout::Limits::with_compression(
                Size::ZERO,
                Size::new(max.width, (max.height - footer.size().height).max(0.0)),
                limits.compression(),
            );
            let body = body
                .as_widget_mut()
                .layout(body_tree, renderer, &body_limits);
            (body, footer)
        };
        footer.move_to_mut(Point::new(0.0, body.size().height));
        let size = limits.resolve(
            Length::Fill,
            Length::Shrink,
            Size::new(
                body.size().width.max(footer.size().width),
                body.size().height + footer.size().height,
            ),
        );
        layout::Node::with_children(size, vec![body, footer])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            for ((child, tree), child_layout) in self
                .children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(layout.children())
            {
                child.as_widget_mut().operate(
                    tree,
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
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let mut inspector_only = false;
        if let Arrangement::Inspector = self.arrangement {
            let mut layouts = layout.children();
            let content = layouts.next().expect("content layout");
            let inspector = layouts
                .next()
                .expect("inspector layout")
                .with_virtual_offset(layout.virtual_offset());
            let mut operate = |operation: &mut dyn Operation| {
                self.children[1].as_widget_mut().operate(
                    &mut tree.children[1],
                    inspector,
                    renderer,
                    operation,
                );
            };
            match event {
                // Check before dispatch. Even a key the field ignores or
                // one that blurs it must stay out of the shell.
                Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed { .. })
                | Event::InputMethod(_) => {
                    let mut focus = super::ChildFocus::default();
                    operate(&mut focus);
                    inspector_only = focus.0;
                }
                // A terminal captures its press before the inspector sees
                // the outside click that would normally blur its field.
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                | Event::Touch(cosmic::iced::touch::Event::FingerPressed { .. })
                    if !shell.is_event_captured() && cursor.is_over(content.bounds()) =>
                {
                    operate(
                        &mut cosmic::iced::advanced::widget::operation::focusable::unfocus::<()>(),
                    );
                }
                _ => {}
            }
            inspector_only = tree
                .state
                .downcast_mut::<ReservedKeys>()
                .routes(event, inspector_only);
        }
        for ((child, tree), child_layout) in self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .zip(layout.children())
            .skip(usize::from(inspector_only))
        {
            child.as_widget_mut().update(
                tree,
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

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .map(|((child, tree), child_layout)| {
                child.as_widget().mouse_interaction(
                    tree,
                    child_layout.with_virtual_offset(layout.virtual_offset()),
                    cursor,
                    viewport,
                    renderer,
                )
            })
            .max()
            .unwrap_or_default()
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
        if layout.bounds().intersection(viewport).is_none() {
            return;
        }
        for ((child, tree), child_layout) in self
            .children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
        {
            child.as_widget().draw(
                tree,
                renderer,
                theme,
                style,
                child_layout.with_virtual_offset(layout.virtual_offset()),
                cursor,
                viewport,
            );
        }
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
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
                .map(|((child, tree), child_layout)| {
                    child.as_widget().a11y_nodes(
                        child_layout.with_virtual_offset(layout.virtual_offset()),
                        tree,
                        cursor,
                    )
                }),
        )
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        for ((child, tree), child_layout) in self
            .children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
        {
            child.as_widget().drag_destinations(
                tree,
                child_layout.with_virtual_offset(layout.virtual_offset()),
                renderer,
                destinations,
            );
        }
    }
}
