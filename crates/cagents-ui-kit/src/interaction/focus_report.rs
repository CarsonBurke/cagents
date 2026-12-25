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

use crate::text_selection::{document::FocusedSelection, links::FocusedLink};

/// The control with keyboard focus in a [`focus_reported`] region.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FocusedControl {
    id: Option<Id>,
    control: bool,
    link: bool,
    stop: bool,
    selection: bool,
}

impl FocusedControl {
    pub fn is(&self, id: &Id) -> bool {
        self.id.as_ref() == Some(id)
    }

    /// Whether it is a link in text, which Enter opens.
    pub fn is_link(&self) -> bool {
        self.link
    }

    /// Whether it is text pressed to select it, which is no control that a key
    /// presses.
    pub fn is_text(&self) -> bool {
        !self.control
    }

    /// Whether Tab stops on it. It passes by what no key presses, such as a
    /// diff pressed to select in it and a button that is off.
    pub fn is_stop(&self) -> bool {
        self.stop
    }

    /// Whether it is text with some of it selected, which the first Escape
    /// clears and does nothing else.
    pub fn has_selection(&self) -> bool {
        self.selection
    }

    /// The control's id, of one that has any.
    pub(super) fn into_id(self) -> Option<Id> {
        self.id
    }
}

/// `content`, whose owner `report` tells which control inside has keyboard
/// focus, or that none has. It is asked after every event that can move
/// focus and in the frame after an operation that did, and in every frame
/// while a control has it, so it answers with a message only where the owner
/// believes otherwise.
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

#[derive(Default)]
struct State {
    /// Nothing inside had the keyboard when last looked, the owner knows, and
    /// nothing since can have brought it there. Looking walks every widget
    /// inside, which for a long diff is thousands, so frames that only
    /// animate leave it.
    settled: bool,
}

/// Finds the focused control: the first that Tab stops on, or else the last
/// thing that has focus. Text around a control, or a page, can have it too.
#[derive(Default)]
pub(super) struct FindFocused(pub(super) Option<FocusedControl>);

impl Operation for FindFocused {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let found = self
            .0
            .as_ref()
            .is_some_and(|found| found.id.is_some() && found.stop);
        if !found {
            operate(self);
        }
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if state.is_focused() {
            self.0 = Some(FocusedControl {
                id: id.cloned(),
                control: id.is_some() && state.is_control(),
                link: false,
                stop: state.is_focus_stop(),
                selection: false,
            });
        }
    }
    fn custom(&mut self, id: Option<&Id>, _bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(found) = self.0.as_mut().filter(|found| found.id.as_ref() == id) {
            found.link |= state.is::<FocusedLink>();
            found.selection |= state.is::<FocusedSelection>();
        }
    }
}

/// Passes an operation on, noting whether it gave a control focus or took it
/// away. Most only look, and some do in every frame.
struct WatchFocus<'a> {
    operation: &'a mut dyn Operation,
    moved: &'a mut bool,
}

