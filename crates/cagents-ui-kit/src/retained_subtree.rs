//! Generic retained widget subtree with isolated named states, cached layout,
//! and parking-aware residency.
//!
//! Building, diffing, laying out, and sweeping (`Tree::take_all_named`) an
//! unchanged subtree on every window frame costs work proportional to the
//! whole window rather than the part that actually changed. A
//! [`RetainedSubtree`] keeps its inner `Element<'static, Message>` and
//! computed `layout::Node` inside its own `tree::State`, while storing its
//! child `Tree` in standard `tree.children[0]` constructed via
//! `Tree::new_isolated` so iced skips sweeping the subtree's named states on
//! every frame (even when wrapped in transparent widgets such as `Container`
//! or `Element::map`).
//!
//! When it rebuilds (or diffs a [`live`] frame), it reconciles its child `Tree`
//! via `Tree::diff_isolated` (or `Tree::diff_in_place_isolated` for structurally
//! stable shells), keeping named states private to the subtree.
//!
//! When an enclosing virtual strip parks a card tree, [`release_parked`] (and
//! [`crate::ui_memory::release_parked`]) drops the cached element and layout,
//! marks the subtree so its next remount rebuilds even if the dependency
//! matches, and walks `tree.children` normally to release any
//! [`crate::ui_memory::gate`]d presentation state.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use cosmic::iced::advanced::widget::{Operation, Tree, operation, tree};
use cosmic::iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use cosmic::iced::{Event, Length, Point, Rectangle, Size, Vector};
use cosmic::{Element, Renderer, Theme};

#[cfg(test)]
thread_local! {
    /// How many times a retained subtree was actually laid out, rather than
    /// reusing its cached `layout::Node`.
    pub(crate) static LAYOUTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many times a retained subtree actually walked its child widget tree
    /// for `drag_destinations`, rather than reusing its cached DnD rectangles.
    pub(crate) static DND_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Retains the widget produced by `build` for as long as `dependency` compares
/// equal, skipping `build`, `diff`, `layout`, and `Tree::take_all_named()` on
/// unchanged frames.
pub fn view<'a, D, Message>(
    dependency: D,
    build: impl FnOnce() -> Element<'static, Message> + 'a,
) -> Element<'a, Message>
where
    D: PartialEq + 'static,
    Message: 'static,
{
    RetainedSubtree::new(dependency, build).into()
}

/// Like [`view`], but takes a pure function pointer `fn(&D) -> Element<'static, Message>`
/// that cannot capture `&self` or any state outside `props`.
///
/// The compiler therefore guarantees that every value read by `build` lives in
/// `props` and participates in `PartialEq` invalidation.
pub fn view_pure<'a, D, Message>(
    props: D,
    build: fn(&D) -> Element<'static, Message>,
) -> Element<'a, Message>
where
    D: PartialEq + 'static,
    Message: 'static,
{
    RetainedSubtree::pure(props, build).into()
}

/// Like [`view_pure`], for a row of a vertical list that is itself retained:
/// as tall as its content.
///
/// What is inside the row is its own, so when the list is rebuilt, the
/// list's sweep for named states and its layout stop at each row. Put the row
/// directly in a widget named for it, by which the list moves the two as one:
/// a row that moved keeps its widgets, their state (such as keyboard focus)
/// and its layout.
pub fn view_pure_row<'a, D, Message>(
    props: D,
    build: fn(&D) -> Element<'static, Message>,
) -> Element<'a, Message>
where
    D: PartialEq + 'static,
    Message: 'static,
{
    RetainedSubtree::pure(props, build)
        .with_size(Size::new(Length::Fill, Length::Shrink))
        .into()
}

/// Like [`view`], for a subtree whose `layout()` may lazily materialize rows
/// from frame-scoped state `'a` (such as a virtualized transcript column) into
/// its isolated child `Tree`, while `build_retained` provides the `'static`
/// widget shell used for `draw`, `update`, `operate`, `overlay`, and
/// accessibility across unchanged frames.
///
/// While `dependency` is unchanged and the cached layout is not invalidated,
/// neither `build_retained` nor `build_layout` is invoked.
///
/// Rebuilds reconcile `build_retained` in place via
/// `Tree::diff_in_place_isolated`, so any named widgets inside `build_retained`
/// must keep stable tree positions across rebuilds.
pub fn view_with_layout<'a, D, Message>(
    dependency: D,
    build_retained: impl Fn() -> Element<'static, Message> + 'a,
    build_layout: impl Fn() -> Element<'a, Message> + 'a,
) -> Element<'a, Message>
where
    D: Clone + PartialEq + 'static,
    Message: 'static,
{
    RetainedSubtree::with_layout(dependency, build_retained, build_layout).into()
}

/// Wraps a live `Element<'a, Message>` in the same `RetainedSubtree` node
/// identity as [`view`], diffing it every frame while preserving the child
/// `Tree` across transitions between retained and live frames (for example
/// when a pane opens or closes an inspector that borrows frame-scoped state).
pub fn live<'a, D, Message>(element: Element<'a, Message>) -> Element<'a, Message>
where
    D: PartialEq + 'static,
    Message: 'static,
{
    RetainedSubtree::<D, Message>::live(element).into()
}

/// Releases cached layouts and gated presentation state inside any
/// [`RetainedSubtree`] (and any [`crate::ui_memory::gate`]) under `tree`.
///
/// Returns `true` if any gated subtree released children.
pub fn release_parked(tree: &mut Tree) -> bool {
    crate::ui_memory::release_parked(tree)
}

/// Clears cached retained state on `tree` if it is a `RetainedSubtree` node.
///
/// Called by [`crate::ui_memory::release_parked_children`] before it walks
/// `tree.children` normally.
pub(crate) fn release_parked_node(tree: &mut Tree) {
    if tree.tag != tree::Tag::of::<Holder>() {
        return;
    }
    let holder = tree.state.downcast_mut::<Holder>();
    (holder.release)(holder.inner.as_mut());
}

/// The retained subtree's own layout, which the parent's leaf layout node
/// omits.
#[cfg(test)]
pub(crate) fn content_layout(tree: &Tree) -> &layout::Node {
    let holder = tree.state.downcast_ref::<Holder>();
    (holder.layout_node)(holder.inner.as_ref()).expect("retained subtree has been laid out")
}

/// Passed to `Operation::custom` by `RetainedSubtree::operate` so downstream
/// operations can opt in to receiving a cloned [`KeptLayout`] without paying a
/// layout clone during normal operations.
pub struct KeptLayoutRequest(pub bool);

/// What a retained subtree hands a test's operation: the layout it keeps,
/// which begins where the bounds passed with it do.
pub struct KeptLayout(pub layout::Node);

/// A widget that retains an owned `Element<'static, Message>` and its
/// `layout::Node` across frames while its dependency `D` is unchanged, keeping
/// its child `Tree` isolated in `tree.children[0]`.
pub struct RetainedSubtree<'a, D, Message> {
    source: Source<'a, D, Message>,
    size: Size<Length>,
    /// Child `Tree` constructed during `state()` and handed to `children()`
    /// immediately afterward by `Tree::new`.
    pending: RefCell<Option<Tree>>,
}

enum Source<'a, D, Message> {
    Retained {
        dependency: RefCell<Option<D>>,
        build: RefCell<Option<Box<dyn FnOnce() -> Element<'static, Message> + 'a>>>,
    },
    RetainedPure {
        props: Rc<D>,
        build: fn(&D) -> Element<'static, Message>,
    },
    RetainedWithLayout {
        dependency: D,
        clone_dependency: fn(&D) -> D,
        build_retained: Box<dyn Fn() -> Element<'static, Message> + 'a>,
        build_layout: Box<dyn Fn() -> Element<'a, Message> + 'a>,
    },
    Live(Element<'a, Message>),
}

