//! A label with something that must stay beside it, such as a duration or
//! a picker's chevron.
//!
//! In a row sized to its contents, iced lays out each child in turn with the
//! room the earlier ones left, so a long label takes the whole width and
//! pushes whatever follows it out of view. This lays out the trailing element
//! first and gives the label what is left, while the pair still shrinks to a
//! short label rather than stretching across its row.

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer,
    widget::{Operation, Tree},
};
use cosmic::iced::{Event, Length, Point, Rectangle, Size, Vector};
use cosmic::{Element, Renderer, Theme};

/// `lead`, held to the room `trail` leaves it, followed by `trail`, the two
/// centred on one another vertically. Give `lead` a
/// [`FadeText`](super::FadeText), which fades where it is held short.
pub fn trailing<'a, Message: 'a>(
    lead: impl Into<Element<'a, Message>>,
    trail: impl Into<Element<'a, Message>>,
    spacing: f32,
) -> Element<'a, Message> {
    trailing_keeping(lead, trail, spacing, 0.0)
}

/// [`trailing`], where `trail` gives way too: it is held to what leaves
/// `lead` at least `keep` wide, or its whole width where that is less, so a
/// long trail, such as a state that says what it waits for, fades rather
/// than taking the name beside it out of view. Give both a
/// [`FadeText`](super::FadeText).
pub fn trailing_keeping<'a, Message: 'a>(
    lead: impl Into<Element<'a, Message>>,
    trail: impl Into<Element<'a, Message>>,
    spacing: f32,
    keep: f32,
) -> Element<'a, Message> {
    Element::new(Trailing {
        children: [lead.into(), trail.into()],
        spacing,
        keep,
        least: 0.0,
        apart: false,
    })
}

/// [`trailing_keeping`] across the whole of its row, with `trail` at the far
/// edge. The lead still has all the room the trail leaves, however little it
/// is sure to keep.
pub fn trailing_apart<'a, Message: 'a>(
    lead: impl Into<Element<'a, Message>>,
    trail: impl Into<Element<'a, Message>>,
    spacing: f32,
    keep: f32,
) -> Element<'a, Message> {
    Element::new(Trailing {
        children: [lead.into(), trail.into()],
        spacing,
        keep,
        least: 0.0,
        apart: true,
    })
}

/// [`trailing`], where `lead` is left out if `trail` leaves it less than
/// `least`, or than its whole width where that is less, since what would show
/// of it says nothing.
pub fn trailing_yielding<'a, Message: 'a>(
    lead: impl Into<Element<'a, Message>>,
    trail: impl Into<Element<'a, Message>>,
    spacing: f32,
    least: f32,
) -> Element<'a, Message> {
    Element::new(Trailing {
        children: [lead.into(), trail.into()],
        spacing,
        keep: 0.0,
        least,
        apart: false,
    })
}

struct Trailing<'a, Message> {
    children: [Element<'a, Message>; 2],
    spacing: f32,
    /// The least room the lead keeps from the trail.
    keep: f32,
    /// With less room than this, or than its own width, the lead is left out.
    least: f32,
    /// Whether the pair fills its row, the trail at the far edge.
    apart: bool,
}

impl<Message> Trailing<'_, Message> {
    fn width(&self) -> Length {
        if self.apart {
            Length::Fill
        } else {
            Length::Shrink
        }
    }
}

