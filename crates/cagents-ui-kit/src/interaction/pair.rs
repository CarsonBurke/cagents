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
    Element::new(Pair {
        arrangement: Arrangement::Footer,
        on_focus_change: None,
        children: [body.into(), footer.into()],
    })
}

/// Dock an inspector to the right of a pane. A pane can read raw keys
/// whenever its card is active, even while a field beside it has focus.
///
/// `focus` is whether the application knows something in the inspector to have
/// the keyboard, and the message that tells it otherwise.
pub fn with_inspector<'a, Message: 'a>(
    content: Element<'a, Message>,
    inspector: Element<'a, Message>,
    focus: Option<(bool, Message)>,
) -> Element<'a, Message> {
    Element::new(Pair {
        arrangement: Arrangement::Inspector,
        on_focus_change: focus,
        children: [content, inspector],
    })
}

enum Arrangement {
    Footer,
    Inspector,
}

struct Pair<'a, Message> {
    arrangement: Arrangement,
    /// Whether the inspector is known to have the keyboard, and the message to
    /// publish once that is wrong.
    on_focus_change: Option<(bool, Message)>,
    /// The body, then the footer or inspector: the order people read, tab and hear them.
    children: [Element<'a, Message>; 2],
}

impl<Message> Widget<Message, Theme, Renderer> for Pair<'_, Message> {
    fn tag(&self) -> tree::Tag {
        match self.arrangement {
            Arrangement::Footer => tree::Tag::stateless(),
            Arrangement::Inspector => tree::Tag::of::<ReservedKeys>(),
        }
    }

    fn state(&self) -> tree::State {
        match self.arrangement {
            Arrangement::Footer => tree::State::None,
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
            Arrangement::Footer => Size::new(Length::Fill, Length::Shrink),
            Arrangement::Inspector => Size::new(Length::Fill, Length::Fill),
        }
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        if let Arrangement::Inspector = self.arrangement {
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
        }
        let limits = limits.width(Length::Fill).height(Length::Shrink);
        let max = limits.max();
        let [body, footer] = &mut self.children;
        let [body_tree, footer_tree] = &mut tree.children[..] else {
            unreachable!("a pair has two children");
        };
        let footer_limits = layout::Limits::with_compression(Size::ZERO, max, limits.compression());
        let mut footer = footer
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
                // Tab and focus operations move focus between events, and ask
                // for a frame when they do.
                Event::Window(cosmic::iced::window::Event::RedrawRequested(_)) => {
                    if let Some((known, message)) = self.on_focus_change.take() {
                        let mut focus = super::ChildFocus::default();
                        operate(&mut focus);
                        if focus.0 == known {
                            self.on_focus_change = Some((known, message));
                        } else {
                            shell.publish(message);
                        }
                    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::{clipboard, widget::Id, widget::operation::focusable};
    use cosmic::iced::{time::Instant, window};

    /// However focus reaches a docked inspector, the application hears of it
    /// by the next frame, and only when it does not know.
    #[test]
    fn an_inspector_reports_taking_and_losing_the_keyboard() {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::with_size(Size::new(300.0, 40.0));
        let filter = Id::new("test.filter");
        for (focused, known) in [(false, false), (true, false), (true, true), (false, true)] {
            let mut element = with_inspector(
                cosmic::iced::widget::Space::new().into(),
                cosmic::widget::text_input("Filter files", "")
                    .on_input(|_| ())
                    .id(filter.clone())
                    .into(),
                Some((known, ())),
            );
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            if focused {
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut focusable::focus::<()>(filter.clone()),
                );
            }
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &Event::Window(window::Event::RedrawRequested(Instant::now())),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            assert_eq!(
                messages.len(),
                usize::from(focused != known),
                "focused {focused}, known {known}"
            );
        }
    }
}
