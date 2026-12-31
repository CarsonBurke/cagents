//! The space that stands for history outside the loaded transcript window.
//!
//! A long conversation is loaded a window at a time. Giving the history
//! before and after the window an estimated height lets the scrollbar span
//! the whole conversation, so its thumb says where the reader is in it and a
//! track click or drag can reach any part of it. While that part loads, the
//! space shows the outline of messages rather than an empty pane.
//!
//! The space is a whole number of outlined messages tall, so the outline
//! lines up with both of its edges. The reader is kept still by the loaded
//! rows next to the space, or by the conversation's start while they see
//! only the space, and either way the outline does not move under them as
//! the space changes height.

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, renderer,
    widget::{Operation, Tree, tree},
};
use cosmic::iced::{
    Background, Border, Color, Event, Length, Point, Rectangle, Shadow, Size, Vector, mouse,
};
use cosmic::{Element, Renderer, Theme};
use std::cell::Cell;

/// How tall one outlined message is, with the gap after it.
const PERIOD: f32 = 132.0;
/// Each outlined message's lines, as fractions of the row's width.
const LINES: [f32; 4] = [0.94, 0.88, 0.72, 0.46];
const LINE_HEIGHT: f32 = 10.0;
const LINE_GAP: f32 = 14.0;
/// Where an outlined message starts within its period.
const INSET: f32 = 24.0;

/// The least room at each side of the notice.
const MARGIN: f32 = 16.0;

/// The height of the space standing for `items` unloaded items, at an
/// estimated `per_item` each.
pub fn height(items: u64, per_item: f32) -> f32 {
    if items == 0 {
        return 0.0;
    }
    (items as f32 * per_item / PERIOD).round().max(1.0) * PERIOD
}

/// The outline is drawn while `outlined` says so, and the space is empty
/// otherwise. `notice` stays in the part of the space on screen, and out of
/// the loaded rows beside it.
pub fn space<'a, Message: 'a>(
    height: f32,
    outlined: impl Fn() -> bool + 'a,
    notice: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Unloaded {
        height,
        outlined,
        notice,
    })
}

struct Unloaded<'a, Message, F> {
    height: f32,
    outlined: F,
    notice: Option<Element<'a, Message>>,
}

/// Where the notice is. The space can be far taller than the screen, so the
/// notice follows what is seen of it rather than having one place in it.
#[derive(Default)]
struct Placed {
    node: layout::Node,
    top: Cell<f32>,
}

impl Placed {
    /// Follows the part of `space` that `viewport` shows.
    fn follow(&self, space: Rectangle, viewport: &Rectangle) {
        if let Some(seen) = space.intersection(viewport) {
            let height = self.node.size().height;
            let centred = seen.center_y() - height / 2.0 - space.y;
            self.top
                .set(centred.min(space.height - height).max(0.0).round());
        }
    }

