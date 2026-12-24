//! Scrollable strip overflow fade probing, rendering, and pointer clipping.

use super::*;

/// How far each edge's fade reaches, given how far the content has scrolled
/// from its start and how much of it lies past the viewport's end.
///
/// The fade is as deep as the content still hidden beyond that edge, up to
/// [`OVERFLOW_FADE`], so it shrinks to nothing as the content's own end comes
/// into view rather than vanishing over whatever row last reached the edge.
pub(super) fn overflow_fades(offset: f32, viewport: f32, content: f32) -> (f32, f32) {
    let fade = |hidden: f32| {
        if hidden > 0.5 {
            hidden.min(OVERFLOW_FADE)
        } else {
            0.0
        }
    };
    (fade(offset), fade(content - offset - viewport))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Axis {
    Horizontal,
    Vertical,
}

pub(super) struct OverflowFade<'a, Message> {
    pub(super) content: Element<'a, Message>,
    pub(super) axis: Axis,
    pub(super) fill: Box<dyn Fn(&Theme) -> Color + 'a>,
    /// Whether the content is a list whose headers pin to its leading edge.
    pub(super) headers: bool,
    /// Whether the content is a strip of bare labels; see
    /// [`overflow_fade_x_labels`].
    pub(super) labels: bool,
}

/// How far the fade reaches at the start and the end of the strip.
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct OverflowState {
    pub(super) start: f32,
    pub(super) end: f32,
    /// How far the start's edge lies from the nearest group of a list whose
    /// headers pin there, when it has any: none while one spans the edge.
    pub(super) header_room: Option<f32>,
    /// How much of a label cut by each edge the fade covers in full before
    /// its ramp begins; see [`label_cuts`].
    pub(super) start_solid: f32,
    pub(super) end_solid: f32,
}

pub(super) struct OverflowProbe {
    pub(super) axis: Axis,
    pub(super) state: OverflowState,
    pub(super) found: bool,
    /// Whether to look inside the scrollable for [`PinnedHeaders`].
    pub(super) headers: bool,
    /// The extents of the strip's focusable controls, in its content's
    /// coordinates, when it is a strip of bare labels.
    pub(super) labels: Option<Vec<(f32, f32)>>,
    /// Where the strip's content starts, how far it is scrolled, and how wide
    /// its viewport is.
    pub(super) strip: (f32, f32, f32),
    /// The strip's start, where the scrollable lays its content out.
    pub(super) edge: f32,
    /// How far below the scrollable, or once inside the list below it, the
    /// walk has come.
    pub(super) depth: usize,
    pub(super) seek: Seek,
}

/// How far a probe has come through a list whose headers pin.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Seek {
    Looking,
    /// The list was marked; its own children are its groups.
    Entering,
    /// Inside the list, looking for its groups.
    Groups,
    /// A group was marked; its own children are its rows.
    Group,
    Done,
}

impl OverflowProbe {
    pub(super) fn new(axis: Axis, headers: bool, labels: bool) -> Self {
        Self {
            axis,
            state: OverflowState::default(),
            found: false,
            headers,
            labels: labels.then(Vec::new),
            strip: (0.0, 0.0, 0.0),
            edge: 0.0,
            depth: 0,
            seek: Seek::Looking,
        }
    }
}

impl<T> Operation<T> for OverflowProbe {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        // The strip is found near the root; every row beneath it would
        // otherwise be walked on each event and layout for nothing.
        if !self.found || self.labels.is_some() {
            operate(self);
            return;
        }
        if !self.headers {
            return;
        }
        let mut descend = |probe: &mut Self, limit: usize| {
            if probe.depth < limit {
                probe.depth += 1;
                operate(probe);
                probe.depth -= 1;
            }
        };
        match self.seek {
            Seek::Looking => descend(self, PINNED_LIST_DEPTH),
            Seek::Entering => {
                self.seek = Seek::Groups;
                let outside = std::mem::take(&mut self.depth);
                descend(self, PINNED_GROUP_DEPTH);
                self.depth = outside;
                self.seek = Seek::Done;
            }
            // A group's own rows say nothing more.
            Seek::Group => self.seek = Seek::Groups,
            Seek::Groups => descend(self, PINNED_GROUP_DEPTH),
            Seek::Done => {}
        }
    }

    fn focusable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        _state: &mut dyn operation::Focusable,
    ) {
        if self.found
            && let Some(labels) = self.labels.as_mut()
        {
            let start = bounds.x - self.strip.0;
            labels.push((start, start + bounds.width));
        }
    }

    fn custom(&mut self, _id: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        if !self.found {
            return;
        }
        match (self.seek, state.downcast_ref::<PinnedHeaders>()) {
            (Seek::Looking, Some(PinnedHeaders::List)) => self.seek = Seek::Entering,
            (Seek::Groups, Some(PinnedHeaders::Group)) => {
                self.seek = Seek::Group;
                let (top, bottom) = (bounds.y - self.edge, bounds.y + bounds.height - self.edge);
                // Above the edge, the room is how far the group's end has
                // gone past it; below, how far its header is from reaching
                // it; spanning it, its header is pinned there.
                let room = if bottom <= 0.0 { -bottom } else { top.max(0.0) };
                self.state.header_room = Some(self.state.header_room.map_or(room, |r| r.min(room)));
            }
            _ => {}
        }
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        _state: &mut dyn operation::Scrollable,
    ) {
        // The strip is the outermost scrollable. Nested ones (editor
        // panes, menus, code blocks) would otherwise overwrite the fade with
        // their offset.
        if self.found {
            return;
        }
        self.found = true;
        // The content is laid out from the viewport's start and drawn
        // shifted back by the scroll.
        self.edge = bounds.y + translation.y;
        self.strip = (content_bounds.x, translation.x, bounds.width);
        let (start, end) = match self.axis {
            Axis::Horizontal => overflow_fades(translation.x, bounds.width, content_bounds.width),
            Axis::Vertical => overflow_fades(translation.y, bounds.height, content_bounds.height),
        };
        self.state = OverflowState {
            start,
            end,
            ..OverflowState::default()
        };
    }
}

