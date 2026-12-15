//! Popups raised in the window's own widget tree, such as a popover, a
//! composer's menu or a context menu, and the surface that takes their place.
//!
//! A front that takes the keyboard over the window, such as the command
//! palette in a [`focus_holding_layer`](super::focus_holding_layer), keeps
//! the popups raised beneath it but doesn't show them. Left open, one would
//! come back as the front closed, as a chat's account picker did after a
//! click away from the palette, and take a second click to close. So as the
//! front opens it asks each of them to close, as a press outside it would.

use super::*;

/// What a popup raised in the window's tree keeps beside its own state:
/// whether something that took its place asked it to close.
#[derive(Debug, Default)]
pub(crate) struct Raised {
    asked: bool,
}

impl Raised {
    /// Offers the open popup this belongs to to `operation`, which a
    /// [`CloseRaised`] asks to close.
    pub(crate) fn offer(&mut self, bounds: Rectangle, operation: &mut dyn Operation) {
        operation.custom(None, bounds, self);
    }

    /// Whether it was asked to close since this was last asked, forgetting
    /// that it was.
    pub(crate) fn take(&mut self) -> bool {
        std::mem::take(&mut self.asked)
    }
}

/// Asks each open popup in the tree it runs over to close, the next time
/// it sees an event, with the message a press outside it sends.
#[derive(Debug, Default)]
pub(super) struct CloseRaised {
    /// How many it asked.
    pub(super) asked: usize,
}

impl Operation for CloseRaised {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }

    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(raised) = state.downcast_mut::<Raised>() {
            raised.asked = true;
            self.asked += 1;
        }
    }
}

thread_local! {
    /// Whether a front holds the keyboard over the window, as the command
    /// palette does: see [`front_holds_keyboard`].
    static FRONT_HOLDS_KEYBOARD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a front, such as the command palette, holds the keyboard over the
/// window, so nothing beneath it is to take the keyboard back: a popup it
/// closed hands no focus back to its opener.
pub fn front_holds_keyboard() -> bool {
    FRONT_HOLDS_KEYBOARD.with(std::cell::Cell::get)
}

pub(super) fn set_front_holds_keyboard(holds: bool) {
    FRONT_HOLDS_KEYBOARD.with(|cell| cell.set(holds));
}

/// `content`, a backdrop over which every press, of any button, including
/// Back and Forward, or a touch, only sends `dismiss`: nothing beneath it
/// answers.
pub fn dismissing_backdrop<'a, Message: Clone + 'a>(
    content: impl Into<Element<'a, Message>>,
    dismiss: Message,
) -> Element<'a, Message> {
    super::opaque(Element::new(Backdrop {
        content: content.into(),
        dismiss,
    }))
}

struct Backdrop<'a, Message> {
    content: Element<'a, Message>,
    dismiss: Message,
}

impl<Message: Clone> Widget<Message, Theme, Renderer> for Backdrop<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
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
    fn update(
        &mut self,
        _tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        use cosmic::iced::touch;
        let over = match event {
            Event::Mouse(mouse::Event::ButtonPressed(_)) => cursor.is_over(layout.bounds()),
            Event::Touch(touch::Event::FingerPressed { position, .. }) => {
                layout.bounds().contains(*position)
            }
            _ => false,
        };
        if over {
            shell.publish(self.dismiss.clone());
            shell.capture_event();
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
}