impl Operation for WatchFocus<'_> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let moved = &mut *self.moved;
        self.operation.traverse(&mut |operation| {
            operate(&mut WatchFocus {
                operation,
                moved: &mut *moved,
            });
        });
    }
    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        self.operation.container(id, bounds);
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        self.operation
            .scrollable(id, bounds, content_bounds, translation, state);
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        let before = state.is_focused();
        self.operation.focusable(id, bounds, state);
        *self.moved |= state.is_focused() != before;
    }
    fn text_input(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::TextInput,
    ) {
        self.operation.text_input(id, bounds, state);
    }
    fn text(&mut self, id: Option<&Id>, bounds: Rectangle, text: &str) {
        self.operation.text(id, bounds, text);
    }
    fn custom(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        self.operation.custom(id, bounds, state);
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
        tree::Tag::of::<State>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.state.downcast_mut::<State>().settled = false;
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
        let mut moved = false;
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            layout,
            renderer,
            &mut WatchFocus {
                operation,
                moved: &mut moved,
            },
        );
        if moved {
            tree.state.downcast_mut::<State>().settled = false;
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
        let state = tree.state.downcast_mut::<State>();
        if !may_move_focus(event) {
            // Any other event but the pointer passing over may move it too,
            // as an assistive technology's does, which the next frame finds.
            state.settled &= matches!(
                event,
                Event::Mouse(mouse::Event::CursorMoved { .. } | mouse::Event::WheelScrolled { .. })
            );
            return;
        }
        if state.settled && matches!(event, Event::Window(_)) {
            return;
        }
        let mut found = FindFocused::default();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut found);
        let nothing = found.0.is_none();
        let told = (self.report)(found.0);
        tree.state.downcast_mut::<State>().settled = nothing && told.is_none();
        if let Some(message) = told {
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
        let inside = FocusedControl {
            id: Some(id.clone()),
            control: true,
            link: false,
            stop: true,
            selection: false,
        };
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

    #[test]
    fn a_link_is_told_from_other_controls_and_from_selected_text() {
        use crate::text_selection::links::{self, StopFocus};
        let (id, bounds) = (Id::unique(), Rectangle::with_size(Size::ZERO));
        let mut focused = Some(0);
        let mut find = |id: Option<&Id>, link: bool| {
            let mut found = FindFocused::default();
            let mut stop = StopFocus {
                focused: &mut focused,
                index: 0,
            };
            match id {
                Some(id) if link => links::operate(&mut found, id, bounds, stop),
                id => found.focusable(id, bounds, &mut stop),
            }
            found.0.expect("it has the keyboard")
        };
        let link = find(Some(&id), true);
        assert!(link.is(&id) && link.is_link() && !link.is_text());
        let control = find(Some(&id), false);
        assert!(control.is(&id) && !control.is_link() && !control.is_text());
        let text = find(None, false);
        assert!(text.is_text() && !text.is_link());

        /// Selectable text, which has an id too.
        struct Selectable;
        impl operation::Focusable for Selectable {
            fn is_focused(&self) -> bool {
                true
            }
            fn focus(&mut self) {}
            fn unfocus(&mut self) {}
            fn is_control(&self) -> bool {
                false
            }
        }
        let mut found = FindFocused::default();
        found.focusable(Some(&id), bounds, &mut Selectable);
        assert!(found.0.is_some_and(|text| text.is_text()));
    }

    /// Counts the times an operation comes to it.
    struct Visited<'a>(&'a std::cell::Cell<usize>);

    impl<Message> Widget<Message, Theme, Renderer> for Visited<'_> {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Shrink, Length::Shrink)
        }
        fn layout(&mut self, _: &mut Tree, _: &Renderer, _: &layout::Limits) -> layout::Node {
            layout::Node::new(Size::ZERO)
        }
        fn draw(
            &self,
            _: &Tree,
            _: &mut Renderer,
            _: &Theme,
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }
        fn operate(&mut self, _: &mut Tree, _: Layout<'_>, _: &Renderer, _: &mut dyn Operation) {
            self.0.set(self.0.get() + 1);
        }
    }

    /// A long diff is thousands of widgets, and an agent at work draws frame
    /// after frame beside it.
    #[test]
    fn a_region_is_searched_only_when_focus_may_have_come_and_no_further_than_it() {
        fn held(visits: &std::cell::Cell<usize>) -> Element<'_, Option<FocusedControl>> {
            cosmic::widget::container(Element::new(Visited(visits))).into()
        }
        let (before, after) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
        let id = Id::new("inside");
        let region: Element<'_, Option<FocusedControl>> = cosmic::widget::row::with_children(vec![
            held(&before),
            cosmic::widget::button::text("")
                .id(id.clone())
                .on_press(None)
                .into(),
            held(&after),
        ])
        .into();
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut ui = UserInterface::build(
            focus_reported(region, |found| found.is_some().then_some(found)),
            Size::new(200.0, 40.0),
            Cache::new(),
            &mut renderer,
        );
        // How often a frame comes to what is before the control and after it,
        // once `operation` is done, and what the owner is told.
        let mut frame = |operation: Option<&mut dyn Operation>| {
            if let Some(operation) = operation {
                ui.operate(&renderer, operation);
            }
            let was = (before.get(), after.get());
            let mut told = Vec::new();
            let _ = ui.update(
                &[Event::Window(window::Event::RedrawRequested(
                    std::time::Instant::now(),
                ))],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut told,
            );
            (before.get() - was.0, after.get() - was.1, told.len())
        };
        assert_eq!(frame(None), (1, 1, 0));
        assert_eq!(frame(None), (0, 0, 0), "nothing happened since");
        assert_eq!(frame(Some(&mut FindFocused::default())), (0, 0, 0));
        assert_eq!(frame(Some(&mut focusable::focus::<()>(id))), (1, 0, 1));
        assert_eq!(frame(None), (1, 0, 1), "the owner hasn't taken it in");
        assert_eq!(frame(Some(&mut focusable::unfocus::<()>())), (1, 1, 0));
        assert_eq!(frame(None), (0, 0, 0));
    }
}
