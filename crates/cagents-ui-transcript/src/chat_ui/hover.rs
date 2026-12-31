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
use iced::{Element, Length, Size, Vector, window};
use std::cell::Cell;
use std::rc::Rc;

use cagents_ui_kit::input_trace::Press;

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
    hover(
        base.into(),
        top.into(),
        false,
        Fit::Within,
        Reveal::OnFocusWithin,
    )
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
    hover(
        base.into(),
        top.into(),
        pinned,
        Fit::Within,
        Reveal::OnFocusInTop,
    )
}

/// [`over`], whose `top` also shows while `pinned`, hovered or not, and while
/// keyboard focus is in `base` or `top`: for a short row or header whose
/// hover action should appear as soon as the row itself has focus.
pub fn over_within_pinned<'a, Message, Theme, Renderer>(
    base: impl Into<Element<'a, Message, Theme, Renderer>>,
    top: impl Into<Element<'a, Message, Theme, Renderer>>,
    pinned: bool,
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
        Fit::Within,
        Reveal::OnFocusWithin,
    )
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
        Fit::Natural(align_x),
        Reveal::OnFocusInTop,
    )
}

/// What a row and the actions over it share, for [`over_room`]: how much of
/// its words' cell the actions take, and where that cell is.
#[derive(Debug)]
pub struct Room {
    /// How far within the row the cell starts.
    start: f32,
    width: Cell<f32>,
    taken: Cell<f32>,
}

impl Room {
    /// In a cell that starts this far within its row, with `taken` of its end
    /// already kept free.
    pub fn new(start: f32, taken: f32) -> Rc<Self> {
        Rc::new(Self {
            start,
            width: Cell::new(0.0),
            taken: Cell::new(taken),
        })
    }

    pub fn start(&self) -> f32 {
        self.start
    }

    /// How much of the cell's end its words leave free.
    pub fn taken(&self) -> f32 {
        self.taken.get()
    }

    /// How wide the cell is, with what is taken of it.
    pub fn width(&self) -> f32 {
        self.width.get()
    }

    pub fn set_width(&self, width: f32) {
        self.width.set(width);
    }
}

/// [`over_pinned`] for a row that fades its words where they don't fit: `top`
/// goes at the end of the words' cell, and while it shows, the words end
/// before it. What follows the cell, such as a time, and the row itself stay
/// where they are.
pub fn over_room<'a, Message, Theme, Renderer>(
    base: impl Into<Element<'a, Message, Theme, Renderer>>,
    top: impl Into<Element<'a, Message, Theme, Renderer>>,
    room: Rc<Room>,
    pinned: bool,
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
        Fit::Room(room),
        Reveal::OnFocusInTop,
    )
}

/// Where [`over_under`] floats `top`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Place {
    /// Beneath `base`, at this part of its width.
    Beneath(iced::Alignment),
    /// Beneath `base`, with what `top` draws this far within its own start
    /// lined up with `base`'s. While that is out of view it is kept in view
    /// over `base`, and stands at the end there, where a line may be blank.
    BeneathStart(f32),
    /// Beside the last line of a `base` that leaves room for it in its row,
    /// and otherwise beneath its end. Neither covers the words read next.
    Beside,
    /// Before a `base` at the end of its row, level with its last line, which
    /// has this much blank beneath it. Where the row has no room there, it
    /// goes where it covers neither `base`'s words nor what follows.
    Before { foot: f32, otherwise: Otherwise },
}

/// Where [`Place::Before`] goes in a row with no room before `base`, this far
/// within `base`'s end.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Otherwise {
    /// Over the lower corner of a `base` whose last line is blank there.
    Corner(f32),
    /// Above it, or over its lower edge while there is no room in view: on
    /// the blank beneath its last line and the gap that follows.
    Above(f32),
}

impl From<iced::Alignment> for Place {
    fn from(align: iced::Alignment) -> Self {
        Self::Beneath(align)
    }
}

impl Place {
    /// How far beside `base` it stands, and how far below its last line it
    /// reaches there.
    const APART: f32 = 4.0;

    /// Whether `top`, `width` wide, goes beside `base`, on either side of it,
    /// in a row `room` wide.
    fn beside(self, base: Size, width: f32, room: f32) -> bool {
        matches!(self, Self::Beside | Self::Before { .. })
            && base.width + Self::APART + width <= room
    }

    /// Where `top` goes from `base`'s top left corner, `gap` from it beneath.
    fn at(self, base: Size, top: Size, gap: f32, room: f32) -> Vector {
        let beside = self.beside(base, top.width, room);
        let level = base.height + Self::APART - top.height;
        let x = match self {
            Self::Before { foot, .. } if beside => {
                return Vector::new(-Self::APART - top.width, level - foot);
            }
            Self::Before { otherwise, .. } => {
                let (within, y) = match otherwise {
                    Otherwise::Corner(within) => (within, base.height - top.height - Self::APART),
                    Otherwise::Above(within) => (within, -gap - top.height),
                };
                return Vector::new(base.width - top.width - within, y);
            }
            Self::Beside if beside => return Vector::new(base.width + Self::APART, level),
            Self::BeneathStart(inset) => -inset,
            Self::Beneath(iced::Alignment::Start) => 0.0,
            Self::Beneath(iced::Alignment::Center) => (base.width - top.width) / 2.0,
            Self::Beneath(iced::Alignment::End) | Self::Beside => base.width - top.width,
        };
        Vector::new(x, base.height + gap)
    }
}

/// Reveals `top` as a floating overlay at `place` by `base` on hover,
/// keyboard focus in `top`, or while `pinned` — without reserving any dead
/// vertical space under `base` or inflating inter-row gaps. It keeps out of
/// the way while a mouse button is held, as it is to select text.
///
/// `base` keeps its exact layout size so sibling rows flow with uniform
/// spacing. When revealed, `top` renders in Iced's overlay layer clipped to
/// the enclosing viewport, staying reachable as the pointer crosses the small
/// `gap` from `base` onto `top`.
pub fn over_under<'a, Message, Theme, Renderer>(
    base: impl Into<Element<'a, Message, Theme, Renderer>>,
    top: impl Into<Element<'a, Message, Theme, Renderer>>,
    pinned: bool,
    place: Place,
    gap: f32,
) -> Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: core::Renderer + 'a,
{
    hover_under(base.into(), top.into(), pinned, place, gap)
}