    fn layout(&self, space: Layout<'_>) -> Layout<'_> {
        let position = space.position();
        Layout::with_offset(
            Vector::new(position.x, position.y + self.top.get()),
            &self.node,
        )
        .with_virtual_offset(space.virtual_offset())
    }
}

impl<Message, F: Fn() -> bool> Widget<Message, Theme, Renderer> for Unloaded<'_, Message, F> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Placed>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(Placed::default())
    }

    fn children(&self) -> Vec<Tree> {
        self.notice.iter().map(Tree::new).collect()
    }

    fn diff(&mut self, tree: &mut Tree) {
        match &mut self.notice {
            Some(notice) => tree.diff_children(std::slice::from_mut(notice)),
            None => tree.children.clear(),
        }
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fixed(self.height))
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let space = Size::new(limits.max().width, self.height);
        if let Some(notice) = &mut self.notice {
            let limits = layout::Limits::new(Size::ZERO, space)
                .shrink(Size::new(2.0 * MARGIN, 0.0))
                .max_width(super::layout::READING_COLUMN);
            let node = notice
                .as_widget_mut()
                .layout(&mut tree.children[0], renderer, &limits);
            let left = ((space.width - node.size().width) / 2.0).max(0.0);
            tree.state.downcast_mut::<Placed>().node = node.move_to(Point::new(left, 0.0));
        }
        layout::Node::new(space)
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
        if let Some(notice) = &mut self.notice {
            let placed = tree.state.downcast_ref::<Placed>();
            placed.follow(layout.bounds(), viewport);
            notice.as_widget_mut().update(
                &mut tree.children[0],
                event,
                placed.layout(layout),
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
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
        let Some(notice) = &self.notice else {
            return mouse::Interaction::None;
        };
        let placed = tree.state.downcast_ref::<Placed>().layout(layout);
        notice
            .as_widget()
            .mouse_interaction(&tree.children[0], placed, cursor, viewport, renderer)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if let Some(notice) = &mut self.notice {
            let placed = tree.state.downcast_ref::<Placed>().layout(layout);
            notice
                .as_widget_mut()
                .operate(&mut tree.children[0], placed, renderer, operation);
        }
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        let Some(notice) = &self.notice else {
            return iced_accessibility::A11yTree::default();
        };
        let placed = tree.state.downcast_ref::<Placed>().layout(layout);
        notice
            .as_widget()
            .a11y_nodes(placed, &tree.children[0], cursor)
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
        let Some(visible) = bounds.intersection(viewport) else {
            return;
        };
        if let Some(notice) = &self.notice {
            let placed = tree.state.downcast_ref::<Placed>();
            placed.follow(bounds, viewport);
            notice.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                placed.layout(layout),
                cursor,
                viewport,
            );
            return;
        }
        if !(self.outlined)() {
            return;
        }
        let color = Color {
            a: 0.07,
            ..crate::design::muted_color(theme)
        };
        let origin = bounds.y;
        let period = |y: f32| ((y - origin) / PERIOD).floor() as i64;
        for index in period(visible.y)..=period(visible.y + visible.height) {
            let start = origin + index as f32 * PERIOD;
            for (line, fraction) in LINES.iter().enumerate() {
                let y = start + INSET + line as f32 * (LINE_HEIGHT + LINE_GAP);
                let bar = Rectangle {
                    x: bounds.x,
                    y,
                    width: bounds.width * fraction,
                    height: LINE_HEIGHT,
                };
                if bar.y < bounds.y || bar.y + bar.height > bounds.y + bounds.height {
                    continue;
                }
                if bar.intersection(&visible).is_none() {
                    continue;
                }
                renderer::Renderer::fill_quad(
                    renderer,
                    renderer::Quad {
                        bounds: bar,
                        border: Border {
                            radius: (LINE_HEIGHT / 2.0).into(),
                            ..Border::default()
                        },
                        shadow: Shadow::default(),
                        snap: true,
                    },
                    Background::Color(color),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Rectangle = Rectangle {
        x: 0.0,
        y: 100.0,
        width: 800.0,
        height: 600.0,
    };
    const NOTICE: f32 = 40.0;

    /// Where on screen the notice of a space from `top` to `bottom` is.
    fn notice(top: f32, bottom: f32) -> Rectangle {
        let placed = Placed {
            node: layout::Node::new(Size::new(300.0, NOTICE)),
            ..Placed::default()
        };
        let space = Rectangle::new(Point::new(0.0, top), Size::new(SCREEN.width, bottom - top));
        placed.follow(space, &SCREEN);
        let node = layout::Node::new(space.size()).move_to(space.position());
        placed.layout(Layout::new(&node)).bounds()
    }

    /// The space is seen in part above the loaded rows, in part below them,
    /// or over the whole screen.
    #[test]
    fn the_notice_is_amid_what_is_seen_of_the_space() {
        for (top, bottom, seen) in [
            (-5_000.0, 300.0, (100.0, 300.0)),
            (450.0, 9_000.0, (450.0, 700.0)),
            (-5_000.0, 9_000.0, (100.0, 700.0)),
        ] {
            let at = notice(top, bottom);
            assert!(
                (at.center_y() - (seen.0 + seen.1) / 2.0).abs() <= 1.0,
                "{at:?}"
            );
        }
    }

    /// A strip lower than the notice shows part of it. The rest is past the
    /// screen's edge and never over the rows.
    #[test]
    fn the_notice_never_covers_loaded_rows() {
        for strip in [1.0, 10.0, 39.0, 60.0] {
            let above = notice(-1_000.0, SCREEN.y + strip);
            assert!(above.y + above.height <= SCREEN.y + strip, "{above:?}");
            let bottom = SCREEN.y + SCREEN.height;
            let below = notice(bottom - strip, 9_000.0);
            assert!(below.y >= bottom - strip, "{below:?}");
        }
    }
}
