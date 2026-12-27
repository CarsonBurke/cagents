//! Keeping a transcript row between frames.
//!
//! iced rebuilds, diffs and lays out the whole view after every message, so a
//! streaming answer used to pay for every exchange above it twenty times a
//! second. A retained row (one prompt, step strip or message of an exchange)
//! is built once for each fingerprint of what it draws, its widgets are kept
//! in its tree between frames, and its layout is reused while it is given the
//! same room.
//!
//! A widget inside that changes its own size asks for a new layout through the
//! shell, which is honored here. An overlay (a tooltip) that asks for one only
//! lays out itself, never the exchange beneath it, so it needs nothing here.
//! The application loads its fonts before any transcript is shown. Changing the
//! font settings builds every kept row again; a system font changed while it
//! runs reaches a kept exchange's measurements the next time the exchange
//! changes or is given different room.

use crate::{
    chat_stage::{self, Stage},
    design,
};
use cosmic::{
    Element,
    iced::{self, Length},
};
use iced::advanced::{
    Clipboard, Layout, Shell, Widget,
    clipboard::DndDestinationRectangles,
    layout, mouse, overlay, renderer,
    widget::{Operation, Tree, operation, tree},
};
use iced::{Event, Rectangle, Size, Vector};
use std::cell::{Cell, RefCell};

thread_local! {
    static LAYOUT_CACHE_HITS: Cell<u64> = const { Cell::new(0) };
}

pub(super) fn layout_cache_hits() -> u64 {
    LAYOUT_CACHE_HITS.with(Cell::get)
}

type Dyn<'a, Message> = dyn Widget<Message, cosmic::Theme, cosmic::Renderer> + 'a;

/// An exchange kept for as long as `fingerprint` names what it draws, built by
/// `build` only when it does not.
pub fn kept<'a, Message: 'static>(
    fingerprint: u64,
    build: impl Fn() -> Element<'static, Message> + 'a,
) -> Element<'a, Message> {
    Element::new(Retained {
        fingerprint: in_typography(fingerprint),
        build: Builder::Repeat(Box::new(build)),
        pending: RefCell::new(None),
    })
}

/// Like [`kept`], accepting a one-shot builder box used only during `state()`
/// or `diff()` when `fingerprint` does not match the row's existing `Tree`.
pub(super) fn kept_once<'a, Message: 'static>(
    fingerprint: u64,
    build: Box<dyn FnOnce() -> Element<'static, Message> + 'a>,
) -> Element<'a, Message> {
    Element::new(Retained {
        fingerprint: in_typography(fingerprint),
        build: Builder::Once(RefCell::new(Some(build))),
        pending: RefCell::new(None),
    })
}

/// A `'static` shell with the same `Tree` identity as [`kept`] that delegates
/// every widget pass to the `Element<'static, Message>` already stored inside
/// the row's `Memo` state.
pub(super) fn passive<Message: 'static>() -> Element<'static, Message> {
    Element::new(Retained {
        fingerprint: 0,
        build: Builder::Passive,
        pending: RefCell::new(None),
    })
}

/// Returns `true` if `tree` is a [`kept`] row whose cached `Element` already
/// matches `fingerprint`.
pub(super) fn has_fingerprint<Message: 'static>(tree: &Tree, fingerprint: u64) -> bool {
    tree.tag == tree::Tag::of::<Memo<Message>>()
        && tree.state.downcast_ref::<Memo<Message>>().fingerprint()
            == Some(in_typography(fingerprint))
}

/// `fingerprint` in the fonts now set, which a kept row is built with whatever
/// it draws.
fn in_typography(fingerprint: u64) -> u64 {
    fingerprint ^ design::typography_epoch().wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

enum Builder<'a, Message> {
    Repeat(Box<dyn Fn() -> Element<'static, Message> + 'a>),
    Once(RefCell<Option<Box<dyn FnOnce() -> Element<'static, Message> + 'a>>>),
    Passive,
}

impl<Message: 'static> Builder<'_, Message> {
    fn invoke(&self) -> Element<'static, Message> {
        match self {
            Self::Repeat(build) => build(),
            Self::Once(build) => build
                .borrow_mut()
                .take()
                .expect("kept_once builder invoked at most once")(
            ),
            Self::Passive => unreachable!("passive retained row cannot construct fresh content"),
        }
    }
}