impl<'a, D, Message> RetainedSubtree<'a, D, Message>
where
    D: PartialEq + 'static,
    Message: 'static,
{
    pub fn new(dependency: D, build: impl FnOnce() -> Element<'static, Message> + 'a) -> Self {
        Self {
            source: Source::Retained {
                dependency: RefCell::new(Some(dependency)),
                build: RefCell::new(Some(Box::new(build))),
            },
            size: Size::new(Length::Fill, Length::Fill),
            pending: RefCell::new(None),
        }
    }

    pub fn pure(props: D, build: fn(&D) -> Element<'static, Message>) -> Self {
        Self {
            source: Source::RetainedPure {
                props: Rc::new(props),
                build,
            },
            size: Size::new(Length::Fill, Length::Fill),
            pending: RefCell::new(None),
        }
    }

    pub fn with_layout(
        dependency: D,
        build_retained: impl Fn() -> Element<'static, Message> + 'a,
        build_layout: impl Fn() -> Element<'a, Message> + 'a,
    ) -> Self
    where
        D: Clone,
    {
        Self {
            source: Source::RetainedWithLayout {
                dependency,
                clone_dependency: D::clone,
                build_retained: Box::new(build_retained),
                build_layout: Box::new(build_layout),
            },
            size: Size::new(Length::Fill, Length::Fill),
            pending: RefCell::new(None),
        }
    }

    pub fn live(element: Element<'a, Message>) -> Self {
        let size = element.as_widget().size();
        Self {
            source: Source::Live(element),
            size,
            pending: RefCell::new(None),
        }
    }

    pub fn with_size(mut self, size: Size<Length>) -> Self {
        self.size = size;
        self
    }

    fn make_holder_and_child(&self) -> (Holder, Tree) {
        let typography = crate::design::typography_epoch();
        let (state, child) = match &self.source {
            Source::Retained { dependency, build } => {
                let dep = dependency
                    .borrow_mut()
                    .take()
                    .expect("retained subtree dependency consumed once");
                let element = build
                    .borrow_mut()
                    .take()
                    .expect("retained subtree builder invoked at most once")(
                );
                let child = Tree::new_isolated(&element);
                (
                    State {
                        retained: Some((Rc::new(dep), element)),
                        layout: None,
                        typography,
                        stale: false,
                        parked_released: false,
                    },
                    child,
                )
            }
            Source::RetainedPure { props, build } => {
                let element = build(props);
                let child = Tree::new_isolated(&element);
                (
                    State {
                        retained: Some((Rc::clone(props), element)),
                        layout: None,
                        typography,
                        stale: false,
                        parked_released: false,
                    },
                    child,
                )
            }
            Source::RetainedWithLayout {
                dependency,
                clone_dependency,
                build_retained,
                ..
            } => {
                let dep = clone_dependency(dependency);
                let element = build_retained();
                let child = Tree::new_isolated(&element);
                (
                    State {
                        retained: Some((Rc::new(dep), element)),
                        layout: None,
                        typography,
                        stale: false,
                        parked_released: false,
                    },
                    child,
                )
            }
            Source::Live(element) => {
                let child = Tree::new_isolated(element);
                (
                    State {
                        retained: None,
                        layout: None,
                        typography,
                        stale: false,
                        parked_released: false,
                    },
                    child,
                )
            }
        };
        (Holder::new(state), child)
    }
}

impl<'a, D, Message> From<RetainedSubtree<'a, D, Message>> for Element<'a, Message>
where
    D: PartialEq + 'static,
    Message: 'static,
{
    fn from(retained: RetainedSubtree<'a, D, Message>) -> Self {
        Element::new(retained)
    }
}

/// Type-erased wrapper stored in `Tree::state` so `ui_memory::release_parked`
/// can clear retained elements and cached layouts regardless of `D` or `Message`.
struct Holder {
    inner: Box<dyn Any>,
    release: fn(&mut dyn Any),
    #[cfg(test)]
    layout_node: fn(&dyn Any) -> Option<&layout::Node>,
}

impl Holder {
    fn new<D: 'static, Message: 'static>(state: State<D, Message>) -> Self {
        Self {
            inner: Box::new(state),
            release: |any| {
                let state = any
                    .downcast_mut::<State<D, Message>>()
                    .expect("retained subtree state type");
                state.release_parked();
            },
            #[cfg(test)]
            layout_node: |any| {
                let state = any
                    .downcast_ref::<State<D, Message>>()
                    .expect("retained subtree state type");
                state.layout.as_ref().map(|kept| &kept.node)
            },
        }
    }

    fn downcast_ref<D: 'static, Message: 'static>(&self) -> &State<D, Message> {
        self.inner
            .downcast_ref::<State<D, Message>>()
            .expect("retained subtree state matches widget")
    }

    fn downcast_mut<D: 'static, Message: 'static>(&mut self) -> &mut State<D, Message> {
        self.inner
            .downcast_mut::<State<D, Message>>()
            .expect("retained subtree state matches widget")
    }
}

struct State<D, Message> {
    /// The retained `(dependency, element)` pair while driven by a retained
    /// source, or `None` while driven by `Source::Live`.
    retained: Option<(Rc<D>, Element<'static, Message>)>,
    /// The subtree's kept layout, until rebuilt or invalidated.
    layout: Option<Kept>,
    /// The typography the retained element was built in. Any text in it may
    /// be set in the chosen fonts, whatever its dependency says.
    typography: u64,
    /// A descendant asked for a new layout. Until the window lays out again,
    /// passes keep using the kept layout, as the window keeps using its own.
    stale: bool,
    /// Set when the enclosing virtual strip parked this tree and released its
    /// layout / gated presentation state. Forces a fresh rebuild + diff on the
    /// next remount so gated subtrees repopulate.
    parked_released: bool,
}

struct Kept {
    limits: layout::Limits,
    node: layout::Node,
    /// Cached drag-and-drop destination rectangles at `origin` for a specific
    /// `virtual_offset`. Cleared automatically on rebuild/relayout and whenever
    /// an operation, captured/wheel/DnD event, or ongoing scroll animation may
    /// have shifted or altered inner drop targets.
    dnd: RefCell<Option<CachedDnd>>,
    /// True while a descendant (such as a `Scrollable` smooth-wheel or
    /// middle-click auto-scroll animation) is requesting `RedrawRequested`
    /// frames to advance internal offsets without invalidating layout.
    dnd_animating: bool,
}

struct CachedDnd {
    rectangles: Vec<cosmic::iced::clipboard::dnd::DndDestinationRectangle>,
    origin: Point,
    virtual_offset: Vector,
}

impl Kept {
    /// Places the kept layout at the position and virtual offset where the
    /// parent placed this widget.
    fn place<'a>(&'a self, outer: Layout<'_>) -> Layout<'a> {
        Layout::with_offset(outer.position() - self.node.bounds().position(), &self.node)
            .with_virtual_offset(outer.virtual_offset())
    }
}

impl<D, Message> State<D, Message> {
    /// Whether what is retained was built for `dependency`, in the typography
    /// now set.
    fn keeps(&self, dependency: &D) -> bool
    where
        D: PartialEq,
    {
        !self.parked_released
            && self.typography == crate::design::typography_epoch()
            && self
                .retained
                .as_ref()
                .is_some_and(|(kept, _)| **kept == *dependency)
    }

    /// Reconciles a rebuilt retained element with the isolated child `Tree`,
    /// moving named states only among this subtree's own widgets.
    fn rebuild(
        &mut self,
        child: &mut Tree,
        dependency: Rc<D>,
        mut element: Element<'static, Message>,
    ) {
        child.diff_isolated(element.as_widget_mut());
        self.retained = Some((dependency, element));
        self.layout = None;
        self.typography = crate::design::typography_epoch();
        self.stale = false;
        self.parked_released = false;
    }

    /// Reconciles a structurally stable retained shell in place without
    /// sweeping every mounted descendant through `Tree::take_all_named()`.
    fn rebuild_in_place(
        &mut self,
        child: &mut Tree,
        dependency: Rc<D>,
        mut element: Element<'static, Message>,
    ) {
        child.diff_in_place_isolated(element.as_widget_mut());
        self.retained = Some((dependency, element));
        self.layout = None;
        self.typography = crate::design::typography_epoch();
        self.stale = false;
        self.parked_released = false;
    }

    /// Reconciles a frame-scoped live element with the isolated child `Tree`.
    fn diff_live(&mut self, child: &mut Tree, element: &mut Element<'_, Message>) {
        child.diff_isolated(element.as_widget_mut());
        self.retained = None;
        self.layout = None;
        self.stale = false;
        self.parked_released = false;
    }

