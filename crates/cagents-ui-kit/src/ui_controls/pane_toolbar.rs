//! A pane's title with its controls, which wrap beneath it rather than run
//! past the pane's edge.
//!
//! A pane's header is a row: its title, then a filter that fills the space
//! between, then pickers and buttons at the end. In a pane narrower than all
//! of them, a row lays them out at their natural widths anyway, so the last
//! controls are drawn past the pane's edge, cut off, and the accessibility
//! tree reports a sliver of each. Here the controls that do not fit move to
//! a line beneath, still in order and at the end, and every control keeps
//! its whole size.

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Operation, Tree},
};
use cosmic::iced::{Event, Length, Point, Rectangle, Size, Vector, mouse};
use cosmic::{Element, Renderer, Theme};

/// `title` at the start of a pane's header, followed by the controls added
/// with [`push`](PaneToolbar::push) and
/// [`push_flexible`](PaneToolbar::push_flexible).
///
/// The controls are placed in order, filling each line before starting the
/// next, the first line after the title. Each line ends at the header's end:
/// a flexible control on it takes the width the others leave, and a line
/// without one is aligned to the end. A control on a line of its own that is
/// wider than the header is the only thing that can overflow it.
pub fn pane_toolbar<'a, Message: 'a>(
    title: impl Into<Element<'a, Message>>,
) -> PaneToolbar<'a, Message> {
    PaneToolbar {
        children: vec![title.into()],
        flexible: vec![None],
        kept: false,
        spacing: 0.0,
        line_spacing: 0.0,
        line_height: 0.0,
    }
}

/// The header of a pane that says what it is elsewhere: `field`, which fills
/// the first line, before its controls. It is never narrower than
/// `min_width`; controls that would make it so wrap beneath it.
pub fn field_toolbar<'a, Message: 'a>(
    field: impl Into<Element<'a, Message>>,
    min_width: f32,
) -> PaneToolbar<'a, Message> {
    PaneToolbar {
        flexible: vec![Some(min_width)],
        ..pane_toolbar(field)
    }
}

pub struct PaneToolbar<'a, Message> {
    /// The title or field, what keeps the first line's end, then each
    /// control in order; see [`order`](Self::order).
    children: Vec<Element<'a, Message>>,
    /// For each child, the narrowest a flexible one may become.
    flexible: Vec<Option<f32>>,
    /// Whether the second child keeps the end of the first line.
    kept: bool,
    spacing: f32,
    line_spacing: f32,
    line_height: f32,
}

impl<'a, Message> PaneToolbar<'a, Message> {
    /// A control at its natural width.
    pub fn push(mut self, control: impl Into<Element<'a, Message>>) -> Self {
        self.children.push(control.into());
        self.flexible.push(None);
        self
    }

    /// A control that takes the width its line leaves, such as a filter
    /// that rests as a button at the end of its slot and opens as a field
    /// there. It is placed as though `min_width` wide, so opening it moves
    /// nothing when the minimum is its resting width.
    pub fn push_flexible(
        mut self,
        control: impl Into<Element<'a, Message>>,
        min_width: f32,
    ) -> Self {
        self.children.push(control.into());
        self.flexible.push(Some(min_width));
        self
    }

    /// Controls that keep the end of the first line whatever wraps beneath
    /// it, such as the ones that open and close what is beside the pane.
    /// They hold on to their state, the keyboard's focus with it, as the
    /// controls before them come and go.
    pub fn keep(mut self, control: impl Into<Element<'a, Message>>) -> Self {
        debug_assert!(!self.kept, "one control keeps the first line's end");
        self.children.insert(1, control.into());
        self.flexible.insert(1, None);
        self.kept = true;
        self
    }

    /// The children as they are read: what is kept comes after the rest,
    /// though its place among them never changes.
    fn order(&self) -> Vec<usize> {
        let count = self.children.len();
        if self.kept {
            std::iter::once(0).chain(2..count).chain([1]).collect()
        } else {
            (0..count).collect()
        }
    }

    /// The gap after the title and between controls on a line.
    pub fn spacing(mut self, spacing: f32) -> Self {
        self.spacing = spacing;
        self
    }

    /// The gap between lines.
    pub fn line_spacing(mut self, spacing: f32) -> Self {
        self.line_spacing = spacing;
        self
    }

    /// The least height of a line, such as a control's, so a line keeps its
    /// height when a lower control, such as an opened filter field, takes a
    /// button's place on it.
    pub fn line_height(mut self, height: f32) -> Self {
        self.line_height = height;
        self
    }
}

impl<'a, Message: 'a> From<PaneToolbar<'a, Message>> for Element<'a, Message> {
    fn from(widget: PaneToolbar<'a, Message>) -> Self {
        Element::new(widget)
    }
}

