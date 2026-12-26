//! Outlines a whole tab while keyboard traversal has its title focused.
use cosmic::iced::advanced::{
    Clipboard, Layout, Renderer as _, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector, mouse, touch, window};
use cosmic::{Element, Renderer, Theme};

use crate::design;

/// `tab`, outlined along its own edge while its title, the control `title`,
/// has keyboard focus that Tab or an assistive technology gave it.
///
/// A title is only part of its tab, which may hold a close control beside
/// it, so an outline of the title's own would draw a box inside the tab.
/// The title also holds the keyboard for a pane with no input of its own,
/// such as Accounts, where the tab's selected fill already says so: focus
/// the application places draws no outline.
///
/// The outline is drawn inside the tab, since the strip clips to its height.
pub fn focus_outline<'a, Message: 'a>(
    tab: impl Into<Element<'a, Message>>,
    title: Id,
) -> Element<'a, Message> {
    Element::new(FocusOutline {
        tab: tab.into(),
        id: Id::new(format!("{title}.outline")),
        title,
    })
}

struct FocusOutline<'a, Message> {
    tab: Element<'a, Message>,
    title: Id,
    /// Keeps the outline with its tab when a tab before it closes or moves,
    /// as the title's own ID keeps its focus.
    id: Id,
}

#[derive(Default)]
struct State {
    focused: bool,
    outlined: bool,
}

struct FindTitle<'a> {
    title: &'a Id,
    focused: bool,
}

impl Operation for FindTitle<'_> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn focusable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        self.focused |= id == Some(self.title) && state.is_focused();
    }
}

impl<Message> FocusOutline<'_, Message> {
    fn title_focused(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) -> bool {
        let mut find = FindTitle {
            title: &self.title,
            focused: false,
        };
        self.tab
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut find);
        find.focused
    }
}

