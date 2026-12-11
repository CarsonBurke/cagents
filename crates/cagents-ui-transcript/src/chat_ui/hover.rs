//! Chat hover for transcript rows, preserving the semantic subtree,
//! targeted actions and the scrollable's virtual offset.
//! Adapted from iced/widget/src/helpers.rs hover at libcosmic caec74c2559924443f12fc6faf97a5bcefe6271d.
/*
Copyright 2019 Héctor Ramón, Iced contributors

Permission is hereby granted, free of charge, to any person obtaining a copy of
this software and associated documentation files (the "Software"), to deal in
the Software without restriction, including without limitation the rights to
use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software is furnished to do so,
subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS
FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
*/
use cosmic::iced;
use iced::advanced as core;
use iced::advanced::widget::Operation as _;
use iced::advanced::{Widget, widget::operation};
use iced::{Element, Length, window};

/// iced's `hover`, laid out the same way, that keeps the scroll offset and
/// accessibility tree of what it wraps. The pinned upstream one rebuilds its
/// children's layouts without the scrollable's virtual offset, which anchors a
/// context menu inside a scrolled message in content space, and it exposes no
/// accessibility nodes for the message at all.
///
/// Children are kept, laid out and visited in reading order: `base`, then the
/// `top` actions it reveals over it.
///
/// `top` also shows while keyboard focus is anywhere in `base`, so a row
/// that marks what pressing it does, such as the Open arrow of a row that
/// opens another pane, says so to the keyboard as it does to the pointer.
/// Keep `base` small, a row or a control: finding its focus walks it on
/// every redraw.
pub fn over<'a, Message, Theme, Renderer>(
    base: impl Into<Element<'a, Message, Theme, Renderer>>,
    top: impl Into<Element<'a, Message, Theme, Renderer>>,
) -> Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: core::Renderer + 'a,
{
    hover(base.into(), top.into(), false, None, Reveal::OnFocusWithin)
}

/// [`over`], whose `top` also shows while `pinned`, hovered or not: when it
/// says something the reader must see, such as why a copy didn't go through.
pub fn over_pinned<'a, Message, Theme, Renderer>(
    base: impl Into<Element<'a, Message, Theme, Renderer>>,
    top: impl Into<Element<'a, Message, Theme, Renderer>>,
    pinned: bool,
) -> Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: core::Renderer + 'a,
{
    hover(base.into(), top.into(), pinned, None, Reveal::OnFocusInTop)
}

/// [`over_pinned`] for actions that need their own width, such as a
/// message's Copy and time beneath a reply shorter than they are. `top` is
/// laid out at its natural width, within the room the widget is given, and
/// the widget takes the wider of it and `base`; both keep to `align_x` within
/// that width. As tall as `base`, so the row it sits in never moves.
pub fn over_fitting<'a, Message, Theme, Renderer>(
    base: impl Into<Element<'a, Message, Theme, Renderer>>,
    top: impl Into<Element<'a, Message, Theme, Renderer>>,
    pinned: bool,
    align_x: iced::Alignment,
) -> Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: core::Renderer + 'a,
{
    hover(
        base.into(),
        top.into(),
        pinned,
        Some(align_x),
        Reveal::OnFocusInTop,
    )
}

/// Which keyboard focus, besides the pointer, shows `top`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reveal {
    /// Focus on one of `top`'s own controls, which must stay visible to be
    /// used. `base` may be a whole message, too large to search each frame.
    OnFocusInTop,
    /// Focus on `top` or anywhere in `base`.
    OnFocusWithin,
}

