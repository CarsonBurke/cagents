//! A transcript column whose widget trees exist only near the viewport.
//!
//! Row descriptors and measured heights are cheap. Shaped text, editors and
//! retained elements belong only to mounted rows and are dropped on eviction.
use super::retained;
use crate::design;
use cosmic::{
    Element,
    iced::{self, Length},
    widget,
};
use iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use iced::{Event, Point, Rectangle, Size, Vector};
use std::{
    cell::{Cell, OnceCell},
    collections::{HashMap, HashSet},
    ops::Range,
    rc::Rc,
    sync::{Arc, atomic::Ordering},
};

const OVERSCAN: f32 = 600.0;
/// Extra retention band beyond [`OVERSCAN`] before evicting already-mounted
/// rows. Small back-and-forth scrolls near an overscan boundary keep those
/// rows mounted instead of repeatedly tearing down and re-shaping them.
const EVICT_HYSTERESIS: f32 = 300.0;
#[cfg(any(test, feature = "test-support"))]
thread_local! { static CONSTRUCTED: Cell<usize> = const { Cell::new(0) }; }
/// How many rows this thread has built, without the gaps between them, which
/// every layout makes anew.
#[cfg(any(test, feature = "test-support"))]
pub fn constructed_rows() -> usize {
    CONSTRUCTED.with(Cell::get)
}

static NEXT_COLUMN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

thread_local! {
    /// Incremented whenever any virtualized column or retained row changes
    /// structure, offsets, mounted window, or computes a non-cached layout.
    static LAYOUT_CHANGE_EPOCH: Cell<u64> = const { Cell::new(0) };
    /// Incremented each time any virtualized column runs `Widget::layout`.
    static COLUMN_LAYOUTS: Cell<u64> = const { Cell::new(0) };
    /// When true, `Column::layout` updates descriptor offsets without mounting
    /// any rows (used while an enclosing reader is still hidden behind its
    /// cold-restoration veil and draws nothing from its content).
    static DEFER_MOUNTING: Cell<bool> = const { Cell::new(false) };
    /// Enclosing vertical column's viewport `(top, height)` relative to the
    /// child row currently being laid out, so newly mounted nested vertical
    /// columns size their initial window to the real clipped band instead of
    /// mounting every block with a default `800px` bottom viewport.
    static ACTIVE_VERTICAL_VIEWPORT: Cell<Option<(f32, f32)>> = const { Cell::new(None) };
    /// Actual viewport height of the enclosing anchored scrollable, used by an
    /// unobserved top-level vertical column instead of the `800.0` fallback.
    static ANCHORED_VIEWPORT_HEIGHT: Cell<Option<f32>> = const { Cell::new(None) };
}

/// Guard that suppresses row mounting inside nested virtualized columns while
/// held, leaving estimated `PrefixSums` intact for scrollable sizing.
pub struct DeferMountingGuard(bool);

impl Drop for DeferMountingGuard {
    fn drop(&mut self) {
        DEFER_MOUNTING.with(|flag| flag.set(self.0));
    }
}

/// Suppresses row mounting in virtualized columns for the duration of the guard.
pub fn defer_mounting() -> DeferMountingGuard {
    let previous = DEFER_MOUNTING.with(|flag| flag.replace(true));
    DeferMountingGuard(previous)
}

/// Guard supplying the enclosing scrollable's viewport height to an unobserved
/// top-level vertical column during layout.
pub struct ViewportHeightGuard(Option<f32>);

impl Drop for ViewportHeightGuard {
    fn drop(&mut self) {
        ANCHORED_VIEWPORT_HEIGHT.with(|slot| slot.set(self.0));
    }
}

/// Supplies `height` as the initial viewport height for unobserved top-level
/// vertical columns for the duration of the guard.
pub fn with_viewport_height(height: f32) -> ViewportHeightGuard {
    let previous = ANCHORED_VIEWPORT_HEIGHT.with(|slot| slot.replace(Some(height)));
    ViewportHeightGuard(previous)
}

struct VerticalViewportGuard(Option<(f32, f32)>);

impl VerticalViewportGuard {
    fn enter(top: f32, height: f32) -> Self {
        let previous = ACTIVE_VERTICAL_VIEWPORT.with(|slot| slot.replace(Some((top, height))));
        Self(previous)
    }
}

impl Drop for VerticalViewportGuard {
    fn drop(&mut self) {
        ACTIVE_VERTICAL_VIEWPORT.with(|slot| slot.set(self.0));
    }
}

/// Probe handed to `Operation::custom` by widgets that would otherwise do
/// expensive focusable-only geometry work (such as laying out link bounds).
/// Operations that never visit `Operation::focusable` (like [`UpdateViewport`]
/// or bounds scans) set `.0 = true`.
pub struct SkipsFocusable(pub bool);

pub(super) fn note_layout_change() {
    LAYOUT_CHANGE_EPOCH.with(|epoch| epoch.set(epoch.get().wrapping_add(1)));
}

/// Thread-local monotonic counter advanced whenever a virtualized column or
/// retained row modifies layout-relevant state. Callers wrapping a transcript
/// can compare this before and after `layout()` to detect a completely steady
/// pass without scanning offscreen placeholders.
pub fn layout_change_epoch() -> u64 {
    LAYOUT_CHANGE_EPOCH.with(Cell::get)
}

/// Thread-local count of virtualized column `layout()` calls. Paired with
/// [`layout_change_epoch`] to confirm a wrapped subtree actually ran a
/// virtualized column with zero layout-relevant changes.
pub fn column_layouts() -> u64 {
    COLUMN_LAYOUTS.with(Cell::get)
}

/// Allocates a globally unique, non-zero revision token for row descriptors.
pub fn next_revision() -> u64 {
    NEXT_COLUMN.fetch_add(1, Ordering::Relaxed)
}

/// Identifies one sequence of row descriptors handed to a virtualized column.
///
/// A cached caller reuses the same [`DescriptorStamp`] while descriptors are
/// unchanged (giving `prepare_rows` an O(1) fast path), advances `revision`
/// while keeping `shape` (and optionally supplying `transition`) when only row
/// revisions or estimates changed, and mints a fresh `shape` whenever row
/// count, keys, anchors, aliases, logical ranges, or descendants change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DescriptorStamp {
    /// Monotonic token for structural descriptor identity. `0` disables the
    /// O(1) shape-match fast path and forces structural verification.
    pub shape: u64,
    /// Monotonic token for the full descriptors (structure + row revisions and
    /// estimates). Never `0`.
    pub revision: u64,
    /// Optional incremental delta `(previous_revision, (start, end))`: when the
    /// column's state is already at `previous_revision` with the same `shape`,
    /// only rows in `start..end` may have changed `revision` or `estimate`.
    pub transition: Option<(u64, (usize, usize))>,
}

impl DescriptorStamp {
    /// A unique stamp for an uncached column built on the fly.
    pub fn fresh() -> Self {
        Self {
            shape: 0,
            revision: next_revision(),
            transition: None,
        }
    }
}

/// Reusable metadata describing one row of a virtualized column.
///
/// Shared across frames via `Rc<Vec<Descriptor>>` so unchanged or incrementally
/// updated transcripts avoid per-frame `Vec<Row>` rebuilds and alias cloning.
#[derive(Clone)]
pub struct Descriptor {
    pub key: u64,
    pub revision: u64,
    pub estimate: f32,
    pub aliases: Rc<[Id]>,
    pub anchor: bool,
    pub logical: Option<LogicalRange>,
    pub descendants: LogicalRanges,
    /// When `true`, this row is empty vertical/horizontal space of height
    /// `estimate` and never invokes the column's row builder.
    pub space: bool,
}

impl Descriptor {
    /// Whether `other` occupies the exact same structural identity in column
    /// indexes (everything except `revision` and `estimate`).
    pub fn same_shape(&self, other: &Self) -> bool {
        self.key == other.key
            && self.anchor == other.anchor
            && self.space == other.space
            && (Rc::ptr_eq(&self.aliases, &other.aliases) || *self.aliases == *other.aliases)
            && self.logical == other.logical
            && self.descendants.same(&other.descendants)
    }
}

#[derive(Clone, Copy)]
pub struct Viewport {
    pub top: f32,
    pub height: f32,
    pub bottom: bool,
}
pub type Window = Rc<Cell<Option<Viewport>>>;

/// Sparse input operations opt out of placeholder enumeration. Offscreen
/// aliases exist for explicit navigation operations, never pointer hit tests.
#[derive(Default)]
pub struct PlaceholderPolicy {
    /// The reader's anchoring pass needs all aliases.
    pub visit: bool,
    /// An explicit navigation request needs only its own alias.
    pub wanted: Option<Id>,
    /// The alias it settles for where no row has that one.
    pub otherwise: Option<Id>,
}

/// The identity of the rendered block at `path` within item `item`: the key
/// selection, find and a row's [`LogicalRange`] all name that block by.
pub fn logical_identity(item: &str, path: &[u32]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = cagents_ui_kit::fingerprint::hasher();
    ("native-rendered-block", item, path).hash(&mut hash);
    hash.finish()
}

#[derive(Clone, PartialEq)]
pub struct LogicalRange {
    pub identity: u64,
    pub bytes: std::ops::Range<usize>,
    pub chunk: bool,
}

