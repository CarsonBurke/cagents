//! A subtree that shows one of several contexts and keeps the widget state of
//! the ones it showed last.
//!
//! A chat pane shows either the conversation's transcript or a subagent's in
//! the same place. Without this, choosing the other one diffs its rows against
//! the tree of the one left, which replaces every row's state: returning to a
//! long answer mounted, described, measured and shaped it again, in one frame
//! that grew with the answer (#7496). Here the tree of the context left is set
//! aside whole and put back when its context is shown again, so switching back
//! and forth diffs each context only against its own last frame.
//!
//! At most [`KEPT`] contexts are kept beside the one shown, the most recently
//! left first, so going from the conversation to one subagent and on to
//! another still finds the conversation's tree on the way back. What each
//! keeps is what its tree held while shown: rows near its viewport, not its
//! whole transcript. They go with this widget's tree, so a gated or unmounted
//! subtree releases them as it releases the shown one.

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget,
    clipboard::DndDestinationRectangles,
    layout, overlay, renderer,
    widget::{Operation, Tree, tree},
};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector, mouse};
use cosmic::{Element, Renderer, Theme};

/// Show `content` as the context `key`, keeping the trees of the contexts
/// shown before it, each put back when its context is shown again.
pub fn keep<'a, Message: 'a, Key: Clone + PartialEq + 'static>(
    key: Key,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Contexts {
        key,
        content: content.into(),
    })
}

struct Contexts<'a, Message, Key> {
    key: Key,
    content: Element<'a, Message>,
}

/// How many contexts besides the shown one keep their trees.
pub const KEPT: usize = 2;

struct State<Key> {
    shown: Key,
    /// The contexts left, the most recently left last.
    kept: Vec<(Key, Tree)>,
}

impl<Message, Key: Clone + PartialEq + 'static> Widget<Message, Theme, Renderer>
    for Contexts<'_, Message, Key>
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State<Key>>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State {
            shown: self.key.clone(),
            kept: Vec::new(),
        })
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<State<Key>>();
        if state.shown != self.key {
            let tag = self.content.as_widget().tag();
            let restored = state
                .kept
                .iter()
                .position(|(kept, _)| *kept == self.key)
                .map(|index| state.kept.remove(index).1)
                .filter(|kept| kept.tag == tag);
            let mut left = std::mem::replace(
                &mut tree.children[0],
                restored.unwrap_or_else(|| Tree::new(&self.content)),
            );
            // Iced takes named states out before diffing; one set aside here
            // would otherwise come back without them.
            crate::workspace_widget::reclaim_named_states(&mut left);
            let shown = std::mem::replace(&mut state.shown, self.key.clone());
            if state.kept.len() == KEPT {
                state.kept.remove(0);
            }
            state.kept.push((shown, left));
        }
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

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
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
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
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
            layout,
            cursor,
            viewport,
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
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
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
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        rectangles: &mut DndDestinationRectangles,
    ) {
        self.content
            .as_widget()
            .drag_destinations(&tree.children[0], layout, renderer, rectangles);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::widget::Id;
    use std::cell::Cell;

    thread_local! { static NEXT: Cell<u32> = const { Cell::new(1) }; }

    /// A leaf whose tree state records which tree it is, named like the
    /// transcript's scrollable when it has a name.
    struct Probe(Option<&'static str>);

    impl Widget<(), Theme, Renderer> for Probe {
        fn tag(&self) -> tree::Tag {
            tree::Tag::of::<u32>()
        }

        fn id(&self) -> Option<Id> {
            self.0.map(Id::new)
        }

        fn state(&self) -> tree::State {
            tree::State::new(NEXT.with(|next| next.replace(next.get() + 1)))
        }

        fn size(&self) -> Size<Length> {
            Size::new(Length::Shrink, Length::Shrink)
        }

        fn layout(&mut self, _: &mut Tree, _: &Renderer, _: &layout::Limits) -> layout::Node {
            layout::Node::new(Size::ZERO)
        }

        fn draw(
            &self,
            _: &Tree,
            _: &mut Renderer,
            _: &Theme,
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }
    }

    /// Shows each context in turn, returning which tree each one showed.
    fn show(contexts: &[&'static str]) -> Vec<u32> {
        show_named(contexts, None)
    }

    /// Shows each context in turn as iced does, which takes named states
    /// out of the tree before every diff.
    fn show_named(contexts: &[&'static str], name: Option<&'static str>) -> Vec<u32> {
        let mut tree: Option<Tree> = None;
        contexts
            .iter()
            .map(|&context| {
                let mut element: Element<'_, ()> = keep(context, Element::new(Probe(name)));
                match &mut tree {
                    Some(tree) => {
                        tree::NAMED.with(|named| *named.borrow_mut() = tree.take_all_named());
                        tree.diff(element.as_widget_mut());
                    }
                    None => tree = Some(Tree::new(&element)),
                }
                *tree.as_ref().unwrap().children[0]
                    .state
                    .downcast_ref::<u32>()
            })
            .collect()
    }

    #[test]
    fn a_context_shown_again_gets_its_own_tree_back() {
        let trees = show(&["main", "scout", "main", "scout", "main"]);
        assert_ne!(trees[0], trees[1]);
        assert_eq!(&trees[2..], &[trees[0], trees[1], trees[0]]);
    }

    #[test]
    fn only_the_most_recently_left_contexts_are_kept() {
        let trees = show(&["main", "scout", "planner", "main"]);
        assert_eq!(trees[3], trees[0], "two contexts left are both kept");
        let trees = show(&["main", "scout", "planner", "builder", "main"]);
        assert!(
            !trees[..4].contains(&trees[4]),
            "a third context left releases the first"
        );
    }

    #[test]
    fn a_kept_context_keeps_its_named_state() {
        // Both contexts name their widget alike, as each transcript names its
        // scrollable, so a state left out of a kept tree would be handed to
        // the other context or come back empty.
        let trees = show_named(&["main", "scout", "main", "scout"], Some("transcript"));
        assert_ne!(trees[0], trees[1]);
        assert_eq!(&trees[2..], &[trees[0], trees[1]]);
    }
}