    /// Releases the retained element tree and cached layout while parked.
    fn release_parked(&mut self) {
        self.retained = None;
        self.layout = None;
        self.stale = false;
        self.parked_released = true;
    }
}

impl<D, Message> Widget<Message, Theme, Renderer> for RetainedSubtree<'_, D, Message>
where
    D: PartialEq + 'static,
    Message: 'static,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Holder>()
    }

    fn state(&self) -> tree::State {
        let (holder, child) = self.make_holder_and_child();
        *self.pending.borrow_mut() = Some(child);
        tree::State::new(holder)
    }

    fn children(&self) -> Vec<Tree> {
        let pending = self.pending.borrow_mut().take();
        debug_assert!(
            pending.is_some(),
            "RetainedSubtree::state() must be called before children()"
        );
        let child = pending.unwrap_or_else(|| {
            let mut empty = Tree::empty();
            empty.isolated_named = true;
            empty
        });
        vec![child]
    }

    fn diff(&mut self, tree: &mut Tree) {
        let Tree {
            state, children, ..
        } = tree;
        let holder = state.downcast_mut::<Holder>();
        if let Some(state) = holder.inner.downcast_mut::<State<D, Message>>() {
            debug_assert_eq!(children.len(), 1);
            let child = &mut children[0];
            match &mut self.source {
                Source::Retained { dependency, build } => {
                    // `VirtualStrip::diff` calls `Tree::new(&card.content)`
                    // followed immediately by `child.diff(&mut card.content)`
                    // on the same newly mounted element. In that case `state()`
                    // already consumed `dependency` and `build` to initialize
                    // `State` for this frame, so there is nothing left to diff.
                    let needs_rebuild = {
                        let dep_ref = dependency.borrow();
                        let Some(dep) = dep_ref.as_ref() else {
                            crate::reorder::diff_retained(child);
                            return;
                        };
                        !state.keeps(dep)
                    };
                    if needs_rebuild {
                        let dep = dependency
                            .borrow_mut()
                            .take()
                            .expect("retained subtree dependency present during diff");
                        let element = build
                            .borrow_mut()
                            .take()
                            .expect("retained subtree builder invoked at most once")(
                        );
                        state.rebuild(child, Rc::new(dep), element);
                    }
                }
                Source::RetainedPure { props, build } => {
                    // `state` need not be what `state()` built from these
                    // props: a row that moved to another parent is mounted
                    // afresh, then given the state it had, from older props.
                    if !state.keeps(props) {
                        let element = build(props);
                        state.rebuild(child, Rc::clone(props), element);
                    } else if let Some((kept, _)) = &mut state.retained {
                        // Adopt the equal incoming props so revision-fast
                        // wrappers (like `SharedRevisioned`) pick up a new
                        // revision after a no-op mutable borrow and release
                        // older shared allocations immediately.
                        *kept = Rc::clone(props);
                    }
                }
                Source::RetainedWithLayout {
                    dependency,
                    clone_dependency,
                    build_retained,
                    ..
                } => {
                    if !state.keeps(dependency) {
                        let dep = clone_dependency(dependency);
                        let element = build_retained();
                        state.rebuild_in_place(child, Rc::new(dep), element);
                    }
                }
                Source::Live(element) => {
                    state.diff_live(child, element);
                }
            }
            crate::reorder::diff_retained(child);
        } else {
            let (new_holder, new_child) = self.make_holder_and_child();
            *holder = new_holder;
            *children = vec![new_child];
        }
    }

    fn size(&self) -> Size<Length> {
        self.size
    }

    fn size_hint(&self) -> Size<Length> {
        self.size
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let Tree {
            state, children, ..
        } = tree;
        let state = state.downcast_mut::<Holder>().downcast_mut::<D, Message>();
        let child = &mut children[0];
        let kept = match &state.layout {
            Some(kept) if !state.stale && kept.limits == *limits => kept,
            _ => {
                #[cfg(test)]
                LAYOUTS.with(|layouts| layouts.set(layouts.get() + 1));
                // Free the stale layout first so the new one can reuse its
                // memory.
                state.layout = None;
                let node = match &mut self.source {
                    Source::Live(element) => {
                        element.as_widget_mut().layout(child, renderer, limits)
                    }
                    Source::Retained { .. } | Source::RetainedPure { .. } => state
                        .retained
                        .as_mut()
                        .expect("retained subtree element built")
                        .1
                        .as_widget_mut()
                        .layout(child, renderer, limits),
                    Source::RetainedWithLayout { build_layout, .. } => {
                        let mut layout_element = build_layout();
                        layout_element
                            .as_widget_mut()
                            .layout(child, renderer, limits)
                    }
                };
                state.stale = false;
                state.layout.insert(Kept {
                    limits: *limits,
                    node,
                    dnd: RefCell::new(None),
                    dnd_animating: false,
                })
            }
        };
        layout::Node::new(kept.node.size())
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let Tree {
            state, children, ..
        } = tree;
        let State {
            retained,
            layout: Some(kept),
            stale,
            ..
        } = state.downcast_mut::<Holder>().downcast_mut::<D, Message>()
        else {
            return;
        };
        let child = &mut children[0];
        #[cfg(test)]
        operation.custom(None, layout.bounds(), &mut KeptLayout(kept.node.clone()));
        #[cfg(not(test))]
        {
            let mut request = KeptLayoutRequest(false);
            operation.custom(None, layout.bounds(), &mut request);
            if request.0 {
                operation.custom(None, layout.bounds(), &mut KeptLayout(kept.node.clone()));
            }
        }
        let placed = kept.place(layout);
        let widget: &mut dyn Widget<Message, Theme, Renderer> = match &mut self.source {
            Source::Live(element) => element.as_widget_mut(),
            Source::Retained { .. }
            | Source::RetainedPure { .. }
            | Source::RetainedWithLayout { .. } => retained
                .as_mut()
                .expect("retained subtree element built")
                .1
                .as_widget_mut(),
        };
        let (_, invalidated) = operation::track_layout_invalidation(|| {
            widget.operate(child, placed, renderer, operation);
        });
        kept.dnd.borrow_mut().take();
        *stale |= invalidated;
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
        let Tree {
            state, children, ..
        } = tree;
        let State {
            retained,
            layout: Some(kept),
            stale,
            ..
        } = state.downcast_mut::<Holder>().downcast_mut::<D, Message>()
        else {
            return;
        };
        let child = &mut children[0];
        let placed = kept.place(layout);
        let widget: &mut dyn Widget<Message, Theme, Renderer> = match &mut self.source {
            Source::Live(element) => element.as_widget_mut(),
            Source::Retained { .. }
            | Source::RetainedPure { .. }
            | Source::RetainedWithLayout { .. } => retained
                .as_mut()
                .expect("retained subtree element built")
                .1
                .as_widget_mut(),
        };
        let was_captured = shell.is_event_captured();
        let saved_redraw = shell.redraw_request();
        Shell::replace_redraw_request(shell, cosmic::iced::window::RedrawRequest::Wait);
        let invalidated = shell.track_layout_invalidation(|shell| {
            widget.update(
                child, event, placed, cursor, renderer, clipboard, shell, viewport,
            );
        });
        let child_redraw = shell.redraw_request();
        shell.request_redraw_at(saved_redraw);
        let child_requested_redraw = child_redraw != cosmic::iced::window::RedrawRequest::Wait;
        let captured_here = !was_captured && shell.is_event_captured();
        let is_wheel_or_dnd = matches!(
            event,
            Event::Mouse(mouse::Event::WheelScrolled { .. }) | Event::Dnd(_)
        );
        let is_redraw = matches!(
            event,
            Event::Window(cosmic::iced::window::Event::RedrawRequested(_))
        );
        if invalidated
            || captured_here
            || is_wheel_or_dnd
            || (is_redraw && (kept.dnd_animating || child_requested_redraw))
        {
            kept.dnd.borrow_mut().take();
        }
        if is_redraw {
            kept.dnd_animating = child_requested_redraw;
        } else if is_wheel_or_dnd || captured_here {
            kept.dnd_animating |= child_requested_redraw;
        }
        *stale |= invalidated;
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        let state = tree
            .state
            .downcast_ref::<Holder>()
            .downcast_ref::<D, Message>();
        let Some(kept) = &state.layout else {
            return mouse::Interaction::None;
        };
        let widget: &dyn Widget<Message, Theme, Renderer> = match &self.source {
            Source::Live(element) => element.as_widget(),
            Source::Retained { .. }
            | Source::RetainedPure { .. }
            | Source::RetainedWithLayout { .. } => state
                .retained
                .as_ref()
                .expect("retained subtree element built")
                .1
                .as_widget(),
        };
        widget.mouse_interaction(
            &tree.children[0],
            kept.place(layout),
            cursor,
            viewport,
            renderer,
        )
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
        let state = tree
            .state
            .downcast_ref::<Holder>()
            .downcast_ref::<D, Message>();
        let Some(kept) = &state.layout else {
            return;
        };
        let widget: &dyn Widget<Message, Theme, Renderer> = match &self.source {
            Source::Live(element) => element.as_widget(),
            Source::Retained { .. }
            | Source::RetainedPure { .. }
            | Source::RetainedWithLayout { .. } => state
                .retained
                .as_ref()
                .expect("retained subtree element built")
                .1
                .as_widget(),
        };
        widget.draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            kept.place(layout),
            cursor,
            viewport,
        );
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        let state = tree
            .state
            .downcast_ref::<Holder>()
            .downcast_ref::<D, Message>();
        let Some(kept) = &state.layout else {
            return iced_accessibility::A11yTree::default();
        };
        let widget: &dyn Widget<Message, Theme, Renderer> = match &self.source {
            Source::Live(element) => element.as_widget(),
            Source::Retained { .. }
            | Source::RetainedPure { .. }
            | Source::RetainedWithLayout { .. } => state
                .retained
                .as_ref()
                .expect("retained subtree element built")
                .1
                .as_widget(),
        };
        widget.a11y_nodes(kept.place(layout), &tree.children[0], cursor)
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        let state = tree
            .state
            .downcast_ref::<Holder>()
            .downcast_ref::<D, Message>();
        let Some(kept) = &state.layout else {
            return;
        };
        if let Source::Live(element) = &self.source {
            element.as_widget().drag_destinations(
                &tree.children[0],
                kept.place(layout),
                renderer,
                destinations,
            );
            return;
        }
        let origin = layout.position();
        let virtual_offset = layout.virtual_offset();
        if let Some(cached) = kept.dnd.borrow().as_ref()
            && cached.virtual_offset == virtual_offset
        {
            if cached.rectangles.is_empty() {
                return;
            }
            if cached.origin == origin {
                let mut rects = cached.rectangles.clone();
                destinations.append(&mut rects);
            } else {
                let dx = f64::from(origin.x) - f64::from(cached.origin.x);
                let dy = f64::from(origin.y) - f64::from(cached.origin.y);
                let mut translated = Vec::with_capacity(cached.rectangles.len());
                for rect in &cached.rectangles {
                    let mut moved = rect.clone();
                    moved.rectangle.x += dx;
                    moved.rectangle.y += dy;
                    translated.push(moved);
                }
                destinations.append(&mut translated);
            }
            return;
        }
        let widget = state
            .retained
            .as_ref()
            .expect("retained subtree element built")
            .1
            .as_widget();
        #[cfg(test)]
        DND_WALKS.with(|walks| walks.set(walks.get() + 1));
        let mut inner = cosmic::iced::advanced::clipboard::DndDestinationRectangles::new();
        widget.drag_destinations(&tree.children[0], kept.place(layout), renderer, &mut inner);
        let mut rects = inner.into_rectangles();
        *kept.dnd.borrow_mut() = Some(CachedDnd {
            rectangles: rects.clone(),
            origin,
            virtual_offset,
        });
        destinations.append(&mut rects);
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        let Tree {
            state, children, ..
        } = tree;
        let State {
            retained,
            layout: Some(kept),
            stale,
            ..
        } = state.downcast_mut::<Holder>().downcast_mut::<D, Message>()
        else {
            return None;
        };
        let child = &mut children[0];
        let placed = kept.place(layout);
        let widget: &mut dyn Widget<Message, Theme, Renderer> = match &mut self.source {
            Source::Live(element) => element.as_widget_mut(),
            Source::Retained { .. }
            | Source::RetainedPure { .. }
            | Source::RetainedWithLayout { .. } => retained
                .as_mut()
                .expect("retained subtree element built")
                .1
                .as_widget_mut(),
        };
        widget
            .overlay(child, placed, renderer, viewport, translation)
            .map(|content| Watched::element(content, stale))
    }
}