/// An immutable prepared outline can back many nested row descriptors. The
/// range/chunk view is body-free and avoids cloning every descendant per view.
#[derive(Clone, Default)]
pub struct LogicalRanges {
    source: Option<std::sync::Arc<[LogicalRange]>>,
    range: std::ops::Range<usize>,
    chunk: bool,
}
impl LogicalRanges {
    pub fn shared(
        source: std::sync::Arc<[LogicalRange]>,
        range: std::ops::Range<usize>,
        chunk: bool,
    ) -> Self {
        if range.start > range.end || range.end > source.len() {
            return Self::default();
        }
        Self {
            source: Some(source),
            range,
            chunk,
        }
    }
    /// These ranges and then `next`'s, for a row that draws several blocks.
    pub fn and(self, next: Self) -> Self {
        if next.range.is_empty() {
            return self;
        }
        if self.range.is_empty() {
            return next;
        }
        let both: std::sync::Arc<[_]> = self.iter().chain(next.iter()).collect();
        let range = 0..both.len();
        Self::shared(both, range, false)
    }
    /// Whether both name the same ranges, which those of the same prepared
    /// outline show without reading them.
    fn same(&self, other: &Self) -> bool {
        if self.chunk != other.chunk {
            return false;
        }
        match (&self.source, &other.source) {
            (Some(left), Some(right)) => {
                (self.range == other.range && std::sync::Arc::ptr_eq(left, right))
                    || left[self.range.clone()] == right[other.range.clone()]
            }
            (left, right) => left.is_none() && right.is_none(),
        }
    }
    pub fn iter(&self) -> impl Iterator<Item = LogicalRange> + '_ {
        self.source.as_deref().unwrap_or(&[])[self.range.clone()]
            .iter()
            .cloned()
            .map(|mut logical| {
                logical.chunk |= self.chunk;
                logical
            })
    }
}
pub struct Row<'a, Message> {
    pub key: u64,
    pub revision: u64,
    pub estimate: f32,
    pub aliases: Vec<Id>,
    pub anchor: bool,
    pub logical: Option<LogicalRange>,
    pub descendants: LogicalRanges,
    source: Source<'a, Message>,
    content: Option<Element<'a, Message>>,
}
/// What a row builds its element from.
enum Source<'a, Message> {
    /// A builder that can run again after the row's tree is evicted.
    Rebuild(Box<dyn Fn() -> Element<'a, Message> + 'a>),
    /// A builder the rows of one column share, given this row's index and
    /// revision, so describing a row allocates nothing of its own.
    Shared(Shared<'a, Message>, usize),
    /// A builder that runs once; the row keeps the element it built.
    Once(Option<Box<dyn FnOnce() -> Element<'a, Message> + 'a>>),
    /// Empty space of this height, which needs no builder of its own.
    Space(f32),
}
/// What builds a row of a column from its index and revision: see
/// [`Row::shared`].
pub type Shared<'a, Message> = Rc<dyn Fn(usize, u64) -> Element<'a, Message> + 'a>;
impl<'a, Message: 'a> Row<'a, Message> {
    pub fn once(
        key: u64,
        revision: u64,
        estimate: f32,
        id: Option<Id>,
        build: impl FnOnce() -> Element<'a, Message> + 'a,
    ) -> Self {
        Self {
            key,
            revision,
            estimate,
            aliases: id.into_iter().collect(),
            anchor: false,
            logical: None,
            descendants: LogicalRanges::default(),
            source: Source::Once(Some(Box::new(build))),
            content: None,
        }
    }
    pub fn new(
        key: u64,
        revision: u64,
        estimate: f32,
        id: Option<Id>,
        build: impl Fn() -> Element<'a, Message> + 'a,
    ) -> Self {
        Self {
            key,
            revision,
            estimate,
            aliases: id.into_iter().collect(),
            anchor: false,
            logical: None,
            descendants: LogicalRanges::default(),
            source: Source::Rebuild(Box::new(build)),
            content: None,
        }
    }
    /// A row that `build` makes, as often as it is mounted, from `index` and
    /// the row's revision. A long column's rows share one builder, so the
    /// rows it never mounts cost no allocation and no copy of what the
    /// builder captures.
    pub fn shared(
        key: u64,
        revision: u64,
        estimate: f32,
        build: &Shared<'a, Message>,
        index: usize,
    ) -> Self {
        Self {
            key,
            revision,
            estimate,
            aliases: Vec::new(),
            anchor: false,
            logical: None,
            descendants: LogicalRanges::default(),
            source: Source::Shared(build.clone(), index),
            content: None,
        }
    }
    /// A row of empty space, such as the gap between two other rows.
    pub fn space(key: u64, revision: u64, height: f32) -> Self {
        Self {
            key,
            revision,
            estimate: height,
            aliases: Vec::new(),
            anchor: false,
            logical: None,
            descendants: LogicalRanges::default(),
            source: Source::Space(height),
            content: None,
        }
    }
    fn element(&mut self) -> &mut Element<'a, Message> {
        if self.content.is_none() {
            #[cfg(any(test, feature = "test-support"))]
            CONSTRUCTED.with(|count| count.set(count.get() + 1));
            self.content = Some(match &mut self.source {
                Source::Rebuild(build) => build(),
                Source::Shared(build, index) => build(*index, self.revision),
                Source::Once(build) => build.take().expect("a static row is built once")(),
                Source::Space(height) => widget::Space::new().height(*height).into(),
            });
        }
        self.content.as_mut().unwrap()
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Axis {
    #[default]
    Vertical,
    Horizontal,
}
impl Axis {
    fn point(self, main: f32) -> Point {
        match self {
            Self::Vertical => Point::new(0.0, main),
            Self::Horizontal => Point::new(main, 0.0),
        }
    }
    fn main(self, size: Size) -> f32 {
        match self {
            Self::Vertical => size.height,
            Self::Horizontal => size.width,
        }
    }
    fn cross(self, size: Size) -> f32 {
        match self {
            Self::Vertical => size.width,
            Self::Horizontal => size.height,
        }
    }
    fn size(self, main: f32, cross: f32) -> Size {
        match self {
            Self::Vertical => Size::new(cross, main),
            Self::Horizontal => Size::new(main, cross),
        }
    }
}

/// A row produced by [`observed_retained_shared_column`]'s builder during
/// layout, storing its `'static` widget element inside the column's `Tree` so
/// an enclosing `RetainedSubtree` can draw, update, and operate on mounted rows
/// across frames without retaining the builder's `'a` borrow.
pub enum BuiltRow<'a, Message: 'static> {
    /// An owned row element (`'static`).
    Owned(Element<'static, Message>),
    /// A fingerprinted retained row whose builder runs only if the row's
    /// mounted `Tree` is new or has a different fingerprint; its resulting
    /// `Element<'static, Message>` lives inside `retained::Memo`.
    Retained {
        fingerprint: u64,
        build: Box<dyn FnOnce() -> Element<'static, Message> + 'a>,
    },
}

/// Like [`observed_shared_column`], for a column whose mounted `'static` row
/// elements are stored inside the column's `Tree` state during `layout()`,
/// allowing a matching [`observed_passive_shared_column`] shell inside a
/// `RetainedSubtree` to handle `draw`, `update`, `operate`, `overlay`, and
/// accessibility without holding `'a`.
pub fn observed_retained_shared_column<'a, Message: 'static>(
    descriptors: Rc<Vec<Descriptor>>,
    stamp: DescriptorStamp,
    window: Window,
    build: impl Fn(usize, u64) -> BuiltRow<'a, Message> + 'a,
    before_redraw: impl Fn() + 'a,
    nearby: Option<fn(&mut dyn std::any::Any)>,
    after_redraw: impl Fn(&mut Shell<'_, Message>) + 'a,
) -> Element<'a, Message> {
    vertical(
        Rows::RetainedShared(RetainedSharedRows {
            descriptors,
            build: Rc::new(build),
        }),
        stamp,
        window,
        Some(Redraw {
            before: Box::new(before_redraw),
            nearby,
            after: Box::new(after_redraw),
        }),
    )
}

/// The `'static` companion to [`observed_retained_shared_column`] kept inside a
/// `RetainedSubtree`. Delegates `draw`, `update`, `operate`, `overlay`,
/// `mouse_interaction`, and `a11y_nodes` to the mounted `Element<'static,
/// Message>` rows stored inside the column's `Tree` by the last layout pass.
pub fn observed_passive_shared_column<Message: 'static>(
    descriptors: Rc<Vec<Descriptor>>,
    stamp: DescriptorStamp,
    window: Window,
    before_redraw: impl Fn() + 'static,
    nearby: Option<fn(&mut dyn std::any::Any)>,
    after_redraw: impl Fn(&mut Shell<'_, Message>) + 'static,
) -> Element<'static, Message> {
    vertical(
        Rows::RetainedPassive(descriptors),
        stamp,
        window,
        Some(Redraw {
            before: Box::new(before_redraw),
            nearby,
            after: Box::new(after_redraw),
        }),
    )
}

pub fn column<'a, Message: 'static>(
    rows: Vec<Row<'a, Message>>,
    window: Window,
) -> Element<'a, Message> {
    vertical(Rows::Explicit(rows), DescriptorStamp::fresh(), window, None)
}

pub fn column_with_stamp<'a, Message: 'static>(
    rows: Vec<Row<'a, Message>>,
    stamp: DescriptorStamp,
    window: Window,
) -> Element<'a, Message> {
    vertical(Rows::Explicit(rows), stamp, window, None)
}

/// A vertical column backed by a cached descriptor table shared across frames.
/// Only rows mounted near the viewport invoke `build`.
pub fn shared_column<'a, Message: 'static>(
    descriptors: Rc<Vec<Descriptor>>,
    stamp: DescriptorStamp,
    window: Window,
    build: impl Fn(usize, u64) -> Element<'a, Message> + 'a,
) -> Element<'a, Message> {
    vertical(
        Rows::Shared(SharedRows {
            descriptors,
            build: Rc::new(build),
            window: 0..0,
            mounted: Vec::new(),
        }),
        stamp,
        window,
        None,
    )
}

/// Brackets redraw events sent to the intersecting rows, including when
/// none of them intersects the viewport.
///
/// `nearby` visits the states of the widgets in mounted rows that lie within
/// the column's overscan of the viewport, after the intersecting rows' redraw
/// and before `after_redraw`, once for each layout of the column. A widget
/// out of view receives no redraw, whether its row is outside the viewport or
/// a tall row reaches past it, so this is how it can prepare before it
/// scrolls into view.
pub fn observed_column<'a, Message: 'static>(
    rows: Vec<Row<'a, Message>>,
    window: Window,
    before_redraw: impl Fn() + 'a,
    nearby: Option<fn(&mut dyn std::any::Any)>,
    after_redraw: impl Fn(&mut Shell<'_, Message>) + 'a,
) -> Element<'a, Message> {
    vertical(
        Rows::Explicit(rows),
        DescriptorStamp::fresh(),
        window,
        Some(Redraw {
            before: Box::new(before_redraw),
            nearby,
            after: Box::new(after_redraw),
        }),
    )
}

/// Like [`observed_column`], backed by a shared descriptor table and monotonic
/// [`DescriptorStamp`] so unchanged frames skip descriptor rebuilds and scans.
pub fn observed_shared_column<'a, Message: 'static>(
    descriptors: Rc<Vec<Descriptor>>,
    stamp: DescriptorStamp,
    window: Window,
    build: impl Fn(usize, u64) -> Element<'a, Message> + 'a,
    before_redraw: impl Fn() + 'a,
    nearby: Option<fn(&mut dyn std::any::Any)>,
    after_redraw: impl Fn(&mut Shell<'_, Message>) + 'a,
) -> Element<'a, Message> {
    vertical(
        Rows::Shared(SharedRows {
            descriptors,
            build: Rc::new(build),
            window: 0..0,
            mounted: Vec::new(),
        }),
        stamp,
        window,
        Some(Redraw {
            before: Box::new(before_redraw),
            nearby,
            after: Box::new(after_redraw),
        }),
    )
}

struct Redraw<'a, Message> {
    before: Box<dyn Fn() + 'a>,
    nearby: Option<fn(&mut dyn std::any::Any)>,
    after: Box<dyn Fn(&mut Shell<'_, Message>) + 'a>,
}

