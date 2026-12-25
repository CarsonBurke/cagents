//! Accessibility-preserving responsive layout, backported from the pinned Iced widget.
use core::layout::{self, Layout};
use core::mouse;
use core::overlay;
use core::renderer;
use core::widget;
use core::widget::Tree;
use core::{Clipboard, Shell, Widget};
use cosmic::iced::advanced as core;
use cosmic::iced::widget::space;
use cosmic::iced::{Element, Event, Length, Rectangle, Size, Vector};

/// Builds the content for a size, or answers `None` to keep what it built last.
/// It must build when told that nothing is mounted.
type Build<'a, Message, Theme, Renderer> =
    Box<dyn FnMut(Size, bool) -> Option<Element<'a, Message, Theme, Renderer>> + 'a>;

/// A widget that is aware of its dimensions.
///
/// A [`Responsive`] widget will always try to fill all the available space of
/// its parent.
pub struct Responsive<'a, Message, Theme = cosmic::Theme, Renderer = cosmic::Renderer> {
    build: Build<'a, Message, Theme, Renderer>,
    width: Length,
    height: Length,
    content: Element<'a, Message, Theme, Renderer>,
    /// The size `content` was built for, when that is all it depends on.
    built: Option<Size>,
    only_by_size: bool,
}

impl<'a, Message, Theme, Renderer> Responsive<'a, Message, Theme, Renderer>
where
    Renderer: core::Renderer,
{
    /// Creates a new [`Responsive`] widget with a closure that produces its
    /// contents.
    ///
    /// The `view` closure will receive the maximum available space for
    /// the [`Responsive`] during layout. You can use this [`Size`] to
    /// conditionally build the contents.
    pub fn new(view: impl Fn(Size) -> Element<'a, Message, Theme, Renderer> + 'a) -> Self {
        Self::building(Box::new(move |size, _| Some(view(size))))
    }

    /// Creates a [`Responsive`] that keeps its contents from one layout to the
    /// next while the size and what `read` answers stay the same, so that a
    /// scroll or an animation elsewhere in the window doesn't build them again.
    ///
    /// `read` runs at every layout, and must answer everything `view` depends
    /// on that can change before the application makes its next view.
    pub fn reading<Reading: PartialEq + 'a>(
        read: impl Fn(Size) -> Reading + 'a,
        view: impl Fn(Size, &Reading) -> Element<'a, Message, Theme, Renderer> + 'a,
    ) -> Self {
        let mut built: Option<(Size, Reading)> = None;
        Self::building(Box::new(move |size, unmounted| {
            let now = (size, read(size));
            if !unmounted && built.as_ref() == Some(&now) {
                return None;
            }
            let content = view(size, &now.1);
            built = Some(now);
            Some(content)
        }))
    }

    fn building(build: Build<'a, Message, Theme, Renderer>) -> Self {
        Self {
            build,
            width: Length::Fill,
            height: Length::Fill,
            content: Element::new(space()),
            built: None,
            only_by_size: false,
        }
    }

    /// Says the view reads nothing that changes between two layouts, such as
    /// a live scroll offset, except the size. A layout at the size it was last
    /// built for then keeps it, so that a scroll or an animation elsewhere in
    /// the window doesn't build it again.
    pub fn only_by_size(mut self) -> Self {
        self.only_by_size = true;
        self
    }

    /// Sets the width of the [`Responsive`].
    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }

    /// Sets the height of the [`Responsive`].
    pub fn height(mut self, height: impl Into<Length>) -> Self {
        self.height = height.into();
        self
    }
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for Responsive<'_, Message, Theme, Renderer>
where
    Renderer: core::Renderer,
{
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        let Some(child) = layout.children().next() else {
            return Default::default();
        };
        let Some(state) = tree.children.first() else {
            return Default::default();
        };
        self.content.as_widget().a11y_nodes(
            child.with_virtual_offset(layout.virtual_offset()),
            state,
            cursor,
        )
    }

    fn diff(&mut self, _tree: &mut Tree) {
        // Diff is deferred to layout
    }

    fn size(&self) -> Size<Length> {
        Size {
            width: self.width,
            height: self.height,
        }
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let limits = limits.width(self.width).height(self.height);
        let size = limits.max();

        let unmounted = tree.children.is_empty();
        if (!self.only_by_size || self.built != Some(size) || unmounted)
            && let Some(content) = (self.build)(size, unmounted)
        {
            self.content = content;
            tree.diff_children(std::slice::from_mut(&mut self.content));
            self.built = Some(size);
        }

        let node =
            self.content
                .as_widget_mut()
                .layout(&mut tree.children[0], renderer, &limits.loose());

        let size = limits.resolve(self.width, self.height, node.size());

        layout::Node::with_children(size, vec![node])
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
            layout
                .children()
                .next()
                .unwrap()
                .with_virtual_offset(layout.virtual_offset()),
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
            layout
                .children()
                .next()
                .unwrap()
                .with_virtual_offset(layout.virtual_offset()),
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
            layout
                .children()
                .next()
                .unwrap()
                .with_virtual_offset(layout.virtual_offset()),
            cursor,
            viewport,
            renderer,
        )
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            layout
                .children()
                .next()
                .unwrap()
                .with_virtual_offset(layout.virtual_offset()),
            renderer,
            operation,
        );
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout
                .children()
                .next()
                .unwrap()
                .with_virtual_offset(layout.virtual_offset()),
            renderer,
            viewport,
            translation,
        )
    }

    fn drag_destinations(
        &self,
        state: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        dnd_rectangles: &mut core::clipboard::DndDestinationRectangles,
    ) {
        if let Some(l) = layout.children().next() {
            self.content.as_widget().drag_destinations(
                &state.children[0],
                l.with_virtual_offset(layout.virtual_offset()),
                renderer,
                dnd_rectangles,
            );
        }
    }
}

