//! A context menu for a surface whose content may have menus of its own, and
//! chooses what the menu is about as it opens: a conversation's transcript.
use super::context_menu::{MenuSurface, built_on_opening, note_closed};
use super::*;
use cosmic::iced::keyboard;
use std::{cell::Cell, rc::Rc};

/// Which of the things in a surface its menu is about. The one the click that
/// opens the menu was on says so, through [`names_menu`], and the menu is built
/// from that.
///
/// Rows that are built once and kept can't hold what their menu offers, which
/// changes with the application: they hold this, and the surface around them,
/// built on every view, answers for the row it names.
pub struct MenuSubject<T>(Rc<Cell<Option<T>>>);

impl<T: Copy + std::fmt::Debug> std::fmt::Debug for MenuSubject<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("MenuSubject").field(&self.0.get()).finish()
    }
}

impl<T> Clone for MenuSubject<T> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<T> Default for MenuSubject<T> {
    fn default() -> Self {
        Self(Rc::default())
    }
}

/// What it names now changes nothing that is drawn.
impl<T> PartialEq for MenuSubject<T> {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl<T> Eq for MenuSubject<T> {}

impl<T: Copy> MenuSubject<T> {
    fn choose(&self, thing: T) {
        self.0.set(Some(thing));
    }

    fn forget(&self) {
        self.0.set(None);
    }

    pub(crate) fn get(&self) -> Option<T> {
        self.0.get()
    }
}

/// `content` with a context menu wherever nothing in it opens one itself. The
/// content sees the right click first, so that it can select what the menu is
/// for; `builder` is asked after that, and a menu with nothing in it stays
/// closed. The Menu key and Shift+F10 open it where a control with the
/// keyboard answers [`MenuPlace`].
pub fn context_menu_beneath<'a, Message: Clone + 'static>(
    content: impl Into<Element<'a, Message>>,
    builder: impl Fn() -> Vec<widget::menu::Tree<Message>> + 'a,
) -> Element<'a, Message> {
    Element::new(Beneath {
        content: content.into(),
        menu: built_on_opening(builder),
        forget: None,
    })
}

/// [`context_menu_beneath`] for the thing in `content` that the click is on, as
/// its [`names_menu`] tells `subject`, and for nothing where none of them is.
pub fn context_menu_of<'a, T: Copy + 'static, Message: Clone + 'static>(
    content: impl Into<Element<'a, Message>>,
    subject: MenuSubject<T>,
    builder: impl Fn(T) -> Vec<widget::menu::Tree<Message>> + 'a,
) -> Element<'a, Message> {
    let named = subject.clone();
    Element::new(Beneath {
        content: content.into(),
        menu: built_on_opening(move || named.get().map_or_else(Vec::new, &builder)),
        forget: Some(Box::new(move || subject.forget())),
    })
}

/// `content`, whose menu is the one [`context_menu_of`] opens around it for
/// `thing`: wherever in it a right click lands that nothing there takes, and
/// while a control in it has the keyboard.
pub fn names_menu<'a, T: Copy + 'static, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    subject: MenuSubject<T>,
    thing: T,
) -> Element<'a, Message> {
    Element::new(Named {
        content: content.into(),
        choose: Box::new(move || subject.choose(thing)),
    })
}

/// Whether `event` is the one a right click opens a menu with. Its press closes
/// the menu that was open, which may have been in front until then, so only
/// this says what the click is on.
fn opens_menu(event: &Event) -> bool {
    matches!(
        event,
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right))
    )
}

struct Beneath<'a, Message> {
    content: Element<'a, Message>,
    menu: MenuSurface<'a, Message>,
    /// Lets go of what the last menu was about, before the content sees the
    /// click that may open another.
    forget: Option<Box<dyn Fn()>>,
}

/// Whether `event` asks for a menu at what has the keyboard.
fn asks_for_menu(event: &Event) -> bool {
    matches!(
        event,
        Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. })
            if is_menu_key(key, *modifiers)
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
        let opens = opens_menu(event);
        if let Some(forget) = &self.forget
            && opens
        {
            forget();
        }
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
        note_closed(&mut tree.children[1]);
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
        // The menu takes the keys that choose from it before the window notes
        // them, so what they choose is this control's.
        let mut control = focus_report::FindFocused::default();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut control);
        KEY_PRESSED_CONTROL.set(control.0.and_then(FocusedControl::into_id));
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

struct Named<'a, Message> {
    content: Element<'a, Message>,
    choose: Box<dyn Fn()>,
}

impl<Message> Widget<Message, Theme, Renderer> for Named<'_, Message> {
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

    fn id(&self) -> Option<Id> {
        self.content.as_widget().id()
    }

    fn set_id(&mut self, id: Id) {
        self.content.as_widget_mut().set_id(id);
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
        let mut content = |operation: &mut dyn Operation| {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                operation,
            );
        };
        content(operation);
        let mut menu = MenuPlace::default();
        operation.custom(None, layout.bounds(), &mut menu);
        if !menu.wanted {
            return;
        }
        let mut focus = ChildFocus::default();
        content(&mut focus);
        if focus.0 {
            menu.at = Some(layout.bounds().center() - layout.virtual_offset());
            operation.custom(None, layout.bounds(), &mut menu);
        }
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
        if opens_menu(event)
            && !shell.is_event_captured()
            && cursor.is_over(layout.bounds())
            && cursor.is_over(*viewport)
        {
            (self.choose)();
        }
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
        renderer: &Renderer,
        rectangles: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content
            .as_widget()
            .drag_destinations(&tree.children[0], layout, renderer, rectangles);
    }
}