impl<Message> Widget<Message, Theme, Renderer> for Trailing<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(&mut self.children);
    }

    fn size(&self) -> Size<Length> {
        Size::new(self.width(), Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let max = limits.max();
        let compression = limits.compression();
        // A lead narrower than the room kept for it keeps only its own
        // width, so a short name leaves the rest to the trail.
        let natural = if self.keep > 0.0 || self.least > 0.0 {
            self.children[0]
                .as_widget_mut()
                .layout(
                    &mut tree.children[0],
                    renderer,
                    &layout::Limits::with_compression(Size::ZERO, max, compression),
                )
                .size()
                .width
        } else {
            0.0
        };
        let trail_room = if self.keep > 0.0 {
            let keep = self.keep.min(natural);
            Size::new((max.width - keep - self.spacing).max(0.0), max.height)
        } else {
            max
        };
        let trail = self.children[1].as_widget_mut().layout(
            &mut tree.children[1],
            renderer,
            &layout::Limits::with_compression(Size::ZERO, trail_room, compression),
        );
        let mut room = (max.width - trail.size().width - self.spacing).max(0.0);
        if room < self.least.min(natural) {
            room = 0.0;
        }
        let lead = self.children[0].as_widget_mut().layout(
            &mut tree.children[0],
            renderer,
            &layout::Limits::with_compression(Size::ZERO, Size::new(room, max.height), compression),
        );
        // However wide the lead reports itself, the trail starts where the
        // room given to the lead ends at the latest. A lead left out takes
        // no spacing either.
        let lead_width = lead.size().width.min(room);
        let trail_x = if lead_width > 0.0 {
            lead_width + self.spacing
        } else {
            0.0
        };
        let height = lead.size().height.max(trail.size().height);
        let size = limits.resolve(
            self.width(),
            Length::Shrink,
            Size::new(trail_x + trail.size().width, height),
        );
        let trail_x = if self.apart {
            trail_x.max(size.width - trail.size().width)
        } else {
            trail_x
        };
        let centred = |node: &layout::Node| (size.height - node.size().height) / 2.0;
        let lead_y = centred(&lead);
        let trail_y = centred(&trail);
        layout::Node::with_children(
            size,
            vec![
                lead.move_to(Point::new(0.0, lead_y)),
                trail.move_to(Point::new(trail_x, trail_y)),
            ],
        )
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.traverse(&mut |operation| {
            for ((child, state), child_layout) in self
                .children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(layout.children())
            {
                child.as_widget_mut().operate(
                    state,
                    child_layout.with_virtual_offset(layout.virtual_offset()),
                    renderer,
                    operation,
                );
            }
        });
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
        for ((child, state), child_layout) in self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .zip(layout.children())
        {
            child.as_widget_mut().update(
                state,
                event,
                child_layout.with_virtual_offset(layout.virtual_offset()),
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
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
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        for ((child, state), child_layout) in self
            .children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
        {
            child.as_widget().draw(
                state,
                renderer,
                theme,
                style,
                child_layout.with_virtual_offset(layout.virtual_offset()),
                cursor,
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
        self.children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .map(|((child, state), child_layout)| {
                child.as_widget().mouse_interaction(
                    state,
                    child_layout.with_virtual_offset(layout.virtual_offset()),
                    cursor,
                    viewport,
                    renderer,
                )
            })
            .max()
            .unwrap_or_default()
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        overlay::from_children(
            &mut self.children,
            tree,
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
        iced_accessibility::A11yTree::join(
            self.children
                .iter()
                .zip(&tree.children)
                .zip(layout.children())
                .map(|((child, state), child_layout)| {
                    child.as_widget().a11y_nodes(
                        child_layout.with_virtual_offset(layout.virtual_offset()),
                        state,
                        cursor,
                    )
                }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use cosmic::widget;

    fn fixed<'a>(width: f32, height: f32) -> Element<'a, ()> {
        widget::Space::new().width(width).height(height).into()
    }

    /// Lays out `lead` and a 40-wide trail in a row sized to its contents,
    /// as a group's header is, `available` wide: the lead's and the trail's
    /// bounds.
    fn header(lead: Element<'static, ()>, available: f32) -> (Rectangle, Rectangle) {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut element: Element<'_, ()> = widget::container(
            widget::row::with_children(vec![
                fixed(16.0, 16.0),
                trailing(lead, fixed(40.0, 16.0), 8.0),
            ])
            .spacing(8.0),
        )
        .width(Length::Shrink)
        .into();
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(available, 600.0)),
        );
        let row = Layout::new(&node).children().next().unwrap();
        let pair = row.children().nth(1).unwrap();
        let mut parts = pair.children().map(|part| part.bounds());
        (parts.next().unwrap(), parts.next().unwrap())
    }

    /// A heading wider than the pane, even one that reports more than the
    /// room it was given, leaves the trail in view at the pane's edge.
    #[test]
    fn a_long_heading_leaves_its_trail_in_view() {
        for available in [200.0_f32, 320.0, 900.0] {
            for lead in [
                widget::container(fixed(5000.0, 16.0))
                    .width(Length::Fill)
                    .clip(true)
                    .into(),
                fixed(5000.0, 16.0),
            ] {
                let (lead, trail) = header(lead, available);
                assert!(lead.x + lead.width <= trail.x - 8.0 + 0.01, "{available}");
                assert_eq!(trail.x + trail.width, available, "{available}");
            }
        }
    }

    /// A short heading keeps the pair to its own width, so the header does
    /// not stretch across the pane.
    #[test]
    fn a_short_heading_keeps_its_trail_beside_it() {
        let (lead, trail) = header(fixed(60.0, 16.0), 900.0);
        assert_eq!(lead.width, 60.0);
        assert_eq!(trail.x, lead.x + 60.0 + 8.0);
        assert!(trail.x + trail.width < 200.0);
    }

    /// A lead with too little room to say anything is left out, and its trail
    /// starts the line; one that is short in itself stays.
    #[test]
    fn a_lead_yields_rather_than_show_a_sliver() {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        for (lead, available, shown) in [
            (5000.0, 200.0, 0.0),
            (5000.0, 300.0, 192.0),
            (60.0, 200.0, 60.0),
        ] {
            let mut element: Element<'_, ()> = trailing_yielding(
                widget::container(fixed(lead, 16.0)).clip(true),
                fixed(100.0, 16.0),
                8.0,
                120.0,
            );
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(available, 600.0)),
            );
            let mut parts = Layout::new(&node).children().map(|part| part.bounds());
            let (lead, trail) = (parts.next().unwrap(), parts.next().unwrap());
            assert_eq!(lead.width, shown, "{available}");
            let after = if shown > 0.0 { shown + 8.0 } else { 0.0 };
            assert_eq!(trail.x, after, "{available}");
        }
    }

    /// A trail that keeps room for its lead gives way to it: however long,
    /// it leaves the lead the room kept, and the pair stays in its row.
    #[test]
    fn a_long_trail_keeps_its_leads_room() {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut element: Element<'_, ()> = trailing_keeping(
            fixed(60.0, 16.0),
            widget::container(fixed(5000.0, 16.0))
                .width(Length::Fill)
                .clip(true),
            8.0,
            48.0,
        );
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(200.0, 600.0)),
        );
        let mut parts = Layout::new(&node).children().map(|part| part.bounds());
        let (lead, trail) = (parts.next().unwrap(), parts.next().unwrap());
        assert_eq!(lead.width, 48.0);
        assert_eq!(trail.x, 48.0 + 8.0);
        assert_eq!(trail.x + trail.width, 200.0);

        // A lead shorter than the room kept keeps only its own width.
        let mut element: Element<'_, ()> = trailing_keeping(
            fixed(20.0, 16.0),
            widget::container(fixed(5000.0, 16.0))
                .width(Length::Fill)
                .clip(true),
            8.0,
            48.0,
        );
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(200.0, 600.0)),
        );
        let mut parts = Layout::new(&node).children().map(|part| part.bounds());
        let (lead, trail) = (parts.next().unwrap(), parts.next().unwrap());
        assert_eq!(lead.width, 20.0);
        assert_eq!(trail.x, 20.0 + 8.0);
        assert_eq!(trail.x + trail.width, 200.0);
    }

    /// A name given less than its least room is left out with its spacing,
    /// and the trail moves up beside what came before; given that much, it
    /// is drawn cut short.
    #[test]
    fn a_name_without_its_least_room_is_left_out() {
        let name = || -> Element<'static, ()> {
            crate::ui_controls::FadeText::caption("A synthetic account with a long name")
                .least(28.0)
                .into()
        };
        // 16 + 8 before the pair, 40 for the trail and 8 between.
        let (lead, trail) = header(name(), 16.0 + 8.0 + 20.0 + 8.0 + 40.0);
        assert_eq!(lead.width, 0.0);
        assert_eq!(trail.x, lead.x, "no spacing after a name left out");
        let (lead, trail) = header(name(), 16.0 + 8.0 + 40.0 + 8.0 + 40.0);
        assert!((lead.width - 40.0).abs() < 0.5, "{lead:?}");
        assert_eq!(trail.x, lead.x + lead.width + 8.0);
    }

    /// Across a row, the trail holds the far edge, and the lead has whatever
    /// the trail leaves, not only what it is sure to keep.
    #[test]
    fn a_pair_apart_fills_its_row() {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        for (lead_width, available, lead_drawn, trail_x) in [
            (20.0_f32, 300.0_f32, 20.0_f32, 260.0_f32),
            (200.0, 300.0, 200.0, 260.0),
            (400.0, 300.0, 252.0, 260.0),
        ] {
            let mut element: Element<'_, ()> =
                trailing_apart(fixed(lead_width, 16.0), fixed(40.0, 16.0), 8.0, 60.0);
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(available, 600.0)),
            );
            assert_eq!(node.size().width, available);
            let mut parts = Layout::new(&node).children().map(|part| part.bounds());
            assert_eq!(parts.next().unwrap().width, lead_drawn);
            assert_eq!(parts.next().unwrap().x, trail_x);
        }
    }
}
