//! One thing said at several lengths, of which the room picks one.
//!
//! A line that must stay whole, such as an account and what is left of it,
//! can say less where there is less room: drop the reset time before the
//! name. Text that fades cuts whatever comes last instead. This lays out its
//! candidates from the fullest and keeps the first that fits.

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, mouse, renderer,
    widget::{Operation, Tree, tree},
};
use cosmic::iced::{Event, Length, Rectangle, Size};
use cosmic::{Element, Renderer, Theme};

/// The first of `candidates` that fits the room it is given, or the last,
/// held to that room, where none does. Order them from the fullest to the
/// shortest.
///
/// Only the candidate shown takes events, so give the control around them
/// what can be pressed rather than any one of them.
pub fn first_fit<'a, Message: 'a>(
    candidates: impl IntoIterator<Item = Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(FirstFit {
        candidates: candidates.into_iter().collect(),
    })
}

struct FirstFit<'a, Message> {
    candidates: Vec<Element<'a, Message>>,
}

/// Which candidate the last layout kept.
#[derive(Default)]
struct Shown(usize);

impl<Message> Widget<Message, Theme, Renderer> for FirstFit<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Shown>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(Shown::default())
    }

    fn children(&self) -> Vec<Tree> {
        self.candidates.iter().map(Tree::new).collect()
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(&mut self.candidates);
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Shrink, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let max = limits.max();
        let last = self.candidates.len().saturating_sub(1);
        for (index, candidate) in self.candidates.iter_mut().enumerate() {
            let room = if index == last {
                max
            } else {
                Size::new(f32::INFINITY, max.height)
            };
            let node = candidate.as_widget_mut().layout(
                &mut tree.children[index],
                renderer,
                &layout::Limits::with_compression(Size::ZERO, room, limits.compression()),
            );
            if index == last || node.size().width <= max.width {
                tree.state.downcast_mut::<Shown>().0 = index;
                let size = limits.resolve(Length::Shrink, Length::Shrink, node.size());
                return layout::Node::with_children(size, vec![node]);
            }
        }
        layout::Node::new(limits.resolve(Length::Shrink, Length::Shrink, Size::ZERO))
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let shown = tree.state.downcast_ref::<Shown>().0;
        if let (Some(candidate), Some(child)) =
            (self.candidates.get_mut(shown), layout.children().next())
        {
            candidate.as_widget_mut().operate(
                &mut tree.children[shown],
                child.with_virtual_offset(layout.virtual_offset()),
                renderer,
                operation,
            );
        }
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
        let shown = tree.state.downcast_ref::<Shown>().0;
        if let (Some(candidate), Some(child)) =
            (self.candidates.get_mut(shown), layout.children().next())
        {
            candidate.as_widget_mut().update(
                &mut tree.children[shown],
                event,
                child.with_virtual_offset(layout.virtual_offset()),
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
        let shown = tree.state.downcast_ref::<Shown>().0;
        match (self.candidates.get(shown), layout.children().next()) {
            (Some(candidate), Some(child)) => candidate.as_widget().mouse_interaction(
                &tree.children[shown],
                child.with_virtual_offset(layout.virtual_offset()),
                cursor,
                viewport,
                renderer,
            ),
            _ => mouse::Interaction::default(),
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
        let shown = tree.state.downcast_ref::<Shown>().0;
        if let (Some(candidate), Some(child)) =
            (self.candidates.get(shown), layout.children().next())
        {
            candidate.as_widget().draw(
                &tree.children[shown],
                renderer,
                theme,
                style,
                child.with_virtual_offset(layout.virtual_offset()),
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
        let shown = tree.state.downcast_ref::<Shown>().0;
        match (self.candidates.get(shown), layout.children().next()) {
            (Some(candidate), Some(child)) => candidate.as_widget().a11y_nodes(
                child.with_virtual_offset(layout.virtual_offset()),
                &tree.children[shown],
                cursor,
            ),
            _ => Default::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::widget::Space;

    /// Lays out candidates `widths` wide in `room`, and says how wide the
    /// result is and which was kept.
    fn kept(widths: &[f32], room: f32) -> (f32, usize) {
        let mut element = first_fit::<()>(
            widths
                .iter()
                .map(|width| Space::new().width(*width).height(10.0).into()),
        );
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &crate::ui_controls::accessibility_probe::headless_renderer(),
            &layout::Limits::new(Size::ZERO, Size::new(room, 20.0)),
        );
        (node.size().width, tree.state.downcast_ref::<Shown>().0)
    }

    #[test]
    fn the_fullest_candidate_that_fits_is_shown() {
        let widths = [300.0, 200.0, 100.0];
        assert_eq!(kept(&widths, 300.0), (300.0, 0));
        assert_eq!(kept(&widths, 299.0), (200.0, 1));
        assert_eq!(kept(&widths, 150.0), (100.0, 2));
    }

    #[test]
    fn the_last_candidate_is_held_to_the_room_where_none_fits() {
        assert_eq!(kept(&[300.0, 200.0], 80.0), (80.0, 1));
        assert_eq!(kept(&[], 80.0), (0.0, 0));
    }
}