pub(super) fn read_overflow<Message>(
    axis: Axis,
    (headers, labels): (bool, bool),
    content: &mut Element<'_, Message>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
) -> OverflowState {
    let mut probe = OverflowProbe::new(axis, headers, labels);
    content
        .as_widget_mut()
        .operate(tree, layout, renderer, &mut probe);
    let mut state = probe.state;
    if let Some(mut labels) = probe.labels {
        let (_, offset, viewport) = probe.strip;
        (state.start_solid, state.end_solid) = label_cuts(&mut labels, offset, viewport);
    }
    state
}

/// The most of a cut label an overflow fade covers in full: about the width
/// of a short name. Past it, the rest of a long name shows on through the
/// fade's ramp, where it reads as a sentence cut off rather than as stray
/// letters.
pub(super) const LABEL_CUT_HIDE: f32 = 3.0 * OVERFLOW_FADE;

/// How much of the label cut by each edge of a strip of bare labels the
/// fade covers in full, given each control's extent, how far the strip has
/// scrolled and how wide its viewport is. Controls laid edge to edge make one
/// label.
///
/// It is what still shows of the label, up to [`LABEL_CUT_HIDE`], and never
/// more than the label has lost past the edge, so the cover grows from
/// nothing as the edge starts to cut a label rather than blanking a whole
/// one the moment the strip moves.
pub(super) fn label_cuts(controls: &mut [(f32, f32)], offset: f32, viewport: f32) -> (f32, f32) {
    controls.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut labels: Vec<(f32, f32)> = Vec::with_capacity(controls.len());
    for &(start, end) in controls.iter() {
        match labels.last_mut() {
            Some(label) if start <= label.1 + 0.5 => label.1 = label.1.max(end),
            _ => labels.push((start, end)),
        }
    }
    let cover = |shown: f32, lost: f32| shown.min(lost).clamp(0.0, LABEL_CUT_HIDE);
    let edge = offset + viewport;
    let cut = |at: f32| labels.iter().find(|(start, end)| *start < at && *end > at);
    (
        cut(offset).map_or(0.0, |(start, end)| cover(end - offset, offset - start)),
        cut(edge).map_or(0.0, |(start, end)| cover(edge - start, end - edge)),
    )
}

/// The pointer as the strip's content sees it: lifted off it where the fade
/// covers a cut label in full, which hides that label and so must not take
/// its hover or press either.
pub(super) fn uncovered(
    state: &OverflowState,
    bounds: Rectangle,
    cursor: mouse::Cursor,
) -> mouse::Cursor {
    let covered = cursor.position_over(bounds).is_some_and(|point| {
        point.x < bounds.x + state.start_solid
            || point.x > bounds.x + bounds.width - state.end_solid
    });
    if covered { cursor.levitate() } else { cursor }
}

