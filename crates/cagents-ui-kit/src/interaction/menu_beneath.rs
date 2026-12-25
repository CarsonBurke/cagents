//! A context menu for a surface whose content may have menus of its own, and
//! chooses what the menu is about as it opens: a conversation's transcript.
use super::context_menu::{MenuSurface, built_on_opening};
use super::*;
use cosmic::iced::keyboard;

/// `content` with a context menu wherever nothing in it opens one itself. The
/// content sees the right click first, so that it can select what the menu is
/// for; `builder` is asked after that, and a menu with nothing in it stays
/// closed. The Menu key and Shift+F10 open it where a control with the
/// keyboard answers [`MenuPlace`]. `subject` is as for [`context_menu`].
pub fn context_menu_beneath<'a, Message: Clone + 'static>(
    subject: impl std::hash::Hash,
    content: impl Into<Element<'a, Message>>,
    builder: impl Fn() -> Vec<widget::menu::Tree<Message>> + 'a,
) -> Element<'a, Message> {
    Element::new(Beneath {
        content: content.into(),
        menu: built_on_opening(subject, builder),
    })
}

struct Beneath<'a, Message> {
    content: Element<'a, Message>,
    menu: MenuSurface<'a, Message>,
}

/// Whether `event` asks for a menu at what has the keyboard.
fn asks_for_menu(event: &Event) -> bool {
    use keyboard::key::Named;
    matches!(
        event,
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::ContextMenu),
            modifiers,
            ..
        }) if modifiers.is_empty()
    ) || matches!(
        event,
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::F10),
            modifiers,
            ..
        }) if *modifiers == keyboard::Modifiers::SHIFT
    )
}

impl<Message: Clone + 'static> Beneath<'_, Message> {
    /// Hands `event` to the content, then to the menu while it is open or
    /// `event`, which the content left alone, opens it.
    fn content_first(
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
        let opens = matches!(
            event,
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right))
        );
        if !opens
            || shell.is_event_captured()
            || !cursor.is_over(layout.bounds())
            || !cursor.is_over(*viewport)
            || !self.menu.offers()
        {
            return;
        }
        self.menu.update(
            &mut tree.children[1],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }
}

impl<Message: Clone + 'static> Widget<Message, Theme, Renderer> for Beneath<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        let menu: &dyn Widget<Message, Theme, Renderer> = &self.menu;
        vec![Tree::new(&self.content), Tree::new(menu)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        if tree.children.len() != 2 {
            tree.children = self.children();
        }
        tree.children[0].diff(&mut self.content);
        let menu: &mut dyn Widget<Message, Theme, Renderer> = &mut self.menu;
        tree.children[1].diff(menu);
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
        self.menu
            .operate(&mut tree.children[1], layout, renderer, operation);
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
        // An open menu is in front: it has Escape and the press that closes it.
        if self
            .menu
            .menu_open(&mut tree.children[1], renderer, viewport)
        {
            self.menu.update(
                &mut tree.children[1],
                event,
                layout,
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
            if !shell.is_event_captured() {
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
            return;
        }
        self.content_first(
            tree, event, layout, cursor, renderer, clipboard, shell, viewport,
        );
        if shell.is_event_captured() || !asks_for_menu(event) {
            return;
        }
        let mut place = KeyboardMenu::default();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut place);
        let Some(at) = place.at else {
            return;
        };
        for click in [
            mouse::Event::ButtonPressed(mouse::Button::Right),
            mouse::Event::ButtonReleased(mouse::Button::Right),
        ] {
            self.content_first(
                tree,
                &Event::Mouse(click),
                layout,
                mouse::Cursor::Available(at),
                renderer,
                clipboard,
                shell,
                viewport,
            );
        }
        shell.capture_event();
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

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let (content, menu) = tree.children.split_at_mut(1);
        let overlays: Vec<_> = [
            self.content.as_widget_mut().overlay(
                &mut content[0],
                layout,
                renderer,
                viewport,
                translation,
            ),
            self.menu
                .overlay(&mut menu[0], layout, renderer, viewport, translation),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!overlays.is_empty()).then(|| overlay::Group::with_children(overlays).overlay())
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        let trees = [
            self.content
                .as_widget()
                .a11y_nodes(layout, &tree.children[0], cursor),
            self.menu.a11y_nodes(layout, &tree.children[1], cursor),
        ];
        iced_accessibility::A11yTree::join(trees.into_iter())
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        rectangles: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content
            .as_widget()
            .drag_destinations(&tree.children[0], layout, renderer, rectangles);
    }
}
