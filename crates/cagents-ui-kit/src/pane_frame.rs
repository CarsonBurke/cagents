//! One pane of the workspace: its opaque surface, and, while several share
//! the window, the tile it is drawn as.
//!
//! A tiled pane takes its slot of the strip less a gap after it, and has an
//! outline and rounded corners. Its content may be anything, a terminal's
//! own renderer included, and nothing clips to a curve, so the frame is drawn
//! over the content: the corners are covered in the ground's color, and the
//! outline covers the seam between the two.

use cosmic::{
    Element, Renderer, Theme,
    iced::{
        Border, Color, Event, Length, Point, Rectangle, Size, Vector,
        advanced::{
            Clipboard, Layout, Renderer as _, Shell, Widget, clipboard::DndDestinationRectangles,
            layout, mouse, overlay, renderer, widget::Operation, widget::Tree,
        },
    },
};

/// How a pane beside others is drawn, in whole logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tiling {
    /// Between panes, and between a pane and the window's bare edges.
    pub gap: u16,
    pub radius: u16,
    pub outline: u16,
}

impl Tiling {
    pub fn gap(self) -> f32 {
        f32::from(self.gap)
    }

    fn outline(self) -> f32 {
        f32::from(self.outline)
    }

    /// The part of a slot's width that its pane's content doesn't get.
    pub fn taken_width(self) -> f32 {
        self.gap() + 2.0 * self.outline()
    }

    /// The radius of the curve the pane's content is cut to, inside the
    /// outline.
    pub fn content_radius(self) -> f32 {
        (f32::from(self.radius) - self.outline()).max(0.0)
    }

    /// The tile seen of a slot at `bounds` within `viewport`. A pane scrolled
    /// or squeezed partly out of view is a narrower tile rather than one cut
    /// off: both its edges stay whole, and the gap stays after it.
    fn tile(self, bounds: Rectangle, viewport: &Rectangle) -> Option<Rectangle> {
        let seen = bounds.intersection(viewport)?;
        let width = seen.width - self.gap();
        (width > 0.0).then_some(Rectangle { width, ..seen })
    }

    /// What is seen of the content within a `tile`.
    fn interior(self, tile: Rectangle) -> Rectangle {
        let outline = self.outline();
        Rectangle {
            x: tile.x + outline,
            y: tile.y + outline,
            width: (tile.width - 2.0 * outline).max(0.0),
            height: (tile.height - 2.0 * outline).max(0.0),
        }
    }
}

/// `content` as a pane, tiled or filling its slot. The widget is the same
/// either way, so the content keeps its state when a second pane opens.
pub fn pane_frame<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    tiling: Option<Tiling>,
    active: bool,
) -> Element<'a, Message> {
    Element::new(PaneFrame {
        content: content.into(),
        tiling,
        active,
    })
}

struct PaneFrame<'a, Message> {
    content: Element<'a, Message>,
    tiling: Option<Tiling>,
    /// Whether the outline marks this pane as the one in use.
    active: bool,
}

impl<Message> PaneFrame<'_, Message> {
    /// What is seen of the content. The layout's children are clipped to it.
    fn content_viewport(&self, layout: Layout<'_>, viewport: &Rectangle) -> Rectangle {
        let Some(tiling) = self.tiling else {
            return *viewport;
        };
        tiling.tile(layout.bounds(), viewport).map_or(
            Rectangle::new(layout.bounds().position(), Size::ZERO),
            |tile| tiling.interior(tile),
        )
    }

    /// The pointer as the content, seen within `interior`, may see it. A pane
    /// cut off at the strip's edge reaches under the gap there, where nothing
    /// of it is seen.
    fn content_cursor(
        layout: Layout<'_>,
        viewport: &Rectangle,
        interior: &Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Cursor {
        if cursor.is_over(child(layout).bounds())
            && cursor.is_over(*viewport)
            && !cursor.is_over(*interior)
        {
            mouse::Cursor::Unavailable
        } else {
            cursor
        }
    }
}