/// How `top` is laid out over `base`.
#[derive(Debug, Clone)]
enum Fit {
    /// Within `base`'s bounds, as iced does.
    Within,
    /// At its own width, both at this part of the wider of the two.
    Natural(iced::Alignment),
    /// At its own width in this room, which `base` makes for it.
    Room(Rc<Room>),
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
    fit: Fit,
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
        fit: Fit,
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
        /// `base`'s words end before `top`, for [`Fit::Room`].
        makes_room: bool,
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
            // The room is taken before `base` is laid out around it.
            let in_room = if let Fit::Room(room) = &self.fit {
                let top = self.top.as_widget_mut().layout(
                    &mut tree.children[1],
                    renderer,
                    &layout::Limits::new(Size::ZERO, limits.max()),
                );
                let makes_room = tree.state.downcast_ref::<State>().makes_room;
                room.taken
                    .set(if makes_room { top.size().width } else { 0.0 });
                Some((top, room))
            } else {
                None
            };
            let base = self
                .base
                .as_widget_mut()
                .layout(&mut tree.children[0], renderer, limits);
            if let Some((top, room)) = in_room {
                let x = (room.start + room.width.get() - top.size().width).max(0.0);
                return layout::Node::with_children(
                    base.size(),
                    vec![base, top.move_to(iced::Point::new(x, 0.0))],
                );
            }
            let align_x = match self.fit {
                Fit::Within => {
                    let top = self.top.as_widget_mut().layout(
                        &mut tree.children[1],
                        renderer,
                        &layout::Limits::new(Size::ZERO, base.size()),
                    );
                    return layout::Node::with_children(base.size(), vec![base, top]);
                }
                Fit::Room(_) => unreachable!("laid out above"),
                Fit::Natural(align_x) => align_x,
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

            let state = tree.state.downcast_mut::<State>();
            let is_visible = is_hovered || state.is_revealed(self.pinned);
            if matches!(self.fit, Fit::Room(_)) && is_visible != state.makes_room {
                state.makes_room = is_visible;
                shell.invalidate_layout();
            }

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

fn hover_under<'a, Message, Theme, Renderer>(
    base: Element<'a, Message, Theme, Renderer>,
    top: Element<'a, Message, Theme, Renderer>,
    pinned: bool,
    place: Place,
    gap: f32,
) -> Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: core::Renderer + 'a,
{
    use iced::advanced::Shell;
    use iced::advanced::layout::{self, Layout};
    use iced::advanced::mouse;
    use iced::advanced::overlay;
    use iced::advanced::renderer;
    use iced::advanced::widget::tree::{self, Tree};
    use iced::{Event, Point, Rectangle, Size, Vector};

    struct HoverUnder<'a, Message, Theme, Renderer> {
        base: Element<'a, Message, Theme, Renderer>,
        top: Element<'a, Message, Theme, Renderer>,
        pinned: bool,
        place: Place,
        gap: f32,
    }

    #[derive(Default)]
    struct UnderState {
        is_base_hovered: bool,
        is_top_hovered: bool,
        is_top_focused: bool,
        is_top_overlay_active: bool,
        /// A mouse button that went down elsewhere than on `top`, and is held.
        held: Option<Press>,
        /// One went down on `top`.
        is_top_pressed: bool,
        /// Where the pointer last was over `base`.
        left_base_at: Option<Point>,
        max_width: f32,
    }

    /// How far above or below `top` a way to it may lead, as no hand goes
    /// quite straight.
    const ASTRAY: f32 = 8.0;

    /// Whether the pointer, last over `base` at `from`, is at `at` on its way
    /// to `top`.
    fn is_on_the_way(from: Point, at: Point, top: Rectangle) -> bool {
        // The part of the line on from `at`, in steps of what it has come,
        // that is within `top`'s sides, and then within its height as well.
        let mut on = 0.0..f32::INFINITY;
        for (step, at, start, end) in [
            (at.x - from.x, at.x, top.x, top.x + top.width),
            (
                at.y - from.y,
                at.y,
                top.y - ASTRAY,
                top.y + top.height + ASTRAY,
            ),
        ] {
            if step == 0.0 {
                if at < start || at > end {
                    return false;
                }
                continue;
            }
            let (one, other) = ((start - at) / step, (end - at) / step);
            on = on.start.max(one.min(other))..on.end.min(one.max(other));
        }
        on.start <= on.end
    }

    impl UnderState {
        fn is_revealed(&self, pinned: bool) -> bool {
            pinned
                || self.is_top_focused
                || self.is_top_overlay_active
                || (self.held.is_none() && (self.is_base_hovered || self.is_top_hovered))
        }
    }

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

