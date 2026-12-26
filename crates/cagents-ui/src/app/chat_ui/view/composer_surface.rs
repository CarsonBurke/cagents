//! Focus-aware border around the chat composer surface.
//!
//! The composer's inner `TextEditor` is drawn borderless so the draft and its
//! controls read as one card rather than a box inside a box. This wrapper
//! watches whether that editor has keyboard focus and paints the card's
//! rounded border in the theme's accent color while focused and its quiet
//! hairline otherwise, with no layout shift.

use cosmic::iced::advanced::{
    Clipboard, Layout, Renderer as _, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use cosmic::iced::{
    Border, Color, Event, Length, Rectangle, Size, Vector, keyboard, mouse, touch, window,
};
use cosmic::{Element, Renderer, Theme};

use crate::design;

/// Border painted around the composer card: a slightly stronger neutral edge
/// when the inner editor has focus (the caret already shows where typing goes)
/// and the quiet hairline otherwise.
fn composer_surface_border(theme: &Theme, focused: bool) -> Border {
    Border {
        radius: [design::RADIUS_M; 4].into(),
        width: design::BORDER_WIDTH,
        color: if focused {
            design::field_edge_focused(theme)
        } else {
            design::hairline(theme)
        },
    }
}

/// Wraps `content`, the borderless composer surface container, and paints its
/// rounded border using [`composer_surface_border`] according to whether the
/// descendant editor `editor` currently has keyboard focus.
///
/// The wrapper carries no widget [`Id`] of its own so iced's `Tree::diff`
/// never allocates and discards a throwaway composer subtree on view rebuilds.
pub(super) fn composer_surface<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    editor: Id,
) -> Element<'a, Message> {
    Element::new(ComposerSurface {
        content: content.into(),
        editor,
    })
}

struct ComposerSurface<'a, Message> {
    content: Element<'a, Message>,
    editor: Id,
}

#[derive(Default)]
struct State {
    focused: bool,
    /// Set on `diff` so the next redraw re-syncs focus once after a subtree
    /// change while steady-state frames do no subtree walks.
    dirty: bool,
}

struct FindEditor<'a> {
    editor: &'a Id,
    focused: bool,
}

impl Operation for FindEditor<'_> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn focusable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        self.focused |= id == Some(self.editor) && state.is_focused();
    }
}

#[derive(Default)]
struct EditorFocusObservation {
    observed: Option<bool>,
    newly_focused: bool,
}

/// Forwards an operation to the composer subtree while observing whether the
/// watched editor is focused, avoiding a second walk on steady-state calls.
struct WatchEditor<'a> {
    operation: &'a mut dyn Operation,
    editor: &'a Id,
    result: &'a mut EditorFocusObservation,
}