struct Retained<'a, Message> {
    fingerprint: u64,
    build: Builder<'a, Message>,
    /// The tree of an element built by `state`, handed to `children`, which
    /// iced asks for next when it mounts the widget.
    pending: RefCell<Option<Tree>>,
}

/// What a kept exchange keeps: its element, what it was built for, and its
/// last layout with the limits it was computed for.
struct Memo<Message> {
    kept: Option<(u64, Element<'static, Message>)>,
    laid_out: Option<(layout::Limits, layout::Node)>,
}

impl<Message> Memo<Message> {
    fn fingerprint(&self) -> Option<u64> {
        self.kept.as_ref().map(|(fingerprint, _)| *fingerprint)
    }
}

impl<Message: 'static> Retained<'_, Message> {
    /// The element this frame draws and the tree it draws from.
    fn parts<'t>(&'t mut self, tree: &'t mut Tree) -> (&'t mut Dyn<'t, Message>, &'t mut Tree) {
        let Tree {
            state, children, ..
        } = tree;
        let memo = state.downcast_mut::<Memo<Message>>();
        let (_, element) = memo.kept.as_mut().expect("a kept exchange is built");
        (element.as_widget_mut(), &mut children[0])
    }

    fn parts_ref<'t>(&'t self, tree: &'t Tree) -> (&'t Dyn<'t, Message>, &'t Tree) {
        let memo = tree.state.downcast_ref::<Memo<Message>>();
        let (_, element) = memo.kept.as_ref().expect("a kept exchange is built");
        (element.as_widget(), &tree.children[0])
    }
}

