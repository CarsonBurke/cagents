//! Tells an owner which control of a region has keyboard focus.
//!
//! A field's own `on_focus` and `on_unfocus` hear only of presses and Tab in
//! it: an operation that moves the keyboard, as opening a palette does, tells
//! neither field anything. An owner that routes typing by them ends up with
//! two controls hearing one key, or none.

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector, keyboard, mouse, touch, window};
use cosmic::{Element, Renderer, Theme};

/// The control with keyboard focus in a [`focus_reported`] region.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FocusedControl(Option<Id>);

impl FocusedControl {
    pub fn is(&self, id: &Id) -> bool {
        self.0.as_ref() == Some(id)
    }

    /// The control's id, of one that has any.
    pub(super) fn into_id(self) -> Option<Id> {
        self.0
    }
}

/// `content`, whose owner `report` tells which control inside has keyboard
/// focus, or that none has. It is asked after every event that can move
/// focus and before every frame, which follows an operation that did, so it
/// answers with a message only where the owner believes otherwise.
pub fn focus_reported<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    report: impl Fn(Option<FocusedControl>) -> Option<Message> + 'a,
) -> Element<'a, Message> {
    Element::new(FocusReported {
        content: content.into(),
        report: Box::new(report),
    })
}

struct FocusReported<'a, Message> {
    content: Element<'a, Message>,
    report: Box<dyn Fn(Option<FocusedControl>) -> Option<Message> + 'a>,
}

struct ReportTag;

#[derive(Default)]
pub(super) struct FindFocused(pub(super) Option<FocusedControl>);

impl Operation for FindFocused {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if state.is_focused() {
            self.0 = Some(FocusedControl(id.cloned()));
        }
    }
}

/// Whether focus may have moved by the time `event` has been handled.
fn may_move_focus(event: &Event) -> bool {
    matches!(
        event,
        Event::Keyboard(keyboard::Event::KeyPressed { .. })
            | Event::Mouse(mouse::Event::ButtonPressed(_))
            | Event::Touch(touch::Event::FingerPressed { .. })
            | Event::Window(window::Event::RedrawRequested(_))
    )
}

impl<Message> Widget<Message, Theme, Renderer> for FocusReported<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<ReportTag>()
    }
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
        if !may_move_focus(event) {
            return;
        }
        let mut found = FindFocused::default();
        self.operate(tree, layout, renderer, &mut found);
        if let Some(message) = (self.report)(found.0) {
            shell.publish(message);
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
        self.content.as_widget().mouse_interaction(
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
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            layout,
            renderer,
            destinations,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::{clipboard, widget::operation::focusable};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};

    #[test]
    fn an_owner_hears_of_focus_it_has_wrong_and_nothing_else() {
        let id = Id::new("inside");
        let inside = FocusedControl(Some(id.clone()));
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        // What the owner is told when it believes `believed` and `focused`
        // holds the keyboard as a frame is drawn.
        let mut told = |believed: Option<FocusedControl>, focused: Option<&str>| {
            let button = |id: Id| {
                cosmic::widget::button::text("")
                    .id(id)
                    .on_press(None::<FocusedControl>)
            };
            let view = cosmic::widget::row::with_children(vec![
                focus_reported(button(id.clone()), move |found| {
                    (found != believed).then_some(found)
                }),
                button(Id::new("outside")).into(),
            ]);
            let mut ui =
                UserInterface::build(view, Size::new(200.0, 40.0), Cache::new(), &mut renderer);
            if let Some(focused) = focused {
                ui.operate(
                    &renderer,
                    &mut focusable::focus::<()>(Id::new(focused.to_owned())),
                );
            }
            let mut published = Vec::new();
            let _ = ui.update(
                &[Event::Window(window::Event::RedrawRequested(
                    std::time::Instant::now(),
                ))],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut published,
            );
            published
        };
        assert_eq!(told(None, None), []);
        assert_eq!(told(None, Some("outside")), []);
        assert_eq!(told(None, Some("inside")), [Some(inside.clone())]);
        assert_eq!(told(Some(inside.clone()), Some("inside")), []);
        assert_eq!(told(Some(inside.clone()), Some("outside")), [None]);
        assert_eq!(told(Some(inside), None), [None]);
    }
}