impl Operation for WatchEditor<'_> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let editor = self.editor;
        let result = &mut *self.result;
        self.operation.traverse(&mut |operation| {
            operate(&mut WatchEditor {
                operation,
                editor,
                result: &mut *result,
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
        let watched = id == Some(self.editor);
        let before = watched && state.is_focused();
        self.operation.focusable(id, bounds, state);
        if watched {
            let after = state.is_focused();
            self.result.observed = Some(after);
            self.result.newly_focused |= after && !before;
        }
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

impl<Message> ComposerSurface<'_, Message> {
    fn editor_focused(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) -> bool {
        let mut find = FindEditor {
            editor: &self.editor,
            focused: false,
        };
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut find);
        find.focused
    }
}

impl<Message> Widget<Message, Theme, Renderer> for ComposerSurface<'_, Message> {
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
        tree.diff_children(std::slice::from_mut(&mut self.content));
        tree.state.downcast_mut::<State>().dirty = true;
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
        let mut observation = EditorFocusObservation::default();
        let mut watch = WatchEditor {
            operation,
            editor: &self.editor,
            result: &mut observation,
        };
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut watch);
        let recheck = observation.newly_focused
            || (tree.state.downcast_ref::<State>().dirty && observation.observed == Some(true));
        if recheck {
            // A disabled empty read-only editor clears focus in
            // `drop_focus_if_disabled` after `operation.focusable`, so verify
            // once when focus just arrived or after a diff.
            let focused = self.editor_focused(tree, layout, renderer);
            let state = tree.state.downcast_mut::<State>();
            state.focused = focused;
            state.dirty = false;
        } else if let Some(after) = observation.observed {
            let state = tree.state.downcast_mut::<State>();
            state.focused = after;
            state.dirty = false;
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
        match event {
            Event::Window(window::Event::RedrawRequested(_)) => {
                if tree.state.downcast_ref::<State>().dirty {
                    let focused = self.editor_focused(tree, layout, renderer);
                    let state = tree.state.downcast_mut::<State>();
                    state.focused = focused;
                    state.dirty = false;
                }
            }
            Event::Mouse(mouse::Event::ButtonPressed(_))
            | Event::Touch(touch::Event::FingerPressed { .. })
            | Event::Keyboard(keyboard::Event::KeyPressed { .. })
            | Event::A11y(_, _) => {
                let focused = self.editor_focused(tree, layout, renderer);
                let state = tree.state.downcast_mut::<State>();
                state.dirty = false;
                if state.focused != focused {
                    state.focused = focused;
                    shell.request_redraw();
                }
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
        let bounds = layout.bounds();
        if bounds.intersects(viewport) {
            let focused = tree.state.downcast_ref::<State>().focused;
            renderer.fill_quad(
                renderer::Quad {
                    bounds,
                    border: composer_surface_border(theme, focused),
                    ..Default::default()
                },
                Color::TRANSPARENT,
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

    fn surface_focus_states(tree: &Tree) -> Vec<bool> {
        fn collect(tree: &Tree, out: &mut Vec<bool>) {
            if tree.tag == tree::Tag::of::<State>() {
                out.push(tree.state.downcast_ref::<State>().focused);
            }
            for child in &tree.children {
                collect(child, out);
            }
        }
        let mut out = Vec::new();
        collect(tree, &mut out);
        out
    }

    fn run_operation(
        element: &mut Element<'_, crate::app::Message>,
        tree: &mut Tree,
        node: &layout::Node,
        renderer: &Renderer,
        mut op: Box<dyn Operation>,
    ) {
        loop {
            element
                .as_widget_mut()
                .operate(tree, Layout::new(node), renderer, op.as_mut());
            match op.finish() {
                operation::Outcome::Chain(next) => op = next,
                _ => break,
            }
        }
    }

    #[test]
    fn composer_surface_border_distinguishes_focused_from_unfocused_in_both_themes() {
        use cosmic::iced::widget::text_editor;

        for theme in [Theme::dark(), Theme::light()] {
            let unfocused = composer_surface_border(&theme, false);
            let focused = composer_surface_border(&theme, true);

            assert_eq!(unfocused.color, design::hairline(&theme));
            assert_eq!(focused.color, design::field_edge_focused(&theme));
            assert_ne!(focused.color, design::accent_color(&theme));
            assert_ne!(focused.color, unfocused.color);
            assert_eq!(unfocused.width, design::BORDER_WIDTH);
            assert_eq!(focused.width, design::BORDER_WIDTH);
            assert_eq!(unfocused.radius, [design::RADIUS_M; 4].into());
            assert_eq!(focused.radius, unfocused.radius);

            // The inner editor stays borderless in both states so focus never
            // produces a box inside a box.
            for status in [
                text_editor::Status::Active,
                text_editor::Status::Focused { is_hovered: false },
                text_editor::Status::Focused { is_hovered: true },
            ] {
                let editor = super::super::composer_editor_style(&theme, status);
                assert_eq!(editor.border.width, 0.0);
                assert_eq!(
                    editor.background,
                    cosmic::iced::Background::Color(Color::TRANSPARENT)
                );
            }
        }
    }

    #[test]
    fn tabbing_into_and_out_of_the_composer_toggles_the_surface_focus_border() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = crate::app::chat_ui::tests::draft_chat_for_provider(
            &mut app,
            crate::agent::Provider::Codex,
        );
        let composer_id = super::super::card_control_id(card, "chat-composer");
        let surface_id = super::super::card_control_id(card, "chat-composer-surface");
        let renderer = crate::app::tests::headless_renderer();
        let size = Size::new(720.0, 800.0);

        let mut element = app.card_view(card, true, false);
        let (mut tree, node) =
            crate::app::chat_ui::test_support::laid_out(&mut element, &renderer, size);

        struct SurfaceBounds {
            id: Id,
            bounds: Option<Rectangle>,
        }
        impl Operation for SurfaceBounds {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
                if id == Some(&self.id) {
                    self.bounds = Some(bounds);
                }
            }
        }
        let bounds_of = |element: &mut Element<'_, crate::app::Message>,
                         tree: &mut Tree,
                         node: &layout::Node| {
            let mut probe = SurfaceBounds {
                id: surface_id.clone(),
                bounds: None,
            };
            element
                .as_widget_mut()
                .operate(tree, Layout::new(node), &renderer, &mut probe);
            probe.bounds.expect("composer surface container")
        };

        assert_eq!(surface_focus_states(&tree), [false]);
        let unfocused_bounds = bounds_of(&mut element, &mut tree, &node);

        // Focus lands on the empty composer: surface switches to its focused
        // border without shifting layout.
        run_operation(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Box::new(operation::focusable::focus::<()>(composer_id)),
        );
        assert_eq!(surface_focus_states(&tree), [true]);
        let focused_node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, size),
        );
        assert_eq!(
            bounds_of(&mut element, &mut tree, &focused_node),
            unfocused_bounds
        );

        // Shift+Tab onto `+` inside the composer surface: the button draws its
        // own focus ring, so the outer composer border returns to muted.
        run_operation(
            &mut element,
            &mut tree,
            &focused_node,
            &renderer,
            Box::new(operation::focusable::focus_previous::<()>()),
        );
        assert_eq!(surface_focus_states(&tree), [false]);

        // Tab back into the empty Message composer: focus border lights up.
        run_operation(
            &mut element,
            &mut tree,
            &focused_node,
            &renderer,
            Box::new(operation::focusable::focus_next::<()>()),
        );
        assert_eq!(surface_focus_states(&tree), [true]);

        // Tab out of the composer onto the next control: focus border clears.
        run_operation(
            &mut element,
            &mut tree,
            &focused_node,
            &renderer,
            Box::new(operation::focusable::focus_next::<()>()),
        );
        assert_eq!(surface_focus_states(&tree), [false]);
    }

    #[test]
    fn clicking_outside_clears_composer_focus_border_and_requests_redraw() {
        use cosmic::iced::{Point, advanced::clipboard};

        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = crate::app::chat_ui::tests::draft_chat_for_provider(
            &mut app,
            crate::agent::Provider::Codex,
        );
        let composer_id = super::super::card_control_id(card, "chat-composer");
        let renderer = crate::app::tests::headless_renderer();
        let size = Size::new(720.0, 800.0);
        let viewport = Rectangle::with_size(size);

        let mut element = app.card_view(card, true, false);
        let (mut tree, node) =
            crate::app::chat_ui::test_support::laid_out(&mut element, &renderer, size);

        run_operation(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Box::new(operation::focusable::focus::<()>(composer_id)),
        );
        assert_eq!(surface_focus_states(&tree), [true]);

        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(1.0, 1.0)),
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &viewport,
        );
        assert_eq!(surface_focus_states(&tree), [false]);
        assert_eq!(shell.redraw_request(), window::RedrawRequest::NextFrame);
    }

    #[test]
    fn quick_chat_composer_surface_tracks_editor_focus() {
        use std::path::Path;

        let mut app = crate::app::tests::context_inspector_test_app(false);
        let _project = crate::app::chat_ui::new_chat_scope_tests::add_project(
            &mut app,
            "acme-api",
            "/workspace/acme-api",
        );
        let _card = crate::app::chat_ui::tests::draft_chat_in(
            &mut app,
            crate::agent::Provider::Codex,
            Path::new("/workspace/acme-api"),
        );
        drop(app.workspace.resize_viewport(1200.0));
        drop(app.open_quick_chat());
        let quick_card = app.quick_chat.shown_card().expect("quick chat is open");
        let composer_id = super::super::card_control_id(quick_card, "chat-composer");
        let renderer = crate::app::tests::headless_renderer();

        let mut element = app.quick_chat_surface().expect("quick chat surface");
        let (mut tree, node) = crate::app::chat_ui::test_support::laid_out(
            &mut element,
            &renderer,
            Size::new(720.0, 600.0),
        );

        assert_eq!(surface_focus_states(&tree), [false]);

        run_operation(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Box::new(operation::focusable::focus::<()>(composer_id)),
        );
        assert_eq!(surface_focus_states(&tree), [true]);

        run_operation(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Box::new(operation::focusable::focus_next::<()>()),
        );
        assert_eq!(surface_focus_states(&tree), [false]);
    }

    #[test]
    fn split_chat_composers_only_highlight_the_focused_pane() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let left = crate::app::chat_ui::tests::draft_chat_for_provider(
            &mut app,
            crate::agent::Provider::Codex,
        );
        let right = crate::app::chat_ui::tests::draft_chat_for_provider(
            &mut app,
            crate::agent::Provider::Claude,
        );
        assert_ne!(left, right);
        let left_composer = super::super::card_control_id(left, "chat-composer");
        let right_composer = super::super::card_control_id(right, "chat-composer");
        let renderer = crate::app::tests::headless_renderer();

        let mut element: Element<'_, crate::app::Message> =
            cosmic::widget::row::with_children(vec![
                app.card_view(left, true, false),
                app.card_view(right, false, false),
            ])
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
        let (mut tree, node) = crate::app::chat_ui::test_support::laid_out(
            &mut element,
            &renderer,
            Size::new(1200.0, 800.0),
        );

        assert_eq!(surface_focus_states(&tree), [false, false]);

        run_operation(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Box::new(operation::focusable::focus::<()>(left_composer)),
        );
        assert_eq!(surface_focus_states(&tree), [true, false]);

        run_operation(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Box::new(operation::focusable::focus::<()>(right_composer)),
        );
        assert_eq!(surface_focus_states(&tree), [false, true]);
    }

    #[test]
    fn disabled_empty_read_only_composer_does_not_show_focus_border() {
        use cosmic::iced::advanced::clipboard;

        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = crate::app::chat_ui::tests::draft_chat_for_provider(
            &mut app,
            crate::agent::Provider::Codex,
        );
        let composer_id = super::super::card_control_id(card, "chat-composer");
        let renderer = crate::app::tests::headless_renderer();
        let size = Size::new(720.0, 800.0);
        let viewport = Rectangle::with_size(size);
        let runtime = crate::app::chat_ui::tests::chat_runtime(&app, card);

        // An empty composer during a transition is read-only and takes no
        // focus: asking to focus it must not light up the composer border.
        let mut disabled = runtime.view(
            None,
            true,
            true,
            &app.settings.keyboard_shortcuts,
            size.width,
            0.0,
            super::super::Place::default(),
            true,
            None,
            vec![],
            true,
        );
        let (mut tree, node) =
            crate::app::chat_ui::test_support::laid_out(&mut disabled, &renderer, size);
        run_operation(
            &mut disabled,
            &mut tree,
            &node,
            &renderer,
            Box::new(operation::focusable::focus::<()>(composer_id.clone())),
        );
        assert_eq!(surface_focus_states(&tree), [false]);

        // Transitioning from a focused editable composer to a disabled empty
        // read-only composer clears the focus border on the next frame.
        let mut active = runtime.view(
            None,
            false,
            true,
            &app.settings.keyboard_shortcuts,
            size.width,
            0.0,
            super::super::Place::default(),
            true,
            None,
            vec![],
            true,
        );
        let (mut tree, node) =
            crate::app::chat_ui::test_support::laid_out(&mut active, &renderer, size);
        run_operation(
            &mut active,
            &mut tree,
            &node,
            &renderer,
            Box::new(operation::focusable::focus::<()>(composer_id)),
        );
        assert_eq!(surface_focus_states(&tree), [true]);

        tree.diff(disabled.as_widget_mut());
        let node = disabled.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, size),
        );
        let mut messages = Vec::new();
        disabled.as_widget_mut().update(
            &mut tree,
            &Event::Window(window::Event::RedrawRequested(
                cosmic::iced::time::Instant::now(),
            )),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        assert_eq!(surface_focus_states(&tree), [false]);
    }

    #[test]
    fn steady_state_redraw_and_operate_do_not_rewalk_when_clean() {
        use cosmic::iced::{advanced::clipboard, widget::text_editor};
        use std::{cell::Cell, rc::Rc};

        struct CountOperate<'a> {
            inner: Element<'a, ()>,
            operates: Rc<Cell<usize>>,
        }

        impl Widget<(), Theme, Renderer> for CountOperate<'_> {
            fn children(&self) -> Vec<Tree> {
                vec![Tree::new(&self.inner)]
            }
            fn diff(&mut self, tree: &mut Tree) {
                tree.diff_children(std::slice::from_mut(&mut self.inner));
            }
            fn size(&self) -> Size<Length> {
                self.inner.as_widget().size()
            }
            fn layout(
                &mut self,
                tree: &mut Tree,
                renderer: &Renderer,
                limits: &layout::Limits,
            ) -> layout::Node {
                self.inner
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
                self.operates.set(self.operates.get() + 1);
                self.inner.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    operation,
                );
            }
            fn update(
                &mut self,
                tree: &mut Tree,
                event: &Event,
                layout: Layout<'_>,
                cursor: mouse::Cursor,
                renderer: &Renderer,
                clipboard: &mut dyn Clipboard,
                shell: &mut Shell<'_, ()>,
                viewport: &Rectangle,
            ) {
                self.inner.as_widget_mut().update(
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
                self.inner.as_widget().draw(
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

        struct Inspect;
        impl Operation for Inspect {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
        }

        let content = text_editor::Content::new();
        let editor_id = Id::new("composer-steady-state-editor");
        let operates = Rc::new(Cell::new(0usize));
        let inner: Element<'_, ()> = crate::ui_controls::field::editor("Message", &content)
            .id(editor_id.clone())
            .on_action(|_| ())
            .into();
        let mut element = composer_surface(
            Element::new(CountOperate {
                inner,
                operates: operates.clone(),
            }),
            editor_id.clone(),
        );
        // No custom widget ID so iced's Tree::diff does not allocate a
        // throwaway composer subtree on view rebuilds.
        assert!(element.as_widget().id().is_none());

        let renderer = crate::app::tests::headless_renderer();
        let size = Size::new(400.0, 200.0);
        let viewport = Rectangle::with_size(size);
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, size),
        );

        let mut focus = operation::focusable::focus::<()>(editor_id);
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut focus);
        assert_eq!(surface_focus_states(&tree), [true]);

        // A steady-state read-only operation walks the subtree only once.
        operates.set(0);
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut Inspect);
        assert_eq!(operates.get(), 1);
        assert_eq!(surface_focus_states(&tree), [true]);

        // Steady-state RedrawRequested frames do not walk the subtree at all.
        operates.set(0);
        let mut messages = Vec::new();
        for _ in 0..10 {
            element.as_widget_mut().update(
                &mut tree,
                &Event::Window(window::Event::RedrawRequested(
                    cosmic::iced::time::Instant::now(),
                )),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
        }
        assert_eq!(operates.get(), 0);
        assert_eq!(surface_focus_states(&tree), [true]);

        // After diff(), a single RedrawRequested re-syncs once and subsequent
        // frames return to zero walks.
        tree.diff(element.as_widget_mut());
        element.as_widget_mut().update(
            &mut tree,
            &Event::Window(window::Event::RedrawRequested(
                cosmic::iced::time::Instant::now(),
            )),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        assert_eq!(operates.get(), 1);
        for _ in 0..5 {
            element.as_widget_mut().update(
                &mut tree,
                &Event::Window(window::Event::RedrawRequested(
                    cosmic::iced::time::Instant::now(),
                )),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
        }
        assert_eq!(operates.get(), 1);
        assert_eq!(surface_focus_states(&tree), [true]);
    }
}