impl<Message: 'static> Widget<Message, cosmic::Theme, cosmic::Renderer> for Retained<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Memo<Message>>()
    }

    fn state(&self) -> tree::State {
        let element = self.build.invoke();
        *self.pending.borrow_mut() = Some(Tree::new_isolated(&element));
        tree::State::new(Memo {
            kept: Some((self.fingerprint, element)),
            laid_out: None,
        })
    }

    fn children(&self) -> Vec<Tree> {
        let pending = self.pending.borrow_mut().take();
        debug_assert!(
            pending.is_some(),
            "chat_ui::retained::Retained::state() must be called before children()"
        );
        let child = pending.unwrap_or_else(|| {
            let mut empty = Tree::empty();
            empty.isolated_named = true;
            empty
        });
        vec![child]
    }

    fn diff(&mut self, tree: &mut Tree) {
        if matches!(self.build, Builder::Passive) {
            return;
        }
        let Tree {
            state, children, ..
        } = tree;
        let memo = state.downcast_mut::<Memo<Message>>();
        if memo.fingerprint() == Some(self.fingerprint) {
            return;
        }
        let mut element = self.build.invoke();
        children[0].diff_isolated(element.as_widget_mut());
        memo.kept = Some((self.fingerprint, element));
        memo.laid_out = None;
    }

    fn size(&self) -> Size<Length> {
        // A transcript row fills the width and takes the height it needs,
        // whatever it holds; the column asks before the tree is at hand.
        Size::new(Length::Fill, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        if let Some((kept_limits, node)) = &tree.state.downcast_ref::<Memo<Message>>().laid_out
            && kept_limits == limits
        {
            let _stage = chat_stage::scope(Stage::RetainedClone);
            LAYOUT_CACHE_HITS.with(|hits| hits.set(hits.get().wrapping_add(1)));
            return node.clone();
        }
        super::virtualized::note_layout_change();
        let (element, child) = self.parts(tree);
        let node = element.layout(child, renderer, limits).share_children();
        tree.state.downcast_mut::<Memo<Message>>().laid_out = Some((*limits, node.clone()));
        node
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        let (_, invalidated) = operation::track_layout_invalidation(|| {
            let (element, child) = self.parts(tree);
            element.operate(child, layout, renderer, operation);
        });
        if invalidated {
            tree.state.downcast_mut::<Memo<Message>>().laid_out = None;
        }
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
        let invalidated = shell.track_layout_invalidation(|shell| {
            let (element, child) = self.parts(tree);
            element.update(
                child, event, layout, cursor, renderer, clipboard, shell, viewport,
            );
        });
        if invalidated {
            tree.state.downcast_mut::<Memo<Message>>().laid_out = None;
        }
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
        let (element, child) = self.parts_ref(tree);
        element.draw(child, renderer, theme, style, layout, cursor, viewport);
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &cosmic::Renderer,
    ) -> mouse::Interaction {
        let (element, child) = self.parts_ref(tree);
        element.mouse_interaction(child, layout, cursor, viewport, renderer)
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>> {
        let (element, child) = self.parts(tree);
        element.overlay(child, layout, renderer, viewport, translation)
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        let (element, child) = self.parts_ref(tree);
        element.a11y_nodes(layout, child, cursor)
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        dnd_rectangles: &mut DndDestinationRectangles,
    ) {
        let (element, child) = self.parts_ref(tree);
        element.drag_destinations(child, layout, renderer, dnd_rectangles);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::widget;
    use iced::advanced::clipboard;
    use iced::runtime::{UserInterface, user_interface::Cache};
    use std::cell::Cell;
    use std::rc::Rc;

    type Message = ();

    /// A fixed-size leaf that counts its layouts, and asks for a new one when
    /// it receives any event, the way a widget that changed its own size does.
    struct Counting(Rc<Cell<usize>>);

    impl Widget<Message, cosmic::Theme, cosmic::Renderer> for Counting {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Fill, Length::Fixed(20.0))
        }

        fn layout(
            &mut self,
            _: &mut Tree,
            _: &cosmic::Renderer,
            limits: &layout::Limits,
        ) -> layout::Node {
            self.0.set(self.0.get() + 1);
            layout::Node::new(limits.resolve(Length::Fill, 20.0, Size::ZERO))
        }

        fn update(
            &mut self,
            _: &mut Tree,
            _: &Event,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &cosmic::Renderer,
            _: &mut dyn Clipboard,
            shell: &mut Shell<'_, Message>,
            _: &Rectangle,
        ) {
            shell.invalidate_layout();
        }

        fn draw(
            &self,
            _: &Tree,
            _: &mut cosmic::Renderer,
            _: &cosmic::Theme,
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }
    }

    struct Frames {
        renderer: cosmic::Renderer,
        cache: Cache,
        layouts: Rc<Cell<usize>>,
    }

    impl Frames {
        fn new() -> Self {
            Self {
                renderer: crate::tests::headless_renderer(),
                cache: Cache::new(),
                layouts: Rc::default(),
            }
        }

        /// Builds one frame of a leaf kept under `fingerprint`, and says how
        /// many times it was laid out.
        fn frame(&mut self, fingerprint: u64, width: f32, events: &[Event]) -> usize {
            let before = self.layouts.get();
            let layouts = self.layouts.clone();
            let element = kept(fingerprint, move || Element::new(Counting(layouts.clone())));
            let mut ui = UserInterface::build(
                element,
                Size::new(width, 100.0),
                std::mem::replace(&mut self.cache, Cache::new()),
                &mut self.renderer,
            );
            if !events.is_empty() {
                let _ = ui.update(
                    events,
                    mouse::Cursor::Unavailable,
                    &mut self.renderer,
                    &mut clipboard::Null,
                    &mut Vec::new(),
                );
            }
            self.cache = ui.into_cache();
            self.layouts.get() - before
        }
    }

    #[test]
    fn an_unchanged_exchange_is_laid_out_once() {
        let mut frames = Frames::new();
        assert_eq!(frames.frame(1, 400.0, &[]), 1);
        assert_eq!(frames.frame(1, 400.0, &[]), 0, "the same frame again");
        assert_eq!(frames.frame(2, 400.0, &[]), 1, "what it draws changed");
        assert_eq!(frames.frame(2, 300.0, &[]), 1, "the room it has changed");
        assert_eq!(frames.frame(2, 300.0, &[]), 0);
    }

    #[test]
    fn retained_layouts_share_descendants_and_place_each_root_independently() {
        let renderer = crate::tests::headless_renderer();
        let mut element = kept::<Message>(1, || {
            widget::container(widget::Space::new().width(Length::Fill).height(20))
                .padding(5)
                .into()
        });
        let mut tree = Tree::new(&element);
        let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 100.0));
        let mut first = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        first.move_to_mut(iced::Point::new(0.0, 40.0));
        let second = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(first.bounds().y, 40.0);
        assert_eq!(second.bounds().y, 0.0);
        assert_eq!(second.children().len(), 1);
        assert!(std::ptr::eq(first.children(), second.children()));

        let narrower = layout::Limits::new(Size::ZERO, Size::new(300.0, 100.0));
        let resized = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &narrower);
        assert_eq!(resized.bounds().width, 300.0);
        assert_eq!(second.bounds().width, 400.0);
        assert!(!std::ptr::eq(second.children(), resized.children()));
    }

    #[test]
    fn a_widget_that_resizes_itself_is_laid_out_again() {
        let mut frames = Frames::new();
        assert_eq!(frames.frame(1, 400.0, &[]), 1);
        let event = Event::Mouse(mouse::Event::CursorLeft);
        // The update's own relayout, inside the same frame.
        assert_eq!(frames.frame(1, 400.0, &[event]), 1);
        assert_eq!(frames.frame(1, 400.0, &[]), 0);
    }

    struct NamedStateful(widget::Id);

    impl Widget<Message, cosmic::Theme, cosmic::Renderer> for NamedStateful {
        fn id(&self) -> Option<widget::Id> {
            Some(self.0.clone())
        }

        fn tag(&self) -> tree::Tag {
            tree::Tag::of::<u64>()
        }

        fn state(&self) -> tree::State {
            tree::State::new(0_u64)
        }

        fn size(&self) -> Size<Length> {
            Size::new(Length::Fill, Length::Fixed(20.0))
        }

        fn layout(
            &mut self,
            _: &mut Tree,
            _: &cosmic::Renderer,
            limits: &layout::Limits,
        ) -> layout::Node {
            layout::Node::new(limits.resolve(Length::Fill, 20.0, Size::ZERO))
        }

        fn draw(
            &self,
            _: &Tree,
            _: &mut cosmic::Renderer,
            _: &cosmic::Theme,
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }
    }

    #[test]
    fn retained_row_isolates_named_descendants_from_outer_sweeps_and_reconciles_privately() {
        struct ClearNamedOnDrop;
        impl Drop for ClearNamedOnDrop {
            fn drop(&mut self) {
                tree::NAMED.with(|cell| cell.borrow_mut().clear());
            }
        }
        let _guard = ClearNamedOnDrop;

        let named_id = widget::Id::new("retained-row.named-stateful");
        let make = |fingerprint, wrap_in_column| {
            let id = named_id.clone();
            kept::<Message>(fingerprint, move || {
                let inner: Element<'static, Message> = Element::new(NamedStateful(id.clone()));
                if wrap_in_column {
                    widget::column![widget::Space::new().height(4.0), inner].into()
                } else {
                    inner
                }
            })
        };

        let initial = make(1, false);
        let mut tree = Tree::new(&initial);
        assert!(
            tree.children[0].isolated_named,
            "retained row child tree must be isolated from enclosing take_all_named sweeps"
        );
        *tree.children[0].state.downcast_mut::<u64>() = 42;

        // An outer `take_all_named` sweep must not descend into or extract the
        // retained row's named descendant.
        let extracted = tree.take_all_named();
        assert!(!extracted.contains_key("retained-row.named-stateful"));

        // Seed an outer NAMED entry and verify that rebuilding the retained row
        // with a new fingerprint and shifted tree shape reconciles its internal
        // named widget privately via `diff_isolated` (preserving state `42` at
        // the shifted slot) while leaving the enclosing NAMED map untouched.
        tree::NAMED.with(|cell| {
            cell.borrow_mut().insert(
                std::borrow::Cow::Borrowed("outer.sentinel"),
                (tree::State::new(99_u64), Vec::new()),
            );
        });

        let mut rebuilt = make(2, true);
        tree.diff(rebuilt.as_widget_mut());
        assert!(tree.children[0].isolated_named);
        assert_eq!(
            *tree.children[0].children[1].state.downcast_ref::<u64>(),
            42,
            "private diff_isolated must preserve inner named widget state across shape shifts"
        );
        tree::NAMED.with(|cell| {
            let map = cell.borrow();
            let (state, _) = map
                .get("outer.sentinel")
                .expect("enclosing NAMED entry must survive retained row diff");
            assert_eq!(*state.downcast_ref::<u64>(), 99);
            assert!(
                !map.contains_key("retained-row.named-stateful"),
                "retained row named state must not leak into enclosing NAMED"
            );
        });
    }
}