fn hover<'a, Message, Theme, Renderer>(
    base: Element<'a, Message, Theme, Renderer>,
    top: Element<'a, Message, Theme, Renderer>,
    pinned: bool,
    fit: Option<iced::Alignment>,
    reveal: Reveal,
) -> Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: core::Renderer + 'a,
{
    use iced::advanced::Shell;
    use iced::advanced::layout::{self, Layout};
    use iced::advanced::mouse;
    use iced::advanced::renderer;
    use iced::advanced::widget::tree::{self, Tree};
    use iced::{Event, Rectangle, Size};

    struct Hover<'a, Message, Theme, Renderer> {
        base: Element<'a, Message, Theme, Renderer>,
        top: Element<'a, Message, Theme, Renderer>,
        pinned: bool,
        /// Where `base` and `top` sit when `top` is laid out at its own
        /// width; `None` lays `top` out within `base`'s bounds, as iced does.
        fit: Option<iced::Alignment>,
        reveal: Reveal,
    }

    impl<'a, Message, Theme, Renderer> Hover<'a, Message, Theme, Renderer> {
        /// The children in reading order: base, then top.
        fn elements(
            &self,
        ) -> impl DoubleEndedIterator<Item = &Element<'a, Message, Theme, Renderer>> {
            [&self.base, &self.top].into_iter()
        }

        fn elements_mut(
            &mut self,
        ) -> impl Iterator<Item = &mut Element<'a, Message, Theme, Renderer>> {
            [&mut self.base, &mut self.top].into_iter()
        }
    }

    fn child_layouts<'b>(
        layout: Layout<'b>,
    ) -> impl DoubleEndedIterator<Item = Layout<'b>> + ExactSizeIterator {
        layout
            .children()
            .map(move |child| child.with_virtual_offset(layout.virtual_offset()))
    }

    #[derive(Default)]
    struct State {
        is_top_focused: bool,
        /// Keyboard focus is in `base`; only tracked for
        /// [`Reveal::OnFocusWithin`].
        is_base_focused: bool,
        is_top_overlay_active: bool,
        is_hovered: bool,
    }

    impl State {
        /// Whether `top` shows for something other than the pointer.
        fn is_revealed(&self, pinned: bool) -> bool {
            pinned || self.is_top_focused || self.is_base_focused || self.is_top_overlay_active
        }
    }

    /// Whether keyboard focus is anywhere in `element`.
    fn holds_focus<Message, Theme, Renderer: core::Renderer>(
        element: &mut Element<'_, Message, Theme, Renderer>,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
    ) -> bool {
        let mut count = operation::focusable::count();
        element.as_widget_mut().operate(
            tree,
            layout,
            renderer,
            &mut operation::black_box(&mut count),
        );
        matches!(count.finish(), operation::Outcome::Some(count) if count.focused.is_some())
    }

    impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer>
        for Hover<'_, Message, Theme, Renderer>
    where
        Renderer: core::Renderer,
    {
        fn tag(&self) -> tree::Tag {
            tree::Tag::of::<State>()
        }

        fn state(&self) -> tree::State {
            tree::State::new(State::default())
        }

        fn children(&self) -> Vec<Tree> {
            self.elements().map(Tree::new).collect()
        }

        fn diff(&mut self, tree: &mut Tree) {
            tree.diff_children(&mut self.elements_mut().collect::<Vec<_>>());
        }

        fn size(&self) -> Size<Length> {
            self.base.as_widget().size()
        }

        fn size_hint(&self) -> Size<Length> {
            self.base.as_widget().size_hint()
        }

        fn layout(
            &mut self,
            tree: &mut Tree,
            renderer: &Renderer,
            limits: &layout::Limits,
        ) -> layout::Node {
            let base = self
                .base
                .as_widget_mut()
                .layout(&mut tree.children[0], renderer, limits);
            let Some(align_x) = self.fit else {
                let top = self.top.as_widget_mut().layout(
                    &mut tree.children[1],
                    renderer,
                    &layout::Limits::new(Size::ZERO, base.size()),
                );
                return layout::Node::with_children(base.size(), vec![base, top]);
            };
            let height = base.size().height;
            let top = self.top.as_widget_mut().layout(
                &mut tree.children[1],
                renderer,
                &layout::Limits::new(Size::ZERO, Size::new(limits.max().width, height)),
            );
            let width = base.size().width.max(top.size().width);
            let at = |node: layout::Node| {
                let room = width - node.size().width;
                let x = match align_x {
                    iced::Alignment::Start => 0.0,
                    iced::Alignment::Center => room / 2.0,
                    iced::Alignment::End => room,
                };
                node.move_to(iced::Point::new(x, 0.0))
            };
            layout::Node::with_children(Size::new(width, height), vec![at(base), at(top)])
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
            if let Some(bounds) = layout.bounds().intersection(viewport) {
                let mut children = child_layouts(layout).zip(&tree.children);

                let (base_layout, base_tree) = children.next().unwrap();

                self.base.as_widget().draw(
                    base_tree,
                    renderer,
                    theme,
                    style,
                    base_layout,
                    cursor,
                    viewport,
                );

                if cursor.is_over(layout.bounds())
                    || tree.state.downcast_ref::<State>().is_revealed(self.pinned)
                {
                    let (top_layout, top_tree) = children.next().unwrap();
                    // The actions sit at the edge of what they hover over, so
                    // their layer reaches as far past it as a focused
                    // action's ring does. That reach holds `bounds`, which
                    // is already in the viewport, so it never comes up empty.
                    let layer = cagents_ui_kit::ui_controls::ring_clip(layout.bounds(), viewport)
                        .unwrap_or(bounds);

                    renderer.with_layer(layer, |renderer| {
                        self.top.as_widget().draw(
                            top_tree, renderer, theme, style, top_layout, cursor, viewport,
                        );
                    });
                }
            }
        }

        fn operate(
            &mut self,
            tree: &mut Tree,
            layout: Layout<'_>,
            renderer: &Renderer,
            operation: &mut dyn operation::Operation,
        ) {
            // Reading order: the content, then its actions.
            let children = self
                .elements_mut()
                .zip(child_layouts(layout).zip(&mut tree.children));

            for (child, (layout, tree)) in children {
                child
                    .as_widget_mut()
                    .operate(tree, layout, renderer, operation);
            }
        }

        fn update(
            &mut self,
            tree: &mut Tree,
            event: &Event,
            layout: Layout<'_>,
            cursor: mouse::Cursor,
            renderer: &Renderer,
            clipboard: &mut dyn core::Clipboard,
            shell: &mut Shell<'_, Message>,
            viewport: &Rectangle,
        ) {
            if let Event::A11y(id, request) = event {
                use iced_accessibility::{
                    A11yId, IdEq,
                    accesskit::{Action, TreeId},
                };
                let target = A11yId::from(id.clone());
                if request.target_tree != TreeId::ROOT
                    || request.target_node != target.clone().into()
                {
                    return;
                }
                let branch = self
                    .elements()
                    .zip(child_layouts(layout).zip(&tree.children))
                    .position(|(child, (layout, tree))| {
                        let accessible = child.as_widget().a11y_nodes(layout, tree, cursor);
                        accessible
                            .root()
                            .iter()
                            .chain(accessible.children())
                            .any(|node| {
                                IdEq::eq(node.id(), &target)
                                    && node.node().supports_action(
                                        if request.action == Action::Blur {
                                            Action::Focus
                                        } else {
                                            request.action
                                        },
                                    )
                            })
                    });
                let Some(branch) = branch else { return };
                match request.action {
                    Action::Focus => {
                        let mut focus = operation::focusable::focus::<()>(id.clone());
                        self.operate(tree, layout, renderer, &mut focus);
                        let state = tree.state.downcast_mut::<State>();
                        state.is_top_focused = branch == 1;
                        state.is_base_focused = branch == 0 && self.reveal == Reveal::OnFocusWithin;
                    }
                    Action::Blur => {
                        let mut unfocus = operation::focusable::unfocus::<()>();
                        let child = self.elements_mut().nth(branch).unwrap();
                        child.as_widget_mut().operate(
                            &mut tree.children[branch],
                            child_layouts(layout).nth(branch).unwrap(),
                            renderer,
                            &mut unfocus,
                        );
                        let state = tree.state.downcast_mut::<State>();
                        if branch == 1 {
                            state.is_top_focused = false;
                        } else {
                            state.is_base_focused = false;
                        }
                    }
                    _ => {
                        let child = self.elements_mut().nth(branch).unwrap();
                        child.as_widget_mut().update(
                            &mut tree.children[branch],
                            event,
                            child_layouts(layout).nth(branch).unwrap(),
                            cursor,
                            renderer,
                            clipboard,
                            shell,
                            viewport,
                        );
                        return;
                    }
                }
                shell.capture_event();
                shell.request_redraw();
                return;
            }
            let mut children = child_layouts(layout).zip(&mut tree.children);
            let (base_layout, base_tree) = children.next().unwrap();
            let (top_layout, top_tree) = children.next().unwrap();

            let is_hovered = cursor.is_over(layout.bounds());

            if matches!(event, Event::Window(window::Event::RedrawRequested(_))) {
                let is_top_focused = holds_focus(&mut self.top, top_tree, top_layout, renderer);
                let is_base_focused = self.reveal == Reveal::OnFocusWithin
                    && holds_focus(&mut self.base, base_tree, base_layout, renderer);
                let state = tree.state.downcast_mut::<State>();
                state.is_top_focused = is_top_focused;
                state.is_base_focused = is_base_focused;
                state.is_hovered = is_hovered;
            } else if is_hovered != tree.state.downcast_ref::<State>().is_hovered {
                shell.request_redraw();
            }

            let is_visible =
                is_hovered || tree.state.downcast_ref::<State>().is_revealed(self.pinned);

            if matches!(
                event,
                Event::Keyboard(iced::keyboard::Event::KeyReleased { .. })
                    | Event::Mouse(
                        mouse::Event::CursorMoved { .. } | mouse::Event::ButtonReleased(_)
                    )
            ) || is_visible
            {
                let redraw_request = shell.redraw_request();

                self.top.as_widget_mut().update(
                    top_tree, event, top_layout, cursor, renderer, clipboard, shell, viewport,
                );

                // Ignore redraw requests of invisible content
                if !is_visible {
                    Shell::replace_redraw_request(shell, redraw_request);
                }

                if shell.is_event_captured() {
                    return;
                }
            };

            self.base.as_widget_mut().update(
                base_tree,
                event,
                base_layout,
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
        }

        fn a11y_nodes(
            &self,
            layout: Layout<'_>,
            tree: &Tree,
            cursor: mouse::Cursor,
        ) -> iced_accessibility::A11yTree {
            use iced_accessibility::{A11yTree, accesskit::Action};
            // Hover hides a paint layer, not the controls' keyboard/AT reach.
            let mut accessible = A11yTree::join(
                self.elements()
                    .zip(child_layouts(layout).zip(&tree.children))
                    .map(|(child, (layout, tree))| {
                        child.as_widget().a11y_nodes(layout, tree, cursor)
                    }),
            );
            for node in accessible.root_mut() {
                if node.node().supports_action(Action::Focus) {
                    node.node_mut().add_action(Action::Blur);
                }
            }
            for node in accessible.children_mut() {
                if node.node().supports_action(Action::Focus) {
                    node.node_mut().add_action(Action::Blur);
                }
            }
            accessible
        }

        fn mouse_interaction(
            &self,
            tree: &Tree,
            layout: Layout<'_>,
            cursor: mouse::Cursor,
            viewport: &Rectangle,
            renderer: &Renderer,
        ) -> mouse::Interaction {
            self.elements()
                .rev()
                .zip(child_layouts(layout).rev().zip(tree.children.iter().rev()))
                .map(|(child, (layout, tree))| {
                    child
                        .as_widget()
                        .mouse_interaction(tree, layout, cursor, viewport, renderer)
                })
                .find(|&interaction| interaction != mouse::Interaction::None)
                .unwrap_or_default()
        }

        fn overlay<'b>(
            &'b mut self,
            tree: &'b mut core::widget::Tree,
            layout: core::Layout<'b>,
            renderer: &Renderer,
            viewport: &Rectangle,
            translation: iced::Vector,
        ) -> Option<core::overlay::Element<'b, Message, Theme, Renderer>> {
            let mut overlays = [&mut self.base, &mut self.top]
                .into_iter()
                .zip(child_layouts(layout).zip(tree.children.iter_mut()))
                .map(|(child, (layout, tree))| {
                    child
                        .as_widget_mut()
                        .overlay(tree, layout, renderer, viewport, translation)
                });

            if let Some(base_overlay) = overlays.next()? {
                return Some(base_overlay);
            }

            let top_overlay = overlays.next()?;
            tree.state.downcast_mut::<State>().is_top_overlay_active = top_overlay.is_some();

            top_overlay
        }
    }

    Element::new(Hover {
        base,
        top,
        pinned,
        fit,
        reveal,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::accessibility_probe::{Probe, headless_renderer};
    use iced::advanced::layout::{Layout, Limits};
    use iced::advanced::mouse;
    use iced::advanced::widget::Tree;
    use iced::{Point, Size, Vector};

    #[test]
    fn overlaid_actions_keep_their_message_scroll_offset_and_accessibility() {
        let mut element: Element<'_, (), cosmic::Theme, cosmic::Renderer> =
            over(Element::new(Probe), iced::widget::Space::new());
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &headless_renderer(),
            &Limits::new(Size::ZERO, Size::new(80.0, 40.0)),
        );
        // Laid out as iced's hover: the actions share the message's bounds.
        assert_eq!(node.size(), Size::new(80.0, 40.0));
        let node = node.move_to(Point::new(0.0, 100.0));
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&node).with_virtual_offset(Vector::new(0.0, 37.0)),
            &tree,
            mouse::Cursor::Unavailable,
        );
        let message = accessible
            .root()
            .iter()
            .chain(accessible.children())
            .find(|node| node.node().label() == Some("Retained child"))
            .expect("the message stays in the accessibility tree");
        // The probe reports window space, so it saw the scrollable's offset.
        assert_eq!(message.node().bounds().map(|bounds| bounds.y0), Some(63.0));
    }

    /// A `top` that counts how often it is drawn.
    struct Drawn(std::rc::Rc<std::cell::Cell<usize>>);

    impl<Message> Widget<Message, cosmic::Theme, cosmic::Renderer> for Drawn {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Fill, Length::Fill)
        }

        fn layout(
            &mut self,
            _tree: &mut Tree,
            _renderer: &cosmic::Renderer,
            limits: &Limits,
        ) -> iced::advanced::layout::Node {
            iced::advanced::layout::Node::new(limits.max())
        }

        fn draw(
            &self,
            _tree: &Tree,
            _renderer: &mut cosmic::Renderer,
            _theme: &cosmic::Theme,
            _style: &iced::advanced::renderer::Style,
            _layout: Layout<'_>,
            _cursor: mouse::Cursor,
            _viewport: &iced::Rectangle,
        ) {
            self.0.set(self.0.get() + 1);
        }
    }

    /// Whether `top` is drawn over a row control with the pointer away from
    /// it: while keyboard focus is on the control, and on the frame after
    /// focus leaves it.
    fn top_shows_for_keyboard_focus(
        wrap: fn(
            Element<'static, (), cosmic::Theme, cosmic::Renderer>,
            Element<'static, (), cosmic::Theme, cosmic::Renderer>,
        ) -> Element<'static, (), cosmic::Theme, cosmic::Renderer>,
    ) -> (bool, bool) {
        use iced::advanced::{Shell, clipboard, renderer, widget::operation};
        let drawn = std::rc::Rc::new(std::cell::Cell::new(0));
        let id = iced::advanced::widget::Id::new("opens-elsewhere-row");
        let row = cosmic::widget::button::custom(iced::widget::Space::new())
            .id(id.clone())
            .on_press(())
            .width(Length::Fill)
            .height(Length::Fill);
        let mut element = wrap(row.into(), Element::new(Drawn(drawn.clone())));
        let renderer = headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let viewport = iced::Rectangle::with_size(Size::new(200.0, 32.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, viewport.size()),
        );
        let layout = Layout::new(&node);
        let cursor = mouse::Cursor::Unavailable;
        let frame = |element: &mut Element<'static, (), _, _>,
                     tree: &mut Tree,
                     renderer: &mut cosmic::Renderer| {
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                tree,
                &iced::Event::Window(window::Event::RedrawRequested(std::time::Instant::now())),
                layout,
                cursor,
                renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            drawn.set(0);
            element.as_widget().draw(
                tree,
                renderer,
                &cosmic::Theme::dark(),
                &renderer::Style::default(),
                layout,
                cursor,
                &viewport,
            );
            drawn.get() > 0
        };
        // Neither hovered nor focused, nothing marks the row.
        let mut renderer = renderer;
        assert!(!frame(&mut element, &mut tree, &mut renderer));
        let mut focus_row = operation::focusable::focus::<()>(id);
        element
            .as_widget_mut()
            .operate(&mut tree, layout, &renderer, &mut focus_row);
        let focused = frame(&mut element, &mut tree, &mut renderer);
        let mut unfocus = operation::focusable::unfocus::<()>();
        element
            .as_widget_mut()
            .operate(&mut tree, layout, &renderer, &mut unfocus);
        (focused, frame(&mut element, &mut tree, &mut renderer))
    }

    #[test]
    fn a_row_shows_what_pressing_it_does_while_it_has_keyboard_focus() {
        // Shown while focus is on the row, and hidden again once it leaves.
        assert_eq!(top_shows_for_keyboard_focus(over), (true, false));
        // A message's own actions still wait for the pointer or their own
        // focus: finding focus in a whole message would cost every frame.
        assert_eq!(
            top_shows_for_keyboard_focus(|base, top| over_pinned(base, top, false)),
            (false, false)
        );
    }

    #[test]
    fn fitted_actions_keep_their_width_beside_a_shorter_message() {
        use iced::Alignment;
        use iced::widget::Space;
        let layout = |align: Alignment, base: f32| {
            let mut element: Element<'_, (), cosmic::Theme, cosmic::Renderer> = over_fitting(
                Space::new().width(base).height(40.0),
                Space::new().width(100.0).height(20.0),
                false,
                align,
            );
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &headless_renderer(),
                &Limits::new(Size::ZERO, Size::new(300.0, 400.0)),
            );
            let mut children = node.children().iter().map(|child| child.bounds());
            (
                node.size(),
                children.next().unwrap(),
                children.next().unwrap(),
            )
        };
        // A message narrower than its actions widens to them, no taller.
        let (size, base, top) = layout(Alignment::Start, 30.0);
        assert_eq!(size, Size::new(100.0, 40.0));
        assert_eq!((base.x, top.x, top.width), (0.0, 0.0, 100.0));
        // On the right, both keep to the right edge.
        let (size, base, top) = layout(Alignment::End, 30.0);
        assert_eq!(size.width, 100.0);
        assert_eq!((base.x, top.x), (70.0, 0.0));
        // A wider message is unchanged, its actions at its side.
        let (size, base, top) = layout(Alignment::End, 200.0);
        assert_eq!(size, Size::new(200.0, 40.0));
        assert_eq!((base.x, top.x), (0.0, 100.0));
    }
}
