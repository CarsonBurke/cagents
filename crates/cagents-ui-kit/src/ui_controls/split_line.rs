//! One line made of a name and a qualifier after it, such as a tab's title
//! and the folder that tells it from another tab of the same name.

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, renderer,
    widget::{Operation, Tree},
};
use cosmic::iced::{Event, Length, Point, Rectangle, Size, mouse};
use cosmic::{Element, Renderer, Theme};

/// The most of a crowded line a qualifier takes from its name.
const QUALIFIER_SHARE: f32 = 0.5;

/// `name` followed by `qualifier`, filling the width it is given.
///
/// Where both fit, each takes its natural width. Where they do not, the
/// qualifier keeps up to half the line, so what tells the line apart is not
/// the first thing cut, and the name gives way in what is left. Both should
/// be [`super::FadeText`]s, which fade or elide where they are held short.
pub fn split_line<'a, Message: 'a>(
    name: impl Into<Element<'a, Message>>,
    qualifier: impl Into<Element<'a, Message>>,
) -> SplitLine<'a, Message> {
    SplitLine {
        children: [name.into(), qualifier.into()],
        share: QUALIFIER_SHARE,
    }
}

pub struct SplitLine<'a, Message> {
    children: [Element<'a, Message>; 2],
    share: f32,
}

impl<Message> SplitLine<'_, Message> {
    /// Keeps the qualifier whole for as long as the line has room for it,
    /// however little that leaves the name: a figure, which cut short would
    /// read as another.
    pub fn whole_qualifier(mut self) -> Self {
        self.share = 1.0;
        self
    }
}

/// The widths the name and the qualifier take of `room`, given how wide
/// each would be with all the room it wants, and the `share` of a crowded
/// line the qualifier may keep from the name.
fn shares(name: f32, qualifier: f32, room: f32, share: f32) -> (f32, f32) {
    if name + qualifier <= room {
        return (name, qualifier);
    }
    let qualifier = qualifier.min((room - name).max(room * share));
    ((room - qualifier).max(0.0), qualifier)
}

impl<Message> Widget<Message, Theme, Renderer> for SplitLine<'_, Message> {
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
        let limits = limits.width(Length::Fill).height(Length::Shrink);
        let room = limits.max().width;
        let height = limits.max().height;
        let mut lay_out = |index: usize, width: f32| {
            self.children[index].as_widget_mut().layout(
                &mut tree.children[index],
                renderer,
                &layout::Limits::new(Size::ZERO, Size::new(width, height)),
            )
        };
        let natural_name = lay_out(0, f32::INFINITY).size().width;
        let natural_qualifier = lay_out(1, f32::INFINITY).size().width;
        let (name_width, qualifier_width) =
            shares(natural_name, natural_qualifier, room, self.share);
        let name = lay_out(0, name_width);
        let qualifier = lay_out(1, qualifier_width);
        let line = name.size().height.max(qualifier.size().height);
        let centre = |node: layout::Node, x: f32| {
            let y = (line - node.size().height) / 2.0;
            node.move_to(Point::new(x, y))
        };
        let name_end = name.size().width;
        // Its own width is what it shows, which a row that shrinks its
        // children to fit gives it; any other fills the room.
        let shown = Size::new(name_end + qualifier.size().width, line);
        layout::Node::with_children(
            limits.resolve(Length::Fill, Length::Shrink, shown),
            vec![centre(name, 0.0), centre(qualifier, name_end)],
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
        if layout.bounds().intersection(viewport).is_none() {
            return;
        }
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

impl<'a, Message: 'a> From<SplitLine<'a, Message>> for Element<'a, Message> {
    fn from(line: SplitLine<'a, Message>) -> Self {
        Element::new(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::accessibility_probe::headless_renderer;
    use crate::ui_controls::fade_text;

    #[test]
    fn a_crowded_qualifier_keeps_up_to_half_the_line() {
        let half = |name, qualifier| shares(name, qualifier, 100.0, QUALIFIER_SHARE);
        // Room for both.
        assert_eq!(half(60.0, 30.0), (60.0, 30.0));
        // The name gives way first, down to half the line.
        assert_eq!(half(80.0, 30.0), (70.0, 30.0));
        assert_eq!(half(80.0, 70.0), (50.0, 50.0));
        // A short name leaves the qualifier more than half.
        assert_eq!(half(20.0, 120.0), (20.0, 80.0));
    }

    #[test]
    fn a_whole_qualifier_is_cut_only_where_the_line_is_shorter_than_it() {
        let whole = |name, qualifier| shares(name, qualifier, 100.0, 1.0);
        assert_eq!(whole(20.0, 70.0), (20.0, 70.0));
        assert_eq!(whole(80.0, 70.0), (30.0, 70.0));
        assert_eq!(whole(80.0, 120.0), (0.0, 100.0));
    }

    #[test]
    fn the_qualifier_follows_the_name_it_qualifies() {
        let renderer = headless_renderer();
        let lay_out = |room: f32| {
            let mut line: Element<'_, ()> =
                split_line(fade_text("README.md"), fade_text(" · docs")).into();
            let mut tree = Tree::new(line.as_widget());
            let node = line.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(room, 40.0)),
            );
            let name = node.children()[0].bounds();
            let qualifier = node.children()[1].bounds();
            (node.size().width, name, qualifier)
        };
        let (width, name, qualifier) = lay_out(400.0);
        assert_eq!(width, 400.0);
        assert_eq!(qualifier.x, name.width, "{name:?} {qualifier:?}");
        let natural = (name.width, qualifier.width);
        // Held short, the qualifier stays whole while the name gives way.
        let (_, name, qualifier) = lay_out(natural.0 + natural.1 - 20.0);
        assert!((qualifier.width - natural.1).abs() < 0.5, "{qualifier:?}");
        assert!(name.width <= natural.0 - 19.5, "{name:?}");
        assert!(qualifier.x + qualifier.width <= natural.0 + natural.1 - 19.5);
        // In a row that shrinks its children to fit, it is as wide as it
        // shows, not as the room.
        let mut line: Element<'_, ()> =
            split_line(fade_text("README.md"), fade_text(" · docs")).into();
        let mut tree = Tree::new(line.as_widget());
        let node = line.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::with_compression(
                Size::ZERO,
                Size::new(f32::INFINITY, 40.0),
                Size::new(true, false),
            ),
        );
        assert!(
            (node.size().width - (natural.0 + natural.1)).abs() < 0.5,
            "{node:?}"
        );
    }
}