/// Hands the state of every widget within `band` in a subtree to a visitor.
struct Visit {
    visit: fn(&mut dyn std::any::Any),
    band: Rectangle,
}

impl Operation for Visit {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn custom(&mut self, _id: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        if bounds.intersection(&self.band).is_some() {
            (self.visit)(state);
        }
    }
}

fn vertical<'a, Message: 'static>(
    rows: Rows<'a, Message>,
    stamp: DescriptorStamp,
    window: Window,
    redraw: Option<Redraw<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Column {
        rows,
        window,
        stamp,
        axis: Axis::Vertical,
        cross_estimate: 0.0,
        redraw,
    })
}

/// Horizontal virtualization preserves a physical code line/table row while
/// only instantiating cells near its horizontal native scroll viewport.
pub fn row<'a, Message: 'static>(
    rows: Vec<Row<'a, Message>>,
    height: f32,
    window: Window,
) -> Element<'a, Message> {
    Element::new(Column {
        rows: Rows::Explicit(rows),
        window,
        stamp: DescriptorStamp::fresh(),
        axis: Axis::Horizontal,
        cross_estimate: height,
        redraw: None,
    })
}

/// Byte ranges of physical lines, including their original endings. A final
/// newline belongs to its line and does not create an extra visual row.
#[derive(Clone, Debug)]
pub struct LineRanges(Arc<Vec<usize>>);

impl LineRanges {
    pub fn new(text: &str) -> Self {
        let mut end = 0;
        Self(Arc::new(
            text.split_inclusive('\n')
                .map(|line| {
                    end += line.len();
                    end
                })
                .collect(),
        ))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn range(&self, index: usize) -> Range<usize> {
        let start = index.checked_sub(1).map_or(0, |previous| self.0[previous]);
        start..self.0[index]
    }

    fn row_at(&self, byte: usize) -> Option<usize> {
        let last = self.len().checked_sub(1)?;
        (byte <= self.0[last]).then(|| self.0.partition_point(|end| *end <= byte).min(last))
    }
}

/// A line column keeps one factory and prepares widgets only for its mounted
/// window. The input offsets also locate offscreen Find hits and reader anchors.
pub fn lines<'a, Message: 'static>(
    ranges: LineRanges,
    revision: u64,
    estimate: f32,
    logical: Option<(u64, usize)>,
    build: impl Fn(Range<usize>) -> Element<'a, Message> + 'a,
) -> Element<'a, Message> {
    Element::new(Column {
        rows: Rows::Lines(LineRows {
            source: Lines::new(ranges, revision, estimate, logical),
            build: Box::new(build),
            window: 0..0,
            mounted: Vec::new(),
        }),
        window: Window::default(),
        stamp: DescriptorStamp::fresh(),
        axis: Axis::Vertical,
        cross_estimate: 0.0,
        redraw: None,
    })
}

#[derive(Clone)]
struct Lines {
    ranges: LineRanges,
    revision: u64,
    estimate: f32,
    logical: Option<(u64, usize)>,
    namespace: u64,
}

impl Lines {
    fn new(
        ranges: LineRanges,
        revision: u64,
        estimate: f32,
        logical: Option<(u64, usize)>,
    ) -> Self {
        use std::hash::{Hash, Hasher};
        let mut namespace = cagents_ui_kit::fingerprint::hasher();
        ("physical-code-line", logical.map(|(identity, _)| identity)).hash(&mut namespace);
        Self {
            ranges,
            revision,
            estimate,
            logical,
            namespace: namespace.finish(),
        }
    }

    fn key(&self, start: usize) -> u64 {
        self.namespace ^ start as u64
    }

    /// Restore an anchor even in a newly mounted tree. Its byte position
    /// must still name a physical line's exact start in this source.
    fn position(&self, key: u64) -> Option<usize> {
        let start = usize::try_from(self.namespace ^ key).ok()?;
        let row = self.ranges.row_at(start)?;
        (self.ranges.range(row).start == start).then_some(row)
    }
}

struct SharedRows<'a, Message> {
    descriptors: Rc<Vec<Descriptor>>,
    build: Shared<'a, Message>,
    window: Range<usize>,
    mounted: Vec<Row<'a, Message>>,
}

struct LineRows<'a, Message> {
    source: Lines,
    build: Box<dyn Fn(Range<usize>) -> Element<'a, Message> + 'a>,
    window: Range<usize>,
    mounted: Vec<Row<'a, Message>>,
}

type RetainedShared<'a, Message> = Rc<dyn Fn(usize, u64) -> BuiltRow<'a, Message> + 'a>;

struct RetainedSharedRows<'a, Message: 'static> {
    descriptors: Rc<Vec<Descriptor>>,
    build: RetainedShared<'a, Message>,
}