impl<Message> Widget<Message, Theme, Renderer> for OverflowFade<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<OverflowState>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(OverflowState::default())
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
        let node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        let overflow = read_overflow(
            self.axis,
            (self.headers, self.labels),
            &mut self.content,
            &mut tree.children[0],
            Layout::new(&node),
            renderer,
        );
        *tree.state.downcast_mut::<OverflowState>() = overflow;
        node
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            layout.with_virtual_offset(layout.virtual_offset()),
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
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let child_layout = layout.with_virtual_offset(layout.virtual_offset());
        // A wheel there still scrolls the strip, to bring the label back.
        let cursor = if matches!(event, Event::Mouse(mouse::Event::WheelScrolled { .. })) {
            cursor
        } else {
            uncovered(tree.state.downcast_ref(), layout.bounds(), cursor)
        };
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            child_layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        let overflow = read_overflow(
            self.axis,
            (self.headers, self.labels),
            &mut self.content,
            &mut tree.children[0],
            child_layout,
            renderer,
        );
        let state = tree.state.downcast_mut::<OverflowState>();
        if *state != overflow {
            *state = overflow;
            shell.request_redraw();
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
            layout.with_virtual_offset(layout.virtual_offset()),
            uncovered(tree.state.downcast_ref(), layout.bounds(), cursor),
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
            layout.with_virtual_offset(layout.virtual_offset()),
            uncovered(tree.state.downcast_ref(), layout.bounds(), cursor),
            viewport,
        );
        let mut state = *tree.state.downcast_ref::<OverflowState>();
        if self.headers {
            // One statement rather than a nested `if`: without the test probe
            // below, Clippy would collapse the two and move the probe out.
            state.start = state
                .header_room
                .map_or(state.start, |room| state.start.min(room));
            #[cfg(test)]
            TOP_FADES.with(|fades| {
                if let Some(fades) = fades.borrow_mut().as_mut() {
                    fades.push(state.start);
                }
            });
        }
        if state.start <= 0.0 && state.end <= 0.0 {
            return;
        }
        let bounds = layout.bounds();
        let Some(clip) = bounds.intersection(viewport) else {
            return;
        };
        // The fill keeps its own alpha: on a translucent theme the fade
        // matches the composited surface instead of painting an opaque band.
        let color = (self.fill)(theme);
        renderer.with_layer(clip, |renderer| match self.axis {
            Axis::Horizontal => {
                if state.start > 0.0 {
                    let fade = Rectangle {
                        width: (state.start + state.start_solid).min(bounds.width),
                        ..bounds
                    };
                    fill_solid_overflow_fade(renderer, fade, Edge::Left, color, state.start_solid);
                }
                if state.end > 0.0 {
                    let width = (state.end + state.end_solid).min(bounds.width);
                    let fade = Rectangle {
                        x: bounds.x + bounds.width - width,
                        width,
                        ..bounds
                    };
                    fill_solid_overflow_fade(renderer, fade, Edge::Right, color, state.end_solid);
                }
            }
            Axis::Vertical => {
                // The scrollbar's rail keeps full strength: the thumb is the
                // position indicator, and every vertical scrollable keeps its
                // content out of the rail.
                let width = (bounds.width - crate::design::SCROLLBAR_GUTTER).max(0.0);
                if state.start > 0.0 {
                    let fade = Rectangle {
                        width,
                        height: state.start.min(bounds.height),
                        ..bounds
                    };
                    fill_overflow_fade(renderer, fade, Edge::Top, color);
                }
                if state.end > 0.0 {
                    let height = state.end.min(bounds.height);
                    let fade = Rectangle {
                        y: bounds.y + bounds.height - height,
                        width,
                        height,
                        ..bounds
                    };
                    fill_overflow_fade(renderer, fade, Edge::Bottom, color);
                }
            }
        });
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
            layout.with_virtual_offset(layout.virtual_offset()),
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
        self.content.as_widget().a11y_nodes(
            layout.with_virtual_offset(layout.virtual_offset()),
            &tree.children[0],
            cursor,
        )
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
            layout.with_virtual_offset(layout.virtual_offset()),
            renderer,
            destinations,
        );
    }
}

pub(super) struct Inert<'a, Message> {
    pub(super) content: Element<'a, Message>,
    pub(super) clip_redraw: bool,
}

impl<Message> Widget<Message, Theme, Renderer> for Inert<'_, Message> {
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
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Event::Window(window::Event::RedrawRequested(_)) = event {
            let viewport = if self.clip_redraw {
                layout.bounds().intersection(viewport).unwrap_or_default()
            } else {
                *viewport
            };
            self.content.as_widget_mut().update(
                &mut tree.children[0],
                event,
                layout,
                mouse::Cursor::Unavailable,
                renderer,
                clipboard,
                shell,
                &viewport,
            );
        }
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            mouse::Cursor::Unavailable,
            viewport,
        );
    }
}

pub(super) struct FadeOverflow<'a, Message> {
    pub(super) content: Element<'a, Message>,
    pub(super) background: Box<dyn Fn(&Theme) -> Color + 'a>,
}

