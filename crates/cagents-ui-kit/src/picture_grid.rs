//! Pictures shown together in an answer or a description, such as a page
//! before and after a change: beside each other where each is still large
//! enough to judge, and one above the other where it isn't.
use cosmic::Element;
use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Operation, Tree},
};
use cosmic::iced::{Event, Length, Point, Rectangle, Size, Vector, mouse};

/// The tallest a picture in an answer is drawn.
pub const TALLEST: f32 = 360.0;
/// The least room a landscape picture needs to be judged beside another: two
/// fit an answer at its full measure, and none narrower.
const LANDSCAPE: f32 = 350.0;
/// The least room any picture gets, so its name reads beneath it.
const NARROWEST: f32 = 160.0;

/// The least room a picture of `size` pixels needs beside another. One drawn
/// narrower than a landscape picture's, as a phone's screenshot is under the
/// height limit, needs no more than it takes alone. One whose size isn't
/// known yet is taken for a landscape picture.
pub fn least_width(size: Option<(u32, u32)>) -> f32 {
    size.map_or(LANDSCAPE, |(width, height)| {
        let (width, height) = (width as f32, height.max(1) as f32);
        let drawn = width * (TALLEST / height).min(1.0);
        drawn.clamp(NARROWEST, LANDSCAPE)
    })
}

/// How many of `count` pictures go in each row of `width`, `gap` apart, each
/// at least `least` wide.
pub fn columns(count: usize, width: f32, gap: f32, least: f32) -> usize {
    if !width.is_finite() {
        return 1;
    }
    let fit = ((width + gap) / (least + gap)).floor() as usize;
    fit.clamp(1, count.max(1))
}

/// `pictures`, `gap` apart, in as many columns as [`columns`] gives them, or
/// one above the other without a `least` width to put them beside each other.
pub fn grid<'a, Message: 'a>(
    pictures: Vec<Element<'a, Message>>,
    least: Option<f32>,
    gap: f32,
) -> Element<'a, Message> {
    Element::new(Grid {
        children: pictures,
        least,
        gap,
    })
}

struct Grid<'a, Message> {
    children: Vec<Element<'a, Message>>,
    least: Option<f32>,
    gap: f32,
}

impl<Message> Widget<Message, cosmic::Theme, cosmic::Renderer> for Grid<'_, Message> {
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
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let max = limits.max();
        let columns = self.least.map_or(1, |least| {
            columns(self.children.len(), max.width, self.gap, least)
        });
        let width = if columns == 1 {
            max.width
        } else {
            ((max.width - self.gap * (columns - 1) as f32) / columns as f32).floor()
        };
        let cell = layout::Limits::new(Size::ZERO, Size::new(width, max.height));
        let mut nodes = Vec::with_capacity(self.children.len());
        let mut top = 0.0;
        let mut row_height: f32 = 0.0;
        let mut right: f32 = 0.0;
        for (index, (child, tree)) in self.children.iter_mut().zip(&mut tree.children).enumerate() {
            let column = index % columns;
            if column == 0 && index > 0 {
                top += row_height + self.gap;
                row_height = 0.0;
            }
            let left = column as f32 * (width + self.gap);
            let node = child
                .as_widget_mut()
                .layout(tree, renderer, &cell)
                .move_to(Point::new(if column == 0 { 0.0 } else { left }, top));
            row_height = row_height.max(node.size().height);
            right = right.max(node.bounds().x + node.size().width);
            nodes.push(node);
        }
        let size = limits.resolve(
            Length::Fill,
            Length::Shrink,
            Size::new(right, top + row_height),
        );
        layout::Node::with_children(size, nodes)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            for ((child, tree), child_layout) in self
                .children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(layout.children())
            {
                child.as_widget_mut().operate(
                    tree,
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
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        for ((child, tree), child_layout) in self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .zip(layout.children())
        {
            child.as_widget_mut().update(
                tree,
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
        renderer: &cosmic::Renderer,
    ) -> mouse::Interaction {
        self.children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .map(|((child, tree), child_layout)| {
                child.as_widget().mouse_interaction(
                    tree,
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
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        for ((child, tree), child_layout) in self
            .children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
        {
            child.as_widget().draw(
                tree,
                renderer,
                theme,
                style,
                child_layout.with_virtual_offset(layout.virtual_offset()),
                cursor,
                viewport,
            );
        }
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>> {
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
                .map(|((child, tree), child_layout)| {
                    child.as_widget().a11y_nodes(
                        child_layout.with_virtual_offset(layout.virtual_offset()),
                        tree,
                        cursor,
                    )
                }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_go_beside_each_other_only_while_each_stays_large_enough() {
        let landscape = least_width(Some((1440, 900)));
        assert_eq!(landscape, 350.0);
        assert_eq!(least_width(None), 350.0);
        assert_eq!(columns(2, 712.0, 12.0, landscape), 2);
        assert_eq!(columns(2, 711.0, 12.0, landscape), 1);
        assert_eq!(columns(2, 2000.0, 12.0, landscape), 2);
        assert_eq!(columns(2, 100.0, 12.0, landscape), 1);
        assert_eq!(columns(2, f32::INFINITY, 12.0, landscape), 1);
        let phone = least_width(Some((1170, 2532)));
        assert!((160.0..180.0).contains(&phone), "{phone}");
        assert_eq!(columns(2, 720.0, 12.0, phone), 2);
        assert_eq!(least_width(Some((300, 200))), 300.0, "never enlarged");
        assert_eq!(least_width(Some((0, 0))), 160.0);
    }

    fn laid_out(count: usize, least: Option<f32>, width: f32) -> Vec<Rectangle> {
        let pictures = (0..count)
            .map(|index| {
                cosmic::widget::Space::new()
                    .width(Length::Fill)
                    .height(100.0 + 50.0 * index as f32)
                    .into()
            })
            .collect();
        let mut element: Element<'_, ()> = grid(pictures, least, 12.0);
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &crate::ui_controls::accessibility_probe::headless_renderer_in(cosmic::font::default()),
            &layout::Limits::new(Size::ZERO, Size::new(width, 4_000.0)),
        );
        let mut bounds: Vec<_> = node.children().iter().map(|node| node.bounds()).collect();
        bounds.push(node.bounds());
        bounds
    }

    #[test]
    fn a_pair_shares_the_width_and_stacks_when_narrow_or_when_one_is_missing() {
        let wide = laid_out(2, Some(320.0), 720.0);
        assert_eq!(
            wide[0],
            Rectangle::new(Point::ORIGIN, Size::new(354.0, 100.0))
        );
        assert_eq!(
            wide[1],
            Rectangle::new(Point::new(366.0, 0.0), Size::new(354.0, 150.0))
        );
        assert_eq!(wide[2].height, 150.0);
        for stacked in [laid_out(2, Some(320.0), 500.0), laid_out(2, None, 500.0)] {
            assert_eq!(
                stacked[1],
                Rectangle::new(Point::new(0.0, 112.0), Size::new(500.0, 150.0))
            );
            assert_eq!(stacked[2].height, 262.0);
        }
        assert_eq!(laid_out(2, None, 720.0)[1].y, 112.0);
    }

    #[test]
    fn a_third_picture_starts_a_row_below_the_taller_of_the_first_two() {
        let bounds = laid_out(3, Some(320.0), 720.0);
        assert_eq!(bounds[2].x, 0.0);
        assert_eq!(bounds[2].y, 162.0);
        assert_eq!(bounds[2].width, 354.0);
    }
}