fn child(layout: Layout<'_>) -> Layout<'_> {
    layout
        .children()
        .next()
        .expect("a pane frame lays out its content")
        .with_virtual_offset(layout.virtual_offset())
}

/// `bounds` on the screen's pixels once scrolled by `offset`.
fn on_pixels(bounds: Rectangle, offset: Vector, scale: f32) -> Rectangle {
    let snap = |value: f32, offset: f32| ((value - offset) * scale).round() / scale + offset;
    let x = snap(bounds.x, offset.x);
    let y = snap(bounds.y, offset.y);
    Rectangle {
        x,
        y,
        width: snap(bounds.x + bounds.width, offset.x) - x,
        height: snap(bounds.y + bounds.height, offset.y) - y,
    }
}

/// Covers what lies between a `tile` and its rounded outline, then draws the
/// outline. To be drawn in a layer clipped to the tile.
fn draw_frame(
    renderer: &mut Renderer,
    tile: Rectangle,
    radius: f32,
    outline: f32,
    ground: Color,
    edge: Color,
) {
    let radius = radius.min(tile.width / 2.0).min(tile.height / 2.0);
    let ring = |bounds: Rectangle, radius: f32, width: f32, color: Color| {
        (
            renderer::Quad {
                bounds,
                border: Border {
                    color,
                    width,
                    radius: radius.into(),
                },
                snap: false,
                ..Default::default()
            },
            Color::TRANSPARENT,
        )
    };
    if radius > 0.0 {
        // The cover's edge runs down the middle of the outline, which hides
        // its soft pixels: covering only up to the outline's own edge would
        // let the content shine through where the two soft edges meet.
        let inset = outline / 2.0;
        let inner = Rectangle {
            x: tile.x + inset,
            y: tile.y + inset,
            width: tile.width - outline,
            height: tile.height - outline,
        };
        // Past the corner's square, which lies (√2 - 1) radii beyond its curve.
        let width = radius * 0.5 + outline + 2.0;
        let (quad, fill) = ring(
            inner.expand(width),
            (radius - inset).max(0.0) + width,
            width,
            ground,
        );
        renderer.fill_quad(quad, fill);
    }
    if outline > 0.0 {
        let (quad, fill) = ring(tile, radius, outline, edge);
        renderer.fill_quad(quad, fill);
    }
}

impl<Message> Widget<Message, Theme, Renderer> for PaneFrame<'_, Message> {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let size = limits.max();
        let (taken, outline) = self.tiling.map_or((0.0, 0.0), |tiling| {
            (tiling.taken_width(), tiling.outline())
        });
        let inner = Size::new(
            (size.width - taken).max(0.0),
            (size.height - 2.0 * outline).max(0.0),
        );
        let content = self
            .content
            .as_widget_mut()
            .layout(
                &mut tree.children[0],
                renderer,
                &layout::Limits::new(Size::ZERO, inner),
            )
            .move_to(Point::new(outline, outline));
        layout::Node::with_children(size, vec![content])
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
            child(layout),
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
        let interior = self.content_viewport(layout, viewport);
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            child(layout),
            Self::content_cursor(layout, viewport, &interior, cursor),
            renderer,
            clipboard,
            shell,
            &interior,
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
        let interior = self.content_viewport(layout, viewport);
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            child(layout),
            Self::content_cursor(layout, viewport, &interior, cursor),
            &interior,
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
        let surface = |bounds: Rectangle| renderer::Quad {
            bounds,
            snap: false,
            ..Default::default()
        };
        let Some(tiling) = self.tiling else {
            renderer.fill_quad(surface(layout.bounds()), crate::design::pane_surface(theme));
            self.content.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                child(layout),
                cursor,
                viewport,
            );
            return;
        };
        let Some(tile) = tiling.tile(layout.bounds(), viewport) else {
            return;
        };
        let scale = (style.scale_factor as f32).max(0.01);
        let interior = tiling.interior(tile);
        let tile = on_pixels(tile, layout.virtual_offset(), scale);
        if tile.width <= 0.0 || tile.height <= 0.0 {
            return;
        }
        renderer.with_layer(tile, |renderer| {
            renderer.fill_quad(surface(tile), crate::design::pane_surface(theme));
            self.content.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                child(layout),
                Self::content_cursor(layout, viewport, &interior, cursor),
                &interior,
            );
        });
        let outline = if tiling.outline == 0 {
            0.0
        } else {
            (tiling.outline() * scale).round().max(1.0) / scale
        };
        renderer.with_layer(tile, |renderer| {
            draw_frame(
                renderer,
                tile,
                f32::from(tiling.radius),
                outline,
                crate::design::chrome(theme),
                crate::design::pane_edge(theme, self.active),
            );
        });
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
            child(layout),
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
            .a11y_nodes(child(layout), &tree.children[0], cursor)
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            child(layout),
            renderer,
            destinations,
        );
    }
}

#[cfg(test)]
mod tests;