/// An inner widget's overlay (such as a menu or tooltip) handles events apart
/// from the widget's `update`. When it asks for a new layout, the subtree
/// beneath it may have changed too, so its kept layout is marked stale.
struct Watched<'a, Message> {
    content: overlay::Element<'a, Message, Theme, Renderer>,
    stale: &'a mut bool,
}

impl<'a, Message: 'static> Watched<'a, Message> {
    fn element(
        content: overlay::Element<'a, Message, Theme, Renderer>,
        stale: &'a mut bool,
    ) -> overlay::Element<'a, Message, Theme, Renderer> {
        overlay::Element::new(Box::new(Self { content, stale }))
    }
}

impl<Message: 'static> overlay::Overlay<Message, Theme, Renderer> for Watched<'_, Message> {
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> layout::Node {
        self.content.as_overlay_mut().layout(renderer, bounds)
    }

    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) {
        self.content
            .as_overlay()
            .draw(renderer, theme, style, layout, cursor);
    }

    fn operate(&mut self, layout: Layout<'_>, renderer: &Renderer, operation: &mut dyn Operation) {
        self.content
            .as_overlay_mut()
            .operate(layout, renderer, operation);
    }

    fn update(
        &mut self,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) {
        let content = &mut self.content;
        *self.stale |= shell.track_layout_invalidation(|shell| {
            content
                .as_overlay_mut()
                .update(event, layout, cursor, renderer, clipboard, shell);
        });
    }

    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content
            .as_overlay()
            .mouse_interaction(layout, cursor, renderer)
    }

    fn overlay<'b>(
        &'b mut self,
        layout: Layout<'b>,
        renderer: &Renderer,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let stale = &mut *self.stale;
        self.content
            .as_overlay_mut()
            .overlay(layout, renderer)
            .map(|content| Watched::element(content, stale))
    }

    fn index(&self) -> f32 {
        self.content.as_overlay().index()
    }

    fn is_passing(&self) -> bool {
        self.content.as_overlay().is_passing()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::{clipboard, widget::operation};
    use cosmic::iced::time::Instant;
    use cosmic::iced::widget::Id;
    use cosmic::iced::window;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::{Arc, Weak};

    fn renderer() -> Renderer {
        crate::ui_controls::accessibility_probe::headless_renderer()
    }

    #[test]
    fn unchanged_fingerprint_skips_build_layout_and_named_sweep() {
        let builds = Rc::new(Cell::new(0usize));
        let make = |fp: u64| -> Element<'_, ()> {
            let builds = Rc::clone(&builds);
            view(fp, move || {
                builds.set(builds.get() + 1);
                cosmic::widget::id_container(
                    cosmic::widget::text("retained"),
                    Id::new("retained-named-child"),
                )
                .into()
            })
        };

        let renderer = renderer();
        let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 300.0));
        let mut element = make(42);
        let mut tree = Tree::new(&element);
        assert_eq!(builds.get(), 1);
        assert!(
            tree.take_all_named().is_empty(),
            "hidden tree must not be swept by window take_all_named"
        );

        let start = LAYOUTS.with(Cell::get);
        let _ = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(LAYOUTS.with(Cell::get) - start, 1);

        for _ in 0..5 {
            element = make(42);
            tree.diff(element.as_widget_mut());
            let _ = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
        }
        assert_eq!(
            builds.get(),
            1,
            "build must not run on unchanged fingerprint"
        );
        assert_eq!(
            LAYOUTS.with(Cell::get) - start,
            1,
            "layout must be reused on unchanged limits and fingerprint"
        );

        // Changing fingerprint triggers exactly one rebuild and one relayout.
        element = make(43);
        tree.diff(element.as_widget_mut());
        let _ = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(builds.get(), 2);
        assert_eq!(LAYOUTS.with(Cell::get) - start, 2);
    }

    #[test]
    fn release_parked_drops_gated_state_and_forces_rebuild_on_remount() {
        struct Probe(Rc<RefCell<Weak<()>>>);
        impl Widget<(), Theme, Renderer> for Probe {
            fn tag(&self) -> tree::Tag {
                tree::Tag::of::<Arc<()>>()
            }
            fn state(&self) -> tree::State {
                let owner = Arc::new(());
                *self.0.borrow_mut() = Arc::downgrade(&owner);
                tree::State::new(owner)
            }
            fn size(&self) -> Size<Length> {
                Size::new(Length::Fill, Length::Fill)
            }
            fn layout(
                &mut self,
                _: &mut Tree,
                _: &Renderer,
                limits: &layout::Limits,
            ) -> layout::Node {
                layout::Node::new(limits.max())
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

        struct OwnedElementProbe {
            _element_owner: Arc<()>,
            state_slot: Rc<RefCell<Weak<()>>>,
        }
        impl Widget<(), Theme, Renderer> for OwnedElementProbe {
            fn tag(&self) -> tree::Tag {
                tree::Tag::of::<Arc<()>>()
            }
            fn state(&self) -> tree::State {
                let owner = Arc::new(());
                *self.state_slot.borrow_mut() = Arc::downgrade(&owner);
                tree::State::new(owner)
            }
            fn size(&self) -> Size<Length> {
                Size::new(Length::Fill, Length::Fill)
            }
            fn layout(
                &mut self,
                _: &mut Tree,
                _: &Renderer,
                limits: &layout::Limits,
            ) -> layout::Node {
                layout::Node::new(limits.max())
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

        let presentation = Rc::new(RefCell::new(Weak::new()));
        let persistent = Rc::new(RefCell::new(Weak::new()));
        let retained_element_owner = Rc::new(RefCell::new(Weak::new()));
        let builds = Rc::new(Cell::new(0usize));
        let make = || {
            let presentation = Rc::clone(&presentation);
            let persistent = Rc::clone(&persistent);
            let retained_element_owner = Rc::clone(&retained_element_owner);
            let builds = Rc::clone(&builds);
            view(7u64, move || {
                builds.set(builds.get() + 1);
                let owner = Arc::new(());
                *retained_element_owner.borrow_mut() = Arc::downgrade(&owner);
                cosmic::widget::column::with_children(vec![
                    crate::ui_memory::gate(Element::new(Probe(presentation))),
                    Element::new(OwnedElementProbe {
                        _element_owner: owner,
                        state_slot: persistent,
                    }),
                ])
                .into()
            })
        };

        let renderer = renderer();
        let limits = layout::Limits::new(Size::ZERO, Size::new(200.0, 200.0));
        let mut element = make();
        let mut tree = Tree::new(&element);
        let _ = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);

        let old_presentation = presentation.borrow().clone();
        let old_persistent = persistent.borrow().clone();
        let old_retained_element = retained_element_owner.borrow().clone();
        assert!(old_presentation.upgrade().is_some());
        assert!(old_persistent.upgrade().is_some());
        assert!(old_retained_element.upgrade().is_some());
        assert_eq!(builds.get(), 1);

        assert!(
            release_parked(&mut tree),
            "release_parked must reach the gate inside the hidden tree"
        );
        assert!(
            old_retained_element.upgrade().is_none(),
            "retained Element tree must be dropped immediately while parked"
        );
        assert!(
            old_presentation.upgrade().is_none(),
            "gated presentation state must be dropped while parked"
        );
        assert!(
            old_persistent.upgrade().is_some(),
            "non-gated widget state must survive parking"
        );

        // Remounting with the SAME fingerprint must rebuild once to repopulate
        // the gated subtree while keeping persistent state intact.
        element = make();
        tree.diff(element.as_widget_mut());
        assert_eq!(
            builds.get(),
            2,
            "remount after release_parked must force a rebuild even on identical fingerprint"
        );
        assert!(retained_element_owner.borrow().upgrade().is_some());
        assert!(presentation.borrow().upgrade().is_some());
        assert!(old_presentation.upgrade().is_none());
        assert!(old_persistent.upgrade().is_some());

        // Subsequent unchanged frame reuses without rebuilding.
        let _ = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        element = make();
        tree.diff(element.as_widget_mut());
        assert_eq!(builds.get(), 2);
    }

    #[test]
    fn operate_focus_unfocus_scroll_and_virtual_offset_match_live() {
        let scroll_id = Id::new("retained-scroll");
        let input_id = Id::new("retained-input");
        let make_content = |scroll_id: Id, input_id: Id| -> Element<'static, ()> {
            cosmic::widget::scrollable(
                cosmic::widget::column::with_children(vec![
                    cosmic::widget::text_input("placeholder", "hello")
                        .id(input_id)
                        .into(),
                    cosmic::iced::widget::Space::new()
                        .width(Length::Fill)
                        .height(Length::Fixed(600.0))
                        .into(),
                ])
                .width(Length::Fill),
            )
            .id(scroll_id)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
        };

        let renderer = renderer();
        let limits = layout::Limits::new(Size::ZERO, Size::new(300.0, 200.0));
        let mut retained = view(1u64, {
            let scroll_id = scroll_id.clone();
            let input_id = input_id.clone();
            move || make_content(scroll_id, input_id)
        });
        let mut live_el = make_content(scroll_id.clone(), input_id.clone());
        let mut retained_tree = Tree::new(&retained);
        let mut live_tree = Tree::new(&live_el);

        let retained_node = retained
            .as_widget_mut()
            .layout(&mut retained_tree, &renderer, &limits)
            .move_to(Point::new(120.0, 40.0));
        let live_node = live_el
            .as_widget_mut()
            .layout(&mut live_tree, &renderer, &limits)
            .move_to(Point::new(120.0, 40.0));
        assert_eq!(retained_node.bounds(), live_node.bounds());

        let pan = Vector::new(45.0, 0.0);
        let retained_layout = Layout::new(&retained_node).with_virtual_offset(pan);
        let live_layout = Layout::new(&live_node).with_virtual_offset(pan);

        // Focus + scroll operations must behave identically.
        for (el, tree, layout) in [
            (&mut retained, &mut retained_tree, retained_layout),
            (&mut live_el, &mut live_tree, live_layout),
        ] {
            el.as_widget_mut().operate(
                tree,
                layout,
                &renderer,
                &mut operation::focusable::focus::<()>(input_id.clone()),
            );
            el.as_widget_mut().operate(
                tree,
                layout,
                &renderer,
                &mut operation::scrollable::scroll_to::<()>(
                    scroll_id.clone(),
                    operation::scrollable::AbsoluteOffset {
                        x: None,
                        y: Some(120.0),
                    },
                ),
            );
        }

        #[derive(Default, Debug, PartialEq)]
        struct Snapshot {
            focused: Vec<(Option<Id>, Rectangle)>,
            scroll_y: Option<f32>,
        }
        impl Operation for Snapshot {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn focusable(
                &mut self,
                id: Option<&Id>,
                bounds: Rectangle,
                state: &mut dyn operation::Focusable,
            ) {
                if state.is_focused() {
                    self.focused.push((id.cloned(), bounds));
                }
            }
            fn scrollable(
                &mut self,
                _: Option<&Id>,
                _: Rectangle,
                _: Rectangle,
                translation: Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                self.scroll_y = Some(translation.y);
            }
        }

        let probe = |el: &mut Element<'_, ()>, tree: &mut Tree, layout: Layout<'_>| {
            let mut snap = Snapshot::default();
            el.as_widget_mut()
                .operate(tree, layout, &renderer, &mut snap);
            snap
        };
        let r_snap = probe(&mut retained, &mut retained_tree, retained_layout);
        let l_snap = probe(&mut live_el, &mut live_tree, live_layout);
        assert_eq!(r_snap, l_snap);
        assert_eq!(r_snap.focused.len(), 1);
        assert_eq!(r_snap.scroll_y, Some(120.0));

        // Accessibility nodes must match under translation + virtual_offset.
        let r_a11y = retained.as_widget().a11y_nodes(
            retained_layout,
            &retained_tree,
            mouse::Cursor::Unavailable,
        );
        let l_a11y =
            live_el
                .as_widget()
                .a11y_nodes(live_layout, &live_tree, mouse::Cursor::Unavailable);
        let bounds_of = |tree: &iced_accessibility::A11yTree| -> Vec<_> {
            tree.root()
                .iter()
                .chain(tree.children())
                .map(|n| (n.node().role(), n.node().bounds()))
                .collect()
        };
        assert_eq!(bounds_of(&r_a11y), bounds_of(&l_a11y));

        // Unfocus clears focus inside the retained subtree.
        retained.as_widget_mut().operate(
            &mut retained_tree,
            retained_layout,
            &renderer,
            &mut operation::focusable::unfocus::<()>(),
        );
        assert!(
            probe(&mut retained, &mut retained_tree, retained_layout)
                .focused
                .is_empty()
        );
    }

    #[test]
    fn update_forwards_shell_redraw_and_animation_and_watched_overlay_invalidates_layout() {
        struct OverlayWidget {
            wakeup: Instant,
        }
        struct TestOverlay;

        impl overlay::Overlay<(), Theme, Renderer> for TestOverlay {
            fn layout(&mut self, _: &Renderer, _: Size) -> layout::Node {
                layout::Node::new(Size::new(40.0, 20.0))
            }
            fn draw(
                &self,
                _: &mut Renderer,
                _: &Theme,
                _: &renderer::Style,
                _: Layout<'_>,
                _: mouse::Cursor,
            ) {
            }
            fn update(
                &mut self,
                _: &Event,
                _: Layout<'_>,
                _: mouse::Cursor,
                _: &Renderer,
                _: &mut dyn Clipboard,
                shell: &mut Shell<'_, ()>,
            ) {
                shell.invalidate_layout();
            }
        }

        impl Widget<(), Theme, Renderer> for OverlayWidget {
            fn size(&self) -> Size<Length> {
                Size::new(Length::Fill, Length::Fill)
            }
            fn layout(
                &mut self,
                _: &mut Tree,
                _: &Renderer,
                limits: &layout::Limits,
            ) -> layout::Node {
                layout::Node::new(limits.max())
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
            fn update(
                &mut self,
                _: &mut Tree,
                event: &Event,
                _: Layout<'_>,
                _: mouse::Cursor,
                _: &Renderer,
                _: &mut dyn Clipboard,
                shell: &mut Shell<'_, ()>,
                _: &Rectangle,
            ) {
                if matches!(event, Event::Window(window::Event::RedrawRequested(_))) {
                    shell.request_redraw_at(self.wakeup);
                    shell.capture_event();
                }
            }
            fn overlay<'a>(
                &'a mut self,
                _: &'a mut Tree,
                _: Layout<'a>,
                _: &Renderer,
                _: &Rectangle,
                _: Vector,
            ) -> Option<overlay::Element<'a, (), Theme, Renderer>> {
                Some(overlay::Element::new(Box::new(TestOverlay)))
            }
        }

        let renderer = renderer();
        let viewport = Rectangle::with_size(Size::new(200.0, 120.0));
        let limits = layout::Limits::new(Size::ZERO, viewport.size());
        let wakeup = Instant::now() + std::time::Duration::from_millis(250);
        let mut element = view(1u64, move || Element::new(OverlayWidget { wakeup }));
        let mut tree = Tree::new(&element);
        let start = LAYOUTS.with(Cell::get);
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(LAYOUTS.with(Cell::get) - start, 1);

        // Update forwards redraw_at + capture_event on the real shell without
        // erroneously invalidating layout.
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Window(window::Event::RedrawRequested(Instant::now())),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &viewport,
        );
        assert!(shell.is_event_captured());
        assert_eq!(shell.redraw_request(), window::RedrawRequest::At(wakeup));
        assert!(!shell.is_layout_invalid());
        let _ = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(LAYOUTS.with(Cell::get) - start, 1);

        // Overlay invalidating layout marks the retained subtree stale too.
        let mut shell = Shell::new(&mut messages);
        {
            let mut overlay = element
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .expect("overlay forwarded");
            let overlay_node = overlay.as_overlay_mut().layout(&renderer, viewport.size());
            overlay.as_overlay_mut().update(
                &Event::Mouse(mouse::Event::CursorMoved {
                    position: Point::new(5.0, 5.0),
                }),
                Layout::new(&overlay_node),
                mouse::Cursor::Available(Point::new(5.0, 5.0)),
                &renderer,
                &mut clipboard::Null,
                &mut shell,
            );
        }
        assert!(shell.is_layout_invalid());
        let _ = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(LAYOUTS.with(Cell::get) - start, 2);
    }

    #[test]
    fn live_and_retained_modes_share_tree_state_without_remounting() {
        struct Stateful(Rc<Cell<usize>>);
        struct Marker;
        impl Widget<(), Theme, Renderer> for Stateful {
            fn tag(&self) -> tree::Tag {
                tree::Tag::of::<Marker>()
            }
            fn state(&self) -> tree::State {
                let next = self.0.get() + 1;
                self.0.set(next);
                tree::State::new(Marker)
            }
            fn size(&self) -> Size<Length> {
                Size::new(Length::Fill, Length::Fill)
            }
            fn layout(
                &mut self,
                _: &mut Tree,
                _: &Renderer,
                limits: &layout::Limits,
            ) -> layout::Node {
                layout::Node::new(limits.max())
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

        let mounts = Rc::new(Cell::new(0usize));
        let mut el = view(1u64, {
            let mounts = Rc::clone(&mounts);
            move || Element::new(Stateful(mounts))
        });
        let mut tree = Tree::new(&el);
        assert_eq!(mounts.get(), 1);

        // Transition Retained -> Live preserves inner widget state.
        el = live::<u64, ()>(Element::new(Stateful(Rc::clone(&mounts))));
        tree.diff(el.as_widget_mut());
        assert_eq!(mounts.get(), 1, "Retained -> Live must not remount child");

        // Transition Live -> Retained preserves inner widget state.
        el = view(2u64, {
            let mounts = Rc::clone(&mounts);
            move || Element::new(Stateful(mounts))
        });
        tree.diff(el.as_widget_mut());
        assert_eq!(mounts.get(), 1, "Live -> Retained must not remount child");
    }

    #[test]
    fn operate_layout_invalidation_marks_retained_subtree_stale() {
        struct TouchOp;
        impl Operation for TouchOp {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn custom(&mut self, _: Option<&Id>, _: Rectangle, _: &mut dyn Any) {
                operation::invalidate_layout();
            }
        }

        struct CustomLeaf;
        impl Widget<(), Theme, Renderer> for CustomLeaf {
            fn size(&self) -> Size<Length> {
                Size::new(Length::Shrink, Length::Shrink)
            }
            fn layout(&mut self, _: &mut Tree, _: &Renderer, _: &layout::Limits) -> layout::Node {
                layout::Node::new(Size::ZERO)
            }
            fn operate(
                &mut self,
                _: &mut Tree,
                layout: Layout<'_>,
                _: &Renderer,
                operation: &mut dyn Operation,
            ) {
                operation.custom(None, layout.bounds(), &mut ());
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

        let renderer = renderer();
        let limits = layout::Limits::new(Size::ZERO, Size::new(100.0, 100.0));
        let mut element: Element<'_, ()> = view(1u64, || Element::new(CustomLeaf));
        let mut tree = Tree::new(&element);
        let start = LAYOUTS.with(Cell::get);
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(LAYOUTS.with(Cell::get) - start, 1);

        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut TouchOp);
        let _ = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(LAYOUTS.with(Cell::get) - start, 2);
    }

    #[test]
    fn view_with_layout_skips_both_builders_when_steady_and_rebuilds_layout_on_operate_invalidation()
     {
        struct InvalidateOnOperate;
        impl Widget<(), Theme, Renderer> for InvalidateOnOperate {
            fn size(&self) -> Size<Length> {
                Size::new(Length::Fill, Length::Fill)
            }
            fn layout(
                &mut self,
                _: &mut Tree,
                _: &Renderer,
                limits: &layout::Limits,
            ) -> layout::Node {
                layout::Node::new(limits.max())
            }
            fn operate(
                &mut self,
                _: &mut Tree,
                _: Layout<'_>,
                _: &Renderer,
                _: &mut dyn Operation,
            ) {
                operation::invalidate_layout();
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

        struct NoopOp;
        impl Operation for NoopOp {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
        }

        let retained_builds = Rc::new(Cell::new(0usize));
        let layout_builds = Rc::new(Cell::new(0usize));
        let borrowed_height = 42.0f32;
        let make = |dep: u64| -> Element<'_, ()> {
            let rb = Rc::clone(&retained_builds);
            let lb = Rc::clone(&layout_builds);
            let height_ref = &borrowed_height;
            view_with_layout(
                dep,
                move || {
                    rb.set(rb.get() + 1);
                    Element::new(InvalidateOnOperate)
                },
                move || {
                    lb.set(lb.get() + 1);
                    cosmic::iced::widget::Space::new()
                        .width(100.0)
                        .height(*height_ref)
                        .into()
                },
            )
        };

        let renderer = renderer();
        let limits = layout::Limits::new(Size::ZERO, Size::new(100.0, 100.0));
        let mut el = make(1);
        let mut tree = Tree::new(&el);
        let node = el.as_widget_mut().layout(&mut tree, &renderer, &limits);
        assert_eq!(node.size(), Size::new(100.0, 42.0));
        assert_eq!(retained_builds.get(), 1);
        assert_eq!(layout_builds.get(), 1);

        // Unchanged frames skip BOTH retained and layout builders.
        for _ in 0..3 {
            let mut next = make(1);
            tree.diff(next.as_widget_mut());
            let next_node = next.as_widget_mut().layout(&mut tree, &renderer, &limits);
            assert_eq!(next_node.size(), Size::new(100.0, 42.0));
            el = next;
        }
        assert_eq!(retained_builds.get(), 1);
        assert_eq!(layout_builds.get(), 1);

        // `operation::invalidate_layout()` marks only layout stale (0 retained rebuilds, +1 layout).
        el.as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut NoopOp);
        let _ = el.as_widget_mut().layout(&mut tree, &renderer, &limits);
        assert_eq!(retained_builds.get(), 1);
        assert_eq!(layout_builds.get(), 2);

        // Changing dependency triggers 1 retained rebuild and 1 layout build.
        let mut changed = make(2);
        tree.diff(changed.as_widget_mut());
        let _ = changed
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(retained_builds.get(), 2);
        assert_eq!(layout_builds.get(), 3);
    }

    #[test]
    fn view_pure_builds_from_props_and_replaces_child_on_dependency_type_mismatch() {
        #[derive(PartialEq)]
        struct Props {
            label: &'static str,
            width: f32,
        }

        fn build(props: &Props) -> Element<'static, ()> {
            cosmic::iced::widget::Space::new()
                .width(props.width)
                .height(20.0)
                .into()
        }

        let renderer = renderer();
        let limits = layout::Limits::new(Size::ZERO, Size::new(200.0, 200.0));
        let mut el = view_pure(
            Props {
                label: "a",
                width: 40.0,
            },
            build,
        );
        let mut tree = Tree::new(&el);
        assert!(!tree.isolated_named);
        assert_eq!(tree.children.len(), 1);
        assert!(tree.children[0].isolated_named);
        let node = el.as_widget_mut().layout(&mut tree, &renderer, &limits);
        assert_eq!(node.size(), Size::new(40.0, 20.0));

        // Unchanged props skip layout.
        let start = LAYOUTS.with(Cell::get);
        let mut same = view_pure(
            Props {
                label: "a",
                width: 40.0,
            },
            build,
        );
        tree.diff(same.as_widget_mut());
        let node = same.as_widget_mut().layout(&mut tree, &renderer, &limits);
        assert_eq!(node.size(), Size::new(40.0, 20.0));
        assert_eq!(LAYOUTS.with(Cell::get) - start, 0);

        // Changed props rebuild and re-layout.
        let mut updated = view_pure(
            Props {
                label: "b",
                width: 75.0,
            },
            build,
        );
        tree.diff(updated.as_widget_mut());
        let node = updated
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(node.size(), Size::new(75.0, 20.0));
        assert_eq!(LAYOUTS.with(Cell::get) - start, 1);

        // Diffing a different dependency type D2 replaces both Holder and tree.children[0].
        let mut other_type: Element<'_, ()> = view(99u64, || {
            cosmic::iced::widget::Space::new()
                .width(12.0)
                .height(34.0)
                .into()
        });
        tree.diff(other_type.as_widget_mut());
        assert_eq!(tree.children.len(), 1);
        assert!(tree.children[0].isolated_named);
        let node = other_type
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(node.size(), Size::new(12.0, 34.0));
    }

    #[test]
    fn transparent_container_preserves_isolation_across_user_interface_rebuilds() {
        use cosmic::iced::runtime::UserInterface;
        use cosmic::iced::runtime::user_interface::Cache;
        use cosmic::widget;

        let mut renderer = renderer();
        let bounds = Size::new(240.0, 120.0);
        let button_id = cosmic::iced::id::Id::new("retained.moved.button");

        let frame = |grouped: bool| -> Element<'static, ()> {
            let id = button_id.clone();
            widget::container(view(grouped, move || {
                if grouped {
                    widget::Column::new()
                        .push(
                            widget::button::custom(widget::text("Solo"))
                                .id(id)
                                .on_press(()),
                        )
                        .into()
                } else {
                    widget::Row::new()
                        .push(
                            widget::button::custom(
                                widget::Row::new()
                                    .push(widget::text("First"))
                                    .push(widget::text("Second")),
                            )
                            .id(id)
                            .on_press(()),
                        )
                        .into()
                }
            }))
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
        };

        let ui = UserInterface::build(frame(true), bounds, Cache::default(), &mut renderer);
        let cache = ui.into_cache();
        // Rebuild where the named button moves to a different parent and changes
        // its child widget shape while wrapped in a transparent `widget::container`.
        let ui = UserInterface::build(frame(false), bounds, cache, &mut renderer);
        let cache = ui.into_cache();
        // And move back without panicking or losing state.
        let _ui = UserInterface::build(frame(true), bounds, cache, &mut renderer);
    }

    #[test]
    fn view_pure_adopts_equal_props_on_cache_hit() {
        use std::cell::Cell;
        use std::rc::Rc;

        thread_local! {
            static BUILDS: Cell<usize> = const { Cell::new(0) };
        }
        BUILDS.with(|b| b.set(0));

        struct RevisionedProps {
            revision: u64,
            value: u32,
            _token: std::sync::Arc<u32>,
            comparisons: Rc<Cell<usize>>,
        }

        impl PartialEq for RevisionedProps {
            fn eq(&self, other: &Self) -> bool {
                if self.revision == other.revision {
                    return true;
                }
                self.comparisons.set(self.comparisons.get() + 1);
                self.value == other.value
            }
        }

        fn build(props: &RevisionedProps) -> Element<'static, ()> {
            BUILDS.with(|b| b.set(b.get() + 1));
            cosmic::iced::widget::Space::new()
                .width(props.value as f32)
                .height(10.0)
                .into()
        }

        let comparisons = Rc::new(Cell::new(0));
        let make = |revision, value, token: std::sync::Arc<u32>| {
            view_pure(
                RevisionedProps {
                    revision,
                    value,
                    _token: token,
                    comparisons: Rc::clone(&comparisons),
                },
                build,
            )
        };

        let first_token = std::sync::Arc::new(1);
        let first_weak = std::sync::Arc::downgrade(&first_token);
        let first = make(1, 40, first_token);
        let mut tree = Tree::new(&first);
        drop(first);
        assert_eq!(BUILDS.with(Cell::get), 1);
        assert!(
            first_weak.upgrade().is_some(),
            "retained props should hold the first Arc"
        );

        // Same revision: zero content comparisons, zero rebuilds.
        let mut same = make(1, 40, std::sync::Arc::new(2));
        tree.diff(same.as_widget_mut());
        assert_eq!(comparisons.get(), 0);
        assert_eq!(BUILDS.with(Cell::get), 1);
        assert!(
            first_weak.upgrade().is_none(),
            "adopting equal incoming props must release the previous Arc"
        );

        // New revision with equal content: compares once, adopts revision 2, zero rebuilds.
        let rev2_token = std::sync::Arc::new(3);
        let mut bumped = make(2, 40, std::sync::Arc::clone(&rev2_token));
        tree.diff(bumped.as_widget_mut());
        assert_eq!(comparisons.get(), 1);
        assert_eq!(BUILDS.with(Cell::get), 1);

        // Subsequent frame at revision 2 hits O(1) without comparing again.
        let mut settled = make(2, 40, rev2_token);
        tree.diff(settled.as_widget_mut());
        assert_eq!(comparisons.get(), 1);
        assert_eq!(BUILDS.with(Cell::get), 1);

        // Actual content change rebuilds once.
        let mut changed = make(3, 80, std::sync::Arc::new(4));
        tree.diff(changed.as_widget_mut());
        assert_eq!(comparisons.get(), 2);
        assert_eq!(BUILDS.with(Cell::get), 2);
    }

    #[test]
    fn drag_destinations_skips_unchanged_empty_subtrees_and_translates_cached_targets() {
        use cosmic::iced::clipboard::dnd::{DndAction, DndDestinationRectangle};

        struct DropLeaf {
            id: u128,
            walks: Rc<Cell<usize>>,
        }

        impl Widget<(), Theme, Renderer> for DropLeaf {
            fn size(&self) -> Size<Length> {
                Size::new(Length::Fixed(100.0), Length::Fixed(40.0))
            }

            fn layout(
                &mut self,
                _: &mut Tree,
                _: &Renderer,
                limits: &layout::Limits,
            ) -> layout::Node {
                layout::Node::new(limits.resolve(100.0, 40.0, Size::ZERO))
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

            fn drag_destinations(
                &self,
                _: &Tree,
                layout: Layout<'_>,
                _: &Renderer,
                destinations: &mut clipboard::DndDestinationRectangles,
            ) {
                self.walks.set(self.walks.get() + 1);
                let bounds = layout.bounds();
                destinations.push(DndDestinationRectangle {
                    id: self.id,
                    rectangle: cosmic::iced::clipboard::dnd::Rectangle {
                        x: f64::from(bounds.x),
                        y: f64::from(bounds.y),
                        width: f64::from(bounds.width),
                        height: f64::from(bounds.height),
                    },
                    mime_types: vec![std::borrow::Cow::Borrowed("text/plain")],
                    actions: DndAction::Copy,
                    preferred: DndAction::Copy,
                });
            }
        }

        let renderer = renderer();
        let limits = layout::Limits::new(Size::ZERO, Size::new(200.0, 100.0));

        // 1. Empty subtree walks once and fast-skips all subsequent frames.
        let mut empty: Element<'_, ()> = view(1u64, || {
            cosmic::iced::widget::Space::new()
                .width(100.0)
                .height(40.0)
                .into()
        });
        let mut empty_tree = Tree::new(&empty);
        let empty_node = empty
            .as_widget_mut()
            .layout(&mut empty_tree, &renderer, &limits);
        let walks_before = DND_WALKS.with(Cell::get);
        for offset in [Point::ORIGIN, Point::new(12.0, 34.0), Point::new(50.0, 8.0)] {
            let moved = empty_node.clone().move_to(offset);
            let mut out = clipboard::DndDestinationRectangles::new();
            empty.as_widget().drag_destinations(
                &empty_tree,
                Layout::new(&moved),
                &renderer,
                &mut out,
            );
            assert!(out.as_ref().is_empty());
        }
        assert_eq!(
            DND_WALKS.with(Cell::get) - walks_before,
            1,
            "empty retained subtree must walk children only once"
        );

        // 2. Non-empty subtree caches relative rects, translates on move, and
        // re-walks on virtual_offset change, scroll event, or rebuild.
        let leaf_walks = Rc::new(Cell::new(0usize));
        let make_drop = |id: u128| {
            let walks = Rc::clone(&leaf_walks);
            view(id, move || Element::new(DropLeaf { id, walks }))
        };
        let mut drop_el = make_drop(77);
        let mut drop_tree = Tree::new(&drop_el);
        let drop_node = drop_el
            .as_widget_mut()
            .layout(&mut drop_tree, &renderer, &limits);

        let collect = |el: &Element<'_, ()>, tree: &Tree, at: Point, pan: Vector| {
            let moved = drop_node.clone().move_to(at);
            let mut out = clipboard::DndDestinationRectangles::new();
            el.as_widget().drag_destinations(
                tree,
                Layout::new(&moved).with_virtual_offset(pan),
                &renderer,
                &mut out,
            );
            out.into_rectangles()
        };

        let first = collect(&drop_el, &drop_tree, Point::new(10.0, 20.0), Vector::ZERO);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].id, 77);
        assert_eq!(first[0].rectangle.x, 10.0);
        assert_eq!(first[0].rectangle.y, 20.0);
        assert_eq!(leaf_walks.get(), 1);

        // Moving origin translates cached rectangles without re-walking.
        let moved = collect(&drop_el, &drop_tree, Point::new(45.0, 90.0), Vector::ZERO);
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].rectangle.x, 45.0);
        assert_eq!(moved[0].rectangle.y, 90.0);
        assert_eq!(leaf_walks.get(), 1);

        // Uncaptured RedrawRequested keeps the DnD cache hot.
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        drop_el.as_widget_mut().update(
            &mut drop_tree,
            &Event::Window(window::Event::RedrawRequested(Instant::now())),
            Layout::new(&drop_node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &Rectangle::with_size(Size::new(200.0, 100.0)),
        );
        let after_redraw = collect(&drop_el, &drop_tree, Point::new(45.0, 90.0), Vector::ZERO);
        assert_eq!(after_redraw[0].rectangle.x, 45.0);
        assert_eq!(leaf_walks.get(), 1);

        // Wheel scroll invalidates cached DnD rectangles so scrolled targets refresh.
        let mut shell = Shell::new(&mut messages);
        drop_el.as_widget_mut().update(
            &mut drop_tree,
            &Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 },
            }),
            Layout::new(&drop_node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &Rectangle::with_size(Size::new(200.0, 100.0)),
        );
        let _ = collect(&drop_el, &drop_tree, Point::new(45.0, 90.0), Vector::ZERO);
        assert_eq!(leaf_walks.get(), 2);

        // Changing virtual_offset re-walks.
        let _ = collect(
            &drop_el,
            &drop_tree,
            Point::new(45.0, 90.0),
            Vector::new(15.0, 0.0),
        );
        assert_eq!(leaf_walks.get(), 3);

        // Rebuilding the subtree invalidates the cache and emits the new id.
        drop_el = make_drop(88);
        drop_tree.diff(drop_el.as_widget_mut());
        let _ = drop_el
            .as_widget_mut()
            .layout(&mut drop_tree, &renderer, &limits);
        let rebuilt = collect(&drop_el, &drop_tree, Point::new(5.0, 6.0), Vector::ZERO);
        assert_eq!(rebuilt[0].id, 88);
        assert_eq!(rebuilt[0].rectangle.x, 5.0);
        assert_eq!(rebuilt[0].rectangle.y, 6.0);
        assert_eq!(leaf_walks.get(), 4);
    }

    #[test]
    fn drag_destinations_invalidates_through_smooth_scroll_animation_then_recaches() {
        use cosmic::iced::clipboard::dnd::{DndAction, DndDestinationRectangle};

        #[derive(Default)]
        struct SmoothScrollState {
            offset_y: f64,
            remaining_frames: usize,
        }

        struct SmoothScrollDrop {
            walks: Rc<Cell<usize>>,
        }

        impl Widget<(), Theme, Renderer> for SmoothScrollDrop {
            fn tag(&self) -> tree::Tag {
                tree::Tag::of::<SmoothScrollState>()
            }

            fn state(&self) -> tree::State {
                tree::State::new(SmoothScrollState::default())
            }

            fn size(&self) -> Size<Length> {
                Size::new(Length::Fixed(100.0), Length::Fixed(40.0))
            }

            fn layout(
                &mut self,
                _: &mut Tree,
                _: &Renderer,
                limits: &layout::Limits,
            ) -> layout::Node {
                layout::Node::new(limits.resolve(100.0, 40.0, Size::ZERO))
            }

            fn update(
                &mut self,
                tree: &mut Tree,
                event: &Event,
                _: Layout<'_>,
                _: mouse::Cursor,
                _: &Renderer,
                _: &mut dyn Clipboard,
                shell: &mut Shell<'_, ()>,
                _: &Rectangle,
            ) {
                let state = tree.state.downcast_mut::<SmoothScrollState>();
                match event {
                    Event::Mouse(mouse::Event::WheelScrolled { .. }) => {
                        state.remaining_frames = 2;
                        state.offset_y += 10.0;
                        shell.request_redraw();
                    }
                    Event::Window(window::Event::RedrawRequested(_))
                        if state.remaining_frames > 0 =>
                    {
                        state.remaining_frames -= 1;
                        state.offset_y += 10.0;
                        if state.remaining_frames > 0 {
                            shell.request_redraw();
                        }
                    }
                    _ => {}
                }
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

            fn drag_destinations(
                &self,
                tree: &Tree,
                layout: Layout<'_>,
                _: &Renderer,
                destinations: &mut clipboard::DndDestinationRectangles,
            ) {
                self.walks.set(self.walks.get() + 1);
                let state = tree.state.downcast_ref::<SmoothScrollState>();
                let bounds = layout.bounds();
                destinations.push(DndDestinationRectangle {
                    id: 99,
                    rectangle: cosmic::iced::clipboard::dnd::Rectangle {
                        x: f64::from(bounds.x),
                        y: f64::from(bounds.y) - state.offset_y,
                        width: f64::from(bounds.width),
                        height: f64::from(bounds.height),
                    },
                    mime_types: vec![std::borrow::Cow::Borrowed("text/plain")],
                    actions: DndAction::Copy,
                    preferred: DndAction::Copy,
                });
            }
        }

        let renderer = renderer();
        let viewport = Rectangle::with_size(Size::new(200.0, 100.0));
        let limits = layout::Limits::new(Size::ZERO, viewport.size());
        let walks = Rc::new(Cell::new(0usize));
        let mut el = view(1u64, {
            let walks = Rc::clone(&walks);
            move || Element::new(SmoothScrollDrop { walks })
        });
        let mut tree = Tree::new(&el);
        let node = el.as_widget_mut().layout(&mut tree, &renderer, &limits);

        let collect_y = |el: &Element<'_, ()>, tree: &Tree| {
            let mut out = clipboard::DndDestinationRectangles::new();
            el.as_widget()
                .drag_destinations(tree, Layout::new(&node), &renderer, &mut out);
            out.into_rectangles()[0].rectangle.y
        };
        let dispatch = |el: &mut Element<'_, ()>, tree: &mut Tree, event: Event| {
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            el.as_widget_mut().update(
                tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &viewport,
            );
            shell.redraw_request()
        };

        // Initial collect caches y = 0.0.
        assert_eq!(collect_y(&el, &tree), 0.0);
        assert_eq!(walks.get(), 1);

        // WheelScrolled starts animation (offset_y = 10.0) and requests redraw.
        let req = dispatch(
            &mut el,
            &mut tree,
            Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 },
            }),
        );
        assert_eq!(req, window::RedrawRequest::NextFrame);
        assert_eq!(collect_y(&el, &tree), -10.0);
        assert_eq!(walks.get(), 2);

        // Animation frame 1 advances to offset_y = 20.0 and requests another redraw.
        let req = dispatch(
            &mut el,
            &mut tree,
            Event::Window(window::Event::RedrawRequested(Instant::now())),
        );
        assert_eq!(req, window::RedrawRequest::NextFrame);
        assert_eq!(collect_y(&el, &tree), -20.0);
        assert_eq!(walks.get(), 3);

        // Final animation frame advances to offset_y = 30.0 and stops requesting redraw.
        let req = dispatch(
            &mut el,
            &mut tree,
            Event::Window(window::Event::RedrawRequested(Instant::now())),
        );
        assert_eq!(req, window::RedrawRequest::Wait);
        assert_eq!(collect_y(&el, &tree), -30.0);
        assert_eq!(walks.get(), 4);

        // Subsequent idle RedrawRequested frames reuse the cached DnD rectangles.
        for _ in 0..3 {
            let req = dispatch(
                &mut el,
                &mut tree,
                Event::Window(window::Event::RedrawRequested(Instant::now())),
            );
            assert_eq!(req, window::RedrawRequest::Wait);
            assert_eq!(collect_y(&el, &tree), -30.0);
        }
        assert_eq!(
            walks.get(),
            4,
            "idle RedrawRequested after animation finishes must reuse cached DnD rects"
        );
    }
}
