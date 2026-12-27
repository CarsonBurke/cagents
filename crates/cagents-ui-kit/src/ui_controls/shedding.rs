//! Several controls that say less together as their room shrinks.
//!
//! [`first_fit`](super::first_fit) chooses between whole candidates, so a
//! control in it is a widget of its own in every candidate, and its ID would
//! be in the tree once for each. Here every control is in the tree once:
//! [`shedding`] lays out its content at each level of detail in turn, from the
//! fullest, and keeps the first that fits, while each part within says, by
//! [`at_level`] or [`shown_at`], what it shows at the level being tried.

use std::cell::Cell;
use std::rc::Rc;

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer,
    widget::{Operation, Tree, tree},
};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector};
use cosmic::{Element, Renderer, Theme};

/// The level of detail a [`shedding`] group is laid out at, which its parts
/// share: 0 is the fullest.
#[derive(Clone, Debug, Default)]
pub struct Shedding(Rc<Cell<usize>>);

impl Shedding {
    fn level(&self) -> usize {
        self.0.get()
    }
}

/// `content` at the first of `levels` levels of detail at which it fits the
/// room it is given, or at the last, held to that room, where none does.
pub fn shedding<'a, Message: 'a>(
    shedding: Shedding,
    levels: usize,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Shed {
        shedding,
        levels: levels.max(1),
        content: content.into(),
    })
}

/// What a part of a [`shedding`] group shows at each level: `candidates[level]`,
/// or the last beyond them. Keep controls out of the candidates, around them.
pub fn at_level<'a, Message: 'a>(
    shedding: &Shedding,
    candidates: impl IntoIterator<Item = Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(AtLevel {
        shedding: shedding.clone(),
        candidates: candidates.into_iter().collect(),
    })
}

/// `content` at the levels of a [`shedding`] group where `shown[level]` (or
/// its last entry, beyond them) is true, and nothing, taking no room, at the
/// others.
pub fn shown_at<'a, Message: 'a>(
    shedding: &Shedding,
    shown: Vec<bool>,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(ShownAt {
        shedding: shedding.clone(),
        shown,
        content: content.into(),
    })
}

/// The one child of a wrapper laid out with it.
fn child<'b>(layout: Layout<'b>) -> Option<Layout<'b>> {
    layout
        .children()
        .next()
        .map(|child| child.with_virtual_offset(layout.virtual_offset()))
}