    fn child_layouts<'b>(
        layout: Layout<'b>,
    ) -> impl DoubleEndedIterator<Item = Layout<'b>> + ExactSizeIterator {
        layout
            .children()
            .map(move |child| child.with_virtual_offset(layout.virtual_offset()))
    }

    impl<'a, Message, Theme, Renderer> HoverUnder<'a, Message, Theme, Renderer> {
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

    struct UnderOverlay<'b, 'a, Message, Theme, Renderer> {
        top: &'b mut Element<'a, Message, Theme, Renderer>,
        tree: &'b mut Tree,
        state: &'b mut UnderState,
        anchor: Rectangle,
        clip: Rectangle,
        place: Place,
        gap: f32,
        max_width: f32,
    }

    impl<Message, Theme, Renderer> overlay::Overlay<Message, Theme, Renderer>
        for UnderOverlay<'_, '_, Message, Theme, Renderer>
    where
        Renderer: core::Renderer,
    {
        fn layout(&mut self, renderer: &Renderer, bounds: Size) -> layout::Node {
            let max_w = self.max_width.max(self.anchor.width).min(bounds.width);
            let node = self.top.as_widget_mut().layout(
                self.tree,
                renderer,
                &layout::Limits::new(Size::ZERO, Size::new(max_w, bounds.height)),
            );
            let size = node.size();
            let raw = self.anchor.position()
                + self
                    .place
                    .at(self.anchor.size(), size, self.gap, self.max_width);
            let min_x = self.clip.x;
            let max_x = (self.clip.x + self.clip.width - size.width).max(min_x);
            let clip_bottom = self.clip.y + self.clip.height;
            let is_above = raw.y + size.height <= self.anchor.y;
            let raw = match self.place {
                Place::Before { foot, .. } if is_above && raw.y < self.clip.y => {
                    Point::new(raw.x, self.anchor.y + self.anchor.height - foot)
                }
                _ => raw,
            };
            let (x, y) = if raw.y + size.height <= clip_bottom {
                (raw.x, raw.y)
            } else {
                let x = match self.place {
                    Place::BeneathStart(_) => self.anchor.x + self.anchor.width - size.width,
                    Place::Beneath(_) | Place::Beside | Place::Before { .. } => raw.x,
                };
                (x, (clip_bottom - size.height).max(self.anchor.y))
            };
            node.move_to(Point::new(x.clamp(min_x, max_x), y))
        }

        fn draw(
            &self,
            renderer: &mut Renderer,
            theme: &Theme,
            style: &renderer::Style,
            layout: Layout<'_>,
            cursor: mouse::Cursor,
        ) {
            let bounds = layout.bounds();
            let Some(clip) = cagents_ui_kit::ui_controls::ring_clip(bounds, &self.clip) else {
                return;
            };
            renderer.with_layer(clip, |renderer| {
                self.top.as_widget().draw(
                    self.tree, renderer, theme, style, layout, cursor, &self.clip,
                );
            });
        }

        // No `operate`: `HoverUnder` reports `top` in its place in the
        // conversation, shown or not. Reported from here too, it would be two
        // stops with one focus, and Shift+Tab would never leave it.

        fn update(
            &mut self,
            event: &Event,
            layout: Layout<'_>,
            cursor: mouse::Cursor,
            renderer: &Renderer,
            clipboard: &mut dyn core::Clipboard,
            shell: &mut Shell<'_, Message>,
        ) {
            let bounds = layout.bounds();
            // Bridge the tiny gap between `base`'s edge and `top` so moving
            // the pointer straight onto Copy never drops hover. Beside, that
            // is from any of `base`'s lines, across its own row's empty end.
            let beside = self
                .place
                .beside(self.anchor.size(), bounds.width, self.max_width);
            let bridge = if beside {
                let top = self.anchor.y.min(bounds.y);
                Rectangle {
                    x: match self.place {
                        Place::Before { .. } => bounds.x,
                        _ => bounds.x - Place::APART,
                    },
                    y: top,
                    width: bounds.width + Place::APART,
                    height: bounds.y + bounds.height - top,
                }
            } else {
                let (top, bottom) = (bounds.y, bounds.y + bounds.height);
                let y = top.min(self.anchor.y + self.anchor.height);
                Rectangle {
                    y,
                    height: bottom.max(self.anchor.y) - y,
                    ..bounds
                }
            };
            if let Some(at) = cursor.position_over(self.anchor) {
                self.state.left_base_at = Some(at);
            }
            // Beneath one end, they are also on the way from the other.
            let on_the_way = self
                .state
                .left_base_at
                .zip(cursor.position())
                .is_some_and(|(from, at)| is_on_the_way(from, at, bounds));
            let over_top = cursor.is_over(bounds)
                || ((self.state.is_base_hovered || self.state.is_top_hovered)
                    && (on_the_way || cursor.is_over(bridge)));
            if over_top != self.state.is_top_hovered {
                self.state.is_top_hovered = over_top;
                shell.request_redraw();
            }
            if matches!(event, Event::Window(window::Event::RedrawRequested(_))) {
                self.state.is_top_focused = holds_focus(self.top, self.tree, layout, renderer);
            }
            self.top.as_widget_mut().update(
                self.tree, event, layout, cursor, renderer, clipboard, shell, &self.clip,
            );
            // Swallow pointer presses on the floating pill so they never fall
            // through to a sibling row beneath it. The end of a press begun
            // elsewhere is that row's, which may be selecting text.
            let over = cursor.is_over(bounds);
            let swallows = match event {
                Event::Mouse(mouse::Event::ButtonPressed(_)) => {
                    self.state.is_top_pressed = over;
                    over
                }
                Event::Mouse(mouse::Event::ButtonReleased(_)) => {
                    std::mem::take(&mut self.state.is_top_pressed) && over
                }
                _ => false,
            };
            if swallows {
                shell.capture_event();
            }
        }

        fn mouse_interaction(
            &self,
            layout: Layout<'_>,
            cursor: mouse::Cursor,
            renderer: &Renderer,
        ) -> mouse::Interaction {
            if !cursor.is_over(layout.bounds()) {
                return mouse::Interaction::None;
            }
            self.top
                .as_widget()
                .mouse_interaction(self.tree, layout, cursor, &self.clip, renderer)
        }

        fn overlay<'c>(
            &'c mut self,
            layout: Layout<'c>,
            renderer: &Renderer,
        ) -> Option<overlay::Element<'c, Message, Theme, Renderer>> {
            let nested = self.top.as_widget_mut().overlay(
                self.tree,
                layout,
                renderer,
                &self.clip,
                Vector::ZERO,
            );
            self.state.is_top_overlay_active = nested.is_some();
            nested
        }

        fn is_passing(&self) -> bool {
            !self.state.is_top_pressed && !self.state.is_top_overlay_active
        }
    }

    impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer>
        for HoverUnder<'_, Message, Theme, Renderer>
    where
        Renderer: core::Renderer,
    {
        fn tag(&self) -> tree::Tag {
            tree::Tag::of::<UnderState>()
        }

        fn state(&self) -> tree::State {
            tree::State::new(UnderState::default())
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
            let max_width = limits.max().width;
            tree.state.downcast_mut::<UnderState>().max_width = max_width;
            let top = self.top.as_widget_mut().layout(
                &mut tree.children[1],
                renderer,
                &layout::Limits::new(Size::ZERO, Size::new(max_width, f32::INFINITY)),
            );
            let base_size = base.size();
            let place = self.place.at(base_size, top.size(), self.gap, max_width);
            let top = top.move_to(Point::ORIGIN + place);
            // Report strictly `base`'s own size so inter-row spacing stays even.
            layout::Node::with_children(base_size, vec![base, top])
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
            if layout.bounds().intersection(viewport).is_some() {
                let base_layout = child_layouts(layout).next().unwrap();
                self.base.as_widget().draw(
                    &tree.children[0],
                    renderer,
                    theme,
                    style,
                    base_layout,
                    cursor,
                    viewport,
                );
            }
        }

        fn operate(
            &mut self,
            tree: &mut Tree,
            layout: Layout<'_>,
            renderer: &Renderer,
            operation: &mut dyn operation::Operation,
        ) {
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
                        tree.state.downcast_mut::<UnderState>().is_top_focused = branch == 1;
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
                        if branch == 1 {
                            tree.state.downcast_mut::<UnderState>().is_top_focused = false;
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
            let over_base = cursor.is_over(layout.bounds());
            let state = tree.state.downcast_mut::<UnderState>();
            if matches!(event, Event::Window(window::Event::RedrawRequested(_))) {
                state.is_top_focused = holds_focus(&mut self.top, top_tree, top_layout, renderer);
                state.is_base_hovered = over_base;
            } else if over_base != state.is_base_hovered {
                state.is_base_hovered = over_base;
                shell.request_redraw();
            }
            // `top` takes the presses on it for itself while it shows. A press
            // that moves or leaves the window ends without a release, and the
            // release of any other may go elsewhere.
            let held = match event {
                Event::Mouse(mouse::Event::ButtonPressed(button)) => Some(Press::begin(*button)),
                Event::Mouse(mouse::Event::ButtonReleased(_) | mouse::Event::CursorLeft)
                | Event::Window(window::Event::Unfocused) => None,
                _ => state.held.filter(|press| !press.has_ended()),
            };
            if held != state.held {
                state.held = held;
                if over_base {
                    shell.request_redraw();
                }
            }
            // Keyboard events reach a focused `top` even before an overlay pass
            // mounts `UnderOverlay`; mouse events are owned strictly by
            // `UnderOverlay` while revealed so an invisible pill never steals
            // clicks from the row below.
            if state.is_top_focused && matches!(event, Event::Keyboard(_)) {
                self.top.as_widget_mut().update(
                    top_tree, event, top_layout, cursor, renderer, clipboard, shell, viewport,
                );
                if shell.is_event_captured() {
                    return;
                }
            }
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
            let base_layout = child_layouts(layout).next().unwrap();
            self.base.as_widget().mouse_interaction(
                &tree.children[0],
                base_layout,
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
            let mut children = child_layouts(layout).zip(tree.children.iter_mut());
            let (base_layout, base_tree) = children.next().unwrap();
            let (_, top_tree) = children.next().unwrap();
            let base_overlay = self.base.as_widget_mut().overlay(
                base_tree,
                base_layout,
                renderer,
                viewport,
                translation,
            );
            let state = tree.state.downcast_mut::<UnderState>();
            let anchor = layout.bounds() + translation;
            let visible = state.is_revealed(self.pinned) && anchor.intersection(viewport).is_some();
            if !visible {
                state.is_top_hovered = false;
                state.is_top_overlay_active = false;
                return base_overlay;
            }
            let max_width = state.max_width;
            let under_overlay = overlay::Element::new(Box::new(UnderOverlay {
                top: &mut self.top,
                tree: top_tree,
                state,
                anchor,
                clip: *viewport,
                place: self.place,
                gap: self.gap,
                max_width,
            }));
            match base_overlay {
                Some(base_overlay) => {
                    Some(overlay::Group::with_children(vec![base_overlay, under_overlay]).overlay())
                }
                None => Some(under_overlay),
            }
        }
    }

    Element::new(HoverUnder {
        base,
        top,
        pinned,
        place,
        gap,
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
        assert_eq!(
            top_shows_for_keyboard_focus(|base, top| over_within_pinned(base, top, false)),
            (true, false)
        );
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

    /// Two messages one above the other, the pointer going from the first to
    /// the second between two frames, so the second's actions show in the
    /// frame whose update laid out the first's.
    #[test]
    fn the_actions_the_pointer_moves_to_are_laid_out_as_themselves() {
        use iced::advanced::{clipboard, renderer};
        use iced::runtime::{UserInterface, user_interface::Cache};
        use iced::widget::{Space, column};

        type Placed = std::rc::Rc<std::cell::Cell<Option<iced::Rectangle>>>;

        /// Records where it is drawn, or reached by an operation.
        struct Records(Placed);
        impl Widget<(), cosmic::Theme, cosmic::Renderer> for Records {
            fn size(&self) -> Size<Length> {
                Size::new(Length::Fixed(20.0), Length::Fixed(20.0))
            }

            fn layout(
                &mut self,
                _tree: &mut Tree,
                _renderer: &cosmic::Renderer,
                _limits: &Limits,
            ) -> iced::advanced::layout::Node {
                iced::advanced::layout::Node::new(Size::new(20.0, 20.0))
            }

            fn operate(
                &mut self,
                _tree: &mut Tree,
                layout: Layout<'_>,
                _renderer: &cosmic::Renderer,
                _operation: &mut dyn operation::Operation,
            ) {
                self.0.set(Some(layout.bounds()));
            }

            fn draw(
                &self,
                _tree: &Tree,
                _renderer: &mut cosmic::Renderer,
                _theme: &cosmic::Theme,
                _style: &renderer::Style,
                layout: Layout<'_>,
                _cursor: mouse::Cursor,
                _viewport: &iced::Rectangle,
            ) {
                self.0.set(Some(layout.bounds()));
            }
        }

        type Actions = Element<'static, (), cosmic::Theme, cosmic::Renderer>;
        // The first's actions have no child for the second's to take. A
        // container that got a layout with no room would skip drawing and
        // still look for its child to raise an overlay.
        type Shape = (&'static str, fn() -> Actions, fn(Records) -> Actions);
        let shapes: [Shape; 2] = [
            (
                "a button",
                || Space::new().width(60.0).height(24.0).into(),
                |records| {
                    cosmic::widget::button::custom(Element::new(records))
                        .on_press(())
                        .into()
                },
            ),
            (
                "a container",
                || Space::new().into(),
                |records| cosmic::widget::container(Element::new(records)).into(),
            ),
        ];

        for ((shape, first, second), draws) in shapes
            .into_iter()
            .flat_map(|shape| [(shape, true), (shape, false)])
        {
            let placed = Placed::default();
            let message = |top: Actions| {
                over_under(
                    Space::new().width(200.0).height(40.0),
                    top,
                    false,
                    Place::Beneath(iced::Alignment::Start),
                    4.0,
                )
            };
            let mut renderer = headless_renderer();
            let mut ui = UserInterface::build(
                column![message(first()), message(second(Records(placed.clone())))].spacing(100.0),
                Size::new(400.0, 400.0),
                Cache::new(),
                &mut renderer,
            );
            let mut cursor = mouse::Cursor::Unavailable;
            // The first message's actions are raised, laid out and shown, and
            // then the pointer is over the second.
            for y in [20.0, 20.0, 160.0] {
                cursor = mouse::Cursor::Available(Point::new(20.0, y));
                let _ = ui.update(
                    &[iced::Event::Window(window::Event::RedrawRequested(
                        std::time::Instant::now(),
                    ))],
                    cursor,
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut Vec::new(),
                );
            }
            placed.set(None);
            if draws {
                ui.draw(
                    &mut renderer,
                    &cosmic::Theme::dark(),
                    &renderer::Style::default(),
                    cursor,
                );
            } else {
                let mut focused = operation::focusable::count();
                ui.operate(&renderer, &mut operation::black_box(&mut focused));
            }
            let bounds = placed.get().expect("the second's actions are reached");
            // Beneath the second message, which ends at 180.
            assert!(bounds.y >= 184.0, "{shape}, draws: {draws}, at {bounds:?}");
        }
    }

    /// A frame can carry the pointer's new place before its own event does,
    /// and scrolling brings a message to a pointer that never moves. Nothing
    /// else asks for a frame in a chat at rest, so the one that first finds
    /// the pointer over a message, or the keyboard in its actions, shows
    /// them, and asks for no other.
    #[test]
    fn actions_show_in_the_frame_that_first_finds_them_wanted() {
        use iced::advanced::{clipboard, renderer, widget::Id};
        use iced::runtime::{
            UserInterface,
            user_interface::{Cache, State},
        };
        use iced::widget::{Space, stack};

        let over_message = mouse::Cursor::Available(Point::new(20.0, 20.0));
        for (wanted, cursor, focus) in [
            ("the pointer", over_message, false),
            ("the keyboard", mouse::Cursor::Unavailable, true),
        ] {
            let drawn = std::rc::Rc::new(std::cell::Cell::new(0));
            let copy = Id::new("copy");
            let mut renderer = headless_renderer();
            let button = cosmic::widget::button::custom(Space::new())
                .id(copy.clone())
                .on_press(());
            let mut ui = UserInterface::build(
                over_under(
                    Space::new().width(350.0).height(40.0),
                    iced::widget::container(stack![button, Element::new(Drawn(drawn.clone()))])
                        .width(100.0)
                        .height(24.0),
                    false,
                    Place::Beside,
                    4.0,
                ),
                Size::new(400.0, 400.0),
                Cache::new(),
                &mut renderer,
            );
            if focus {
                ui.operate(&renderer, &mut operation::focusable::focus::<()>(copy));
            }
            let mut tell = |event, renderer: &mut cosmic::Renderer| {
                let (state, _) = ui.update(
                    &[event],
                    cursor,
                    renderer,
                    &mut clipboard::Null,
                    &mut Vec::new(),
                );
                drawn.set(0);
                ui.draw(
                    renderer,
                    &cosmic::Theme::dark(),
                    &renderer::Style::default(),
                    cursor,
                );
                let State::Updated { redraw_request, .. } = state else {
                    panic!("the interface is still the one it was built as");
                };
                (redraw_request, drawn.get() > 0)
            };
            let frame =
                || iced::Event::Window(window::Event::RedrawRequested(std::time::Instant::now()));
            let (asked, shown) = tell(frame(), &mut renderer);
            assert!(shown, "{wanted} brings the actions up");
            assert_eq!(asked, window::RedrawRequest::Wait, "{wanted} is settled");
        }
    }

    /// The actions show while they have the keyboard, so a frame after focus
    /// moves to them they are both laid out in the row and raised over it.
    /// Tab counts them once, or it comes back to them instead of moving on.
    #[test]
    fn shown_actions_are_one_stop_between_their_message_and_the_next_control() {
        use iced::advanced::widget::{Id, Operation};
        use iced::runtime::{UserInterface, user_interface::Cache};
        use iced::widget::{Space, column};

        type Ui<'a> = UserInterface<'a, (), cosmic::Theme, cosmic::Renderer>;

        /// Every focusable that has the keyboard, by its ID.
        #[derive(Default)]
        struct Focused(Vec<Option<Id>>);
        impl Operation for Focused {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn focusable(
                &mut self,
                id: Option<&Id>,
                _bounds: iced::Rectangle,
                state: &mut dyn operation::Focusable,
            ) {
                if state.is_focused() {
                    self.0.push(id.cloned());
                }
            }
        }

        /// Moves focus as the app does, then draws a frame.
        fn step(ui: &mut Ui<'_>, renderer: &mut cosmic::Renderer, walk: Box<dyn Operation>) {
            let mut walk = walk;
            loop {
                ui.operate(renderer, walk.as_mut());
                match walk.finish() {
                    operation::Outcome::Chain(next) => walk = next,
                    _ => break,
                }
            }
            let _ = ui.update(
                &[iced::Event::Window(window::Event::RedrawRequested(
                    std::time::Instant::now(),
                ))],
                mouse::Cursor::Unavailable,
                renderer,
                &mut iced::advanced::clipboard::Null,
                &mut Vec::new(),
            );
        }
        fn focused(ui: &mut Ui<'_>, renderer: &cosmic::Renderer) -> Vec<Option<Id>> {
            let mut focused = Focused::default();
            ui.operate(renderer, &mut focused);
            focused.0
        }

        let [before, message, actions, after] =
            ["before", "message", "actions", "after"].map(Id::new);
        let button = |id: &Id| {
            cosmic::widget::button::custom(Space::new().width(20.0).height(20.0))
                .id(id.clone())
                .on_press(())
        };
        let mut renderer = headless_renderer();
        let mut ui: Ui<'_> = UserInterface::build(
            column![
                button(&before),
                over_under(
                    button(&message),
                    button(&actions),
                    false,
                    Place::Beneath(iced::Alignment::Start),
                    4.0,
                ),
                button(&after),
            ],
            Size::new(400.0, 400.0),
            Cache::new(),
            &mut renderer,
        );

        let to_actions = || Box::new(operation::focusable::focus::<()>(actions.clone()));
        step(&mut ui, &mut renderer, to_actions());
        assert_eq!(focused(&mut ui, &renderer), [Some(actions.clone())]);
        let mut count = operation::focusable::count();
        ui.operate(&renderer, &mut operation::black_box(&mut count));
        let operation::Outcome::Some(count) = count.finish() else {
            panic!("a count");
        };
        assert_eq!((count.focused, count.total), (Some(2), 4));

        step(
            &mut ui,
            &mut renderer,
            Box::new(operation::focusable::focus_previous::<()>()),
        );
        assert_eq!(focused(&mut ui, &renderer), [Some(message)], "Shift+Tab");
        step(&mut ui, &mut renderer, to_actions());
        step(
            &mut ui,
            &mut renderer,
            Box::new(operation::focusable::focus_next::<()>()),
        );
        assert_eq!(focused(&mut ui, &renderer), [Some(after)], "Tab");
    }

    #[test]
    fn under_overlay_preserves_base_height_and_only_reveals_when_hovered_or_pinned() {
        use iced::Alignment;
        use iced::widget::Space;

        let mut element: Element<'_, (), cosmic::Theme, cosmic::Renderer> = over_under(
            Space::new().width(200.0).height(40.0),
            Space::new().width(100.0).height(24.0),
            false,
            Place::Beneath(Alignment::Start),
            4.0,
        );
        let renderer = headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let viewport = iced::Rectangle::with_size(Size::new(400.0, 400.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, viewport.size()),
        );
        // Zero reserved dead vertical space beneath `base`.
        assert_eq!(node.size(), Size::new(200.0, 40.0));
        // Not hovered or pinned -> no overlay is active.
        assert!(
            element
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .is_none()
        );
        // Hovering `base` reveals the overlay right beneath `base`.
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &iced::Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(20.0, 20.0),
            }),
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(20.0, 20.0)),
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut iced::advanced::Shell::new(&mut messages),
            &viewport,
        );
        let mut overlay = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("hovered base reveals under-overlay");
        let overlay_node = overlay.as_overlay_mut().layout(&renderer, viewport.size());
        assert_eq!(
            overlay_node.bounds(),
            iced::Rectangle {
                x: 0.0,
                y: 44.0,
                width: 100.0,
                height: 24.0,
            }
        );
    }

    /// Held at the edge while the message's end is below it, the actions lie
    /// over its words, so they leave the start of the line readable.
    #[test]
    fn actions_held_in_view_keep_off_the_start_of_the_line() {
        use iced::widget::Space;

        let mut element: Element<'_, (), cosmic::Theme, cosmic::Renderer> = over_under(
            Space::new().width(200.0).height(100.0),
            Space::new().width(80.0).height(24.0),
            true,
            Place::BeneathStart(10.0),
            2.0,
        );
        let renderer = headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let window = Size::new(400.0, 400.0);
        let node =
            element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &Limits::new(Size::ZERO, window));
        for (shown, expected) in [
            (400.0, Point::new(0.0, 102.0)),
            (60.0, Point::new(120.0, 36.0)),
        ] {
            let viewport = iced::Rectangle::with_size(Size::new(400.0, shown));
            let mut overlay = element
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .expect("pinned actions show");
            let placed = overlay.as_overlay_mut().layout(&renderer, window);
            assert_eq!(placed.bounds().position(), expected, "{shown} in view");
        }
    }

    /// Beside a message that leaves room in its row, on its last line, where
    /// the pointer gets to them without leaving; beneath the end of another.
    #[test]
    fn actions_stand_beside_a_short_message() {
        let actions = Size::new(100.0, 24.0);
        let at =
            |width, height, room| Place::Beside.at(Size::new(width, height), actions, 2.0, room);
        assert_eq!(at(60.0, 20.0, 400.0), Vector::new(64.0, 0.0));
        assert_eq!(at(296.0, 60.0, 400.0), Vector::new(300.0, 40.0));
        assert_eq!(at(297.0, 60.0, 400.0), Vector::new(197.0, 62.0));
        assert_eq!(
            Place::Beneath(iced::Alignment::Start).at(Size::new(60.0, 20.0), actions, 2.0, 400.0),
            Vector::new(0.0, 22.0)
        );
        assert_eq!(
            Place::BeneathStart(10.0).at(Size::new(60.0, 20.0), actions, 2.0, 400.0),
            Vector::new(-10.0, 22.0)
        );
    }

    /// Before a message at the end of its row, level with its last line, or
    /// within its lower corner where there is no room: never on what follows.
    #[test]
    fn actions_stand_before_a_message_at_the_end_of_its_row() {
        let actions = Size::new(100.0, 24.0);
        let at = |width, height, otherwise| {
            Place::Before {
                foot: 8.0,
                otherwise,
            }
            .at(Size::new(width, height), actions, 2.0, 400.0)
        };
        for otherwise in [Otherwise::Corner(28.0), Otherwise::Above(34.0)] {
            assert_eq!(at(60.0, 36.0, otherwise), Vector::new(-104.0, 8.0));
            assert_eq!(at(296.0, 90.0, otherwise), Vector::new(-104.0, 62.0));
        }
        // With no room before it: over its blank corner, or clear of it.
        let corner = Otherwise::Corner(28.0);
        assert_eq!(at(297.0, 90.0, corner), Vector::new(169.0, 62.0));
        assert_eq!(at(400.0, 90.0, corner), Vector::new(272.0, 62.0));
        let above = Otherwise::Above(34.0);
        assert_eq!(at(297.0, 90.0, above), Vector::new(163.0, -26.0));
        assert_eq!(at(400.0, 36.0, above), Vector::new(266.0, -26.0));
    }

    /// While they show, the actions of a row take their room from its words'
    /// cell before the row is laid out, and stand at the end of that cell. The
    /// row keeps its size.
    #[test]
    fn a_row_makes_room_for_its_actions_among_its_words() {
        use iced::widget::Space;

        /// The words' cell: what is left of the row before 60 px of time.
        struct Words(Rc<Room>);
        impl Widget<(), cosmic::Theme, cosmic::Renderer> for Words {
            fn size(&self) -> Size<iced::Length> {
                Size::new(iced::Length::Fill, iced::Length::Fixed(20.0))
            }
            fn layout(
                &mut self,
                _: &mut Tree,
                _: &cosmic::Renderer,
                limits: &Limits,
            ) -> iced::advanced::layout::Node {
                self.0.set_width(limits.max().width - self.0.start() - 60.0);
                iced::advanced::layout::Node::new(Size::new(limits.max().width, 20.0))
            }
            fn draw(
                &self,
                _: &Tree,
                _: &mut cosmic::Renderer,
                _: &cosmic::Theme,
                _: &iced::advanced::renderer::Style,
                _: Layout<'_>,
                _: mouse::Cursor,
                _: &iced::Rectangle,
            ) {
            }
        }

        let renderer = headless_renderer();
        let viewport = iced::Rectangle::with_size(Size::new(400.0, 400.0));
        let limits = Limits::new(Size::ZERO, viewport.size());
        let room = Room::new(30.0, 0.0);
        let mut element: Element<'_, (), cosmic::Theme, cosmic::Renderer> = over_room(
            Element::new(Words(room.clone())),
            Space::new().width(100.0).height(20.0),
            room.clone(),
            false,
        );
        let mut tree = Tree::new(element.as_widget());
        let mut node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        for (y, shown) in [(300.0, false), (10.0, true), (12.0, true), (300.0, false)] {
            let position = Point::new(50.0, y);
            let mut messages = Vec::new();
            let mut shell = iced::advanced::Shell::new(&mut messages);
            let was = room.taken() > 0.0;
            element.as_widget_mut().update(
                &mut tree,
                &iced::Event::Mouse(mouse::Event::CursorMoved { position }),
                Layout::new(&node),
                mouse::Cursor::Available(position),
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut shell,
                &viewport,
            );
            // Moving along the row lays nothing out again.
            assert_eq!(shell.is_layout_invalid(), shown != was, "at {y}");
            node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            assert_eq!(room.taken(), if shown { 100.0 } else { 0.0 }, "at {y}");
            assert_eq!(node.size(), Size::new(400.0, 20.0));
            assert_eq!(node.children()[1].bounds().x, 240.0);
        }
    }

    /// With no room above it in view, the actions go over the message's lower
    /// edge, not over what follows it.
    #[test]
    fn actions_with_no_room_above_go_over_the_lower_edge() {
        use iced::widget::Space;

        let place = Place::Before {
            foot: 8.0,
            otherwise: Otherwise::Above(34.0),
        };
        let mut element: Element<'_, (), cosmic::Theme, cosmic::Renderer> = over_under(
            Space::new().width(350.0).height(40.0),
            Space::new().width(100.0).height(24.0),
            true,
            place,
            2.0,
        );
        let renderer = headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let window = Size::new(400.0, 400.0);
        let node =
            element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &Limits::new(Size::ZERO, window));
        for (down, expected) in [(60.0, 34.0), (26.0, 0.0), (25.0, 57.0), (0.0, 32.0)] {
            let mut overlay = element
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::with_offset(Vector::new(50.0, down), &node),
                    &renderer,
                    &iced::Rectangle::with_size(window),
                    Vector::ZERO,
                )
                .expect("pinned actions show");
            let placed = overlay.as_overlay_mut().layout(&renderer, window);
            assert_eq!(
                placed.bounds().position(),
                Point::new(266.0, expected),
                "{down} down"
            );
        }
    }

    /// A selection can come to a message only drawn since the button went
    /// down. Letting go over its actions still ends it.
    #[test]
    fn actions_take_only_the_end_of_their_own_press() {
        use iced::widget::Space;

        let mut element: Element<'_, (), cosmic::Theme, cosmic::Renderer> = over_under(
            Space::new().width(60.0).height(20.0),
            Space::new().width(100.0).height(24.0),
            false,
            Place::Beside,
            4.0,
        );
        let renderer = headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let viewport = iced::Rectangle::with_size(Size::new(400.0, 400.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, viewport.size()),
        );
        let position = Point::new(20.0, 10.0);
        element.as_widget_mut().update(
            &mut tree,
            &iced::Event::Mouse(mouse::Event::CursorMoved { position }),
            Layout::new(&node),
            mouse::Cursor::Available(position),
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut iced::advanced::Shell::new(&mut Vec::new()),
            &viewport,
        );
        let mut overlay = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("the message is under the pointer");
        let overlay = overlay.as_overlay_mut();
        let actions = overlay.layout(&renderer, viewport.size());
        let button = mouse::Button::Left;
        for (event, taken) in [
            (mouse::Event::ButtonReleased(button), false),
            (mouse::Event::ButtonPressed(button), true),
            (mouse::Event::ButtonReleased(button), true),
        ] {
            let mut messages = Vec::new();
            let mut shell = iced::advanced::Shell::new(&mut messages);
            overlay.update(
                &iced::Event::Mouse(event),
                Layout::new(&actions),
                mouse::Cursor::Available(actions.bounds().center()),
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut shell,
            );
            assert_eq!(shell.is_event_captured(), taken, "{event:?}");
        }
    }

    /// Actions beneath a message are there for the pointer, and leave what
    /// they cover to be selected while a button is held.
    #[test]
    fn floating_actions_make_way_for_a_selection() {
        use iced::widget::Space;

        let mut element: Element<'_, (), cosmic::Theme, cosmic::Renderer> = over_under(
            Space::new().width(350.0).height(40.0),
            Space::new().width(100.0).height(24.0),
            false,
            Place::Beside,
            4.0,
        );
        let renderer = headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let viewport = iced::Rectangle::with_size(Size::new(400.0, 400.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, viewport.size()),
        );
        assert_eq!(node.size(), Size::new(350.0, 40.0));
        let position = Point::new(20.0, 20.0);
        for (event, shown) in [
            (mouse::Event::CursorMoved { position }, true),
            (mouse::Event::ButtonPressed(mouse::Button::Left), false),
            (mouse::Event::CursorMoved { position }, false),
            (mouse::Event::ButtonReleased(mouse::Button::Left), true),
            (mouse::Event::ButtonPressed(mouse::Button::Left), false),
            // A window drag takes the pointer without a release.
            (mouse::Event::CursorLeft, true),
        ] {
            element.as_widget_mut().update(
                &mut tree,
                &iced::Event::Mouse(event),
                Layout::new(&node),
                mouse::Cursor::Available(position),
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut iced::advanced::Shell::new(&mut Vec::new()),
                &viewport,
            );
            let bounds = element
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .map(|mut overlay| {
                    let node = overlay.as_overlay_mut().layout(&renderer, viewport.size());
                    node.bounds()
                });
            let beneath = iced::Rectangle::new(Point::new(250.0, 44.0), Size::new(100.0, 24.0));
            assert_eq!(bounds, shown.then_some(beneath), "after {event:?}");
        }
    }

    /// The press that moves a pane out of view, or raises an overlay over it,
    /// is let go where the message is not told of it.
    #[test]
    fn actions_come_back_after_a_release_that_went_elsewhere() {
        use iced::widget::Space;

        let mut element: Element<'_, (), cosmic::Theme, cosmic::Renderer> = over_under(
            Space::new().width(350.0).height(40.0),
            Space::new().width(100.0).height(24.0),
            false,
            Place::BeneathStart(10.0),
            2.0,
        );
        let renderer = headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let viewport = iced::Rectangle::with_size(Size::new(400.0, 400.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, viewport.size()),
        );
        let position = Point::new(20.0, 20.0);
        let mut shown_after = |event: mouse::Event| {
            element.as_widget_mut().update(
                &mut tree,
                &iced::Event::Mouse(event),
                Layout::new(&node),
                mouse::Cursor::Available(position),
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut iced::advanced::Shell::new(&mut Vec::new()),
                &viewport,
            );
            element
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .is_some()
        };
        let moved = mouse::Event::CursorMoved { position };
        assert!(shown_after(moved));
        assert!(!shown_after(mouse::Event::ButtonPressed(
            mouse::Button::Left
        )));
        assert!(!shown_after(moved), "the button is still held");
        cagents_ui_kit::input_trace::InputTrace::default().record(&iced::Event::Mouse(
            mouse::Event::ButtonReleased(mouse::Button::Left),
        ));
        assert!(shown_after(moved));
    }

    /// Actions stand beneath the end of a long message, and the pointer comes to
    /// them from anywhere in it, past the end of its last line.
    #[test]
    fn actions_stay_for_a_pointer_on_its_way_to_them() {
        use iced::widget::Space;

        let renderer = headless_renderer();
        let viewport = iced::Rectangle::with_size(Size::new(400.0, 400.0));
        // A message this far down, at the end of its row.
        let shown_from = |down: f32, place: Place, width: f32, way: &[(f32, f32)]| {
            let mut element: Element<'_, (), cosmic::Theme, cosmic::Renderer> = over_under(
                Space::new().width(width).height(40.0),
                Space::new().width(100.0).height(24.0),
                false,
                place,
                4.0,
            );
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &Limits::new(Size::ZERO, viewport.size()),
            );
            // A message at the end of its row leaves the row's start blank.
            let node = match place {
                Place::Before { .. } => node.move_to(Point::new(400.0 - width, down)),
                _ => node,
            };
            let layout = Layout::new(&node);
            let mut shown = false;
            // Each place twice, as the frame drawn there is told of it too.
            for &(x, y) in way.iter().flat_map(|at| [at, at]) {
                let position = Point::new(x, y);
                let event = iced::Event::Mouse(mouse::Event::CursorMoved { position });
                let cursor = mouse::Cursor::Available(position);
                if let Some(mut overlay) = element.as_widget_mut().overlay(
                    &mut tree,
                    layout,
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                ) {
                    let overlay = overlay.as_overlay_mut();
                    let actions = overlay.layout(&renderer, viewport.size());
                    overlay.update(
                        &event,
                        Layout::new(&actions),
                        cursor,
                        &renderer,
                        &mut iced::advanced::clipboard::Null,
                        &mut iced::advanced::Shell::new(&mut Vec::new()),
                    );
                }
                element.as_widget_mut().update(
                    &mut tree,
                    &event,
                    layout,
                    cursor,
                    &renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut iced::advanced::Shell::new(&mut Vec::new()),
                    &viewport,
                );
                shown = element
                    .as_widget_mut()
                    .overlay(&mut tree, layout, &renderer, &viewport, Vector::ZERO)
                    .is_some();
            }
            shown
        };
        let shown_after =
            |place: Place, width: f32, way: &[(f32, f32)]| shown_from(0.0, place, width, way);
        let before = Place::Before {
            foot: 8.0,
            otherwise: Otherwise::Corner(0.0),
        };
        // Before it, they are from 196 to 296 across, and from 12 to 36 down.
        let before_it = |way: &[(f32, f32)]| shown_after(before, 100.0, way);
        assert!(before_it(&[(350.0, 20.0), (298.0, 22.0), (290.0, 24.0)]));
        assert!(before_it(&[(302.0, 2.0), (297.0, 3.0), (280.0, 20.0)]));
        assert!(!before_it(&[(350.0, 20.0), (340.0, 50.0)]));
        assert!(!before_it(&[(350.0, 20.0), (290.0, 24.0), (150.0, 24.0)]));
        // Within its corner, they show for as long as the pointer is on it.
        assert!(shown_after(before, 350.0, &[(100.0, 5.0), (390.0, 30.0)]));

        // Above it, they are from 266 to 366 across, and from 32 to 56 down.
        let above = Place::Before {
            foot: 8.0,
            otherwise: Otherwise::Above(34.0),
        };
        let above_it = |way: &[(f32, f32)]| shown_from(60.0, above, 350.0, way);
        assert!(above_it(&[(300.0, 80.0), (300.0, 58.0), (300.0, 40.0)]));
        assert!(above_it(&[(120.0, 70.0), (160.0, 58.0), (300.0, 40.0)]));
        assert!(!above_it(&[(300.0, 80.0), (300.0, 40.0), (300.0, 20.0)]));
        // With its top at the edge of the view they are over its lower edge,
        // from 32 to 56 down.
        let at_the_edge = |way: &[(f32, f32)]| shown_from(0.0, above, 350.0, way);
        assert!(at_the_edge(&[(300.0, 20.0), (300.0, 42.0), (300.0, 52.0)]));

        let shown_after = |way: &[(f32, f32)]| shown_after(Place::Beside, 350.0, way);
        // They are from 250 to 350 across, and from 44 to 68 down.
        assert!(shown_after(&[(20.0, 20.0), (200.0, 45.0), (300.0, 56.0)]));
        assert!(shown_after(&[(20.0, 39.0), (34.0, 41.0)]));
        // On to the message beneath, or along its first line away from them.
        assert!(!shown_after(&[(20.0, 20.0), (30.0, 50.0)]));
        assert!(!shown_after(&[(200.0, 20.0), (100.0, 50.0)]));
        assert!(!shown_after(&[(20.0, 20.0), (200.0, 45.0), (200.0, 80.0)]));
    }

    #[test]
    fn hidden_under_overlay_does_not_steal_clicks_below_base() {
        use iced::Alignment;
        use iced::widget::Space;

        let top_button = cosmic::widget::button::custom(Space::new().width(100.0).height(24.0))
            .on_press(())
            .width(100.0)
            .height(24.0);
        let mut element: Element<'_, (), cosmic::Theme, cosmic::Renderer> = over_under(
            Space::new().width(200.0).height(40.0),
            top_button,
            false,
            Place::Beneath(Alignment::Start),
            4.0,
        );
        let renderer = headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let viewport = iced::Rectangle::with_size(Size::new(400.0, 400.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, viewport.size()),
        );
        let layout = Layout::new(&node);

        // Clicking where the hidden overlay would sit (in the sibling row
        // directly below `base`) while `base` is NOT hovered must neither fire
        // `top` nor capture the click.
        let below_base = Point::new(20.0, 52.0);
        let mut messages = Vec::new();
        for event in [
            iced::Event::Mouse(mouse::Event::CursorMoved {
                position: below_base,
            }),
            iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            let mut shell = iced::advanced::Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &event,
                layout,
                mouse::Cursor::Available(below_base),
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut shell,
                &viewport,
            );
            assert!(
                !shell.is_event_captured(),
                "hidden under-overlay must not steal events from the row below"
            );
        }
        assert!(
            messages.is_empty(),
            "hidden under-overlay button must not activate when base is not hovered"
        );

        // Hovering `base` reveals the overlay, and clicking inside the overlay
        // activates the button and captures the click.
        let over_base = Point::new(20.0, 20.0);
        element.as_widget_mut().update(
            &mut tree,
            &iced::Event::Mouse(mouse::Event::CursorMoved {
                position: over_base,
            }),
            layout,
            mouse::Cursor::Available(over_base),
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut iced::advanced::Shell::new(&mut messages),
            &viewport,
        );
        let mut overlay = element
            .as_widget_mut()
            .overlay(&mut tree, layout, &renderer, &viewport, Vector::ZERO)
            .expect("hovered base reveals under-overlay");
        let overlay_node = overlay.as_overlay_mut().layout(&renderer, viewport.size());
        let overlay_layout = Layout::new(&overlay_node);
        for event in [
            iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            let mut shell = iced::advanced::Shell::new(&mut messages);
            overlay.as_overlay_mut().update(
                &event,
                overlay_layout,
                mouse::Cursor::Available(below_base),
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut shell,
            );
            assert!(
                shell.is_event_captured(),
                "revealed under-overlay captures clicks on its own pill"
            );
            assert_eq!(
                overlay.as_overlay().is_passing(),
                matches!(event, iced::Event::Mouse(mouse::Event::ButtonReleased(_))),
                "a pressed pill needs to hear its release"
            );
        }
        assert_eq!(messages.len(), 1);
    }
}
