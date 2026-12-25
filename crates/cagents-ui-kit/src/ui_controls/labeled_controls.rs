//! A label with trailing controls that move beneath it when a line cannot
//! hold both.

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Operation, Tree},
};
use cosmic::iced::{Event, Length, Point, Rectangle, Size, Vector, alignment::Horizontal, mouse};
use cosmic::{Element, Renderer, Theme};

/// Lays out `label` with `controls` at the end of the same line while the
/// label keeps at least [`min_label`](LabeledControls::min_label) of width,
/// or its natural width if that is less. Otherwise the label takes the whole
/// line and the controls follow beneath it, aligned by
/// [`stacked_align`](LabeledControls::stacked_align) (to the end by default)
/// and wrapped onto further lines as needed.
///
/// Controls keep their natural widths and their order, so an action's keys
/// and buttons are never squeezed out of view by a long label, and a short
/// label is never wrapped to make room for controls that would fit.
pub fn labeled_controls<'a, Message: 'a>(
    label: impl Into<Element<'a, Message>>,
    controls: impl IntoIterator<Item = Element<'a, Message>>,
) -> LabeledControls<'a, Message> {
    let mut children = vec![label.into()];
    children.extend(controls);
    LabeledControls {
        children,
        min_label: 0.0,
        spacing: 0.0,
        label_gap: 0.0,
        stacked_gap: None,
        stacked_align: Horizontal::Right,
        stacked_outdent: 0.0,
        stack_if_shorter: false,
    }
}

pub struct LabeledControls<'a, Message> {
    /// The label, then each control in order.
    children: Vec<Element<'a, Message>>,
    min_label: f32,
    spacing: f32,
    label_gap: f32,
    stacked_gap: Option<f32>,
    stacked_align: Horizontal,
    stacked_outdent: f32,
    stack_if_shorter: bool,
}

impl<Message> LabeledControls<'_, Message> {
    /// The narrowest the label may become beside the controls before they
    /// move beneath it.
    pub fn min_label(mut self, width: f32) -> Self {
        self.min_label = width;
        self
    }

    /// The gap between controls, and between lines of controls.
    pub fn spacing(mut self, spacing: f32) -> Self {
        self.spacing = spacing;
        self
    }

    /// The gap between the label and the controls beside or beneath it.
    pub fn label_gap(mut self, gap: f32) -> Self {
        self.label_gap = gap;
        self
    }

    /// Overrides the vertical gap between the label and the controls when
    /// they stack beneath it, leaving [`Self::label_gap`] for the inline row.
    pub fn stacked_gap(mut self, gap: f32) -> Self {
        self.stacked_gap = Some(gap);
        self
    }

    /// How each wrapped line of controls aligns once they move beneath the
    /// label. Defaults to [`Horizontal::Right`].
    pub fn stacked_align(mut self, align: Horizontal) -> Self {
        self.stacked_align = align;
        self
    }

    /// Shifts left-aligned stacked control lines left by `outdent` so a
    /// [`quiet`](super::button::quiet) button's label aligns flush with the
    /// text above it, while keeping inline controls unshifted. Ignored unless
    /// [`Self::stacked_align`] is [`Horizontal::Left`]; the enclosing container
    /// must leave `outdent` of leading padding free.
    pub fn stacked_outdent(mut self, outdent: f32) -> Self {
        self.stacked_outdent = outdent.max(0.0);
        self
    }

    /// Also moves the controls beneath the label when wrapping the label
    /// beside them would make the row taller than stacking them. Keeps height
    /// monotonic when additional controls appear beside the same text.
    pub fn stack_if_shorter(mut self) -> Self {
        self.stack_if_shorter = true;
        self
    }
}

/// One wrapped line of `nodes[start..]`: its exclusive end index, total width,
/// and tallest control height.
fn next_control_line(
    nodes: &[layout::Node],
    start: usize,
    line_width: f32,
    spacing: f32,
) -> (usize, f32, f32) {
    let mut end = start;
    let mut used = 0.0;
    let mut line = 0.0_f32;
    while end < nodes.len() {
        let size = nodes[end].size();
        let next = size.width + if end > start { spacing } else { 0.0 };
        if end > start && used + next > line_width {
            break;
        }
        used += next;
        line = line.max(size.height);
        end += 1;
    }
    (end, used, line)
}