impl<'a, Message, Theme, Renderer> From<Responsive<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: core::Renderer + 'a,
{
    fn from(responsive: Responsive<'a, Message, Theme, Renderer>) -> Self {
        Self::new(responsive)
    }
}

pub fn responsive<'a, Message: 'a>(
    view: impl Fn(Size) -> cosmic::Element<'a, Message> + 'a,
) -> Responsive<'a, Message> {
    Responsive::new(view)
}

/// [`responsive`] contents that are built again only when their size or what
/// `read` answers changes: see [`Responsive::reading`].
pub fn responsive_reading<'a, Reading: PartialEq + 'a, Message: 'a>(
    read: impl Fn(Size) -> Reading + 'a,
    view: impl Fn(Size, &Reading) -> cosmic::Element<'a, Message> + 'a,
) -> Responsive<'a, Message> {
    Responsive::reading(read, view)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_view_that_depends_on_its_size_alone_is_built_once_per_size() {
        let builds = |only_by_size: bool| {
            let count = std::cell::Cell::new(0);
            let mut responsive = Responsive::<(), cosmic::Theme, ()>::new(|_| {
                count.set(count.get() + 1);
                Element::new(space())
            });
            responsive.only_by_size = only_by_size;
            let mut tree = Tree::empty();
            for width in [80.0, 80.0, 100.0, 100.0] {
                let limits = layout::Limits::new(Size::ZERO, Size::new(width, 40.0));
                responsive.layout(&mut tree, &(), &limits);
            }
            count.get()
        };
        assert_eq!(builds(true), 2);
        assert_eq!(builds(false), 4);
    }

    #[test]
    fn a_view_that_says_what_it_reads_is_built_when_that_or_its_size_changes() {
        let (reading, count) = (std::cell::Cell::new(1.0), std::cell::Cell::new(0));
        let mut responsive = Responsive::<(), cosmic::Theme, ()>::reading(
            |_| reading.get(),
            |_, _: &f32| {
                count.set(count.get() + 1);
                Element::new(space())
            },
        );
        let mut tree = Tree::empty();
        let mut builds = |tree: &mut Tree, width| {
            let limits = layout::Limits::new(Size::ZERO, Size::new(width, 40.0));
            responsive.layout(tree, &(), &limits);
            count.replace(0)
        };
        assert_eq!(builds(&mut tree, 80.0), 1);
        assert_eq!(builds(&mut tree, 80.0), 0, "nothing changed");
        assert_eq!(builds(&mut tree, 100.0), 1, "the size did");
        reading.set(2.0);
        assert_eq!(builds(&mut tree, 100.0), 1, "what it reads did");
        assert_eq!(builds(&mut tree, 100.0), 0);
        assert_eq!(builds(&mut Tree::empty(), 100.0), 1, "it was unmounted");
        reading.set(f32::NAN);
        assert_eq!(builds(&mut tree, 100.0), 1);
        assert_eq!(builds(&mut tree, 100.0), 1, "equal to nothing");
    }

    #[test]
    fn responsive_preserves_accessibility_after_layout_and_retained_diffs() {
        let mut responsive =
            Responsive::<()>::new(|_| Element::new(super::super::accessibility_probe::Probe));
        let mut tree = Tree::empty();
        let node = layout::Node::with_children(
            Size::new(80.0, 40.0),
            vec![layout::Node::new(Size::new(80.0, 40.0))],
        );
        let bounds = Layout::new(&node).with_virtual_offset(Vector::new(0.0, 37.0));
        assert!(
            responsive
                .a11y_nodes(bounds, &tree, mouse::Cursor::Unavailable)
                .root()
                .is_empty()
        );
        responsive.content = (responsive.build)(Size::new(80.0, 40.0), true).unwrap();
        tree.diff_children(std::slice::from_mut(&mut responsive.content));
        let first = responsive.a11y_nodes(bounds, &tree, mouse::Cursor::Unavailable);
        responsive.content = (responsive.build)(Size::new(100.0, 60.0), true).unwrap();
        tree.diff_children(std::slice::from_mut(&mut responsive.content));
        let second = responsive.a11y_nodes(bounds, &tree, mouse::Cursor::Unavailable);
        assert_eq!(first.root()[0].id(), second.root()[0].id());
        assert_eq!(second.root()[0].node().label(), Some("Retained child"));
        assert_eq!(
            second.root()[0].node().bounds(),
            Some(iced_accessibility::accesskit::Rect::new(
                0.0, -37.0, 80.0, 3.0
            ))
        );
    }
}