/// Forwards everything but layout to the one child a wrapper chose, if any.
macro_rules! forward_to_chosen {
    ($chosen:ident) => {
        fn operate(
            &mut self,
            tree: &mut Tree,
            layout: Layout<'_>,
            renderer: &Renderer,
            operation: &mut dyn Operation,
        ) {
            if let (Some((element, index)), Some(child)) = (self.$chosen(tree), child(layout)) {
                element.as_widget_mut().operate(
                    &mut tree.children[index],
                    child,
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
            if let (Some((element, index)), Some(child)) = (self.$chosen(tree), child(layout)) {
                element.as_widget_mut().update(
                    &mut tree.children[index],
                    event,
                    child,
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
            match (self.chosen_ref(tree), child(layout)) {
                (Some((element, index)), Some(child)) => element.as_widget().mouse_interaction(
                    &tree.children[index],
                    child,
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
            if let (Some((element, index)), Some(child)) = (self.chosen_ref(tree), child(layout)) {
                element.as_widget().draw(
                    &tree.children[index],
                    renderer,
                    theme,
                    style,
                    child,
                    cursor,
                    viewport,
                );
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
            let child = child(layout)?;
            let (element, index) = self.$chosen(tree)?;
            element.as_widget_mut().overlay(
                &mut tree.children[index],
                child,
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
            match (self.chosen_ref(tree), child(layout)) {
                (Some((element, index)), Some(child)) => {
                    element
                        .as_widget()
                        .a11y_nodes(child, &tree.children[index], cursor)
                }
                _ => Default::default(),
            }
        }
    };
}

struct Shed<'a, Message> {
    shedding: Shedding,
    levels: usize,
    content: Element<'a, Message>,
}

impl<'a, Message> Shed<'a, Message> {
    fn chosen(&mut self, _: &Tree) -> Option<(&mut Element<'a, Message>, usize)> {
        Some((&mut self.content, 0))
    }

    fn chosen_ref(&self, _: &Tree) -> Option<(&Element<'a, Message>, usize)> {
        Some((&self.content, 0))
    }
}

impl<Message> Widget<Message, Theme, Renderer> for Shed<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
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
        let last = self.levels - 1;
        let mut level = 0;
        loop {
            self.shedding.0.set(level);
            let room = if level == last {
                max
            } else {
                Size::new(f32::INFINITY, max.height)
            };
            let node = self.content.as_widget_mut().layout(
                &mut tree.children[0],
                renderer,
                &layout::Limits::with_compression(Size::ZERO, room, limits.compression()),
            );
            if level == last || node.size().width <= max.width {
                let size = limits.resolve(Length::Shrink, Length::Shrink, node.size());
                return layout::Node::with_children(size, vec![node]);
            }
            level += 1;
        }
    }

    forward_to_chosen!(chosen);
}

/// Which candidate, or whether the content, the last layout kept.
#[derive(Default)]
struct Kept(Option<usize>);

struct AtLevel<'a, Message> {
    shedding: Shedding,
    candidates: Vec<Element<'a, Message>>,
}

impl<'a, Message> AtLevel<'a, Message> {
    fn chosen(&mut self, tree: &Tree) -> Option<(&mut Element<'a, Message>, usize)> {
        let index = tree.state.downcast_ref::<Kept>().0?;
        Some((self.candidates.get_mut(index)?, index))
    }

    fn chosen_ref(&self, tree: &Tree) -> Option<(&Element<'a, Message>, usize)> {
        let index = tree.state.downcast_ref::<Kept>().0?;
        Some((self.candidates.get(index)?, index))
    }
}

impl<Message> Widget<Message, Theme, Renderer> for AtLevel<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Kept>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(Kept::default())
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
        let Some(last) = self.candidates.len().checked_sub(1) else {
            tree.state.downcast_mut::<Kept>().0 = None;
            return layout::Node::new(Size::ZERO);
        };
        let index = self.shedding.level().min(last);
        tree.state.downcast_mut::<Kept>().0 = Some(index);
        let node = self.candidates[index].as_widget_mut().layout(
            &mut tree.children[index],
            renderer,
            limits,
        );
        layout::Node::with_children(node.size(), vec![node])
    }

    forward_to_chosen!(chosen);
}

struct ShownAt<'a, Message> {
    shedding: Shedding,
    shown: Vec<bool>,
    content: Element<'a, Message>,
}

impl<'a, Message> ShownAt<'a, Message> {
    fn chosen(&mut self, tree: &Tree) -> Option<(&mut Element<'a, Message>, usize)> {
        tree.state.downcast_ref::<Kept>().0?;
        Some((&mut self.content, 0))
    }

    fn chosen_ref(&self, tree: &Tree) -> Option<(&Element<'a, Message>, usize)> {
        tree.state.downcast_ref::<Kept>().0?;
        Some((&self.content, 0))
    }
}

impl<Message> Widget<Message, Theme, Renderer> for ShownAt<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Kept>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(Kept::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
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
        let level = self.shedding.level();
        let shown = self
            .shown
            .get(level)
            .or(self.shown.last())
            .copied()
            .unwrap_or(false);
        if !shown {
            tree.state.downcast_mut::<Kept>().0 = None;
            return layout::Node::new(Size::ZERO);
        }
        tree.state.downcast_mut::<Kept>().0 = Some(0);
        let node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        layout::Node::with_children(node.size(), vec![node])
    }

    forward_to_chosen!(chosen);
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::widget::{Row, Space};

    /// A shedding row of parts that are `widths[level]` wide, laid out in
    /// `room`: how wide it is and the level kept.
    fn kept(parts: &[&[f32]], room: f32) -> (f32, usize) {
        let shed = Shedding::default();
        let levels = parts.iter().map(|widths| widths.len()).max().unwrap_or(1);
        let row = Row::with_children(parts.iter().map(|widths| {
            at_level::<()>(
                &shed,
                widths
                    .iter()
                    .map(|width| Space::new().width(*width).height(10.0).into()),
            )
        }));
        let mut element = shedding(shed.clone(), levels, row);
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &crate::ui_controls::accessibility_probe::headless_renderer(),
            &layout::Limits::new(Size::ZERO, Size::new(room, 20.0)),
        );
        (node.size().width, shed.level())
    }

    #[test]
    fn the_fullest_level_at_which_every_part_fits_is_kept() {
        let parts: [&[f32]; 2] = [&[100.0, 60.0, 20.0], &[100.0, 100.0, 20.0]];
        assert_eq!(kept(&parts, 200.0), (200.0, 0));
        assert_eq!(kept(&parts, 199.0), (160.0, 1));
        assert_eq!(kept(&parts, 100.0), (40.0, 2));
        // A part with fewer levels keeps its last beyond them.
        assert_eq!(kept(&[&[50.0], &[100.0, 10.0]], 100.0), (60.0, 1));
    }

    #[test]
    fn a_part_shown_only_at_some_levels_takes_no_room_at_the_others() {
        let shed = Shedding::default();
        let row = Row::with_children([
            shown_at::<()>(
                &shed,
                vec![true, false],
                Space::new().width(80.0).height(10.0),
            ),
            at_level(
                &shed,
                [
                    Space::new().width(40.0).height(10.0).into(),
                    Space::new().width(40.0).height(10.0).into(),
                ],
            ),
        ]);
        let mut element = shedding(shed.clone(), 2, row);
        let mut tree = Tree::new(&element);
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut width = |room: f32| {
            element
                .as_widget_mut()
                .layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(room, 20.0)),
                )
                .size()
                .width
        };
        assert_eq!(width(120.0), 120.0);
        assert_eq!(width(100.0), 40.0);
        assert_eq!(shed.level(), 1);
    }
}