enum Rows<'a, Message: 'static> {
    Explicit(Vec<Row<'a, Message>>),
    Shared(SharedRows<'a, Message>),
    Lines(LineRows<'a, Message>),
    RetainedShared(RetainedSharedRows<'a, Message>),
    RetainedPassive(Rc<Vec<Descriptor>>),
}

impl<'a, Message: 'static> Rows<'a, Message> {
    fn is_tree_mounted(&self) -> bool {
        matches!(self, Self::RetainedShared(_) | Self::RetainedPassive(_))
    }

    fn mount(&mut self, window: Range<usize>) {
        match self {
            Self::Explicit(_) | Self::RetainedShared(_) | Self::RetainedPassive(_) => {}
            Self::Shared(shared) => {
                if shared.window == window {
                    return;
                }
                let mut previous = std::mem::replace(&mut shared.window, window.clone())
                    .zip(std::mem::take(&mut shared.mounted))
                    .peekable();
                shared.mounted.reserve(window.len());
                for index in window {
                    while previous.peek().is_some_and(|(old, _)| *old < index) {
                        drop(previous.next());
                    }
                    let row = if previous.peek().is_some_and(|(old, _)| *old == index) {
                        previous.next().unwrap().1
                    } else {
                        let desc = &shared.descriptors[index];
                        Row {
                            key: desc.key,
                            revision: desc.revision,
                            estimate: desc.estimate,
                            aliases: Vec::new(),
                            anchor: desc.anchor,
                            logical: None,
                            descendants: LogicalRanges::default(),
                            source: if desc.space {
                                Source::Space(desc.estimate)
                            } else {
                                Source::Shared(shared.build.clone(), index)
                            },
                            content: None,
                        }
                    };
                    shared.mounted.push(row);
                }
            }
            Self::Lines(lines) => {
                if lines.window == window {
                    return;
                }
                let mut previous = std::mem::replace(&mut lines.window, window.clone())
                    .zip(std::mem::take(&mut lines.mounted))
                    .peekable();
                lines.mounted.reserve(window.len());
                for index in window {
                    while previous.peek().is_some_and(|(old, _)| *old < index) {
                        drop(previous.next());
                    }
                    let row = if previous.peek().is_some_and(|(old, _)| *old == index) {
                        previous.next().unwrap().1
                    } else {
                        let range = lines.source.ranges.range(index);
                        #[cfg(any(test, feature = "test-support"))]
                        CONSTRUCTED.with(|count| count.set(count.get() + 1));
                        Row {
                            key: lines.source.key(range.start),
                            revision: lines.source.revision,
                            estimate: lines.source.estimate,
                            aliases: Vec::new(),
                            anchor: true,
                            logical: None,
                            descendants: LogicalRanges::default(),
                            source: Source::Once(None),
                            content: Some((lines.build)(range)),
                        }
                    };
                    lines.mounted.push(row);
                }
            }
        }
    }

    fn aliases(&self, index: usize) -> &[Id] {
        match self {
            Self::Explicit(rows) => &rows[index].aliases,
            Self::Shared(shared) => &shared.descriptors[index].aliases,
            Self::RetainedShared(shared) => &shared.descriptors[index].aliases,
            Self::RetainedPassive(descriptors) => &descriptors[index].aliases,
            Self::Lines(_) => &[],
        }
    }

    fn slice_mut(&mut self) -> (&mut [Row<'a, Message>], usize) {
        match self {
            Self::Explicit(rows) => (rows, 0),
            Self::Shared(shared) => (&mut shared.mounted, shared.window.start),
            Self::Lines(lines) => (&mut lines.mounted, lines.window.start),
            Self::RetainedShared(_) | Self::RetainedPassive(_) => {
                unreachable!("tree-mounted rows use State::mounted_elements")
            }
        }
    }
}

impl<'a, Message: 'static> std::ops::Index<usize> for Rows<'a, Message> {
    type Output = Row<'a, Message>;

    fn index(&self, index: usize) -> &Self::Output {
        match self {
            Self::Explicit(rows) => &rows[index],
            Self::Shared(shared) => &shared.mounted[index - shared.window.start],
            Self::Lines(lines) => &lines.mounted[index - lines.window.start],
            Self::RetainedShared(_) | Self::RetainedPassive(_) => {
                unreachable!("tree-mounted rows use State::mounted_elements")
            }
        }
    }
}

impl<Message: 'static> std::ops::IndexMut<usize> for Rows<'_, Message> {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        match self {
            Self::Explicit(rows) => &mut rows[index],
            Self::Shared(shared) => &mut shared.mounted[index - shared.window.start],
            Self::Lines(lines) => &mut lines.mounted[index - lines.window.start],
            Self::RetainedShared(_) | Self::RetainedPassive(_) => {
                unreachable!("tree-mounted rows use State::mounted_elements")
            }
        }
    }
}

struct Column<'a, Message: 'static> {
    axis: Axis,
    cross_estimate: f32,
    redraw: Option<Redraw<'a, Message>>,
    stamp: DescriptorStamp,
    rows: Rows<'a, Message>,
    window: Window,
}
#[derive(Clone, Copy)]
struct Height {
    revision: u64,
    height: f32,
    estimate: f32,
    cross: f32,
}
impl Height {
    fn with_estimate(&self, revision: u64, estimate: f32) -> f32 {
        if self.revision == revision {
            self.height
        } else {
            (self.height + estimate - self.estimate).max(0.0)
        }
    }
}
#[cfg(test)]
thread_local! {
    /// How many times this thread's columns rebuilt every index.
    static REINDEXES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many row descriptor inspections `prepare_rows` performed on this thread.
    static ROW_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

trait RowMeta {
    fn key(&self) -> u64;
    fn revision(&self) -> u64;
    fn estimate(&self) -> f32;
    fn anchor(&self) -> bool;
    fn aliases(&self) -> &[Id];
    fn clone_aliases(&self) -> Rc<[Id]>;
    fn aliases_eq(&self, other: &Rc<[Id]>) -> bool {
        self.aliases() == &**other
    }
    fn logical(&self) -> Option<&LogicalRange>;
    fn descendants(&self) -> &LogicalRanges;
}

impl<Message> RowMeta for Row<'_, Message> {
    fn key(&self) -> u64 {
        self.key
    }
    fn revision(&self) -> u64 {
        self.revision
    }
    fn estimate(&self) -> f32 {
        self.estimate
    }
    fn anchor(&self) -> bool {
        self.anchor
    }
    fn aliases(&self) -> &[Id] {
        &self.aliases
    }
    fn clone_aliases(&self) -> Rc<[Id]> {
        Rc::from(self.aliases.as_slice())
    }
    fn logical(&self) -> Option<&LogicalRange> {
        self.logical.as_ref()
    }
    fn descendants(&self) -> &LogicalRanges {
        &self.descendants
    }
}

impl RowMeta for Descriptor {
    fn key(&self) -> u64 {
        self.key
    }
    fn revision(&self) -> u64 {
        self.revision
    }
    fn estimate(&self) -> f32 {
        self.estimate
    }
    fn anchor(&self) -> bool {
        self.anchor
    }
    fn aliases(&self) -> &[Id] {
        &self.aliases
    }
    fn clone_aliases(&self) -> Rc<[Id]> {
        Rc::clone(&self.aliases)
    }
    fn aliases_eq(&self, other: &Rc<[Id]>) -> bool {
        Rc::ptr_eq(&self.aliases, other) || *self.aliases == **other
    }
    fn logical(&self) -> Option<&LogicalRange> {
        self.logical.as_ref()
    }
    fn descendants(&self) -> &LogicalRanges {
        &self.descendants
    }
}

/// What a row last gave the column's indexes, so a column rebuilt with the
/// same rows corrects only the offsets of rows that changed.
struct Shape {
    key: u64,
    anchor: bool,
    aliases: Rc<[Id]>,
    logical: Option<LogicalRange>,
    descendants: LogicalRanges,
    revision: u64,
    estimate: f32,
}
impl Shape {
    fn of<R: RowMeta>(row: &R) -> Self {
        Self {
            key: row.key(),
            anchor: row.anchor(),
            aliases: row.clone_aliases(),
            logical: row.logical().cloned(),
            descendants: row.descendants().clone(),
            revision: row.revision(),
            estimate: row.estimate(),
        }
    }
    /// Whether `row` holds the same place in every index but the offsets.
    fn indexes<R: RowMeta>(&self, row: &R) -> bool {
        self.key == row.key()
            && self.anchor == row.anchor()
            && row.aliases_eq(&self.aliases)
            && self.logical.as_ref() == row.logical()
            && self.descendants.same(row.descendants())
    }
}

type LogicalIndex = HashMap<u64, Vec<(std::ops::Range<usize>, usize, bool)>>;

#[derive(Default)]
struct State {
    axis: Axis,
    constraint: f32,
    /// The fonts its rows were measured in; see [`design::typography_epoch`].
    typography: u64,
    heights: HashMap<u64, Height>,
    cross_extents: std::collections::BTreeMap<u32, usize>,
    mounted: Vec<(usize, u64)>,
    /// Reusable scratch map for migrating mounted widget trees on scroll/evict.
    /// Cleared before `layout` returns so evicted trees drop immediately.
    mounted_scratch: HashMap<u64, Tree>,
    /// Owned `'static` row elements parallel to `mounted` and `tree.children`
    /// when driven by [`Rows::RetainedShared`] / [`Rows::RetainedPassive`].
    /// Stored type-erased so [`State`] stays non-generic for `UpdateViewport`,
    /// `logical_bounds`, and `anchor_points`.
    mounted_elements: Option<Box<dyn std::any::Any>>,
    // The exact last layout window, including an empty insertion point.
    realized: std::ops::Range<usize>,
    offsets: PrefixSums,
    descriptors: u64,
    shape_revision: u64,
    shapes: Vec<Shape>,
    observed: Option<Viewport>,
    positions: HashMap<u64, usize>,
    logical: OnceCell<LogicalIndex>,
    aliased: Vec<usize>,
    aliases: HashMap<Id, Vec<usize>>,
    /// Line positions come from this range index instead of `positions`.
    lines: Option<Lines>,
    /// How many times the column has been laid out, and at which of those
    /// layouts the rows around the viewport were last visited.
    layouts: u64,
    nearby_visited: Option<u64>,
}

impl State {
    fn prepare_rows<R: RowMeta>(
        &mut self,
        rows: &[R],
        stamp: DescriptorStamp,
        constraint_changed: bool,
    ) {
        let switched = self.lines.take().is_some();
        if !switched && !constraint_changed && self.descriptors == stamp.revision {
            return;
        }
        note_layout_change();
        // A transcript builds its column again for every frame, mostly with
        // the same rows: a streaming answer changes one row's revision.
        // Rebuilding every index for that is work in the length of the
        // transcript on every frame, so only a changed row is corrected.
        let shape_matched = !switched
            && stamp.shape != 0
            && self.shape_revision == stamp.shape
            && self.shapes.len() == rows.len();
        let reshaped = switched
            || (self.descriptors != stamp.revision
                && !shape_matched
                && (self.shapes.len() != rows.len() || {
                    #[cfg(test)]
                    ROW_SCANS.with(|count| count.set(count.get() + rows.len()));
                    !rows
                        .iter()
                        .zip(&self.shapes)
                        .all(|(row, shape)| shape.indexes(row))
                }));
        if constraint_changed || switched {
            self.cross_extents.clear();
            let measured = std::mem::take(&mut self.heights);
            if !reshaped {
                // A resize invalidates measured geometry, not row identities.
                // Reset just the measured offsets unless enough rows have
                // been visited for a linear pass to be cheaper.
                let count = rows.len();
                let update_cost = count.checked_ilog2().unwrap_or(0) as usize + 1;
                if measured.len() > count / update_cost || self.positions.len() != count {
                    self.offsets =
                        PrefixSums::new(rows.iter().map(|row| row.estimate().max(0.0)).collect());
                } else {
                    for key in measured.into_keys() {
                        let index = self.positions[&key];
                        self.offsets.set(index, rows[index].estimate().max(0.0));
                    }
                }
            }
        }
        if !reshaped && self.descriptors != stamp.revision {
            let range = if !constraint_changed
                && shape_matched
                && let Some((previous, (start, end))) = stamp.transition
                && self.descriptors == previous
                && start <= end
                && end <= rows.len()
            {
                start..end
            } else {
                0..rows.len()
            };
            #[cfg(test)]
            ROW_SCANS.with(|count| count.set(count.get() + range.len()));
            for index in range {
                let row = &rows[index];
                let shape = &mut self.shapes[index];
                let row_rev = row.revision();
                let row_est = row.estimate();
                if shape.revision != row_rev || shape.estimate != row_est {
                    shape.revision = row_rev;
                    shape.estimate = row_est;
                    self.offsets.set(
                        index,
                        self.heights
                            .get(&row.key())
                            .map_or(row_est, |height| height.with_estimate(row_rev, row_est))
                            .max(0.0),
                    );
                }
            }
            self.descriptors = stamp.revision;
            self.shape_revision = stamp.shape;
        }
        if reshaped {
            #[cfg(test)]
            REINDEXES.with(|count| count.set(count.get() + 1));
            #[cfg(test)]
            ROW_SCANS.with(|count| count.set(count.get() + rows.len()));
            self.shapes = rows.iter().map(Shape::of).collect();
            self.positions = rows
                .iter()
                .enumerate()
                .map(|(index, row)| (row.key(), index))
                .collect();
            self.aliases.clear();
            self.aliased.clear();
            for (index, row) in rows
                .iter()
                .enumerate()
                .filter(|(_, row)| !row.aliases().is_empty())
            {
                self.aliased.push(index);
                for id in row.aliases() {
                    let positions = self.aliases.entry(id.clone()).or_default();
                    if positions.last() != Some(&index) {
                        positions.push(index);
                    }
                }
            }
            self.logical.take();
            // Retain only descriptors still loaded by the transcript window.
            self.heights
                .retain(|key, _| self.positions.contains_key(key));
            self.cross_extents.clear();
            for measured in self.heights.values() {
                *self
                    .cross_extents
                    .entry(measured.cross.to_bits())
                    .or_default() += 1;
            }
            self.offsets = PrefixSums::new(
                rows.iter()
                    .map(|row| {
                        let row_est = row.estimate();
                        self.heights
                            .get(&row.key())
                            .map_or(row_est, |height| {
                                height.with_estimate(row.revision(), row_est)
                            })
                            .max(0.0)
                    })
                    .collect(),
            );
            self.realized = 0..0;
            self.descriptors = stamp.revision;
            self.shape_revision = stamp.shape;
        }
    }

    fn prepare_lines(&mut self, lines: &Lines, revision: u64, constraint_changed: bool) {
        if !constraint_changed && self.descriptors == revision {
            return;
        }
        note_layout_change();
        let previous = self.lines.replace(lines.clone());
        self.descriptors = revision;
        self.shape_revision = 0;
        if !constraint_changed
            && let Some(previous) = &previous
            && previous.estimate == lines.estimate
            && previous.logical == lines.logical
            && Arc::ptr_eq(&previous.ranges.0, &lines.ranges.0)
        {
            return;
        }

        self.offsets = PrefixSums::uniform(lines.ranges.len(), lines.estimate.max(0.0));
        self.cross_extents.clear();
        if constraint_changed
            || previous.as_ref().is_none_or(|previous| {
                previous.logical.map(|(identity, _)| identity)
                    != lines.logical.map(|(identity, _)| identity)
            })
        {
            self.heights.clear();
            self.positions.clear();
            self.shapes.clear();
            self.aliases.clear();
            self.aliased.clear();
            self.logical.take();
            self.realized = 0..0;
            return;
        }

        // An append may change the line count or extend the last measured
        // line. Keep geometry by actual byte start, as explicit rows did.
        self.heights.retain(|key, height| {
            let Some(index) = lines.position(*key) else {
                return false;
            };
            *self
                .cross_extents
                .entry(height.cross.to_bits())
                .or_default() += 1;
            self.offsets.set(
                index,
                height
                    .with_estimate(lines.revision, lines.estimate)
                    .max(0.0),
            );
            true
        });
    }
}

/// Mutable measured heights with logarithmic corrections and prefix lookup.
/// Ordinary wheel/layout passes never rebuild an all-history offset vector.
enum PrefixSums {
    Dense {
        values: Vec<f32>,
        tree: Vec<f64>,
    },
    Uniform {
        count: usize,
        estimate: f32,
        values: HashMap<usize, f32>,
        // Corrections to the uniform estimate, indexed only when a mounted
        // row measured differently. f64 avoids cumulative layout drift.
        tree: HashMap<usize, f64>,
    },
}
impl Default for PrefixSums {
    fn default() -> Self {
        Self::Dense {
            values: Vec::new(),
            tree: Vec::new(),
        }
    }
}
impl PrefixSums {
    fn new(values: Vec<f32>) -> Self {
        let mut tree = vec![0.0; values.len() + 1];
        for at in 1..tree.len() {
            tree[at] += f64::from(values[at - 1]);
            let next = at + (at & at.wrapping_neg());
            if next < tree.len() {
                tree[next] += tree[at];
            }
        }
        Self::Dense { values, tree }
    }
    fn uniform(count: usize, estimate: f32) -> Self {
        Self::Uniform {
            count,
            estimate,
            values: HashMap::new(),
            tree: HashMap::new(),
        }
    }
    fn len(&self) -> usize {
        match self {
            Self::Dense { values, .. } => values.len(),
            Self::Uniform { count, .. } => *count,
        }
    }
    fn height(&self, index: usize) -> f32 {
        match self {
            Self::Dense { values, .. } => values[index],
            Self::Uniform {
                estimate, values, ..
            } => values.get(&index).copied().unwrap_or(*estimate),
        }
    }
    fn span(&self, at: usize) -> f64 {
        match self {
            Self::Dense { tree, .. } => tree[at],
            Self::Uniform { estimate, tree, .. } => {
                let width = at & at.wrapping_neg();
                width as f64 * f64::from(*estimate) + tree.get(&at).copied().unwrap_or(0.0)
            }
        }
    }
    fn prefix(&self, mut end: usize) -> f32 {
        let mut sum = 0.0;
        while end > 0 {
            sum += self.span(end);
            end &= end - 1;
        }
        sum as f32
    }
    fn total(&self) -> f32 {
        self.prefix(self.len())
    }
    fn set(&mut self, index: usize, value: f32) {
        let previous = self.height(index);
        if previous == value {
            return;
        }
        let count = self.len();
        let delta = f64::from(value) - f64::from(previous);
        match self {
            Self::Dense { values, .. } => values[index] = value,
            Self::Uniform {
                estimate, values, ..
            } => {
                if value == *estimate {
                    values.remove(&index);
                } else {
                    values.insert(index, value);
                }
            }
        }
        let mut at = index + 1;
        while at <= count {
            match self {
                Self::Dense { tree, .. } => tree[at] += delta,
                Self::Uniform { tree, .. } => {
                    let correction = tree.entry(at).or_default();
                    *correction += delta;
                    if *correction == 0.0 {
                        tree.remove(&at);
                    }
                }
            }
            at += at & at.wrapping_neg();
        }
    }
    fn partition_point(&self, predicate: impl Fn(f32) -> bool) -> usize {
        if !predicate(0.0) {
            return 0;
        }
        // Fenwick cells hold successive power-of-two spans. Walk those spans
        // directly, so selecting a viewport takes one logarithmic lookup.
        let count = self.len();
        let mut span = count.checked_ilog2().map_or(0, |exponent| 1 << exponent);
        let mut index = 0;
        let mut offset = 0.0;
        while span != 0 {
            let next = index + span;
            if next <= count {
                let candidate = offset + self.span(next);
                if predicate(candidate as f32) {
                    index = next;
                    offset = candidate;
                }
            }
            span /= 2;
        }
        index + 1
    }
}

fn visible_with_margin(
    offsets: &PrefixSums,
    top: f32,
    height: f32,
    margin: f32,
) -> std::ops::Range<usize> {
    let count = offsets.len();
    let first = offsets
        .partition_point(|offset| offset < top - margin)
        .saturating_sub(1)
        .min(count);
    let end = offsets
        .partition_point(|offset| offset <= top + height + margin)
        .min(count);
    first..end.max(first)
}

fn visible(offsets: &PrefixSums, top: f32, height: f32) -> std::ops::Range<usize> {
    visible_with_margin(offsets, top, height, OVERSCAN)
}

/// Rows required within [`OVERSCAN`] of the viewport, while keeping already-
/// mounted rows that still lie within `OVERSCAN + EVICT_HYSTERESIS` so small
/// back-and-forth scrolls do not immediately evict and re-mount boundary rows.
fn retained_range(
    offsets: &PrefixSums,
    top: f32,
    height: f32,
    current: std::ops::Range<usize>,
) -> std::ops::Range<usize> {
    let must = visible(offsets, top, height);
    let count = offsets.len();
    let current = current.start.min(count)..current.end.min(count);
    if current.is_empty() {
        return must;
    }
    let keep = visible_with_margin(offsets, top, height, OVERSCAN + EVICT_HYSTERESIS);
    if current.end <= keep.start || current.start >= keep.end {
        return must;
    }
    let retained_start = current.start.max(keep.start);
    let retained_end = current.end.min(keep.end);
    must.start.min(retained_start)..must.end.max(retained_end)
}

fn record_height(
    state: &mut State,
    key: u64,
    revision: u64,
    height: f32,
    estimate: f32,
    cross: f32,
) {
    let next = Height {
        revision,
        height,
        estimate,
        cross,
    };
    match state.heights.entry(key) {
        std::collections::hash_map::Entry::Occupied(mut entry) => {
            let prev = entry.get_mut();
            let prev_cross = prev.cross.to_bits();
            let next_cross = cross.to_bits();
            if prev.height.to_bits() != height.to_bits() || prev_cross != next_cross {
                note_layout_change();
            }
            if prev_cross != next_cross {
                if let Some(count) = state.cross_extents.get_mut(&prev_cross) {
                    *count -= 1;
                    if *count == 0 {
                        state.cross_extents.remove(&prev_cross);
                    }
                }
                *state.cross_extents.entry(next_cross).or_default() += 1;
            }
            *prev = next;
        }
        std::collections::hash_map::Entry::Vacant(entry) => {
            note_layout_change();
            entry.insert(next);
            *state.cross_extents.entry(cross.to_bits()).or_default() += 1;
        }
    }
}

/// Whether `event` is a button or finger going down or up, or ends a press
/// whose release goes elsewhere.
fn is_press_or_release(event: &Event) -> bool {
    use iced::touch;
    matches!(
        event,
        Event::Mouse(
            mouse::Event::ButtonPressed(_)
                | mouse::Event::ButtonReleased(_)
                | mouse::Event::CursorLeft
        ) | Event::Window(iced::window::Event::Unfocused)
            | Event::Touch(
                touch::Event::FingerPressed { .. }
                    | touch::Event::FingerLifted { .. }
                    | touch::Event::FingerLost { .. }
            )
    )
}

impl<'a, Message: 'static> Widget<Message, cosmic::Theme, cosmic::Renderer>
    for Column<'a, Message>
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }
    fn diff(&mut self, _: &mut Tree) {}
    fn size(&self) -> Size<Length> {
        match self.axis {
            Axis::Vertical => Size::new(Length::Fill, Length::Shrink),
            Axis::Horizontal => Size::new(Length::Shrink, Length::Shrink),
        }
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        COLUMN_LAYOUTS.with(|count| count.set(count.get().wrapping_add(1)));
        let state = tree.state.downcast_mut::<State>();
        state.layouts = state.layouts.wrapping_add(1);
        let width = match self.axis {
            Axis::Vertical => {
                if limits.max().width.is_finite() {
                    limits.max().width
                } else {
                    design::READABLE_MEASURE
                }
            }
            Axis::Horizontal => self.cross_estimate,
        };
        // An unbounded horizontal parent needs each physical code line's
        // natural width. The finite estimate is only for viewport estimates;
        // it must not cap the child's measured horizontal scroll extent.
        let constraint = match self.axis {
            Axis::Vertical => limits.max().width,
            Axis::Horizontal => self.cross_estimate,
        };
        let typography = design::typography_epoch();
        let constraint_changed = state.constraint != constraint
            || state.axis != self.axis
            || state.typography != typography;
        state.typography = typography;
        state.axis = self.axis;
        state.constraint = constraint;
        match &self.rows {
            Rows::Explicit(rows) => {
                state.mounted_elements = None;
                state.prepare_rows(rows, self.stamp, constraint_changed);
            }
            Rows::Shared(shared) => {
                state.mounted_elements = None;
                state.prepare_rows(&shared.descriptors, self.stamp, constraint_changed);
            }
            Rows::Lines(lines) => {
                state.mounted_elements = None;
                state.prepare_lines(&lines.source, self.stamp.revision, constraint_changed);
            }
            Rows::RetainedShared(shared) => {
                state.prepare_rows(&shared.descriptors, self.stamp, constraint_changed);
            }
            Rows::RetainedPassive(descriptors) => {
                state.prepare_rows(descriptors, self.stamp, constraint_changed);
            }
        }
        if DEFER_MOUNTING.with(Cell::get) {
            if !state.mounted.is_empty()
                || !tree.children.is_empty()
                || state.mounted_elements.is_some()
            {
                state.mounted.clear();
                tree.children.clear();
                state.mounted_elements = None;
                state.realized = 0..0;
                note_layout_change();
            }
            state.observed = None;
            let total = state.offsets.total();
            return layout::Node::with_children(self.axis.size(total, width), Vec::new());
        }
        let child_max = match self.axis {
            Axis::Vertical => Size::new(limits.max().width, f32::INFINITY),
            Axis::Horizontal => Size::new(f32::INFINITY, f32::INFINITY),
        };
        // Match an intrinsic iced Column/Row: fluid descendants shrink on
        // unbounded axes. Activity rails inherit Fill height, so discarding
        // this compression makes them grow to infinity when a Find-expanded
        // tool has no height cap.
        let child_limits = layout::Limits::with_compression(
            Size::ZERO,
            child_max,
            Size::new(
                limits.compression().width || !child_max.width.is_finite(),
                true,
            ),
        );
        let mut nodes = Vec::new();
        if let Rows::RetainedShared(shared) = &self.rows {
            let mut mounted_elements: Vec<Element<'static, Message>> = state
                .mounted_elements
                .take()
                .and_then(|any| any.downcast::<Vec<Element<'static, Message>>>().ok())
                .map(|boxed| *boxed)
                .unwrap_or_default();
            let mut built_this_layout: HashSet<u64> = HashSet::new();
            let mut element_scratch: HashMap<u64, Element<'static, Message>> = HashMap::new();
            for _ in 0..3 {
                let total = state.offsets.total();
                let viewport = state.observed.or(self.window.get()).unwrap_or_else(|| {
                    if self.axis == Axis::Vertical {
                        if let Some((parent_top, parent_height)) =
                            ACTIVE_VERTICAL_VIEWPORT.with(Cell::get)
                        {
                            Viewport {
                                top: parent_top,
                                height: parent_height,
                                bottom: false,
                            }
                        } else {
                            Viewport {
                                top: 0.0,
                                height: ANCHORED_VIEWPORT_HEIGHT.with(Cell::get).unwrap_or(800.0),
                                bottom: true,
                            }
                        }
                    } else {
                        Viewport {
                            top: 0.0,
                            height: 800.0,
                            bottom: false,
                        }
                    }
                });
                let top = if viewport.bottom {
                    (total - viewport.height).max(0.0)
                } else {
                    viewport.top
                };
                let range =
                    retained_range(&state.offsets, top, viewport.height, state.realized.clone());
                if range.is_empty() && !nodes.is_empty() {
                    break;
                }
                state.realized = range.clone();
                let same_mounted = state.mounted.len() == tree.children.len()
                    && state.mounted.len() == mounted_elements.len()
                    && state.mounted.len() == range.len()
                    && state.mounted.iter().zip(range.clone()).all(
                        |(&(old_index, old_key), index)| {
                            old_index == index && old_key == shared.descriptors[index].key
                        },
                    );
                nodes.clear();
                nodes.reserve(range.len());
                let mut changed = false;
                if same_mounted {
                    for (slot, index) in range.enumerate() {
                        let _vp = (self.axis == Axis::Vertical).then(|| {
                            VerticalViewportGuard::enter(
                                (top - state.offsets.prefix(index)).max(0.0),
                                viewport.height,
                            )
                        });
                        let desc = &shared.descriptors[index];
                        let key = desc.key;
                        let revision = desc.revision;
                        let estimate = desc.estimate;
                        let child = &mut tree.children[slot];
                        let hits_before = retained::layout_cache_hits();
                        let node = if desc.space {
                            if built_this_layout.insert(key) {
                                let mut space: Element<'static, Message> =
                                    widget::Space::new().height(estimate).into();
                                child.diff(space.as_widget_mut());
                                mounted_elements[slot] = space;
                            }
                            mounted_elements[slot].as_widget_mut().layout(
                                child,
                                renderer,
                                &child_limits,
                            )
                        } else if !built_this_layout.insert(key)
                            || retained::has_fingerprint::<Message>(child, revision)
                        {
                            mounted_elements[slot].as_widget_mut().layout(
                                child,
                                renderer,
                                &child_limits,
                            )
                        } else {
                            #[cfg(any(test, feature = "test-support"))]
                            CONSTRUCTED.with(|count| count.set(count.get() + 1));
                            match (shared.build)(index, revision) {
                                BuiltRow::Owned(mut elem) => {
                                    child.diff(elem.as_widget_mut());
                                    let node =
                                        elem.as_widget_mut().layout(child, renderer, &child_limits);
                                    mounted_elements[slot] = elem;
                                    node
                                }
                                BuiltRow::Retained { fingerprint, build } => {
                                    let mut live = retained::kept_once(fingerprint, build);
                                    child.diff(live.as_widget_mut());
                                    let node =
                                        live.as_widget_mut().layout(child, renderer, &child_limits);
                                    mounted_elements[slot] = retained::passive();
                                    node
                                }
                            }
                        };
                        if !desc.space && retained::layout_cache_hits() == hits_before {
                            note_layout_change();
                        }
                        let height = self.axis.main(node.size());
                        changed |= (height - state.offsets.height(index)).abs() > 0.5;
                        let cross = self.axis.cross(node.size()).max(0.0);
                        record_height(state, key, revision, height, estimate, cross);
                        state.offsets.set(index, height);
                        nodes.push(node);
                    }
                } else {
                    note_layout_change();
                    state.mounted_scratch.clear();
                    element_scratch.clear();
                    let had_elements = mounted_elements.len() == state.mounted.len();
                    if had_elements {
                        for (((_, key), child), elem) in state
                            .mounted
                            .drain(..)
                            .zip(tree.children.drain(..))
                            .zip(mounted_elements.drain(..))
                        {
                            state.mounted_scratch.insert(key, child);
                            element_scratch.insert(key, elem);
                        }
                    } else {
                        mounted_elements.clear();
                        state.mounted_scratch.extend(
                            state
                                .mounted
                                .drain(..)
                                .zip(tree.children.drain(..))
                                .map(|((_, key), child)| (key, child)),
                        );
                    }
                    for index in range {
                        let _vp = (self.axis == Axis::Vertical).then(|| {
                            VerticalViewportGuard::enter(
                                (top - state.offsets.prefix(index)).max(0.0),
                                viewport.height,
                            )
                        });
                        let desc = &shared.descriptors[index];
                        let key = desc.key;
                        let revision = desc.revision;
                        let estimate = desc.estimate;
                        let mut existing_child = state.mounted_scratch.remove(&key);
                        let mut existing_elem = element_scratch.remove(&key);
                        let (child, elem, node) = if desc.space {
                            if !built_this_layout.insert(key)
                                && existing_child.is_some()
                                && existing_elem.is_some()
                            {
                                let mut child = existing_child.take().unwrap();
                                let mut elem = existing_elem.take().unwrap();
                                let node = elem.as_widget_mut().layout(
                                    &mut child,
                                    renderer,
                                    &child_limits,
                                );
                                (child, elem, node)
                            } else {
                                let mut space: Element<'static, Message> =
                                    widget::Space::new().height(estimate).into();
                                let mut child = existing_child.unwrap_or_else(|| Tree::new(&space));
                                child.diff(space.as_widget_mut());
                                let node = space.as_widget_mut().layout(
                                    &mut child,
                                    renderer,
                                    &child_limits,
                                );
                                (child, space, node)
                            }
                        } else if existing_child.as_ref().is_some_and(|child| {
                            existing_elem.is_some()
                                && (!built_this_layout.contains(&key)
                                    && retained::has_fingerprint::<Message>(child, revision)
                                    || built_this_layout.contains(&key))
                        }) {
                            built_this_layout.insert(key);
                            let mut child = existing_child.take().unwrap();
                            let mut elem = existing_elem.take().unwrap();
                            let node =
                                elem.as_widget_mut()
                                    .layout(&mut child, renderer, &child_limits);
                            (child, elem, node)
                        } else {
                            built_this_layout.insert(key);
                            #[cfg(any(test, feature = "test-support"))]
                            CONSTRUCTED.with(|count| count.set(count.get() + 1));
                            match (shared.build)(index, revision) {
                                BuiltRow::Owned(mut elem) => {
                                    let mut child =
                                        existing_child.unwrap_or_else(|| Tree::new(&elem));
                                    child.diff(elem.as_widget_mut());
                                    let node = elem.as_widget_mut().layout(
                                        &mut child,
                                        renderer,
                                        &child_limits,
                                    );
                                    (child, elem, node)
                                }
                                BuiltRow::Retained { fingerprint, build } => {
                                    let mut live = retained::kept_once(fingerprint, build);
                                    let mut child =
                                        existing_child.unwrap_or_else(|| Tree::new(&live));
                                    child.diff(live.as_widget_mut());
                                    let node = live.as_widget_mut().layout(
                                        &mut child,
                                        renderer,
                                        &child_limits,
                                    );
                                    (child, retained::passive(), node)
                                }
                            }
                        };
                        let height = self.axis.main(node.size());
                        changed |= (height - state.offsets.height(index)).abs() > 0.5;
                        let cross = self.axis.cross(node.size()).max(0.0);
                        record_height(state, key, revision, height, estimate, cross);
                        state.offsets.set(index, height);
                        nodes.push(node);
                        tree.children.push(child);
                        mounted_elements.push(elem);
                        state.mounted.push((index, key));
                    }
                    state.mounted_scratch.clear();
                    element_scratch.clear();
                }
                if !changed {
                    break;
                }
            }
            state.mounted_elements = Some(Box::new(mounted_elements));
        } else if matches!(self.rows, Rows::RetainedPassive(_)) {
            if let Some(elements) = state
                .mounted_elements
                .as_mut()
                .and_then(|any| any.downcast_mut::<Vec<Element<'static, Message>>>())
            {
                nodes.reserve(state.mounted.len());
                for ((&(index, _), child), elem) in state
                    .mounted
                    .iter()
                    .zip(&mut tree.children)
                    .zip(elements.iter_mut())
                {
                    let node = elem.as_widget_mut().layout(child, renderer, &child_limits);
                    let height = self.axis.main(node.size());
                    if index < state.offsets.len() {
                        state.offsets.set(index, height);
                    }
                    nodes.push(node);
                }
            }
        } else {
            for _ in 0..3 {
                let total = state.offsets.total();
                let viewport = state.observed.or(self.window.get()).unwrap_or_else(|| {
                    if self.axis == Axis::Vertical {
                        if let Some((parent_top, parent_height)) =
                            ACTIVE_VERTICAL_VIEWPORT.with(Cell::get)
                        {
                            Viewport {
                                top: parent_top,
                                height: parent_height,
                                bottom: false,
                            }
                        } else {
                            Viewport {
                                top: 0.0,
                                height: ANCHORED_VIEWPORT_HEIGHT.with(Cell::get).unwrap_or(800.0),
                                bottom: true,
                            }
                        }
                    } else {
                        Viewport {
                            top: 0.0,
                            height: 800.0,
                            bottom: false,
                        }
                    }
                });
                let top = if viewport.bottom {
                    (total - viewport.height).max(0.0)
                } else {
                    viewport.top
                };
                let range =
                    retained_range(&state.offsets, top, viewport.height, state.realized.clone());
                // A measurement in this layout can shrink the mounted source
                // below the old observed viewport. Keep this pass's native owners
                // until the parent refreshes that viewport; dropping them here can
                // discard the ready geometry that produced the shrink. An empty
                // window on the first pass still evicts genuinely offscreen rows.
                if range.is_empty() && !nodes.is_empty() {
                    break;
                }
                state.realized = range.clone();
                self.rows.mount(range.clone());
                let same_mounted = state.mounted.len() == tree.children.len()
                    && state.mounted.len() == range.len()
                    && state.mounted.iter().zip(range.clone()).all(
                        |(&(old_index, old_key), index)| {
                            old_index == index && old_key == self.rows[index].key
                        },
                    );
                nodes.clear();
                nodes.reserve(range.len());
                let mut changed = false;
                if same_mounted {
                    for (slot, index) in range.enumerate() {
                        let _vp = (self.axis == Axis::Vertical).then(|| {
                            VerticalViewportGuard::enter(
                                (top - state.offsets.prefix(index)).max(0.0),
                                viewport.height,
                            )
                        });
                        let row = &mut self.rows[index];
                        let key = row.key;
                        let revision = row.revision;
                        let estimate = row.estimate;
                        let is_space = matches!(row.source, Source::Space(_));
                        let element = row.element();
                        let child = &mut tree.children[slot];
                        child.diff(element.as_widget_mut());
                        let hits_before = retained::layout_cache_hits();
                        let node = element
                            .as_widget_mut()
                            .layout(child, renderer, &child_limits);
                        if !is_space && retained::layout_cache_hits() == hits_before {
                            note_layout_change();
                        }
                        let height = self.axis.main(node.size());
                        changed |= (height - state.offsets.height(index)).abs() > 0.5;
                        let cross = self.axis.cross(node.size()).max(0.0);
                        record_height(state, key, revision, height, estimate, cross);
                        state.offsets.set(index, height);
                        nodes.push(node);
                    }
                } else {
                    note_layout_change();
                    state.mounted_scratch.clear();
                    state.mounted_scratch.extend(
                        state
                            .mounted
                            .drain(..)
                            .zip(tree.children.drain(..))
                            .map(|((_, key), child)| (key, child)),
                    );
                    for index in range {
                        let _vp = (self.axis == Axis::Vertical).then(|| {
                            VerticalViewportGuard::enter(
                                (top - state.offsets.prefix(index)).max(0.0),
                                viewport.height,
                            )
                        });
                        let row = &mut self.rows[index];
                        let key = row.key;
                        let revision = row.revision;
                        let estimate = row.estimate;
                        let element = row.element();
                        let mut child = state
                            .mounted_scratch
                            .remove(&key)
                            .unwrap_or_else(|| Tree::new(&*element));
                        child.diff(element.as_widget_mut());
                        let node =
                            element
                                .as_widget_mut()
                                .layout(&mut child, renderer, &child_limits);
                        let height = self.axis.main(node.size());
                        changed |= (height - state.offsets.height(index)).abs() > 0.5;
                        let cross = self.axis.cross(node.size()).max(0.0);
                        record_height(state, key, revision, height, estimate, cross);
                        state.offsets.set(index, height);
                        nodes.push(node);
                        tree.children.push(child);
                        state.mounted.push((index, key));
                    }
                    // Reusable descriptors retain logical sources, never visited
                    // widget elements or styled fragments once their tree is evicted.
                    if let Rows::Explicit(rows) = &mut self.rows {
                        for key in state.mounted_scratch.keys() {
                            if let Some(index) = state.positions.get(key) {
                                let row = &mut rows[*index];
                                if !matches!(row.source, Source::Once(_)) {
                                    row.content = None;
                                }
                            }
                        }
                    }
                    state.mounted_scratch.clear();
                }
                if !changed {
                    break;
                }
            }
        }
        // Update positions after measurements, retaining the viewport's anchor
        // through the outer transcript's layout-time anchoring operation.
        let total = state.offsets.total();
        for ((index, _), node) in state.mounted.iter().zip(&mut nodes) {
            node.move_to_mut(self.axis.point(state.offsets.prefix(*index)));
        }
        // An evicted row keeps only cheap measured geometry. Losing its
        // cross extent would collapse a horizontal scrollbar while scrolling
        // past short physical lines (or shrink a tall table row sideways).
        let measured_cross = state
            .cross_extents
            .last_key_value()
            .map(|(bits, _)| f32::from_bits(*bits));
        let cross = match self.axis {
            Axis::Vertical if limits.max().width.is_finite() => width,
            Axis::Vertical => measured_cross.unwrap_or(0.0),
            // A table row is as tall as its tallest cell once every cell is
            // measured; an estimate that guessed high would otherwise leave
            // a gap under the row. Until then, as when a wide table has
            // cells past its scroll viewport, the estimate stands in for
            // them so the row doesn't grow as they scroll into view.
            Axis::Horizontal if state.heights.len() >= state.positions.len() => {
                measured_cross.unwrap_or(width)
            }
            Axis::Horizontal => measured_cross.map_or(width, |measured| measured.max(width)),
        };
        layout::Node::with_children(self.axis.size(total, cross), nodes)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        let state = tree.state.downcast_mut::<State>();
        operation.custom(None, layout.bounds(), state);
        // Placeholder bounds make unloaded items addressable by find/history
        // anchoring without constructing their text or widget trees.
        let mut placeholders = PlaceholderPolicy::default();
        operation.custom(None, layout.bounds(), &mut placeholders);
        let wanted = placeholders
            .wanted
            .as_ref()
            .filter(|id| state.aliases.contains_key(*id))
            .or(placeholders.otherwise.as_ref())
            .or(placeholders.wanted.as_ref());
        let (indexes, wanted) = match (placeholders.visit, wanted) {
            (true, _) => (state.aliased.as_slice(), None),
            (false, Some(id)) => (
                state.aliases.get(id).map(Vec::as_slice).unwrap_or_default(),
                Some(id),
            ),
            (false, None) => (&[][..], None),
        };
        let mut cursor = 0usize;
        let mut running = 0.0f64;
        for &index in indexes {
            let start = match &state.offsets {
                PrefixSums::Dense { values, .. } if placeholders.visit && index >= cursor => {
                    for &height in &values[cursor..index] {
                        running += f64::from(height);
                    }
                    cursor = index;
                    running as f32
                }
                _ => state.offsets.prefix(index),
            };
            let size = self.axis.size(
                state.offsets.height(index),
                self.axis.cross(layout.bounds().size()),
            );
            let bounds = Rectangle::new(
                layout.bounds().position()
                    + match self.axis {
                        Axis::Vertical => Vector::new(0.0, start),
                        Axis::Horizontal => Vector::new(start, 0.0),
                    },
                size,
            );
            if let Some(id) = wanted {
                operation.container(Some(id), bounds);
            } else {
                for id in self.rows.aliases(index) {
                    operation.container(Some(id), bounds);
                }
            }
        }
        operation.traverse(&mut |operation| {
            if self.rows.is_tree_mounted() {
                if let Some(elements) = state
                    .mounted_elements
                    .as_mut()
                    .and_then(|any| any.downcast_mut::<Vec<Element<'static, Message>>>())
                {
                    for ((elem, child), child_layout) in elements
                        .iter_mut()
                        .zip(&mut tree.children)
                        .zip(layout.children())
                    {
                        elem.as_widget_mut().operate(
                            child,
                            child_layout.with_virtual_offset(layout.virtual_offset()),
                            renderer,
                            operation,
                        );
                    }
                }
            } else {
                for (((index, _), child), child_layout) in state
                    .mounted
                    .iter()
                    .zip(&mut tree.children)
                    .zip(layout.children())
                {
                    self.rows[*index]
                        .content
                        .as_mut()
                        .unwrap()
                        .as_widget_mut()
                        .operate(
                            child,
                            child_layout.with_virtual_offset(layout.virtual_offset()),
                            renderer,
                            operation,
                        );
                }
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
        let redraw = self.redraw.as_ref().filter(|_| {
            matches!(
                event,
                Event::Window(iced::window::Event::RedrawRequested(_))
            )
        });
        if let Some(redraw) = redraw {
            (redraw.before)();
        }
        let state = tree.state.downcast_mut::<State>();
        // A row out of view has only a press or its end to hear of, by which
        // its controls give up the keyboard and the press they were held by.
        // It is never the pointer's, wherever its place falls.
        let reaches_all = is_press_or_release(event);
        let cursor_over = |shown: bool| {
            if shown {
                Some(cursor)
            } else {
                reaches_all.then_some(mouse::Cursor::Unavailable)
            }
        };
        if self.rows.is_tree_mounted() {
            if let Some(elements) = state
                .mounted_elements
                .as_mut()
                .and_then(|any| any.downcast_mut::<Vec<Element<'static, Message>>>())
            {
                for ((elem, child), child_layout) in elements
                    .iter_mut()
                    .zip(&mut tree.children)
                    .zip(layout.children())
                {
                    let shown = child_layout.bounds().intersection(viewport).is_some();
                    if let Some(cursor) = cursor_over(shown) {
                        elem.as_widget_mut().update(
                            child,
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
            }
        } else {
            for (((index, _), child), child_layout) in state
                .mounted
                .iter()
                .zip(&mut tree.children)
                .zip(layout.children())
            {
                let shown = child_layout.bounds().intersection(viewport).is_some();
                if let Some(cursor) = cursor_over(shown) {
                    self.rows[*index]
                        .content
                        .as_mut()
                        .unwrap()
                        .as_widget_mut()
                        .update(
                            child,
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
        }
        if let Some(redraw) = redraw {
            if let Some(nearby) = redraw.nearby
                && state.nearby_visited != Some(state.layouts)
            {
                state.nearby_visited = Some(state.layouts);
                let mut visit = Visit {
                    visit: nearby,
                    band: Rectangle {
                        y: viewport.y - OVERSCAN,
                        height: viewport.height + 2.0 * OVERSCAN,
                        ..*viewport
                    },
                };
                if self.rows.is_tree_mounted() {
                    if let Some(elements) = state
                        .mounted_elements
                        .as_mut()
                        .and_then(|any| any.downcast_mut::<Vec<Element<'static, Message>>>())
                    {
                        for ((elem, child), child_layout) in elements
                            .iter_mut()
                            .zip(&mut tree.children)
                            .zip(layout.children())
                        {
                            if child_layout.bounds().intersection(&visit.band).is_some() {
                                elem.as_widget_mut().operate(
                                    child,
                                    child_layout.with_virtual_offset(layout.virtual_offset()),
                                    renderer,
                                    &mut visit,
                                );
                            }
                        }
                    }
                } else {
                    for (((index, _), child), child_layout) in state
                        .mounted
                        .iter()
                        .zip(&mut tree.children)
                        .zip(layout.children())
                    {
                        if child_layout.bounds().intersection(&visit.band).is_some() {
                            self.rows[*index]
                                .content
                                .as_mut()
                                .unwrap()
                                .as_widget_mut()
                                .operate(
                                    child,
                                    child_layout.with_virtual_offset(layout.virtual_offset()),
                                    renderer,
                                    &mut visit,
                                );
                        }
                    }
                }
            }
            (redraw.after)(shell);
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
        let state = tree.state.downcast_ref::<State>();
        if self.rows.is_tree_mounted() {
            if let Some(elements) = state
                .mounted_elements
                .as_ref()
                .and_then(|any| any.downcast_ref::<Vec<Element<'static, Message>>>())
            {
                for ((elem, child), child_layout) in
                    elements.iter().zip(&tree.children).zip(layout.children())
                {
                    if child_layout.bounds().intersection(viewport).is_some() {
                        elem.as_widget().draw(
                            child,
                            renderer,
                            theme,
                            style,
                            child_layout.with_virtual_offset(layout.virtual_offset()),
                            cursor,
                            viewport,
                        );
                    }
                }
            }
        } else {
            for (((index, _), child), child_layout) in state
                .mounted
                .iter()
                .zip(&tree.children)
                .zip(layout.children())
            {
                if child_layout.bounds().intersection(viewport).is_some() {
                    self.rows[*index]
                        .content
                        .as_ref()
                        .unwrap()
                        .as_widget()
                        .draw(
                            child,
                            renderer,
                            theme,
                            style,
                            child_layout.with_virtual_offset(layout.virtual_offset()),
                            cursor,
                            viewport,
                        );
                }
            }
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
        let state = tree.state.downcast_ref::<State>();
        if self.rows.is_tree_mounted() {
            state
                .mounted_elements
                .as_ref()
                .and_then(|any| any.downcast_ref::<Vec<Element<'static, Message>>>())
                .map(|elements| {
                    elements
                        .iter()
                        .zip(&tree.children)
                        .zip(layout.children())
                        .filter_map(|((elem, child), child_layout)| {
                            child_layout.bounds().intersection(viewport)?;
                            Some(elem.as_widget().mouse_interaction(
                                child,
                                child_layout.with_virtual_offset(layout.virtual_offset()),
                                cursor,
                                viewport,
                                renderer,
                            ))
                        })
                        .max()
                        .unwrap_or_default()
                })
                .unwrap_or_default()
        } else {
            state
                .mounted
                .iter()
                .zip(&tree.children)
                .zip(layout.children())
                .filter_map(|(((index, _), child), child_layout)| {
                    child_layout.bounds().intersection(viewport)?;
                    Some(
                        self.rows[*index]
                            .content
                            .as_ref()
                            .unwrap()
                            .as_widget()
                            .mouse_interaction(
                                child,
                                child_layout.with_virtual_offset(layout.virtual_offset()),
                                cursor,
                                viewport,
                                renderer,
                            ),
                    )
                })
                .max()
                .unwrap_or_default()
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
        let mut overlays = Vec::new();
        if self.rows.is_tree_mounted() {
            let Tree {
                state, children, ..
            } = tree;
            if let Some(elements) = state
                .downcast_mut::<State>()
                .mounted_elements
                .as_mut()
                .and_then(|any| any.downcast_mut::<Vec<Element<'static, Message>>>())
            {
                for ((elem, child), child_layout) in elements
                    .iter_mut()
                    .zip(children.iter_mut())
                    .zip(layout.children())
                {
                    if let Some(overlay) = elem.as_widget_mut().overlay(
                        child,
                        child_layout.with_virtual_offset(layout.virtual_offset()),
                        renderer,
                        viewport,
                        translation,
                    ) {
                        overlays.push(overlay);
                    }
                }
            }
        } else {
            let state = tree.state.downcast_ref::<State>();
            // Rows and trees are disjoint, in the same monotonically increasing order.
            let (mut remaining, mut offset) = self.rows.slice_mut();
            for (((index, _), child), child_layout) in state
                .mounted
                .iter()
                .zip(&mut tree.children)
                .zip(layout.children())
            {
                let (_, rest) = remaining.split_at_mut(*index - offset);
                let (row, rest) = rest.split_first_mut().unwrap();
                remaining = rest;
                offset = *index + 1;
                if let Some(overlay) = row.content.as_mut().unwrap().as_widget_mut().overlay(
                    child,
                    child_layout.with_virtual_offset(layout.virtual_offset()),
                    renderer,
                    viewport,
                    translation,
                ) {
                    overlays.push(overlay);
                }
            }
        }
        (!overlays.is_empty()).then(|| overlay::Group::with_children(overlays).overlay())
    }
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        let state = tree.state.downcast_ref::<State>();
        if self.rows.is_tree_mounted() {
            state
                .mounted_elements
                .as_ref()
                .and_then(|any| any.downcast_ref::<Vec<Element<'static, Message>>>())
                .map(|elements| {
                    iced_accessibility::A11yTree::join(
                        elements
                            .iter()
                            .zip(&tree.children)
                            .zip(layout.children())
                            .map(|((elem, child), child_layout)| {
                                elem.as_widget().a11y_nodes(
                                    child_layout.with_virtual_offset(layout.virtual_offset()),
                                    child,
                                    cursor,
                                )
                            }),
                    )
                })
                .unwrap_or_default()
        } else {
            iced_accessibility::A11yTree::join(
                state
                    .mounted
                    .iter()
                    .zip(&tree.children)
                    .zip(layout.children())
                    .map(|(((index, _), child), child_layout)| {
                        self.rows[*index]
                            .content
                            .as_ref()
                            .unwrap()
                            .as_widget()
                            .a11y_nodes(
                                child_layout.with_virtual_offset(layout.virtual_offset()),
                                child,
                                cursor,
                            )
                    }),
            )
        }
    }
}

/// Geometry from cheap row descriptions. Exact glyph geometry, when mounted,
/// supersedes this estimate in scroll::locate_logical. No hidden builder runs.
pub fn logical_bounds(
    state: &dyn std::any::Any,
    bounds: Rectangle,
    identity: u64,
    byte: usize,
) -> Option<(Rectangle, u8)> {
    let state = state.downcast_ref::<State>()?;
    if let Some(lines) = &state.lines {
        let (source, start) = lines.logical?;
        if identity != source {
            return None;
        }
        let byte = byte.checked_sub(start)?;
        let index = lines.ranges.row_at(byte)?;
        return Some((
            range_bounds(state, bounds, index, lines.ranges.range(index), byte),
            1,
        ));
    }
    // Only explicit Find navigation needs the index over every logical range.
    // Layout, scrolling and reader anchoring can use the sparse row geometry.
    let ranges = state
        .logical
        .get_or_init(|| {
            let mut index = LogicalIndex::new();
            for (position, shape) in state.shapes.iter().enumerate() {
                for logical in shape
                    .logical
                    .iter()
                    .cloned()
                    .chain(shape.descendants.iter())
                {
                    index.entry(logical.identity).or_default().push((
                        logical.bytes,
                        position,
                        logical.chunk,
                    ));
                }
            }
            index
        })
        .get(&identity)?;
    let at = ranges
        .partition_point(|(range, _, _)| range.start <= byte)
        .saturating_sub(1);
    let (range, index, chunk) = ranges.get(at)?;
    if byte > range.end {
        return None;
    }
    Some((
        range_bounds(state, bounds, *index, range.clone(), byte),
        if *chunk { 2 } else { 1 },
    ))
}

fn range_bounds(
    state: &State,
    bounds: Rectangle,
    index: usize,
    range: Range<usize>,
    byte: usize,
) -> Rectangle {
    let top = state.offsets.prefix(index);
    let height = state.offsets.prefix(index + 1) - top;
    let fraction = byte.saturating_sub(range.start) as f32 / range.len().max(1) as f32;
    match state.axis {
        Axis::Vertical => Rectangle {
            x: bounds.x,
            y: bounds.y + top + height * fraction,
            width: bounds.width,
            height: 1.0,
        },
        Axis::Horizontal => Rectangle {
            x: bounds.x + top + height * fraction,
            y: bounds.y,
            width: 1.0,
            height: bounds.height,
        },
    }
}

/// Fine-grained anchors include the visible window and previously anchored
/// rows even when corrected estimates moved them outside the current window.
/// No hidden row is realized to answer this geometry request, so each anchor
/// says whether it is mounted: an unmounted one has only its estimate.
pub fn anchor_points(
    state: &mut dyn std::any::Any,
    bounds: Rectangle,
    wanted: &HashSet<u64>,
) -> Vec<(u64, Rectangle, bool)> {
    let Some(state) = state.downcast_ref::<State>() else {
        return vec![];
    };
    let mounted = state.mounted.iter().map(|&(index, key)| (index, key, true));
    let remembered = wanted.iter().filter_map(|key| {
        let index = match &state.lines {
            Some(lines) => lines.position(*key)?,
            None => *state.positions.get(key)?,
        };
        (!state.realized.contains(&index)).then_some((index, *key, false))
    });
    mounted
        .chain(remembered)
        .filter(|(index, ..)| state.lines.is_some() || state.shapes[*index].anchor)
        .map(|(index, key, mounted)| {
            let top = state.offsets.prefix(index);
            let rectangle = match state.axis {
                Axis::Vertical => Rectangle {
                    x: bounds.x,
                    y: bounds.y + top,
                    width: bounds.width,
                    height: state.offsets.height(index),
                },
                Axis::Horizontal => Rectangle {
                    x: bounds.x + top,
                    y: bounds.y,
                    width: state.offsets.height(index),
                    height: bounds.height,
                },
            };
            (key, rectangle, mounted)
        })
        .collect()
}

/// The outer native scrollable supplies its actual translation after layout
/// and input. Nested virtual columns share that coordinate space; horizontal
/// code scrollables do not replace the outer vertical viewport.
#[derive(Default)]
pub struct UpdateViewport {
    translation: Vector,
    clip: Option<Rectangle>,
    pending: Option<(Rectangle, Vector)>,
    pub changed: bool,
    pub has_horizontal: bool,
}
impl Operation for UpdateViewport {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        let previous = self.translation;
        let clip = self.clip;
        if let Some((bounds, translation)) = self.pending.take() {
            let bounds = Rectangle {
                x: bounds.x - self.translation.x,
                y: bounds.y - self.translation.y,
                ..bounds
            };
            // Out of view, it shows nothing, but where that is still decides
            // which rows are nearest.
            self.clip = Some(self.clip.map_or(bounds, |clip| {
                clip.intersection(&bounds)
                    .unwrap_or_else(|| Rectangle::new(clip.position(), Size::ZERO))
            }));
            self.translation += translation;
        }
        visit(self);
        self.translation = previous;
        self.clip = clip;
    }
    fn scrollable(
        &mut self,
        _: Option<&Id>,
        bounds: Rectangle,
        _: Rectangle,
        translation: Vector,
        _: &mut dyn operation::Scrollable,
    ) {
        self.pending = Some((bounds, translation));
    }
    fn custom(&mut self, _: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(skip) = state.downcast_mut::<SkipsFocusable>() {
            skip.0 = true;
            return;
        }
        if let Some(policy) = state.downcast_mut::<PlaceholderPolicy>() {
            policy.visit = false;
            return;
        }
        if let (Some(state), Some(viewport)) = (state.downcast_mut::<State>(), self.clip) {
            if state.axis == Axis::Horizontal {
                self.has_horizontal = true;
            }
            let (top, height) = match state.axis {
                Axis::Vertical => (
                    (viewport.y + self.translation.y - bounds.y).max(0.0),
                    viewport.height,
                ),
                Axis::Horizontal => (
                    (viewport.x + self.translation.x - bounds.x).max(0.0),
                    viewport.width,
                ),
            };
            let wanted = retained_range(&state.offsets, top, height, state.realized.clone());
            if wanted != state.realized {
                self.changed = true;
                operation::invalidate_layout();
            }
            state.observed = Some(Viewport {
                top,
                height,
                bottom: false,
            });
        }
    }
}

#[cfg(test)]
mod tests;
