//! Popups raised in the window's own widget tree, such as a popover, a
//! composer's menu or a context menu, and the surface that takes their place.
//!
//! A front that takes the keyboard over the window, such as the command
//! palette in a [`focus_holding_layer`](super::focus_holding_layer), keeps
//! the popups raised beneath it but doesn't show them. Left open, one would
//! come back as the front closed, as a chat's account picker did after a
//! click away from the palette, and take a second click to close. So as the
//! front opens it asks each of them to close, as a press outside it would.
//! A COSMIC dropdown's open menu closes too: it offers its state while open
//! (see `vendor/libcosmic/PATCH.md`).

use super::*;

/// What a popup raised in the window's tree keeps beside its own state:
/// whether something that took its place asked it to close.
#[derive(Debug, Default)]
pub(crate) struct Raised {
    asked: bool,
    /// Where the open popover returns the keyboard on Escape, if it does.
    opener: Option<Id>,
}

impl Raised {
    /// Offers the open popup this belongs to to `operation`, which a
    /// [`CloseRaised`] asks to close; `opener` is where the popup returns
    /// the keyboard on Escape, if it does.
    pub(crate) fn offer(
        &mut self,
        bounds: Rectangle,
        opener: Option<&Id>,
        operation: &mut dyn Operation,
    ) {
        self.opener = opener.cloned();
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
            // Recorded as the front takes the keyboard, so the record lasts
            // exactly as long as it holds it.
            if let Some(opener) = raised.opener.take() {
                closed_by_front(opener);
            }
            self.asked += 1;
        } else if let Some(dropdown) = state.downcast_mut::<widget::dropdown::State>() {
            // A dropdown's menu has no message to close with; it closes
            // itself, as it does when its control loses the keyboard.
            widget::dropdown::operation::Dropdown::close(dropdown);
            self.asked += 1;
        } else if let Some(select) = state.downcast_mut::<crate::ui_controls::select::State>() {
            select.close();
            self.asked += 1;
        }
    }
}

/// Finds whether a popup is open in the tree it runs over.
#[derive(Debug, Default)]
pub(super) struct AnyRaised(pub(super) bool);

impl Operation for AnyRaised {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }

    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn std::any::Any) {
        self.0 |= state.is::<Raised>();
    }
}

thread_local! {
    /// The openers of the popovers a front that holds the keyboard over the
    /// window, such as the command palette, closed: see
    /// [`closed_beneath_front`].
    static CLOSED_BENEATH_FRONT: std::cell::RefCell<Vec<Id>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Records that a front holding the keyboard closed the popover `opener`
/// opened, so that closing hands the keyboard back to no one: it is the
/// front's.
fn closed_by_front(opener: Id) {
    CLOSED_BENEATH_FRONT.with_borrow_mut(|closed| {
        if !closed.contains(&opener) {
            closed.push(opener);
        }
    });
}

/// Whether the popover `opener` opened was closed by a front that still
/// holds the keyboard over the window, such as the command palette, so its
/// opener isn't to take the keyboard back. Every other popover's opener
/// may, a dialog's over the front included.
pub(crate) fn closed_beneath_front(opener: &Id) -> bool {
    CLOSED_BENEATH_FRONT.with_borrow(|closed| closed.contains(opener))
}

/// The front let go of the keyboard, or is gone: the popovers it closed are
/// ordinary again, to be opened and closed as ever.
pub(super) fn front_released() {
    CLOSED_BENEATH_FRONT.with_borrow_mut(Vec::clear);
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