fn wrapped_controls_height(nodes: &[layout::Node], line_width: f32, spacing: f32) -> f32 {
    let mut start = 0;
    let mut height = 0.0;
    while start < nodes.len() {
        let (end, _, line) = next_control_line(nodes, start, line_width, spacing);
        if start > 0 {
            height += spacing;
        }
        height += line;
        start = end;
    }
    height
}

impl<'a, Message: 'a> From<LabeledControls<'a, Message>> for Element<'a, Message> {
    fn from(widget: LabeledControls<'a, Message>) -> Self {
        Element::new(widget)
    }
}

impl<Message> Widget<Message, Theme, Renderer> for LabeledControls<'_, Message> {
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
        let compress_width = limits.compression().width || !width.is_finite();
        let spacing = self.spacing;
        let label_gap = self.label_gap;
        let stacked_gap = self.stacked_gap.unwrap_or(label_gap);
        let (label, controls) = self
            .children
            .split_first_mut()
            .expect("a label is always present");
        let (label_tree, control_trees) =
            tree.children.split_first_mut().expect("one tree per child");
        let loose = layout::Limits::with_compression(
            Size::ZERO,
            Size::new(width, height),
            Size::new(compress_width, limits.compression().height),
        );
        let mut nodes: Vec<layout::Node> = controls
            .iter_mut()
            .zip(control_trees.iter_mut())
            .map(|(control, tree)| control.as_widget_mut().layout(tree, renderer, &loose))
            .collect();

        if nodes.is_empty() {
            let label_node = label.as_widget_mut().layout(label_tree, renderer, &loose);
            let size = limits.resolve(Length::Fill, Length::Shrink, label_node.size());
            return layout::Node::with_children(size, vec![label_node]);
        }

        let controls_width = nodes.iter().map(|node| node.size().width).sum::<f32>()
            + spacing * nodes.len().saturating_sub(1) as f32;
        let controls_row_height = nodes
            .iter()
            .map(|node| node.size().height)
            .fold(0.0_f32, f32::max);
        let beside = width - controls_width - label_gap;
        let fits_beside = if beside >= self.min_label {
            true
        } else if beside >= 0.0 {
            let natural_label = label
                .as_widget_mut()
                .layout(
                    label_tree,
                    renderer,
                    &layout::Limits::with_compression(
                        Size::ZERO,
                        Size::new(f32::INFINITY, height),
                        Size::new(true, false),
                    ),
                )
                .size()
                .width;
            beside >= natural_label.min(self.min_label)
        } else {
            false
        };

        let (line_start, line_width) = match self.stacked_align {
            Horizontal::Left => (-self.stacked_outdent, width + self.stacked_outdent),
            Horizontal::Center | Horizontal::Right => (0.0, width),
        };

        let mut stacked_label: Option<layout::Node> = None;
        if fits_beside {
            let inline_limits = layout::Limits::with_compression(
                Size::ZERO,
                Size::new(beside.max(0.0), height),
                Size::new(compress_width, limits.compression().height),
            );
            let mut label_node = label
                .as_widget_mut()
                .layout(label_tree, renderer, &inline_limits);
            let inline_height = controls_row_height.max(label_node.size().height);

            let prefer_inline = if self.stack_if_shorter && inline_height > controls_row_height {
                let stacked = label.as_widget_mut().layout(label_tree, renderer, &loose);
                let stacked_height = stacked.size().height
                    + stacked_gap
                    + wrapped_controls_height(&nodes, line_width, spacing);
                if inline_height <= stacked_height {
                    // Re-establish the inline layout in `label_tree` so drawing
                    // matches the inline bounds returned below.
                    label_node = label
                        .as_widget_mut()
                        .layout(label_tree, renderer, &inline_limits);
                    true
                } else {
                    stacked_label = Some(stacked);
                    false
                }
            } else {
                true
            };

            if prefer_inline {
                let label_height = label_node.size().height;
                let natural = Size::new(
                    label_node.size().width + label_gap + controls_width,
                    inline_height,
                );
                let size = limits.resolve(Length::Fill, Length::Shrink, natural);
                let mut children =
                    vec![label_node.move_to(Point::new(0.0, (size.height - label_height) / 2.0))];
                let mut x = size.width - controls_width;
                for node in &mut nodes {
                    let node_size = node.size();
                    node.move_to_mut(Point::new(x, (size.height - node_size.height) / 2.0));
                    x += node_size.width + spacing;
                }
                children.append(&mut nodes);
                return layout::Node::with_children(size, children);
            }
        }

        let label_node = stacked_label
            .unwrap_or_else(|| label.as_widget_mut().layout(label_tree, renderer, &loose));
        let mut y = label_node.size().height + stacked_gap;
        let mut max_line_width = label_node.size().width;
        let mut children = vec![label_node];
        // Fill lines in order, then align each line according to `stacked_align`.
        let mut start = 0;
        while start < nodes.len() {
            let (end, used, line) = next_control_line(&nodes, start, line_width, spacing);
            max_line_width = max_line_width.max((line_start + used).max(0.0));
            let mut x = match self.stacked_align {
                Horizontal::Left => line_start,
                Horizontal::Center => ((width - used) / 2.0).max(0.0),
                Horizontal::Right => (width - used).max(0.0),
            };
            for node in &mut nodes[start..end] {
                let size = node.size();
                node.move_to_mut(Point::new(x, y + (line - size.height) / 2.0));
                x += size.width + spacing;
            }
            y += line + spacing;
            start = end;
        }
        children.append(&mut nodes);
        let natural = Size::new(max_line_width, y - spacing);
        let size = limits.resolve(Length::Fill, Length::Shrink, natural);
        layout::Node::with_children(size, children)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.container(None, layout.bounds());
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
            let child_layout = child_layout.with_virtual_offset(layout.virtual_offset());
            if child_layout.bounds().intersects(viewport) {
                child.as_widget().draw(
                    state,
                    renderer,
                    theme,
                    style,
                    child_layout,
                    cursor,
                    viewport,
                );
            }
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

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        dnd_rectangles: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        for ((child, state), child_layout) in self
            .children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
        {
            child.as_widget().drag_destinations(
                state,
                child_layout.with_virtual_offset(layout.virtual_offset()),
                renderer,
                dnd_rectangles,
            );
        }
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
                .zip(layout.children())
                .zip(&tree.children)
                .map(|((child, child_layout), state)| {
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
    use crate::ui_controls::accessibility_probe::headless_renderer;
    use cosmic::widget;

    fn control(width: f32) -> Element<'static, ()> {
        widget::Space::new()
            .width(Length::Fixed(width))
            .height(Length::Fixed(20.0))
            .into()
    }

    /// The label's bounds, then each control's, in a line `width` wide.
    fn lay_out(label: &'static str, controls: &[f32], width: f32) -> Vec<Rectangle> {
        let renderer = headless_renderer();
        let mut element: Element<'static, ()> = labeled_controls(
            crate::design::body(label),
            controls.iter().map(|width| control(*width)),
        )
        .min_label(120.0)
        .spacing(4.0)
        .label_gap(8.0)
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
    fn controls_end_the_line_while_the_label_keeps_its_room() {
        let bounds = lay_out("Find in pane", &[80.0, 20.0, 20.0], 400.0);
        let [label, keys, record, reset] = bounds[..] else {
            panic!("{bounds:?}");
        };
        assert_eq!(reset.x + reset.width, 400.0);
        assert_eq!(record.x + record.width + 4.0, reset.x);
        assert_eq!(keys.x + keys.width + 4.0, record.x);
        assert!(label.x + label.width <= keys.x, "{bounds:?}");
        assert!(
            (label.center_y() - keys.center_y()).abs() < 0.5,
            "{bounds:?}"
        );
    }

    #[test]
    fn controls_move_beneath_and_wrap_in_order_when_the_line_is_full() {
        let bounds = lay_out("Previous channel or worktree", &[120.0, 140.0, 44.0], 200.0);
        let [label, first, second, buttons] = bounds[..] else {
            panic!("{bounds:?}");
        };
        assert!(first.y >= label.y + label.height, "{bounds:?}");
        assert!(second.y >= first.y + first.height, "{bounds:?}");
        assert_eq!(second.y, buttons.y, "{bounds:?}");
        assert_eq!(buttons.x + buttons.width, 200.0);
        assert_eq!(second.x + second.width + 4.0, buttons.x);
        assert_eq!(first.x + first.width, 200.0);
    }

    #[test]
    fn left_aligned_stacked_controls_outdent_and_stay_within_width() {
        let renderer = headless_renderer();
        let measure = |width: f32| {
            let mut element: Element<'static, ()> = labeled_controls(
                crate::design::caption("Claude Code isn't connected. Send a message to continue.")
                    .width(Length::Fill),
                [control(120.0), control(100.0)],
            )
            .min_label(160.0)
            .spacing(8.0)
            .label_gap(8.0)
            .stacked_gap(4.0)
            .stacked_align(Horizontal::Left)
            .stacked_outdent(12.0)
            .into();
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(width, 1000.0)),
            );
            node.children()
                .iter()
                .map(layout::Node::bounds)
                .collect::<Vec<_>>()
        };

        // Narrow: stacked, label takes the full width, controls start at -12
        // and stay within 236.
        let narrow = measure(236.0);
        let [label, first, second] = narrow[..] else {
            panic!("{narrow:?}");
        };
        assert_eq!(label.width, 236.0);
        assert_eq!(first.y, label.y + label.height + 4.0);
        assert_eq!(first.x, -12.0);
        assert_eq!(second.y, first.y);
        assert_eq!(second.x, first.x + first.width + 8.0);
        assert!(second.x + second.width <= 236.0, "{narrow:?}");

        // Wide: inline on one row, controls aligned to the end with no outdent.
        let wide = measure(500.0);
        let [label, first, second] = wide[..] else {
            panic!("{wide:?}");
        };
        assert!(label.width >= 160.0, "{wide:?}");
        assert_eq!(second.x + second.width, 500.0);
        assert_eq!(first.x + first.width + 8.0, second.x);
        assert!(label.x + label.width + 8.0 <= first.x + 0.5, "{wide:?}");
        assert!(
            (label.center_y() - first.center_y()).abs() < 0.5,
            "{wide:?}"
        );
    }

    #[test]
    fn stack_if_shorter_keeps_height_monotonic_when_adding_controls() {
        let renderer = headless_renderer();
        let text = "Lost the connection to this chat. Reconnecting; Claude Code may still be working, and your draft is kept.";
        let height = |controls: &[f32], width: f32| {
            let mut element: Element<'static, ()> = labeled_controls(
                crate::design::caption(text).width(Length::Fill),
                controls.iter().map(|width| control(*width)),
            )
            .min_label(160.0)
            .spacing(8.0)
            .label_gap(8.0)
            .stacked_gap(4.0)
            .stacked_align(Horizontal::Left)
            .stacked_outdent(12.0)
            .stack_if_shorter()
            .into();
            let mut tree = Tree::new(element.as_widget());
            element
                .as_widget_mut()
                .layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(width, 1000.0)),
                )
                .size()
                .height
        };
        for width in (200..=700).step_by(10).map(|width| width as f32) {
            let zero = height(&[], width);
            let one = height(&[120.0], width);
            let two = height(&[120.0, 100.0], width);
            assert!(
                zero <= one && one <= two,
                "at {width}: zero={zero}, one={one}, two={two}"
            );
        }
    }

    #[test]
    fn empty_controls_stay_inline_even_narrower_than_min_label() {
        let bounds = lay_out("Reconnecting to this chat.", &[], 80.0);
        let [label] = bounds[..] else {
            panic!("{bounds:?}");
        };
        assert_eq!(label.x, 0.0);
        assert_eq!(label.y, 0.0);
        assert!(label.height > 0.0);
    }
}