impl<Message> Widget<Message, Theme, Renderer> for FadeOverflow<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Shrink)
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let natural =
            layout::Limits::new(Size::ZERO, Size::new(f32::INFINITY, limits.max().height));
        let child = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, &natural);
        let size = limits.width(Length::Fill).height(Length::Shrink).resolve(
            Length::Fill,
            Length::Shrink,
            child.size(),
        );
        layout::Node::with_children(Size::new(size.width, child.size().height), vec![child])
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
        let bounds = layout.bounds();
        let Some(clip) = bounds.intersection(viewport) else {
            return;
        };
        let Some(child) = layout.children().next() else {
            return;
        };
        renderer.with_layer(clip, |renderer| {
            self.content.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                child,
                cursor,
                &clip,
            );
        });
        if child.bounds().width > bounds.width + 0.5 {
            // A layer of its own: within one layer, quads are drawn beneath
            // text, so the fade would sit under the letters it should cover.
            let width = OVERFLOW_FADE.min(bounds.width);
            let fade = Rectangle {
                x: bounds.x + bounds.width - width,
                width,
                ..bounds
            };
            renderer.with_layer(clip, |renderer| {
                fill_overflow_fade(renderer, fade, Edge::Right, (self.background)(theme));
            });
        }
    }
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        layout
            .children()
            .next()
            .map_or_else(Default::default, |child| {
                self.content.as_widget().a11y_nodes(
                    child.with_virtual_offset(layout.virtual_offset()),
                    &tree.children[0],
                    cursor,
                )
            })
    }
}

/// The edge of a scrolling surface that an overflow fade is opaque at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

/// How far a fade's quad runs on past the edge it is opaque at.
///
/// iced's wgpu pipeline never snaps gradient quads to the pixel grid (its
/// vertex layout reads the snap flag from the quad's shadow colour), while
/// the layer clip and the scrollable's own clip are rounded out to whole
/// pixels. At a fractional scale the fade then stops half a pixel short of
/// the clip, and one column or row of content shows through it at half
/// strength: the light seam at the end of the tab strip. Running the quad on
/// past the edge, at full strength, and leaving the clip to cut it covers
/// that pixel at any scale.
pub(super) const FADE_OVERDRAW: f32 = 1.0;

/// The quad that fills `fade` from clear to `color` at `edge`, run on past
/// that edge by [`FADE_OVERDRAW`], and where in it the colour is reached.
pub(super) fn overflow_fade_quad(fade: Rectangle, edge: Edge) -> (Rectangle, Radians, f32) {
    use std::f32::consts::{FRAC_PI_2, PI};
    // iced treats 0 rad as upward (CSS 0deg); a gradient runs from its first
    // stop toward the angle, so it points at the opaque edge.
    let (quad, angle, depth) = match edge {
        Edge::Left => (
            Rectangle {
                x: fade.x - FADE_OVERDRAW,
                width: fade.width + FADE_OVERDRAW,
                ..fade
            },
            Radians(3.0 * FRAC_PI_2),
            fade.width,
        ),
        Edge::Right => (
            Rectangle {
                width: fade.width + FADE_OVERDRAW,
                ..fade
            },
            Radians(FRAC_PI_2),
            fade.width,
        ),
        Edge::Top => (
            Rectangle {
                y: fade.y - FADE_OVERDRAW,
                height: fade.height + FADE_OVERDRAW,
                ..fade
            },
            Radians(0.0),
            fade.height,
        ),
        Edge::Bottom => (
            Rectangle {
                height: fade.height + FADE_OVERDRAW,
                ..fade
            },
            Radians(PI),
            fade.height,
        ),
    };
    (quad, angle, depth / (depth + FADE_OVERDRAW))
}

pub(super) fn fill_overflow_fade(
    renderer: &mut Renderer,
    fade: Rectangle,
    edge: Edge,
    color: Color,
) {
    fill_solid_overflow_fade(renderer, fade, edge, color, 0.0);
}

/// [`fill_overflow_fade`], at full strength over the last `solid` of `fade`
/// before its edge.
pub(super) fn fill_solid_overflow_fade(
    renderer: &mut Renderer,
    fade: Rectangle,
    edge: Edge,
    color: Color,
    solid: f32,
) {
    let (bounds, angle, opaque) = overflow_fade_quad(fade, edge);
    let depth = match edge {
        Edge::Left | Edge::Right => fade.width,
        Edge::Top | Edge::Bottom => fade.height,
    };
    let opaque = if depth > 0.0 {
        opaque * ((depth - solid) / depth).clamp(0.0, 1.0)
    } else {
        opaque
    };
    renderer.fill_quad(
        renderer::Quad {
            bounds,
            border: Border::default(),
            shadow: Shadow::default(),
            snap: true,
        },
        Background::Gradient(Gradient::Linear(
            Linear::new(angle)
                .add_stop(0.0, Color { a: 0.0, ..color })
                .add_stop(opaque, color)
                .add_stop(1.0, color),
        )),
    );
}