impl<Message> Widget<Message, Theme, Renderer> for PaneToolbar<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(&mut self.children);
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
        let width = limits.max().width;
        let height = limits.max().height;
        let spacing = self.spacing;
        let loose = layout::Limits::new(Size::ZERO, Size::new(width, height));
        // A flexible control is laid out once its line's width is known.
        // Everything below goes by the order the children are read in.
        let order = self.order();
        let flexible: Vec<Option<f32>> = order.iter().map(|&child| self.flexible[child]).collect();
        let mut nodes: Vec<Option<layout::Node>> = order
            .iter()
            .zip(&flexible)
            .map(|(&child, flexible)| {
                flexible.is_none().then(|| {
                    self.children[child].as_widget_mut().layout(
                        &mut tree.children[child],
                        renderer,
                        &loose,
                    )
                })
            })
            .collect();
        let widths: Vec<f32> = nodes
            .iter()
            .zip(&flexible)
            .map(|(node, flexible)| match (node, flexible) {
                (Some(node), _) => node.size().width,
                (None, minimum) => minimum.unwrap_or_default(),
            })
            .collect();

        // The first line ends where the controls that keep its end start.
        let placed = widths.len() - usize::from(self.kept);
        let first_width = if self.kept {
            (width - widths[placed] - spacing).max(0.0)
        } else {
            width
        };

        // Fill each line in order; the title or field always starts the first.
        let mut lines = vec![0..1];
        let mut used = widths[0];
        for (index, child_width) in widths[..placed].iter().enumerate().skip(1) {
            let room = if lines.len() == 1 { first_width } else { width };
            // Every line holds at least the child that started it.
            let line = lines.last_mut().expect("the title's line");
            if used + spacing + child_width > room {
                lines.push(index..index + 1);
                used = *child_width;
            } else {
                used += spacing + child_width;
                line.end = index + 1;
            }
        }

        // A field that starts the header is laid out as its controls are.
        let titled = flexible[0].is_none();
        let mut y = 0.0;
        for line in &lines {
            let room = if line.start == 0 { first_width } else { width };
            let first = titled && line.start == 0;
            let controls = line.start + usize::from(first)..line.end;
            let natural = widths[line.clone()].iter().sum::<f32>()
                + spacing * line.len().saturating_sub(1) as f32;
            let sharing = controls
                .clone()
                .filter(|index| flexible[*index].is_some())
                .count();
            // Without a bound, a flexible control keeps its minimum.
            let share = if sharing == 0 || !width.is_finite() {
                0.0
            } else {
                (room - natural).max(0.0) / sharing as f32
            };
            for index in controls.clone() {
                if nodes[index].is_none() {
                    // Alone on its line, even its minimum may be too much.
                    let fixed = if line.len() == 1 {
                        (widths[index] + share).min(room)
                    } else {
                        widths[index] + share
                    };
                    let child = order[index];
                    nodes[index] = Some(self.children[child].as_widget_mut().layout(
                        &mut tree.children[child],
                        renderer,
                        &layout::Limits::new(Size::new(fixed, 0.0), Size::new(fixed, height)),
                    ));
                }
            }
            let laid = |index: usize| nodes[index].as_ref().expect("laid out").size();
            let kept = (self.kept && line.start == 0).then_some(placed);
            let line_height = line
                .clone()
                .chain(kept)
                .map(laid)
                .map(|size| size.height)
                .fold(self.line_height, f32::max);
            // A child taller than a line, such as tabs wrapped onto two,
            // keeps the line's top, and the rest are centred on its first
            // line-height beside it rather than floating between its lines.
            let band = if self.line_height > 0.0 {
                self.line_height.min(line_height)
            } else {
                line_height
            };
            let offset = |height: f32| ((band - height) / 2.0).max(0.0);
            // The controls end the line; the title stays at its start.
            let controls_width = controls
                .clone()
                .map(laid)
                .map(|size| size.width)
                .sum::<f32>()
                + spacing * controls.len().saturating_sub(1) as f32;
            let mut x = (room - controls_width).max(0.0);
            if first {
                let size = laid(0);
                nodes[0]
                    .as_mut()
                    .expect("laid out")
                    .move_to_mut(Point::new(0.0, y + offset(size.height)));
                x = x.max(size.width + spacing);
            }
            for index in controls {
                let node = nodes[index].as_mut().expect("laid out");
                let size = node.size();
                node.move_to_mut(Point::new(x, y + offset(size.height)));
                x += size.width + spacing;
            }
            if let Some(index) = kept {
                let node = nodes[index].as_mut().expect("laid out");
                let size = node.size();
                let x = (width - size.width).max(0.0);
                node.move_to_mut(Point::new(x, y + offset(size.height)));
            }
            y += line_height + self.line_spacing;
        }
        let mut nodes: Vec<(usize, layout::Node)> = order
            .into_iter()
            .zip(nodes)
            .map(|(child, node)| (child, node.expect("laid out")))
            .collect();
        nodes.sort_unstable_by_key(|(child, _)| *child);
        layout::Node::with_children(
            Size::new(width, y - self.line_spacing),
            nodes.into_iter().map(|(_, node)| node).collect(),
        )
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.container(None, layout.bounds());
        let order = self.order();
        let layouts: Vec<_> = layout.children().collect();
        operation.traverse(&mut |operation| {
            for &child in &order {
                self.children[child].as_widget_mut().operate(
                    &mut tree.children[child],
                    layouts[child],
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
        for ((child, state), layout) in self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .zip(layout.children())
        {
            child.as_widget_mut().update(
                state, event, layout, cursor, renderer, clipboard, shell, viewport,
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
            .map(|((child, state), layout)| {
                child
                    .as_widget()
                    .mouse_interaction(state, layout, cursor, viewport, renderer)
            })
            .max()
            .unwrap_or_default()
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
        for ((child, state), layout) in self
            .children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .filter(|(_, layout)| layout.bounds().intersects(viewport))
        {
            child
                .as_widget()
                .draw(state, renderer, theme, style, layout, cursor, viewport);
        }
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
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
        let layouts: Vec<_> = layout.children().collect();
        iced_accessibility::A11yTree::join(self.order().into_iter().map(|child| {
            self.children[child].as_widget().a11y_nodes(
                layouts[child].with_virtual_offset(layout.virtual_offset()),
                &tree.children[child],
                cursor,
            )
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::accessibility_probe::headless_renderer;
    use cosmic::widget;

    fn control(width: f32) -> Element<'static, ()> {
        widget::Space::new()
            .width(Length::Fixed(width))
            .height(Length::Fixed(20.0))
            .into()
    }

    /// The title's bounds, then each control's, in a header `width` wide: a
    /// 60px title, a filter resting at 20px, then `controls`.
    fn lay_out(controls: &[f32], width: f32) -> Vec<Rectangle> {
        let filter = widget::container(control(20.0))
            .width(Length::Fill)
            .align_x(cosmic::iced::Alignment::End);
        lay_out_after(
            pane_toolbar(control(60.0)).push_flexible(filter, 20.0),
            controls,
            width,
        )
    }

    fn lay_out_after(
        toolbar: PaneToolbar<'static, ()>,
        controls: &[f32],
        width: f32,
    ) -> Vec<Rectangle> {
        let renderer = headless_renderer();
        let mut element: Element<'static, ()> = controls
            .iter()
            .fold(toolbar, |toolbar, width| toolbar.push(control(*width)))
            .spacing(4.0)
            .line_spacing(6.0)
            .into();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, 1000.0)),
        );
        node.children().iter().map(layout::Node::bounds).collect()
    }

    #[test]
    fn one_line_ends_at_the_header_end_with_the_filter_taking_the_rest() {
        let bounds = lay_out(&[50.0, 80.0], 400.0);
        let [title, filter, picker, switch] = bounds[..] else {
            panic!("{bounds:?}");
        };
        assert_eq!(title.x, 0.0);
        assert_eq!(filter.x, title.width + 4.0);
        assert_eq!(filter.x + filter.width + 4.0, picker.x);
        assert_eq!(picker.x + picker.width + 4.0, switch.x);
        assert_eq!(switch.x + switch.width, 400.0);
        assert!(
            bounds.iter().all(|bounds| bounds.y == title.y),
            "{bounds:?}"
        );
    }

    #[test]
    fn controls_that_do_not_fit_wrap_beneath_in_order_at_the_end() {
        // 60 + 4 + 20 + 4 + 50 = 138 fits; the 80px switch does not.
        let bounds = lay_out(&[50.0, 80.0, 20.0], 160.0);
        let [title, filter, picker, switch, open] = bounds[..] else {
            panic!("{bounds:?}");
        };
        assert_eq!(filter.y, title.y, "{bounds:?}");
        assert_eq!(picker.x + picker.width, 160.0, "{bounds:?}");
        assert_eq!(filter.x + filter.width + 4.0, picker.x);
        assert_eq!(switch.y, title.y + title.height + 6.0, "{bounds:?}");
        assert_eq!(open.y, switch.y);
        assert_eq!(switch.x + switch.width + 4.0, open.x);
        assert_eq!(open.x + open.width, 160.0);
        for bounds in &bounds {
            assert!(
                bounds.x >= 0.0 && bounds.x + bounds.width <= 160.0,
                "{bounds:?}"
            );
        }
    }

    #[test]
    fn a_line_too_narrow_for_two_controls_takes_one_each() {
        // 60 + 4 + 20 = 84 holds the filter beside the title, and no more.
        let bounds = lay_out(&[50.0, 80.0], 90.0);
        let [title, filter, picker, switch] = bounds[..] else {
            panic!("{bounds:?}");
        };
        assert_eq!(filter.y, title.y);
        assert!(picker.y > title.y && switch.y > picker.y, "{bounds:?}");
        assert_eq!(filter.x + filter.width, 90.0);
        assert_eq!(picker.x + picker.width, 90.0);
        assert_eq!(switch.x + switch.width, 90.0);
    }

    /// A field that needs 100px takes what its line's controls leave, and a
    /// control that would leave it less goes beneath.
    #[test]
    fn a_field_fills_the_first_line_and_keeps_the_room_it_needs() {
        let field = || {
            let field = widget::Space::new()
                .width(Length::Fill)
                .height(Length::Fixed(20.0));
            field_toolbar(field, 100.0)
        };
        let bounds = lay_out_after(field(), &[50.0, 80.0], 400.0);
        let [wide, picker, switch] = bounds[..] else {
            panic!("{bounds:?}");
        };
        assert_eq!((wide.x, wide.width), (0.0, 400.0 - 54.0 - 84.0));
        assert_eq!(picker.x, wide.width + 4.0);
        assert_eq!(switch.x + switch.width, 400.0);
        assert_eq!((picker.y, switch.y), (wide.y, wide.y));

        // 100 + 4 + 50 = 154 fits; the 80px switch does not.
        let bounds = lay_out_after(field(), &[50.0, 80.0], 160.0);
        let [narrow, picker, switch] = bounds[..] else {
            panic!("{bounds:?}");
        };
        assert_eq!((narrow.x, narrow.width), (0.0, 160.0 - 54.0));
        assert_eq!(picker.y, narrow.y);
        assert_eq!(switch.y, narrow.height + 6.0);
        assert_eq!(switch.x + switch.width, 160.0);
    }

    #[test]
    fn controls_beside_a_wrapped_title_line_up_with_its_first_line() {
        // Tabs wrapped onto two lines make the title 46px tall; the 20px
        // control sits on its first 24px line, not between the two.
        let renderer = headless_renderer();
        let short = |height: f32| -> Element<'static, ()> {
            widget::Space::new()
                .width(Length::Fixed(30.0))
                .height(Length::Fixed(height))
                .into()
        };
        let mut element: Element<'static, ()> = pane_toolbar(short(46.0))
            .push(short(20.0))
            .push(short(24.0))
            .spacing(4.0)
            .line_height(24.0)
            .into();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(200.0, 1000.0)),
        );
        let bounds: Vec<_> = node.children().iter().map(layout::Node::bounds).collect();
        let [title, small, button] = bounds[..] else {
            panic!("{bounds:?}");
        };
        assert_eq!(title.y, 0.0);
        assert_eq!(small.y, 2.0, "{bounds:?}");
        assert_eq!(button.y, 0.0, "{bounds:?}");
        assert_eq!(node.size().height, 46.0);
    }

    /// What keeps the first line's end is there however many of the controls
    /// before it wrap, and the field gives way to it where nothing else can.
    #[test]
    fn kept_controls_stay_at_the_end_of_the_first_line() {
        let field = || {
            widget::Space::new()
                .width(Length::Fill)
                .height(Length::Fixed(20.0))
        };
        let toolbar = || {
            field_toolbar(field(), 50.0)
                .push(control(40.0))
                .push(control(30.0))
                .keep(control(20.0))
        };
        let lay_out = |width| {
            let mut bounds = lay_out_after(toolbar(), &[], width);
            // As they are read: what is kept is the second child.
            bounds[1..].rotate_left(1);
            bounds
        };
        // Wide enough: the field fills, then the controls, then what is kept.
        let wide = lay_out(200.0);
        assert_eq!((wide[0].x, wide[0].width), (0.0, 98.0));
        assert_eq!((wide[1].x, wide[2].x, wide[3].x), (102.0, 146.0, 180.0));
        assert!(wide.iter().all(|bounds| bounds.y == 0.0));
        // The last control wraps beneath, to the end of its own line.
        let narrow = lay_out(120.0);
        assert_eq!((narrow[0].width, narrow[1].x), (52.0, 56.0));
        assert_eq!((narrow[2].x, narrow[2].y), (90.0, 26.0));
        assert_eq!((narrow[3].x, narrow[3].y), (100.0, 0.0));
        // Both do, and the field is narrower than it asked to be.
        let least = lay_out(74.0);
        assert_eq!((least[0].width, least[3].x), (50.0, 54.0));
        assert_eq!((least[1].x, least[2].x), (0.0, 44.0));
        assert_eq!((least[1].y, least[2].y), (26.0, 26.0));
        assert_eq!(lay_out(60.0)[0].width, 36.0);
    }
}