impl<Message> Widget<Message, Theme, Renderer> for FocusOutline<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.tab)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.tab));
    }
    fn size(&self) -> Size<Length> {
        self.tab.as_widget().size()
    }
    fn size_hint(&self) -> Size<Length> {
        self.tab.as_widget().size_hint()
    }
    fn id(&self) -> Option<Id> {
        Some(self.id.clone())
    }
    fn set_id(&mut self, id: Id) {
        self.id = id;
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.tab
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
        self.tab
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
        self.tab.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        match event {
            // A press takes focus from every button. The application may
            // hand it back before the next frame, which is a new focus.
            Event::Mouse(mouse::Event::ButtonPressed(_))
            | Event::Touch(touch::Event::FingerPressed { .. }) => {
                *tree.state.downcast_mut::<State>() = State::default();
            }
            // The runtime focuses what an assistive technology asks for
            // before it delivers the request, so a frame may come between.
            Event::A11y(_, request)
                if request.action == iced_accessibility::accesskit::Action::Focus
                    && self.title_focused(tree, layout, renderer) =>
            {
                *tree.state.downcast_mut::<State>() = State {
                    focused: true,
                    outlined: true,
                };
                shell.request_redraw();
            }
            // Operations move focus between events, so it is read as each
            // frame begins. What moved it decides the outline once, when it
            // arrives: a key pressed on the focused title doesn't hide it.
            Event::Window(window::Event::RedrawRequested(_)) => {
                let focused = self.title_focused(tree, layout, renderer);
                let state = tree.state.downcast_mut::<State>();
                state.outlined = focused
                    && if state.focused {
                        state.outlined
                    } else {
                        crate::interaction::focus_stepped_last()
                    };
                state.focused = focused;
            }
            _ => {}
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
        self.tab.as_widget().mouse_interaction(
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
        let outlined = tree.state.downcast_ref::<State>().outlined;
        if outlined {
            // Paint the soft neutral focus fill behind the tab's text and
            // icons so it never veils them.
            renderer.fill_quad(
                renderer::Quad {
                    bounds: layout.bounds(),
                    border: cosmic::iced::Border {
                        radius: theme.cosmic().corner_radii.radius_s.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                design::focus_fill(theme),
            );
        }
        self.tab.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
        if outlined && theme.cosmic().is_high_contrast {
            renderer.fill_quad(
                renderer::Quad {
                    bounds: layout.bounds(),
                    border: cosmic::iced::Border {
                        color: design::focus_edge(theme),
                        width: design::BORDER_WIDTH,
                        radius: theme.cosmic().corner_radii.radius_s.into(),
                    },
                    ..Default::default()
                },
                cosmic::iced::Color::TRANSPARENT,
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
        self.tab.as_widget_mut().overlay(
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
        self.tab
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
        self.tab
            .as_widget()
            .drag_destinations(&tree.children[0], layout, renderer, destinations);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::{clipboard, widget::operation::focusable};
    use cosmic::iced::{Point, keyboard};
    use cosmic::widget;

    struct Harness {
        view: Element<'static, ()>,
        tree: Tree,
        node: layout::Node,
        renderer: Renderer,
    }

    fn title() -> Id {
        Id::new("tab.title")
    }

    impl Harness {
        fn new() -> Self {
            let mut view = Self::view(&["tab"]);
            let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let mut tree = Tree::new(&view);
            let node = Self::laid_out(&mut view, &mut tree, &renderer);
            Self {
                view,
                tree,
                node,
                renderer,
            }
        }

        fn laid_out(
            view: &mut Element<'static, ()>,
            tree: &mut Tree,
            renderer: &Renderer,
        ) -> layout::Node {
            view.as_widget_mut().layout(
                tree,
                renderer,
                &layout::Limits::new(Size::ZERO, Size::new(200.0, 40.0)),
            )
        }

        /// Shows `tabs` in place of those before, finding named state wherever
        /// it moved, as the application does.
        fn show(&mut self, tabs: &[&str]) {
            self.view = Self::view(tabs);
            self.tree.diff_isolated(self.view.as_widget_mut());
            self.node = Self::laid_out(&mut self.view, &mut self.tree, &self.renderer);
        }

        /// A strip of `tabs`, each under a pointer area as the strips' are.
        fn view(tabs: &[&str]) -> Element<'static, ()> {
            let tabs: Vec<_> = tabs
                .iter()
                .map(|tab| Element::from(widget::mouse_area(Self::tab(tab))))
                .collect();
            crate::interaction::window_input(widget::row::with_children(tabs), true)
        }

        fn tab(name: &str) -> Element<'static, ()> {
            let title = Id::new(format!("{name}.title"));
            let row = widget::row::with_children(vec![
                widget::button::custom(widget::Space::new().width(60).height(20))
                    .id(title.clone())
                    .on_press(())
                    .into(),
                widget::button::custom(widget::Space::new().width(20).height(20))
                    .id(Id::new(format!("{name}.close")))
                    .on_press(())
                    .into(),
            ]);
            focus_outline(row, title)
        }

        fn send(&mut self, event: Event) {
            self.view.as_widget_mut().update(
                &mut self.tree,
                &event,
                Layout::new(&self.node),
                mouse::Cursor::Available(Point::new(190.0, 35.0)),
                &self.renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
                &Rectangle::with_size(Size::new(200.0, 40.0)),
            );
        }

        fn key(&mut self, named: keyboard::key::Named, modifiers: keyboard::Modifiers) {
            let key = keyboard::Key::Named(named);
            self.send(Event::Keyboard(keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers,
                text: None,
                repeat: false,
            }));
        }

        fn press(&mut self) {
            self.send(Event::Mouse(mouse::Event::ButtonPressed(
                mouse::Button::Left,
            )));
        }

        fn focus(&mut self, id: Id) {
            self.view.as_widget_mut().operate(
                &mut self.tree,
                Layout::new(&self.node),
                &self.renderer,
                &mut focusable::focus::<()>(id),
            );
        }

        /// Whether the next frame outlines the first tab.
        fn outlined(&mut self) -> bool {
            fn find(tree: &Tree) -> Option<bool> {
                if tree.tag == tree::Tag::of::<State>() {
                    return Some(tree.state.downcast_ref::<State>().outlined);
                }
                tree.children.iter().find_map(find)
            }
            self.send(Event::Window(window::Event::RedrawRequested(
                cosmic::iced::time::Instant::now(),
            )));
            find(&self.tree).expect("the outline is mounted")
        }
    }

    #[test]
    fn focus_the_application_places_after_a_click_or_shortcut_draws_no_outline() {
        let mut tab = Harness::new();
        tab.press();
        tab.focus(title());
        assert!(!tab.outlined());

        let mut tab = Harness::new();
        tab.key(keyboard::key::Named::Tab, keyboard::Modifiers::CTRL);
        tab.focus(title());
        assert!(!tab.outlined());
    }

    #[test]
    fn tab_outlines_the_whole_tab_until_focus_leaves_its_title() {
        let mut tab = Harness::new();
        tab.key(keyboard::key::Named::Tab, keyboard::Modifiers::empty());
        tab.focus(title());
        assert!(tab.outlined());
        // Pressing the title keeps its focus, and so its outline.
        tab.key(keyboard::key::Named::Enter, keyboard::Modifiers::empty());
        assert!(tab.outlined());

        // The close control draws a ring of its own.
        tab.key(keyboard::key::Named::Tab, keyboard::Modifiers::empty());
        tab.focus(Id::new("tab.close"));
        assert!(!tab.outlined());
        tab.key(keyboard::key::Named::Shift, keyboard::Modifiers::SHIFT);
        tab.key(keyboard::key::Named::Tab, keyboard::Modifiers::SHIFT);
        tab.focus(title());
        assert!(tab.outlined());
    }

    #[test]
    fn focus_that_follows_the_pointer_after_tab_draws_no_outline() {
        let mut tab = Harness::new();
        // The terminal takes this Tab for completion.
        tab.key(keyboard::key::Named::Tab, keyboard::Modifiers::empty());
        tab.send(Event::Mouse(mouse::Event::CursorMoved {
            position: Point::new(190.0, 35.0),
        }));
        tab.focus(title());
        assert!(!tab.outlined());
    }

    #[test]
    fn an_assistive_technologys_focus_outlines_the_tab_after_a_frame_too() {
        use iced_accessibility::accesskit::{Action, ActionRequest, NodeId, TreeId};
        let mut tab = Harness::new();
        tab.press();
        tab.focus(title());
        assert!(!tab.outlined());
        tab.send(Event::A11y(
            title(),
            ActionRequest {
                action: Action::Focus,
                target_tree: TreeId::ROOT,
                target_node: NodeId(1),
                data: None,
            },
        ));
        assert!(tab.outlined());
    }

    #[test]
    fn the_outline_stays_with_its_tab_when_the_one_before_it_closes() {
        let mut tab = Harness::new();
        tab.show(&["before", "tab"]);
        tab.key(keyboard::key::Named::Tab, keyboard::Modifiers::empty());
        tab.focus(title());
        assert!(!tab.outlined(), "the first tab is not the focused one");
        tab.key(keyboard::key::Named::Enter, keyboard::Modifiers::empty());
        tab.show(&["tab"]);
        assert!(tab.outlined());
    }

    #[test]
    fn a_press_ends_the_outline_even_when_focus_returns_within_the_frame() {
        let mut tab = Harness::new();
        tab.key(keyboard::key::Named::Tab, keyboard::Modifiers::empty());
        tab.focus(title());
        assert!(tab.outlined());
        tab.press();
        tab.focus(title());
        assert!(!tab.outlined());
    }
}
