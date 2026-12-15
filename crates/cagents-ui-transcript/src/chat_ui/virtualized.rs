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
#[cfg(any(test, feature = "test-support"))]
thread_local! { static CONSTRUCTED: Cell<usize> = const { Cell::new(0) }; }
#[cfg(any(test, feature = "test-support"))]
pub fn constructed_rows() -> usize {
    CONSTRUCTED.with(Cell::get)
}

static NEXT_COLUMN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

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
    /// Whether both name the same ranges of the same prepared outline.
    fn same(&self, other: &Self) -> bool {
        let source = match (&self.source, &other.source) {
            (Some(left), Some(right)) => std::sync::Arc::ptr_eq(left, right),
            (left, right) => left.is_none() && right.is_none(),
        };
        source && self.range == other.range && self.chunk == other.chunk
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

pub fn column<'a, Message: 'a>(
    rows: Vec<Row<'a, Message>>,
    window: Window,
) -> Element<'a, Message> {
    vertical(rows, window, None)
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
pub fn observed_column<'a, Message: 'a>(
    rows: Vec<Row<'a, Message>>,
    window: Window,
    before_redraw: impl Fn() + 'a,
    nearby: Option<fn(&mut dyn std::any::Any)>,
    after_redraw: impl Fn(&mut Shell<'_, Message>) + 'a,
) -> Element<'a, Message> {
    vertical(
        rows,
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

fn vertical<'a, Message: 'a>(
    rows: Vec<Row<'a, Message>>,
    window: Window,
    redraw: Option<Redraw<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Column {
        rows: Rows::Explicit(rows),
        window,
        revision: NEXT_COLUMN.fetch_add(1, Ordering::Relaxed),
        axis: Axis::Vertical,
        cross_estimate: 0.0,
        redraw,
    })
}

/// Horizontal virtualization preserves a physical code line/table row while
/// only instantiating cells near its horizontal native scroll viewport.
pub fn row<'a, Message: 'a>(
    rows: Vec<Row<'a, Message>>,
    height: f32,
    window: Window,
) -> Element<'a, Message> {
    Element::new(Column {
        rows: Rows::Explicit(rows),
        window,
        revision: NEXT_COLUMN.fetch_add(1, Ordering::Relaxed),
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
pub fn lines<'a, Message: 'a>(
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
        revision: NEXT_COLUMN.fetch_add(1, Ordering::Relaxed),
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

struct LineRows<'a, Message> {
    source: Lines,
    build: Box<dyn Fn(Range<usize>) -> Element<'a, Message> + 'a>,
    window: Range<usize>,
    mounted: Vec<Row<'a, Message>>,
}

enum Rows<'a, Message> {
    Explicit(Vec<Row<'a, Message>>),
    Lines(LineRows<'a, Message>),
}

impl<'a, Message: 'a> Rows<'a, Message> {
    fn mount(&mut self, window: Range<usize>) {
        let Self::Lines(lines) = self else {
            return;
        };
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

    fn slice_mut(&mut self) -> (&mut [Row<'a, Message>], usize) {
        match self {
            Self::Explicit(rows) => (rows, 0),
            Self::Lines(lines) => (&mut lines.mounted, lines.window.start),
        }
    }
}

impl<'a, Message> std::ops::Index<usize> for Rows<'a, Message> {
    type Output = Row<'a, Message>;

    fn index(&self, index: usize) -> &Self::Output {
        match self {
            Self::Explicit(rows) => &rows[index],
            Self::Lines(lines) => &lines.mounted[index - lines.window.start],
        }
    }
}

impl<Message> std::ops::IndexMut<usize> for Rows<'_, Message> {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        match self {
            Self::Explicit(rows) => &mut rows[index],
            Self::Lines(lines) => &mut lines.mounted[index - lines.window.start],
        }
    }
}

struct Column<'a, Message> {
    axis: Axis,
    cross_estimate: f32,
    redraw: Option<Redraw<'a, Message>>,
    revision: u64,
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
    fn for_row<Message>(&self, row: &Row<'_, Message>) -> f32 {
        self.with_estimate(row.revision, row.estimate)
    }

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
}

/// What a row last gave the column's indexes, so a column rebuilt with the
/// same rows corrects only the offsets of rows that changed.
struct Shape {
    key: u64,
    anchor: bool,
    aliases: Vec<Id>,
    logical: Option<LogicalRange>,
    descendants: LogicalRanges,
    revision: u64,
    estimate: f32,
}
impl Shape {
    fn of<Message>(row: &Row<'_, Message>) -> Self {
        Self {
            key: row.key,
            anchor: row.anchor,
            aliases: row.aliases.clone(),
            logical: row.logical.clone(),
            descendants: row.descendants.clone(),
            revision: row.revision,
            estimate: row.estimate,
        }
    }
    /// Whether `row` holds the same place in every index but the offsets.
    fn indexes<Message>(&self, row: &Row<'_, Message>) -> bool {
        self.key == row.key
            && self.anchor == row.anchor
            && self.aliases == row.aliases
            && self.logical == row.logical
            && self.descendants.same(&row.descendants)
    }
}

type LogicalIndex = HashMap<u64, Vec<(std::ops::Range<usize>, usize, bool)>>;

#[derive(Default)]
struct State {
    axis: Axis,
    constraint: f32,
    heights: HashMap<u64, Height>,
    cross_extents: std::collections::BTreeMap<u32, usize>,
    mounted: Vec<(usize, u64)>,
    // The exact last layout window, including an empty insertion point.
    realized: std::ops::Range<usize>,
    offsets: PrefixSums,
    descriptors: u64,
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
    fn prepare_rows<Message>(
        &mut self,
        rows: &[Row<'_, Message>],
        revision: u64,
        constraint_changed: bool,
    ) {
        let switched = self.lines.take().is_some();
        // A transcript builds its column again for every frame, mostly with
        // the same rows: a streaming answer changes one row's revision.
        // Rebuilding every index for that is work in the length of the
        // transcript on every frame, so only a changed row is corrected.
        let reshaped = switched
            || self.descriptors != revision
                && (self.shapes.len() != rows.len()
                    || !rows
                        .iter()
                        .zip(&self.shapes)
                        .all(|(row, shape)| shape.indexes(row)));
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
                        PrefixSums::new(rows.iter().map(|row| row.estimate.max(0.0)).collect());
                } else {
                    for key in measured.into_keys() {
                        let index = self.positions[&key];
                        self.offsets.set(index, rows[index].estimate.max(0.0));
                    }
                }
            }
        }
        if !reshaped && self.descriptors != revision {
            for (index, (row, shape)) in rows.iter().zip(&mut self.shapes).enumerate() {
                if shape.revision != row.revision || shape.estimate != row.estimate {
                    shape.revision = row.revision;
                    shape.estimate = row.estimate;
                    self.offsets.set(
                        index,
                        self.heights
                            .get(&row.key)
                            .map_or(row.estimate, |height| height.for_row(row))
                            .max(0.0),
                    );
                }
            }
            self.descriptors = revision;
        }
        if reshaped {
            #[cfg(test)]
            REINDEXES.with(|count| count.set(count.get() + 1));
            self.shapes = rows.iter().map(Shape::of).collect();
            self.positions = rows
                .iter()
                .enumerate()
                .map(|(index, row)| (row.key, index))
                .collect();
            self.aliases.clear();
            self.aliased.clear();
            for (index, row) in rows
                .iter()
                .enumerate()
                .filter(|(_, row)| !row.aliases.is_empty())
            {
                self.aliased.push(index);
                for id in &row.aliases {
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
                        self.heights
                            .get(&row.key)
                            .map_or(row.estimate, |height| height.for_row(row))
                            .max(0.0)
                    })
                    .collect(),
            );
            self.descriptors = revision;
        }
    }

    fn prepare_lines(&mut self, lines: &Lines, revision: u64, constraint_changed: bool) {
        if !constraint_changed && self.descriptors == revision {
            return;
        }
        let previous = self.lines.replace(lines.clone());
        self.descriptors = revision;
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

fn visible(offsets: &PrefixSums, top: f32, height: f32) -> std::ops::Range<usize> {
    let count = offsets.len();
    let first = offsets
        .partition_point(|offset| offset < top - OVERSCAN)
        .saturating_sub(1)
        .min(count);
    let end = offsets
        .partition_point(|offset| offset <= top + height + OVERSCAN)
        .min(count);
    first..end.max(first)
}

impl<'a, Message: 'a> Widget<Message, cosmic::Theme, cosmic::Renderer> for Column<'a, Message> {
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
        let constraint_changed = state.constraint != constraint || state.axis != self.axis;
        state.axis = self.axis;
        state.constraint = constraint;
        match &self.rows {
            Rows::Explicit(rows) => {
                state.prepare_rows(rows, self.revision, constraint_changed);
            }
            Rows::Lines(lines) => {
                state.prepare_lines(&lines.source, self.revision, constraint_changed);
            }
        }
        let mut nodes = Vec::new();
        for _ in 0..3 {
            let total = state.offsets.total();
            let viewport = state.observed.or(self.window.get()).unwrap_or(Viewport {
                top: 0.0,
                height: 800.0,
                bottom: self.axis == Axis::Vertical,
            });
            let top = if viewport.bottom {
                (total - viewport.height).max(0.0)
            } else {
                viewport.top
            };
            let range = visible(&state.offsets, top, viewport.height);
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
            let mut previous: HashMap<_, _> = state
                .mounted
                .drain(..)
                .zip(std::mem::take(&mut tree.children))
                .map(|((_, key), tree)| (key, tree))
                .collect();
            nodes.clear();
            let mut changed = false;
            for index in range {
                let row = &mut self.rows[index];
                let key = row.key;
                let revision = row.revision;
                let estimate = row.estimate;
                let element = row.element();
                let mut child = previous
                    .remove(&key)
                    .unwrap_or_else(|| Tree::new(&*element));
                child.diff(element.as_widget_mut());
                let child_max = match self.axis {
                    Axis::Vertical => Size::new(limits.max().width, f32::INFINITY),
                    Axis::Horizontal => Size::new(f32::INFINITY, f32::INFINITY),
                };
                let mut node = element.as_widget_mut().layout(
                    &mut child,
                    renderer,
                    // Match an intrinsic iced Column/Row: fluid descendants
                    // shrink on unbounded axes. Activity rails inherit Fill
                    // height, so discarding this compression makes them grow
                    // to infinity when a Find-expanded tool has no height cap.
                    &layout::Limits::with_compression(
                        Size::ZERO,
                        child_max,
                        Size::new(
                            limits.compression().width || !child_max.width.is_finite(),
                            true,
                        ),
                    ),
                );
                let height = self.axis.main(node.size());
                changed |= (height - state.offsets.height(index)).abs() > 0.5;
                let cross = self.axis.cross(node.size()).max(0.0);
                if let Some(previous) = state.heights.insert(
                    key,
                    Height {
                        revision,
                        height,
                        estimate,
                        cross,
                    },
                ) && let Some(count) = state.cross_extents.get_mut(&previous.cross.to_bits())
                {
                    *count -= 1;
                    if *count == 0 {
                        state.cross_extents.remove(&previous.cross.to_bits());
                    }
                }
                *state.cross_extents.entry(cross.to_bits()).or_default() += 1;
                state.offsets.set(index, height);
                node.move_to_mut(self.axis.point(state.offsets.prefix(index)));
                nodes.push(node);
                tree.children.push(child);
                state.mounted.push((index, key));
            }
            // Reusable descriptors retain logical sources, never visited
            // widget elements or styled fragments once their tree is evicted.
            if let Rows::Explicit(rows) = &mut self.rows {
                for key in previous.keys() {
                    if let Some(index) = state.positions.get(key) {
                        let row = &mut rows[*index];
                        if !matches!(row.source, Source::Once(_)) {
                            row.content = None;
                        }
                    }
                }
            }
            if !changed {
                break;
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
            .map_or(0.0, |(bits, _)| f32::from_bits(*bits));
        let cross = match self.axis {
            Axis::Vertical if limits.max().width.is_finite() => width,
            Axis::Vertical => measured_cross,
            Axis::Horizontal => measured_cross.max(width),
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
        let (indexes, wanted) = match (placeholders.visit, placeholders.wanted.as_ref()) {
            (true, _) => (state.aliased.as_slice(), None),
            (false, Some(id)) => (
                state.aliases.get(id).map(Vec::as_slice).unwrap_or_default(),
                Some(id),
            ),
            (false, None) => (&[][..], None),
        };
        for &index in indexes {
            let row = &self.rows[index];
            let start = state.offsets.prefix(index);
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
                for id in &row.aliases {
                    operation.container(Some(id), bounds);
                }
            }
        }
        operation.traverse(&mut |operation| {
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
        for (((index, _), child), child_layout) in state
            .mounted
            .iter()
            .zip(&mut tree.children)
            .zip(layout.children())
        {
            if child_layout.bounds().intersection(viewport).is_some() {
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
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &cosmic::Renderer,
    ) -> mouse::Interaction {
        let state = tree.state.downcast_ref::<State>();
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
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>> {
        let state = tree.state.downcast_ref::<State>();
        let mut overlays = Vec::new();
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
        (!overlays.is_empty()).then(|| overlay::Group::with_children(overlays).overlay())
    }
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        let state = tree.state.downcast_ref::<State>();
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
    touches: usize,
    exchanges: Vec<usize>,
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
            self.clip = Some(self.clip.map_or(bounds, |clip| {
                clip.intersection(&bounds).unwrap_or_default()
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
        if let Some(policy) = state.downcast_mut::<PlaceholderPolicy>() {
            policy.visit = false;
            return;
        }
        if let Some(invalidation) = state.downcast_mut::<retained::LayoutInvalidation>() {
            match invalidation {
                retained::LayoutInvalidation::Enter => self.exchanges.push(self.touches),
                retained::LayoutInvalidation::Exit { changed } => {
                    *changed = self
                        .exchanges
                        .pop()
                        .is_some_and(|before| before != self.touches)
                }
            }
            return;
        }
        if let (Some(state), Some(viewport)) = (state.downcast_mut::<State>(), self.clip) {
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
            let wanted = visible(&state.offsets, top, height);
            if wanted != state.realized {
                self.changed = true;
                self.touches += 1;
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
mod tests {
    use super::*;
    use std::{cell::Cell, rc::Rc, sync::Arc};

    type Message = ();

    #[derive(Default)]
    struct Placeholders(HashMap<Id, Rectangle>);

    impl Operation for Placeholders {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
            if let Some(policy) = state.downcast_mut::<PlaceholderPolicy>() {
                policy.visit = true;
            }
        }
        fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
            if let Some(id) = id {
                self.0.insert(id.clone(), bounds);
            }
        }
    }

    #[test]
    fn code_lines_mount_only_the_viewport_and_find_uses_unmounted_source_ranges() {
        const COUNT: usize = 6_000;
        const IDENTITY: u64 = 70;
        const START: usize = 8;
        const ESTIMATE: f32 = 20.0;
        let line = "α\r\n";
        let text = line.repeat(COUNT);
        let ranges = LineRanges::new(&text);
        assert_eq!(ranges.len(), COUNT);
        assert_eq!(&text[ranges.range(0)], line);
        assert_eq!(ranges.row_at(text.len()), Some(COUNT - 1));
        let calls = Cell::new(0);
        let mut column = lines::<Message>(
            ranges.clone(),
            1,
            ESTIMATE,
            Some((IDENTITY, START)),
            |range| {
                calls.set(calls.get() + 1);
                let (width, height) = if range.start == 0 {
                    (400.0, 35.0)
                } else {
                    (20.0, ESTIMATE)
                };
                widget::Space::new().width(width).height(height).into()
            },
        );
        let mut tree = Tree::new(&column);
        assert_eq!(calls.get(), 0);
        tree.state.downcast_mut::<State>().observed = Some(Viewport {
            top: 0.0,
            height: 400.0,
            bottom: false,
        });
        let renderer = crate::tests::headless_renderer();
        let limits = layout::Limits::new(Size::ZERO, Size::new(f32::INFINITY, f32::INFINITY));
        let first = column.as_widget_mut().layout(&mut tree, &renderer, &limits);
        let initial_calls = calls.get();
        assert!(initial_calls > 0 && initial_calls < 60);
        let state = tree.state.downcast_ref::<State>();
        assert!(
            state.shapes.is_empty(),
            "the first layout must not build one descriptor per source line"
        );
        assert!(state.positions.is_empty());
        assert_eq!(state.heights.len(), initial_calls);
        let PrefixSums::Uniform {
            values,
            tree: corrections,
            ..
        } = &state.offsets
        else {
            panic!("every untouched line must use the common estimate");
        };
        assert_eq!(values.len(), 1, "only the tall line differs");
        assert!(
            corrections.len() < 16,
            "the height index stores sparse corrections"
        );
        let anchor = state.mounted[0].1;
        let bounds = Rectangle::new(Point::ORIGIN, first.size());
        let target_line = 4_800;
        let target_anchor = state
            .lines
            .as_ref()
            .unwrap()
            .key(ranges.range(target_line).start);
        let target = ranges.range(target_line).start + START;
        let (destination, priority) = logical_bounds(state, bounds, IDENTITY, target).unwrap();
        assert_eq!(priority, 1);
        assert_eq!(destination.y, ESTIMATE * target_line as f32 + 15.0);
        assert_eq!(calls.get(), initial_calls);
        assert!(logical_bounds(state, bounds, IDENTITY, START - 1).is_none());
        let state = tree.state.downcast_mut::<State>();
        let anchors = anchor_points(state, bounds, &HashSet::from([target_anchor]));
        assert!(
            anchors
                .iter()
                .any(|&(key, rectangle, mounted)| key == target_anchor
                    && rectangle.y == destination.y
                    && !mounted)
        );
        assert_eq!(calls.get(), initial_calls);

        tree.state.downcast_mut::<State>().observed = Some(Viewport {
            top: destination.y,
            height: 400.0,
            bottom: false,
        });
        let next = column.as_widget_mut().layout(&mut tree, &renderer, &limits);
        let state = tree.state.downcast_mut::<State>();
        assert!(state.realized.contains(&target_line));
        assert!(calls.get() - initial_calls < 100);
        assert_eq!(
            next.size(),
            first.size(),
            "eviction keeps horizontal extent"
        );
        let old = anchor_points(state, bounds, &HashSet::from([anchor]));
        assert!(old.iter().any(|&(key, rectangle, mounted)| key == anchor
            && rectangle.height == 35.0
            && !mounted));
        let (end, _) = logical_bounds(state, bounds, IDENTITY, START + text.len()).unwrap();
        assert_eq!(end.y, next.size().height);
    }

    #[test]
    fn only_explicit_navigation_reads_offscreen_alias_bounds() {
        struct Probe {
            wanted: Option<Id>,
            seen: Vec<(Id, Rectangle)>,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
                if let Some(policy) = state.downcast_mut::<PlaceholderPolicy>() {
                    policy.wanted = self.wanted.clone();
                }
            }
            fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
                if let Some(id) = id {
                    self.seen.push((id.clone(), bounds));
                }
            }
        }
        let ids: Vec<_> = (0..1000).map(|_| Id::unique()).collect();
        let rows = ids
            .iter()
            .enumerate()
            .map(|(index, id)| {
                Row::new(index as u64 + 1, 0, 20.0, Some(id.clone()), || {
                    widget::Space::new().height(20.0).into()
                })
            })
            .collect();
        let viewport = Rc::new(Cell::new(Some(Viewport {
            top: 0.0,
            height: 400.0,
            bottom: false,
        })));
        let mut column = column(rows, viewport);
        let renderer = crate::tests::headless_renderer();
        let mut tree = Tree::new(&column);
        let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
        let node = column.as_widget_mut().layout(&mut tree, &renderer, &limits);
        let mut full = Placeholders::default();
        column
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut full);
        assert_eq!(full.0.len(), 1_000);
        let run = |column: &mut Element<'_, Message>, tree: &mut Tree, wanted: Option<Id>| {
            let mut probe = Probe {
                wanted,
                seen: Vec::new(),
            };
            column
                .as_widget_mut()
                .operate(tree, Layout::new(&node), &renderer, &mut probe);
            probe.seen
        };
        assert!(run(&mut column, &mut tree, None).is_empty());
        let result = run(&mut column, &mut tree, Some(ids[900].clone()));
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0, ids[900]);
        assert_eq!(result[0].1.y, 18_000.0);
    }

    #[test]
    fn empty_virtual_windows_settle_and_reenter_after_native_scroll() {
        fn reader(axis: Axis, count: usize, reverse: bool, id: Id) -> Element<'static, Message> {
            let rows = (0..count)
                .map(|at| {
                    let index = if reverse { count - at - 1 } else { at };
                    Row::new(index as u64 + 1, 1, 20.0, None, move || {
                        widget::Space::new().width(20.0).height(20.0).into()
                    })
                })
                .collect();
            let (body, direction): (Element<'static, Message>, _) = match axis {
                Axis::Vertical => (
                    widget::column::with_children(vec![
                        column(rows, Default::default()),
                        widget::Space::new().height(100_000.0).into(),
                    ])
                    .into(),
                    iced::widget::scrollable::Direction::Vertical(Default::default()),
                ),
                Axis::Horizontal => (
                    widget::row::with_children(vec![
                        row(rows, 20.0, Default::default()),
                        widget::Space::new().width(100_000.0).into(),
                    ])
                    .into(),
                    iced::widget::scrollable::Direction::Horizontal(Default::default()),
                ),
            };
            widget::scrollable(body)
                .id(id)
                .direction(direction)
                .anchor_bottom()
                .anchor_right()
                .width(600.0)
                .height(400.0)
                .into()
        }
        #[derive(Default)]
        struct Probe(Option<(std::ops::Range<usize>, usize, usize, Option<usize>)>);
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn custom(&mut self, _: Option<&Id>, _: Rectangle, value: &mut dyn std::any::Any) {
                if let Some(policy) = value.downcast_mut::<PlaceholderPolicy>() {
                    policy.visit = false;
                }
                if let Some(state) = value.downcast_ref::<State>() {
                    self.0 = Some((
                        state.realized.clone(),
                        state.mounted.len(),
                        state.positions.len(),
                        state
                            .positions
                            .get(&(state.positions.len() as u64))
                            .copied(),
                    ));
                }
            }
        }
        let renderer = crate::tests::headless_renderer();
        for axis in [Axis::Vertical, Axis::Horizontal] {
            let id = Id::unique();
            let mut element = reader(axis, 300, false, id.clone());
            let mut tree = Tree::new(&element);
            let mut limits = layout::Limits::new(Size::ZERO, Size::new(600.0, 400.0));
            let mut node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let mut initial = UpdateViewport::default();
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut initial);
            assert!(
                initial.changed,
                "the actual native end viewport first evicts the old mounted rows"
            );
            node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            for _ in 0..8 {
                let mut observation = UpdateViewport::default();
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut observation,
                );
                assert!(
                    !observation.changed && observation.touches == 0,
                    "an empty realized window does not request another layout"
                );
                let mut probe = Probe::default();
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut probe,
                );
                assert_eq!(probe.0, Some((300..300, 0, 300, Some(299))));
            }
            // Native reentry must still request and mount the newly visible rows.
            let mut home = operation::scrollable::scroll_to::<()>(
                id.clone(),
                operation::scrollable::AbsoluteOffset {
                    x: Some(f32::MAX),
                    y: Some(f32::MAX),
                },
            );
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut home);
            let mut reenter = UpdateViewport::default();
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut reenter);
            assert!(
                reenter.changed,
                "native reentry realizes a different row window"
            );
            node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let mut probe = Probe::default();
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut probe);
            assert!(
                probe
                    .0
                    .is_some_and(|(range, mounted, count, _)| range.start == 0
                        && mounted > 0
                        && count == 300)
            );
            // A new descriptor count/order and width must invalidate the old indices.
            element = reader(axis, 301, true, id);
            tree.diff(element.as_widget_mut());
            limits = layout::Limits::new(Size::ZERO, Size::new(500.0, 400.0));
            node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let mut probe = Probe::default();
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut probe);
            assert!(probe.0.is_some_and(|(_, mounted, count, last)| mounted > 0
                && count == 301
                && last == Some(0)));
        }
    }

    /// A transcript builds its column again for every frame. Rebuilt with the
    /// same rows, it corrects the offsets of the rows that changed; with
    /// different rows, it indexes them again. Either way an offscreen row's
    /// placeholder sits where the rows above it end.
    #[test]
    fn a_column_rebuilt_each_frame_keeps_offsets_exact() {
        let renderer = crate::tests::headless_renderer();
        let window = Rc::new(Cell::new(Some(Viewport {
            top: 0.0,
            height: 100.0,
            bottom: false,
        })));
        let build = |rows: &[(u64, f32)]| {
            column(
                rows.iter()
                    .map(|&(key, height)| {
                        Row::<Message>::new(
                            key,
                            u64::from(height.to_bits()),
                            height,
                            Some(Id::from(format!("row-{key}"))),
                            move || widget::Space::new().height(height).into(),
                        )
                    })
                    .collect(),
                window.clone(),
            )
        };
        let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
        let mut rows: Vec<(u64, f32)> = (1..=200)
            .map(|key| (key, 20.0 + (key % 3) as f32))
            .collect();
        let mut tree = Tree::new(build(&rows));
        let reindexes = || REINDEXES.with(Cell::get);
        let mut check = |rows: &[(u64, f32)]| {
            let mut element = build(rows);
            tree.diff(element.as_widget_mut());
            let node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let mut placeholders = Placeholders::default();
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut placeholders,
            );
            let mut top = 0.0;
            for &(key, height) in rows {
                let bounds = placeholders.0[&Id::from(format!("row-{key}"))];
                assert_eq!((bounds.y, bounds.height), (top, height), "row {key}");
                top += height;
            }
            assert_eq!(node.size().height, top);
        };
        check(&rows);
        let indexed = reindexes();
        check(&rows);
        // An offscreen row grows, then a mounted one, and the column only
        // corrects their offsets.
        rows[150].1 = 64.0;
        check(&rows);
        rows[1].1 = 48.0;
        check(&rows);
        assert_eq!(reindexes(), indexed, "the same rows keep their indexes");
        // Earlier history arrives above, and a row leaves.
        rows.insert(0, (999, 33.0));
        rows.remove(120);
        check(&rows);
        assert_eq!(reindexes(), indexed + 1, "new rows are indexed again");
    }

    /// A row measured while mounted, then changed while offscreen, keeps
    /// its measured height adjusted by how its estimate changed, as a full
    /// reindex would place it.
    #[test]
    fn a_measured_row_changed_offscreen_keeps_its_measured_height() {
        let renderer = crate::tests::headless_renderer();
        let window = Rc::new(Cell::new(Some(Viewport {
            top: 0.0,
            height: 100.0,
            bottom: false,
        })));
        // Row 3 is drawn 50 tall against an estimate of 20.
        let build = |revision: u64, estimate: f32| {
            column(
                (1..=200u64)
                    .map(|key| {
                        let (revision, estimate, drawn) = match key {
                            3 => (revision, estimate, 50.0),
                            _ => (0, 20.0, 20.0),
                        };
                        Row::<Message>::new(
                            key,
                            revision,
                            estimate,
                            Some(Id::from(format!("row-{key}"))),
                            move || widget::Space::new().height(drawn).into(),
                        )
                    })
                    .collect(),
                window.clone(),
            )
        };
        let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
        let mut tree = Tree::new(build(1, 20.0));
        let mut placed = |revision: u64, estimate: f32| {
            let mut element = build(revision, estimate);
            tree.diff(element.as_widget_mut());
            let node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let mut placeholders = Placeholders::default();
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut placeholders,
            );
            let bounds = |key: u64| placeholders.0[&Id::from(format!("row-{key}"))];
            (bounds(3).height, bounds(4).y, node.size().height)
        };
        assert_eq!(placed(1, 20.0), (50.0, 90.0, 199.0 * 20.0 + 50.0));
        window.set(Some(Viewport {
            top: 3_000.0,
            height: 100.0,
            bottom: false,
        }));
        assert_eq!(placed(1, 20.0), (50.0, 90.0, 199.0 * 20.0 + 50.0));
        let indexed = REINDEXES.with(Cell::get);
        assert_eq!(placed(2, 26.0), (56.0, 96.0, 199.0 * 20.0 + 56.0));
        assert_eq!(REINDEXES.with(Cell::get), indexed);
    }

    #[test]
    fn measured_height_index_matches_flat_offsets_after_sparse_corrections() {
        let mut values: Vec<_> = (0..10000).map(|at| (at % 17) as f32).collect();
        let mut index = PrefixSums::new(values.clone());
        for at in (0..values.len()).step_by(97) {
            values[at] += 19.5;
            index.set(at, values[at]);
        }
        let mut offsets = vec![0.0];
        for height in values {
            offsets.push(offsets.last().unwrap() + height);
        }
        for (at, expected) in offsets.iter().enumerate() {
            assert_eq!(index.prefix(at), *expected);
        }
        for top in [0.0, 1000.0, 10000.0, index.total()] {
            assert_eq!(
                index.partition_point(|offset| offset < top),
                offsets.partition_point(|offset| *offset < top)
            );
            assert_eq!(
                index.partition_point(|offset| offset <= top),
                offsets.partition_point(|offset| *offset <= top)
            );
        }
    }

    #[test]
    fn intrinsic_rows_keep_fill_height_activity_rails_finite_in_an_unbounded_parent() {
        fn activity() -> Element<'static, Message> {
            widget::row::with_children(vec![
                widget::container(widget::Space::new().height(Length::Fill))
                    .width(1)
                    .height(Length::Fill)
                    .into(),
                widget::column::with_children(vec![
                    widget::Space::new().height(25).width(100).into(),
                    widget::Space::new().height(40).width(100).into(),
                ])
                .into(),
            ])
            .into()
        }
        let renderer = crate::tests::headless_renderer();
        let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
        let mut ordinary: Element<'_, Message> = widget::column::with_children(vec![activity()])
            .width(Length::Fill)
            .height(Length::Shrink)
            .into();
        let mut tree = Tree::new(&ordinary);
        let expected = ordinary
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert!(expected.size().height.is_finite());
        let mut virtualized = column(
            vec![Row::new(1, 1, 65.0, None, activity)],
            Default::default(),
        );
        let mut tree = Tree::new(&virtualized);
        let actual = virtualized
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert!(
            actual.size().height.is_finite(),
            "intrinsic virtual rows must not expand activity rails to infinite height"
        );
        assert_eq!(
            actual.size(),
            expected.size(),
            "same finite native intrinsic layout"
        );
    }

    #[test]
    fn logical_navigation_uses_only_descriptor_offsets_until_a_chunk_is_mounted() {
        let logical = |bytes| {
            Shape::of(&{
                let mut row = Row::<Message>::space(0, 0, 0.0);
                row.logical = Some(LogicalRange {
                    identity: 42,
                    bytes,
                    chunk: true,
                });
                row
            })
        };
        let state = State {
            offsets: PrefixSums::new(vec![1000.0, 500.0]),
            shapes: vec![logical(0..100), logical(100..200)],
            ..Default::default()
        };
        let bounds = Rectangle::new(Point::new(10.0, 20.0), Size::new(720.0, 1500.0));
        let (first, stage) = logical_bounds(&state, bounds, 42, 50).unwrap();
        assert_eq!((first.y, stage), (520.0, 2));
        assert_eq!(logical_bounds(&state, bounds, 42, 100).unwrap().0.y, 1020.0);
        assert_eq!(logical_bounds(&state, bounds, 42, 200).unwrap().0.y, 1520.0);
        assert!(logical_bounds(&state, bounds, 42, 201).is_none());
        assert!(logical_bounds(&state, bounds, 43, 50).is_none());
        assert!(
            state.mounted.is_empty(),
            "no offscreen row was instantiated"
        );
    }

    #[test]
    fn resizing_keeps_offscreen_indexes_and_invalidates_old_measurements() {
        let renderer = crate::tests::headless_renderer();
        let window = Rc::new(Cell::new(Some(Viewport {
            top: 0.0,
            height: 100.0,
            bottom: false,
        })));
        let offscreen_alias = Id::unique();
        let build = |identity| {
            let mut rows: Vec<_> = (0..1000).map(|key| Row::space(key, 0, 20.0)).collect();
            rows[0] = Row::new(0, 0, 20.0, None, || {
                widget::Space::new().height(80.0).into()
            });
            rows[800].aliases.push(offscreen_alias.clone());
            rows[800].logical = Some(LogicalRange {
                identity,
                bytes: 0..20,
                chunk: false,
            });
            column(rows, window.clone())
        };
        let render = |tree: &mut Tree, element: &mut Element<'_, Message>, width| {
            tree.diff(element.as_widget_mut());
            element.as_widget_mut().layout(
                tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(width, f32::INFINITY)),
            )
        };
        let mut element = build(42);
        let mut tree = Tree::new(&element);
        let first = render(&mut tree, &mut element, 600.0);
        let state = tree.state.downcast_ref::<State>();
        assert_eq!(first.size().height, 20_060.0);
        assert!(
            state.logical.get().is_none(),
            "layout does not index Find ranges"
        );
        let index_count = REINDEXES.with(Cell::get);
        assert_eq!(
            logical_bounds(state, first.bounds(), 42, 10).unwrap().0.y,
            16_070.0,
        );

        window.set(Some(Viewport {
            top: 8000.0,
            height: 100.0,
            bottom: false,
        }));
        let second = render(&mut tree, &mut element, 480.0);
        let state = tree.state.downcast_ref::<State>();
        assert_eq!(REINDEXES.with(Cell::get), index_count);
        assert!(
            state.logical.get().is_some(),
            "resizing preserves the Find index"
        );
        assert_eq!(state.aliases[&offscreen_alias], vec![800]);
        assert_eq!(second.size().height, 20_000.0);
        assert_eq!(
            logical_bounds(state, second.bounds(), 42, 10).unwrap().0.y,
            16_010.0,
        );

        let third = render(&mut tree, &mut build(43), 480.0);
        let state = tree.state.downcast_ref::<State>();
        assert_eq!(REINDEXES.with(Cell::get), index_count + 1);
        assert!(state.logical.get().is_none());
        assert!(logical_bounds(state, third.bounds(), 42, 10).is_none());
        assert!(logical_bounds(state, third.bounds(), 43, 10).is_some());
    }

    #[test]
    fn evicted_reusable_rows_release_element_owners_and_can_mount_again() {
        struct Lease {
            _owner: Arc<()>,
        }
        impl Widget<Message, cosmic::Theme, cosmic::Renderer> for Lease {
            fn size(&self) -> Size<Length> {
                Size::new(Length::Fill, Length::Fixed(20.0))
            }
            fn layout(
                &mut self,
                _: &mut Tree,
                _: &cosmic::Renderer,
                limits: &layout::Limits,
            ) -> layout::Node {
                layout::Node::new(Size::new(limits.max().width, 20.0))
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
        let renderer = crate::tests::headless_renderer();
        let owners = Rc::new(std::cell::RefCell::new(Vec::new()));
        let window = Rc::new(Cell::new(Some(Viewport {
            top: 0.0,
            height: 600.0,
            bottom: false,
        })));
        let mut element = column(
            (0..10000)
                .map(|index| {
                    let owners = owners.clone();
                    Row::new(index, 0, 20.0, None, move || {
                        let owner = Arc::new(());
                        owners.borrow_mut().push(Arc::downgrade(&owner));
                        Element::new(Lease { _owner: owner })
                    })
                })
                .collect(),
            window.clone(),
        );
        let mut tree = Tree::new(&element);
        let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let first = owners.borrow().clone();
        assert!(first.iter().all(|owner| owner.upgrade().is_some()));
        window.set(Some(Viewport {
            top: 100000.0,
            height: 600.0,
            bottom: false,
        }));
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert!(
            first.iter().all(|owner| owner.upgrade().is_none()),
            "eviction must drop Element as well as Tree"
        );
        window.set(Some(Viewport {
            top: 0.0,
            height: 600.0,
            bottom: false,
        }));
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert!(
            owners
                .borrow()
                .iter()
                .filter(|owner| owner.upgrade().is_some())
                .count()
                <= 92
        );
    }

    #[test]
    fn only_viewport_rows_are_instantiated_and_evicted_trees_are_released() {
        let renderer = crate::tests::headless_renderer();
        let built = Rc::new(Cell::new(0));
        let window = Rc::new(Cell::new(Some(Viewport {
            top: 40000.0,
            height: 600.0,
            bottom: false,
        })));
        let mut element = column(
            (0..10000)
                .map(|index| {
                    let built = built.clone();
                    Row::<Message>::new(index, 0, 20.0, None, move || {
                        built.set(built.get() + 1);
                        widget::Space::new().height(20).width(Length::Fill).into()
                    })
                })
                .collect(),
            window.clone(),
        );
        let mut tree = Tree::new(&element);
        let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(node.size().height, 200000.0);
        assert!(
            built.get() <= 92,
            "only viewport + overscan rows may be built"
        );
        assert!(tree.children.len() <= 92);
        let before = built.get();
        window.set(Some(Viewport {
            top: 100000.0,
            height: 600.0,
            bottom: false,
        }));
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert!(built.get() - before <= 92);
        assert!(
            tree.children.len() <= 92,
            "old shaping/widget state is evicted"
        );
    }
}
