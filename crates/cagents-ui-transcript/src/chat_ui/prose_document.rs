//! Immutable publication roots shared by UI factories without cloning subtrees.
//!
//! Renderer roots use Rc and stay on the UI thread. At their final release
//! the raw Send graph goes to the root's [`Retire`] function, such as a
//! reclaimer on another thread.
use super::{image_preview, markdown, syntax_fences, virtualized};
use crate::design;
use cosmic::iced;
use imbl::Vector;
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

/// A shorter fence can be shaped as one paragraph.
pub const INLINE_CODE_BYTES: usize = 2048;

/// Aggregate layout inputs are prepared with the immutable graph, never
/// discovered by recursively materializing short UI paragraphs.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Stats {
    pub bytes: usize,
    leaves: usize,
    nodes: usize,
    prose_bytes: usize,
    prose_rows: usize,
    code_rows: usize,
    blocks: usize,
    /// Local images, each estimated as tall as the tallest preview.
    previews: usize,
}
impl Stats {
    pub fn inline(self) -> bool {
        self.bytes <= 4096 && self.nodes <= 16
    }
    fn vertical(&mut self, other: Self) {
        self.bytes = self.bytes.saturating_add(other.bytes);
        self.leaves = self.leaves.saturating_add(other.leaves);
        self.nodes = self.nodes.saturating_add(other.nodes);
        self.prose_bytes = self.prose_bytes.saturating_add(other.prose_bytes);
        self.prose_rows = self.prose_rows.saturating_add(other.prose_rows);
        self.code_rows = self.code_rows.saturating_add(other.code_rows);
        self.blocks = self.blocks.saturating_add(other.blocks);
        self.previews = self.previews.saturating_add(other.previews);
    }
    fn horizontal(&mut self, other: Self) {
        self.bytes = self.bytes.saturating_add(other.bytes);
        self.leaves = self.leaves.saturating_add(other.leaves);
        self.nodes = self.nodes.saturating_add(other.nodes);
        self.prose_bytes = self.prose_bytes.max(other.prose_bytes);
        self.prose_rows = self.prose_rows.max(other.prose_rows);
        self.code_rows = self.code_rows.max(other.code_rows);
        self.blocks = self.blocks.max(other.blocks);
        self.previews = self.previews.max(other.previews);
    }
    pub fn estimate(self, settings: markdown::Settings) -> f32 {
        let prose_line = iced::widget::text::LineHeight::default()
            .to_absolute(settings.text_size)
            .0 as f64;
        let code_line = iced::widget::text::LineHeight::default()
            .to_absolute(settings.code_size)
            .0 as f64;
        let wrapped = (self.prose_bytes as f64 * settings.text_size.0 as f64 * 0.5
            / design::READABLE_MEASURE as f64)
            .ceil();
        let rows = (self.prose_rows as f64).max(wrapped);
        let value = rows * prose_line
            + self.code_rows as f64 * code_line
            + self.previews as f64 * image_preview::MAX_HEIGHT as f64
            + self.blocks.saturating_sub(1) as f64 * settings.spacing.0 as f64;
        // Estimates never become glyph/source authority. Bound the arithmetic
        // so an extreme recipe cannot publish NaN/Infinity into prefix sums.
        if value.is_finite() {
            // Unlike `clamp`, `min` then `max` turn a NaN line height into a
            // bound rather than panicking on it.
            #[allow(clippy::manual_clamp)]
            let floor = prose_line.min(1.0).max(0.0);
            value.clamp(floor, 1.0e12) as f32
        } else {
            1.0e12
        }
    }
}
#[derive(Default)]
struct Metadata {
    stats: Stats,
    /// A hash of everything the node draws, its children included, so a
    /// block or row can be kept while a reparse gives it the same content.
    /// A streaming answer changes its last block; its other blocks keep
    /// theirs (#7161).
    fingerprint: u64,
    /// The [`syntax_fences::fence_key`] of a fenced block, which finds its
    /// highlighting.
    fence: Option<u64>,
    outline: std::ops::Range<usize>,
    children: Vec<Metadata>,
    code_lines: Option<virtualized::LineRanges>,
    /// A table's columns, measured with it so a view sizes them without
    /// reading every cell's text.
    columns: Box<[Measure]>,
}

/// How much room a table column's text wants, in terminal columns (a CJK
/// character counts two): its widest line set unwrapped, and its widest run
/// that cannot wrap, such as a long word, path or URL.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Measure {
    pub line: usize,
    pub word: usize,
}
impl Measure {
    fn of_text(text: &str) -> Self {
        use unicode_width::UnicodeWidthStr;
        let line = text.lines().map(str::width).max().unwrap_or(0);
        let mut word = 0;
        let mut start = 0;
        for (end, _) in unicode_linebreak::linebreaks(text) {
            word = word.max(text[start..end].trim_end().width());
            start = end;
        }
        Self { line, word }
    }
    /// A cell's content: a table cell holds inline text, which the parser
    /// gives as paragraphs, and at most an image among it.
    fn of_items(items: &[markdown::Item]) -> Self {
        let mut measure = Self::default();
        for item in items {
            let next = match item {
                markdown::Item::Paragraph(text) | markdown::Item::Heading(_, text) => {
                    text.with_str(Self::of_text)
                }
                markdown::Item::Image { alt, .. } => alt.with_str(Self::of_text),
                markdown::Item::CodeBlock { code, .. } => Self::of_text(code),
                markdown::Item::Quote(items) => Self::of_items(items),
                markdown::Item::List { bullets, .. } => bullets
                    .iter()
                    .map(|bullet| {
                        let (markdown::Bullet::Point { items }
                        | markdown::Bullet::Task { items, .. }) = bullet;
                        Self::of_items(items)
                    })
                    .fold(Self::default(), Self::max),
                markdown::Item::Rule | markdown::Item::Table { .. } => Self::default(),
            };
            measure = measure.max(next);
        }
        measure
    }
    fn max(self, other: Self) -> Self {
        Self {
            line: self.line.max(other.line),
            word: self.word.max(other.word),
        }
    }
}

/// The width of each of a table's columns, `measures`, set at `text_size`
/// in cells that add `padding` to their text.
///
/// Like a browser's automatic table layout, the columns take the width
/// their text wants when the table fits in `available`. Otherwise each
/// keeps the width of its longest unbreakable run, which a cell can't
/// wrap, and shares the room left with the others that want more. Only
/// when even those widths do not fit does the table grow wider than
/// `available`, to scroll.
pub fn column_widths(
    measures: &[Measure],
    text_size: f32,
    padding: f32,
    available: f32,
) -> Vec<f32> {
    // A terminal column of prose averages about half an em, and of inline
    // code, which the measures don't tell apart, six tenths.
    let advance = text_size * 0.6;
    // Fonts set some glyphs wider than the average a terminal column
    // stands for; one more keeps a short cell from wrapping its last word.
    let text = |columns: usize| advance * (columns.max(1) + 1) as f32;
    // A path or URL wraps by glyph past this, rather than making its
    // column, and so the table, wider than most of its text needs.
    let longest_word = advance * 24.0;
    let natural: Vec<f32> = measures
        .iter()
        .map(|measure| padding + text(measure.line))
        .collect();
    let least: Vec<f32> = measures
        .iter()
        .zip(&natural)
        .map(|(measure, natural)| (padding + text(measure.word).min(longest_word)).min(*natural))
        .collect();
    let wanted: f32 = natural.iter().sum();
    let needed: f32 = least.iter().sum();
    if wanted <= available {
        return natural;
    }
    if needed >= available {
        return least;
    }
    // The room left goes to every column still wanting more in equal
    // shares, each taking no more than it wants, so a short column such as
    // a PR or a date gets all of its text on one line before the longest
    // text takes the rest.
    let mut spare = available - needed;
    let mut gained = vec![0.0f32; least.len()];
    let mut open: Vec<usize> = (0..least.len())
        .filter(|&column| natural[column] > least[column])
        .collect();
    while spare >= 1.0 && !open.is_empty() {
        let share = spare / open.len() as f32;
        open.retain(|&column| {
            let wants = natural[column] - least[column] - gained[column];
            let given = wants.min(share);
            gained[column] += given;
            spare -= given;
            wants > share
        });
    }
    least
        .iter()
        .zip(gained)
        .map(|(least, gained)| least + gained.floor())
        .collect()
}
/// A fingerprint of `value`, hashed alike in every run.
fn fingerprint(value: impl Hash) -> u64 {
    let mut hasher = cagents_ui_kit::fingerprint::hasher();
    value.hash(&mut hasher);
    hasher.finish()
}
/// The fingerprint of `children`, in order, under `tag`.
fn sequence(tag: u8, children: &[Metadata]) -> u64 {
    let mut hasher = cagents_ui_kit::fingerprint::hasher();
    (tag, children.len()).hash(&mut hasher);
    for child in children {
        child.fingerprint.hash(&mut hasher);
    }
    hasher.finish()
}
/// The fingerprint of `text` under `tag`.
fn text_fingerprint(tag: impl Hash, text: &markdown::Text) -> u64 {
    let mut hasher = cagents_ui_kit::fingerprint::hasher();
    tag.hash(&mut hasher);
    text.fingerprint(&mut hasher);
    hasher.finish()
}
struct Leaf {
    path: Box<[u32]>,
    bytes: usize,
}
#[derive(Clone, Hash, PartialEq, Eq)]
struct Binding {
    item: Arc<str>,
    prefix: Box<[u32]>,
}
impl Metadata {
    fn items(items: &[markdown::Item], path: &mut Vec<u32>, outline: &mut Vec<Leaf>) -> Self {
        let start = outline.len();
        let mut stats = Stats::default();
        let children: Vec<_> = items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                path.push(index as u32);
                let metadata = Self::item(item, path, outline);
                path.pop();
                stats.vertical(metadata.stats);
                metadata
            })
            .collect();
        stats.nodes = stats.nodes.saturating_add(1);
        Self {
            stats,
            fingerprint: sequence(0, &children),
            fence: None,
            outline: start..outline.len(),
            children,
            code_lines: None,
            columns: Box::default(),
        }
    }
    fn text(bytes: usize, fingerprint: u64, path: &[u32], outline: &mut Vec<Leaf>) -> Self {
        let start = outline.len();
        outline.push(Leaf {
            path: path.into(),
            bytes,
        });
        Self {
            stats: Stats {
                bytes,
                leaves: 1,
                nodes: 1,
                prose_bytes: bytes,
                prose_rows: 1,
                blocks: 1,
                ..Stats::default()
            },
            fingerprint,
            fence: None,
            outline: start..outline.len(),
            children: vec![],
            code_lines: None,
            columns: Box::default(),
        }
    }
    fn item(item: &markdown::Item, path: &mut Vec<u32>, outline: &mut Vec<Leaf>) -> Self {
        use markdown::Item;
        let start = outline.len();
        match item {
            Item::Paragraph(text) => {
                Self::text(text.len(), text_fingerprint(1u8, text), path, outline)
            }
            Item::Heading(level, text) => Self::text(
                text.len(),
                text_fingerprint((2u8, *level as u8), text),
                path,
                outline,
            ),
            Item::CodeBlock {
                language,
                code,
                source,
                ..
            } => {
                // The source is drawn, and is made from the code.
                let fence = syntax_fences::fence_key(language.as_deref(), code);
                let mut metadata = Self::text(code.len(), fingerprint((3u8, fence)), path, outline);
                metadata.fence = Some(fence);
                metadata.stats.prose_bytes = 0;
                metadata.stats.prose_rows = 0;
                metadata.stats.code_rows = if source.len() > INLINE_CODE_BYTES {
                    let lines = virtualized::LineRanges::new(source);
                    let count = lines.len();
                    metadata.code_lines = Some(lines);
                    count
                } else {
                    source.split_inclusive('\n').count().max(1)
                };
                metadata
            }
            Item::Quote(items) => {
                let mut metadata = Self::items(items, path, outline);
                metadata.fingerprint = fingerprint((4u8, metadata.fingerprint));
                metadata
            }
            Item::List {
                start: first,
                bullets,
            } => {
                let mut stats = Stats::default();
                let children: Vec<_> = bullets
                    .iter()
                    .enumerate()
                    .map(|(index, bullet)| {
                        let (items, task) = match bullet {
                            markdown::Bullet::Point { items } => (items, None),
                            markdown::Bullet::Task { items, done } => (items, Some(*done)),
                        };
                        path.push(index as u32);
                        let mut metadata = Self::items(items, path, outline);
                        path.pop();
                        metadata.fingerprint = fingerprint((task, metadata.fingerprint));
                        stats.vertical(metadata.stats);
                        metadata
                    })
                    .collect();
                stats.nodes = stats.nodes.saturating_add(1);
                Self {
                    stats,
                    fingerprint: fingerprint((5u8, first, sequence(0, &children))),
                    fence: None,
                    outline: start..outline.len(),
                    children,
                    code_lines: None,
                    columns: Box::default(),
                }
            }
            Item::Table { columns, rows } => {
                let mut stats = Stats::default();
                let mut measures = vec![Measure::default(); columns.len()];
                let children: Vec<_> = (0..=rows.len())
                    .map(|row| {
                        path.push(row as u32);
                        let row_start = outline.len();
                        let mut row_stats = Stats::default();
                        let cells: Vec<_> = columns
                            .iter()
                            .enumerate()
                            .map(|(column, header)| {
                                let items = if row == 0 {
                                    header.header.as_slice()
                                } else {
                                    rows[row - 1]
                                        .cells
                                        .get(column)
                                        .map_or(&[][..], Vec::as_slice)
                                };
                                measures[column] = measures[column].max(Measure::of_items(items));
                                path.push(column as u32);
                                let metadata = Self::items(items, path, outline);
                                path.pop();
                                row_stats.horizontal(metadata.stats);
                                metadata
                            })
                            .collect();
                        path.pop();
                        row_stats.nodes = row_stats.nodes.saturating_add(1);
                        stats.vertical(row_stats);
                        Self {
                            stats: row_stats,
                            fingerprint: sequence(1, &cells),
                            fence: None,
                            outline: row_start..outline.len(),
                            children: cells,
                            code_lines: None,
                            columns: Box::default(),
                        }
                    })
                    .collect();
                stats.nodes = stats.nodes.saturating_add(1);
                let mut hasher = cagents_ui_kit::fingerprint::hasher();
                (6u8, columns.len()).hash(&mut hasher);
                for column in columns {
                    std::mem::discriminant(&column.alignment).hash(&mut hasher);
                }
                sequence(0, &children).hash(&mut hasher);
                Self {
                    stats,
                    fingerprint: hasher.finish(),
                    fence: None,
                    outline: start..outline.len(),
                    children,
                    code_lines: None,
                    columns: measures.into(),
                }
            }
            Item::Image {
                url,
                title,
                title_text,
                alt,
            } => {
                // The alternative text is drawn as no text of its own: it
                // names the preview or its link. The title is a caption.
                let mut children = vec![Self::default()];
                let mut stats = Stats::default();
                path.push(1);
                let caption = if title.is_empty() {
                    Self::default()
                } else {
                    Self::text(
                        title_text.len(),
                        text_fingerprint(0u8, title_text),
                        path,
                        outline,
                    )
                };
                path.pop();
                stats.vertical(caption.stats);
                if image_preview::previewed(url) {
                    stats.previews = stats.previews.saturating_add(1);
                } else {
                    stats.prose_rows = stats.prose_rows.saturating_add(1);
                }
                stats.nodes = stats.nodes.saturating_add(1);
                let mut hasher = cagents_ui_kit::fingerprint::hasher();
                (7u8, url, title, caption.fingerprint).hash(&mut hasher);
                alt.fingerprint(&mut hasher);
                children.push(caption);
                Self {
                    stats,
                    fingerprint: hasher.finish(),
                    fence: None,
                    outline: start..outline.len(),
                    children,
                    code_lines: None,
                    columns: Box::default(),
                }
            }
            Item::Rule => Self {
                stats: Stats {
                    nodes: 1,
                    prose_rows: 1,
                    blocks: 1,
                    ..Stats::default()
                },
                fingerprint: fingerprint(8u8),
                fence: None,
                outline: start..start,
                children: vec![],
                code_lines: None,
                columns: Box::default(),
            },
        }
    }
}

/// One top-level item and its place in the document's prepared outline.
/// Its descendants use ranges local to this block, so publishing a changed
/// suffix does not rebuild the preceding blocks' ranges or their bindings.
struct Block {
    metadata: Metadata,
    outline: Vec<Leaf>,
    first_leaf: usize,
    bound: Option<Arc<[virtualized::LogicalRange]>>,
    /// Aggregates up to and including this block. The last retained block
    /// gives the next publication its starting totals in constant space.
    prefix_stats: Stats,
    prefix_fingerprint: u64,
}

impl Binding {
    fn new(item: &Arc<str>, prefix: &[u32]) -> Self {
        Self {
            item: item.clone(),
            prefix: prefix.into(),
        }
    }

    fn matches(&self, item: &Arc<str>, prefix: &[u32]) -> bool {
        (Arc::ptr_eq(&self.item, item) || self.item == *item) && self.prefix.as_ref() == prefix
    }

    fn ranges<'a>(
        &'a self,
        root: usize,
        outline: &'a [Leaf],
    ) -> impl Iterator<Item = virtualized::LogicalRange> + 'a {
        let mut path = self.prefix.to_vec();
        path.push(root as u32);
        let root_len = path.len();
        outline.iter().map(move |leaf| {
            path.truncate(root_len);
            path.extend_from_slice(&leaf.path);
            virtualized::LogicalRange {
                identity: virtualized::logical_identity(&self.item, &path),
                bytes: 0..leaf.bytes,
                chunk: false,
            }
        })
    }
}

/// Prepares successive publications of one parser's document.
#[derive(Default)]
pub struct Builder {
    blocks: Vector<Arc<Block>>,
    binding: Option<Binding>,
}

impl Builder {
    /// Publish with a pre-bound outline for the reader's namespace.
    /// `unchanged` is the number of leading items the parser retained from
    /// this builder's previous publication, or zero after a full restart.
    pub fn snapshot(
        &mut self,
        content: &markdown::Content,
        unchanged: usize,
        item: &Arc<str>,
        prefix: &[u32],
    ) -> Data {
        if !self
            .binding
            .as_ref()
            .is_some_and(|binding| binding.matches(item, prefix))
        {
            self.blocks = Vector::new();
            self.binding = Some(Binding::new(item, prefix));
        }
        self.publish(content.shared_items(), unchanged)
    }

    fn publish(&mut self, items: &Vector<Arc<markdown::Item>>, unchanged: usize) -> Data {
        let unchanged = unchanged.min(items.len()).min(self.blocks.len());
        self.blocks.truncate(unchanged);
        let (mut prefix_stats, mut prefix_fingerprint) = self.blocks.back().map_or_else(
            || (Stats::default(), sequence(0, &[])),
            |block| (block.prefix_stats, block.prefix_fingerprint),
        );
        let mut changed_items = items.focus();
        for index in unchanged..items.len() {
            let mut outline = Vec::new();
            let metadata =
                Metadata::item(changed_items.index(index), &mut Vec::new(), &mut outline);
            let bound = self
                .binding
                .as_ref()
                .filter(|_| !outline.is_empty())
                .map(|binding| binding.ranges(index, &outline).collect());
            let first_leaf = prefix_stats.leaves;
            prefix_stats.vertical(metadata.stats);
            prefix_fingerprint = fingerprint((prefix_fingerprint, metadata.fingerprint));
            self.blocks.push_back(Arc::new(Block {
                metadata,
                outline,
                first_leaf,
                bound,
                prefix_stats,
                prefix_fingerprint,
            }));
        }
        prefix_stats.nodes = prefix_stats.nodes.saturating_add(1);
        Data {
            items: items.clone(),
            blocks: self.blocks.clone(),
            stats: prefix_stats,
            fingerprint: prefix_fingerprint,
            flat_items: OnceCell::new(),
            binding: self.binding.clone(),
            bound_root: OnceCell::new(),
            bound: RefCell::default(),
            #[cfg(any(test, feature = "test-support"))]
            created_on: std::thread::current().id(),
            #[cfg(any(test, feature = "test-support"))]
            disposed: None,
        }
    }
}

pub struct Data {
    items: Vector<Arc<markdown::Item>>,
    blocks: Vector<Arc<Block>>,
    stats: Stats,
    fingerprint: u64,
    flat_items: OnceCell<Vec<markdown::Item>>,
    binding: Option<Binding>,
    bound_root: OnceCell<Arc<[virtualized::LogicalRange]>>,
    bound: RefCell<HashMap<Binding, Arc<[virtualized::LogicalRange]>>>,
    #[cfg(any(test, feature = "test-support"))]
    pub created_on: std::thread::ThreadId,
    #[cfg(any(test, feature = "test-support"))]
    disposed: Option<std::sync::mpsc::Sender<(std::thread::ThreadId, usize)>>,
}
impl Data {
    /// Share `content`'s parsed items and prepare their stats and outline.
    /// A caller publishing large prose builds this on a worker thread.
    pub fn snapshot(content: &markdown::Content) -> Self {
        Builder::default().publish(content.shared_items(), 0)
    }

    pub fn items(items: Vec<markdown::Item>) -> Self {
        Builder::default().publish(&items.into_iter().map(Arc::new).collect(), 0)
    }

    fn flat_items(&self) -> &[markdown::Item] {
        self.flat_items
            .get_or_init(|| self.items.iter().map(|item| (**item).clone()).collect())
    }

    /// Binds the logical ranges for a document prepared without a reader
    /// namespace. Growing documents bind only the changed blocks in
    /// [`Builder::snapshot`].
    pub fn bind(&self, item: &Arc<str>, prefix: &[u32]) {
        if !self.is_bound_to(item, prefix) {
            self.bound(item, prefix);
        }
    }

    fn is_bound_to(&self, item: &Arc<str>, prefix: &[u32]) -> bool {
        self.binding
            .as_ref()
            .is_some_and(|binding| binding.matches(item, prefix))
    }

    fn bound(&self, item: &Arc<str>, prefix: &[u32]) -> Arc<[virtualized::LogicalRange]> {
        if let Some(ranges) = self
            .bound
            .borrow()
            .iter()
            .find_map(|(binding, ranges)| binding.matches(item, prefix).then(|| ranges.clone()))
        {
            return ranges;
        }
        let binding = Binding::new(item, prefix);
        let ranges: Arc<[_]> = self
            .blocks
            .iter()
            .enumerate()
            .flat_map(|(index, block)| binding.ranges(index, &block.outline))
            .collect();
        self.bound.borrow_mut().insert(binding, ranges.clone());
        ranges
    }

    fn bound_root(&self) -> Arc<[virtualized::LogicalRange]> {
        self.bound_root
            .get_or_init(|| {
                self.blocks
                    .iter()
                    .flat_map(|block| block.bound.as_deref().unwrap_or(&[]).iter().cloned())
                    .collect()
            })
            .clone()
    }

    fn metadata(&self, path: &[u32]) -> Option<(&Block, &Metadata)> {
        let (&index, path) = path.split_first()?;
        let block = self.blocks.get(index as usize)?;
        let mut metadata = &block.metadata;
        for &index in path {
            metadata = metadata.children.get(index as usize)?;
        }
        Some((block, metadata))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn watch_disposal(
        &mut self,
        sender: std::sync::mpsc::Sender<(std::thread::ThreadId, usize)>,
    ) {
        self.disposed = Some(sender);
    }
}
impl Drop for Data {
    fn drop(&mut self) {
        let items = std::mem::take(&mut self.items);
        #[cfg(any(test, feature = "test-support"))]
        let count = items.len();
        // Reclaimer batches release real graph owners before releasing
        // admission, including the optional legacy slice and bindings.
        drop(items);
        drop(self.flat_items.take());
        drop(std::mem::take(&mut self.blocks));
        drop(self.bound_root.take());
        self.bound.get_mut().clear();
        #[cfg(any(test, feature = "test-support"))]
        if let Some(disposed) = self.disposed.take() {
            let _ = disposed.send((std::thread::current().id(), count));
        }
    }
}
/// Where a document's graph goes when its last root is dropped, such as a
/// reclaimer that frees it off the UI thread.
pub type Retire = fn(Data);

struct Owner {
    data: Option<Data>,
    retire: Retire,
}
impl Drop for Owner {
    fn drop(&mut self) {
        if let Some(data) = self.data.take() {
            (self.retire)(data);
        }
    }
}
#[derive(Clone)]
pub struct Document(Rc<Owner>);
pub enum Node<'a> {
    Items(&'a [markdown::Item]),
    Item(&'a markdown::Item),
    Bullet(&'a markdown::Bullet),
}
impl Document {
    /// How many item and root paths the document's text is bound under.
    #[cfg(any(test, feature = "test-support"))]
    pub fn bindings(&self) -> usize {
        let data = self.data();
        usize::from(data.binding.is_some()) + data.bound.borrow().len()
    }

    /// A root for `data`, which `retire` receives when the last clone of
    /// the root is dropped.
    pub fn new(data: Data, retire: Retire) -> Self {
        Self(Rc::new(Owner {
            data: Some(data),
            retire,
        }))
    }

    /// Prepare a root on this thread. Large prose is better built as
    /// [`Data`] on a worker and given to [`Self::new`].
    pub fn snapshot(content: &markdown::Content, retire: Retire) -> Self {
        Self::new(Data::snapshot(content), retire)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn from_items(items: &[markdown::Item], retire: Retire) -> Self {
        Self::new(Data::items(items.to_vec()), retire)
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = &markdown::Item> {
        self.data().items.iter().map(Arc::as_ref)
    }

    pub fn snapshot_items(&self) -> markdown::Items {
        markdown::Items(self.data().items.clone())
    }

    /// A contiguous slice for callers that require one. Routine row rendering
    /// indexes the shared blocks via [`Self::node`].
    pub fn items(&self) -> &[markdown::Item] {
        self.data().flat_items()
    }

    fn data(&self) -> &Data {
        self.0.data.as_ref().expect("live document root")
    }

    /// Text bytes, nodes and code rows under the root.
    pub fn census(&self) -> [usize; 3] {
        let stats = self.stats(&[]);
        [stats.bytes, stats.nodes, stats.code_rows]
    }
    pub fn stats(&self, path: &[u32]) -> Stats {
        let data = self.data();
        if path.is_empty() {
            return data.stats;
        }
        data.metadata(path)
            .map_or_else(Stats::default, |(_, metadata)| metadata.stats)
    }
    /// The measures of the columns of the table at `path`: none for another
    /// node.
    pub fn columns(&self, path: &[u32]) -> &[Measure] {
        self.data()
            .metadata(path)
            .map_or(&[], |(_, metadata)| &metadata.columns)
    }
    /// A hash of everything the node at `path` draws, computed with the
    /// document off the UI thread. It is the same for the same content in
    /// any revision of the document, whatever changed elsewhere in it.
    pub fn fingerprint(&self, path: &[u32]) -> u64 {
        let data = self.data();
        if path.is_empty() {
            return data.fingerprint;
        }
        data.metadata(path)
            .map_or(0, |(_, metadata)| metadata.fingerprint)
    }
    /// The [`syntax_fences::fence_key`]s of the fenced blocks under `path`,
    /// in document order: what finds their highlighting, which the
    /// [fingerprint](Self::fingerprint) does not hold.
    pub fn fences(&self, path: &[u32], mut visit: impl FnMut(u64)) {
        fn walk(metadata: &Metadata, visit: &mut impl FnMut(u64)) {
            if let Some(fence) = metadata.fence {
                visit(fence);
            }
            for child in &metadata.children {
                // A fenced block counts at least one code row.
                if child.stats.code_rows > 0 {
                    walk(child, visit);
                }
            }
        }
        let data = self.data();
        if path.is_empty() {
            for block in data.blocks.iter() {
                if block.metadata.stats.code_rows > 0 {
                    walk(&block.metadata, &mut visit);
                }
            }
        } else if let Some((_, metadata)) = data.metadata(path)
            && metadata.stats.code_rows > 0
        {
            walk(metadata, &mut visit);
        }
    }

    pub fn code_lines(&self, path: &[u32]) -> Option<virtualized::LineRanges> {
        self.data().metadata(path)?.1.code_lines.clone()
    }

    /// Logical identities depend on the caller's item and root prefix.
    /// Rows in the worker's namespace reuse their block's bound outline.
    /// A different namespace or the whole root gets a flat outline on demand.
    pub fn logical_ranges(
        &self,
        item: &Arc<str>,
        prefix: &[u32],
        path: &[u32],
        chunk: bool,
    ) -> virtualized::LogicalRanges {
        let data = self.data();
        let prebound = data.is_bound_to(item, prefix);
        if path.is_empty() {
            let source = if prebound {
                data.bound_root()
            } else {
                data.bound(item, prefix)
            };
            let end = source.len();
            return virtualized::LogicalRanges::shared(source, 0..end, chunk);
        }
        let Some((block, metadata)) = data.metadata(path) else {
            return Default::default();
        };
        let range = metadata.outline.clone();
        if prebound {
            return block
                .bound
                .as_ref()
                .map_or_else(Default::default, |source| {
                    virtualized::LogicalRanges::shared(source.clone(), range, chunk)
                });
        }
        let first = block.first_leaf;
        virtualized::LogicalRanges::shared(
            data.bound(item, prefix),
            first + range.start..first + range.end,
            chunk,
        )
    }
    pub fn node(&self, path: &[u32]) -> Option<Node<'_>> {
        fn descend<'a>(items: &'a [markdown::Item], path: &[u32]) -> Option<Node<'a>> {
            let Some((&index, rest)) = path.split_first() else {
                return Some(Node::Items(items));
            };
            descend_item(items.get(index as usize)?, rest)
        }

        fn descend_item<'a>(item: &'a markdown::Item, rest: &[u32]) -> Option<Node<'a>> {
            if rest.is_empty() {
                return Some(Node::Item(item));
            }
            match item {
                markdown::Item::Quote(items) => descend(items, rest),
                markdown::Item::List { bullets, .. } => {
                    let (&index, rest) = rest.split_first()?;
                    let bullet = bullets.get(index as usize)?;
                    if rest.is_empty() {
                        return Some(Node::Bullet(bullet));
                    }
                    let (markdown::Bullet::Point { items } | markdown::Bullet::Task { items, .. }) =
                        bullet;
                    descend(items, rest)
                }
                markdown::Item::Table { columns, rows } => {
                    let (&row, rest) = rest.split_first()?;
                    let (&column, rest) = rest.split_first()?;
                    let items: &[markdown::Item] = if row == 0 {
                        &columns.get(column as usize)?.header
                    } else {
                        rows.get(row as usize - 1)?
                            .cells
                            .get(column as usize)
                            .map(Vec::as_slice)
                            .unwrap_or(&[])
                    };
                    descend(items, rest)
                }
                _ => None,
            }
        }
        let Some((&index, rest)) = path.split_first() else {
            return Some(Node::Items(self.items()));
        };
        descend_item(self.data().items.get(index as usize)?, rest)
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn recursive_quote_fixture(depth: usize) -> String {
    fn quote(source: &str) -> String {
        source
            .split('\n')
            .map(|line| format!("> {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
    fn tree(depth: usize, next: &mut usize, last: usize) -> String {
        if depth == 0 {
            let index = *next;
            *next += 1;
            return format!(
                "leaf {index} {}{}",
                "word ".repeat(380),
                if index == last {
                    " FW16_RECURSIVE_NEEDLE"
                } else {
                    ""
                }
            );
        }
        let first = tree(depth - 1, next, last);
        let second = tree(depth - 1, next, last);
        format!(
            "lead {depth}\n\n{}\n\nseparator {depth}\n\n{}",
            quote(&first),
            quote(&second)
        )
    }
    quote(&tree(depth, &mut 0, (1usize << depth) - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snapshot_of_cold_parsed_prose_styles_none_of_its_text() {
        let source = "paragraph **λ linked [text](https://example.test)**\n\n![alt](image.png \"title\")\n\n".repeat(1024);
        let content = markdown::Content::parse(&source);
        let materialized = markdown::materialized_bytes();
        let document = Document::snapshot(&content, drop);
        assert_eq!(
            markdown::materialized_bytes(),
            materialized,
            "publishing cold prose must not style text"
        );
        assert_eq!(document.items().len(), content.items().len());
        for (parsed, published) in content.items().iter().zip(document.items()) {
            assert_eq!(
                std::mem::discriminant(parsed),
                std::mem::discriminant(published),
                "publishing keeps the parsed shape"
            );
            if let (markdown::Item::Paragraph(parsed), markdown::Item::Paragraph(published)) =
                (parsed, published)
            {
                assert!(
                    markdown::census::shares_cold_spans(parsed, published),
                    "a published paragraph shares its parsed spans, unstyled"
                );
            }
        }
    }
    #[test]
    fn real_recursive_quotes_prepare_aggregate_topology_and_flat_outline_on_worker() {
        let source = recursive_quote_fixture(8);
        assert!(source.len() > 500_000);
        let data = std::thread::spawn(move || {
            let parsed = markdown::Content::parse(&source);
            Data::snapshot(&parsed)
        })
        .join()
        .unwrap();
        assert_ne!(data.created_on, std::thread::current().id());
        fn inspect(items: &[markdown::Item], small: &mut usize, four: &mut usize) {
            assert!(
                items.len() <= 4,
                "actual recursive grammar never triggers the old local >4 gate"
            );
            if items.len() == 4 {
                *four += 1;
            }
            for item in items {
                match item {
                    markdown::Item::Paragraph(text) => {
                        assert!(text.len() <= 2048);
                        *small += 1;
                    }
                    markdown::Item::Quote(items) => inspect(items, small, four),
                    _ => panic!("expected real paragraph/quote parser topology"),
                }
            }
        }
        let (mut small, mut four) = (0, 0);
        inspect(data.flat_items(), &mut small, &mut four);
        assert!(small > 500 && four > 200);
        assert_eq!(data.stats.leaves, small);
        assert!(!data.stats.inline());
        assert_eq!(
            data.blocks
                .iter()
                .map(|block| block.outline.len())
                .sum::<usize>(),
            small
        );
        let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
        assert!(
            data.stats.estimate(settings) > 800.0 * 10.0,
            "large composite estimates prevent each nested initial window mounting its complete tree"
        );
        assert!(data.stats.estimate(settings).is_finite());
    }
    /// A streaming answer grows its last block. Every block before it keeps
    /// its fingerprint, so it is not built, laid out or diffed again, while
    /// a block whose drawing changes, its text or a reference it resolves,
    /// gets a new one.
    #[test]
    fn appending_to_the_last_block_keeps_every_earlier_fingerprint() {
        let fingerprints = |content: &markdown::Content| {
            let document = Document::snapshot(content, drop);
            (0..document.items().len() as u32)
                .map(|index| document.fingerprint(&[index]))
                .collect::<Vec<_>>()
        };
        let head = "# Plan\n\nSee [the docs][docs] first.\n\n- [ ] one\n- [x] two\n\n\
                    > quoted **text**\n\n| a | b |\n| - | -: |\n| 1 | 2 |\n\n\
                    ```rust\nfn main() {}\n```\n\n![alt](https://example.test/i.png \"t\")\n\n---\n\n";
        let mut content = markdown::Content::parse(&format!("{head}The last paragraph"));
        let before = fingerprints(&content);
        assert_eq!(before.len(), 9, "one block per kind: {before:?}");
        assert_eq!(
            before
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            before.len(),
            "blocks with different content have different fingerprints"
        );
        content.push_str(" grows by a few more words");
        let after = fingerprints(&content);
        assert_eq!(after.len(), before.len());
        assert_eq!(
            after[..8],
            before[..8],
            "appending to the last paragraph keeps the earlier blocks' keys"
        );
        assert_ne!(after[8], before[8], "the grown paragraph is keyed anew");
        assert_eq!(
            before,
            fingerprints(&markdown::Content::parse(&format!(
                "{head}The last paragraph"
            ))),
            "the same text fingerprints alike in another parse"
        );

        // A definition arriving later changes what an earlier link resolves
        // to, so the paragraph that links is keyed anew; the rest are not.
        content.push_str("\n\n[docs]: https://example.test/docs\n");
        let defined = fingerprints(&content);
        assert_ne!(defined[1], before[1], "the resolved link is drawn anew");
        assert_eq!(defined[0], before[0]);
        assert_eq!(defined[2..8], before[2..8]);

        // Checking a task, or changing a fence, changes only its own block.
        let checked = fingerprints(&markdown::Content::parse(&format!(
            "{}The last paragraph",
            head.replace("- [ ] one", "- [x] one")
        )));
        assert_ne!(checked[2], before[2]);
        assert_eq!(checked[..2], before[..2]);
        assert_eq!(checked[3..], before[3..]);
        let fenced = fingerprints(&markdown::Content::parse(&format!(
            "{}The last paragraph",
            head.replace("fn main() {}", "fn main() { }")
        )));
        assert_ne!(fenced[5], before[5]);
        assert_eq!(fenced[..5], before[..5]);
        assert_eq!(fenced[6..], before[6..]);
    }
    #[test]
    fn a_streaming_publication_reuses_prepared_blocks_and_reader_ranges() {
        let mut builder = Builder::default();
        let id = Arc::from("opaque:item");
        let prefix = [0];
        let body = concat!(
            "# Heading\n\n",
            "> before **bold**\n\n",
            "| First | Second |\n| --- | --- |\n| [docs][ref] | two |\n\n",
            "a growing paragraph",
        );
        let mut content = markdown::Content::parse(body);
        let unchanged = content.take_unchanged_prefix();
        let before = builder.snapshot(&content, unchanged, &id, &prefix);
        let count = before.items.len();
        assert_eq!(count, 4);
        content.push_str(" gains words");
        let unchanged = content.take_unchanged_prefix();
        assert_eq!(unchanged, count - 1);
        let after = builder.snapshot(&content, unchanged, &id, &prefix);
        for index in 0..count - 1 {
            assert!(Arc::ptr_eq(&before.items[index], &after.items[index]));
            assert!(Arc::ptr_eq(&before.blocks[index], &after.blocks[index]));
        }
        assert!(!Arc::ptr_eq(
            &before.blocks[count - 1],
            &after.blocks[count - 1]
        ));
        assert_eq!(before.stats.bytes + " gains words".len(), after.stats.bytes);
        assert!(before.flat_items.get().is_none() && after.flat_items.get().is_none());

        // Resolving a forward definition reopens the table even though the
        // paragraph being written was the last block.
        content.push_str("\n\n[ref]: https://example.test/docs\n");
        let unchanged = content.take_unchanged_prefix();
        assert_eq!(unchanged, 2);
        let defined = builder.snapshot(&content, unchanged, &id, &prefix);
        assert!(Arc::ptr_eq(&after.blocks[1], &defined.blocks[1]));
        assert_ne!(
            after.blocks[2].metadata.fingerprint,
            defined.blocks[2].metadata.fingerprint
        );
        let incremental = Document::new(defined, drop);
        let fresh = Document::snapshot(
            &markdown::Content::parse(&format!(
                "{body} gains words\n\n[ref]: https://example.test/docs\n",
            )),
            drop,
        );
        assert_eq!(incremental.stats(&[]), fresh.stats(&[]));
        assert_eq!(incremental.fingerprint(&[]), fresh.fingerprint(&[]));
        for path in [&[][..], &[0][..], &[1, 0][..], &[2, 1, 0][..], &[3][..]] {
            let expected = fresh.logical_ranges(&id, &prefix, path, true);
            assert!(
                incremental
                    .logical_ranges(&id, &prefix, path, true)
                    .iter()
                    .eq(expected.iter()),
                "incremental outline differs at path {path:?}",
            );
        }
        assert_eq!(incremental.bindings(), 1);
        assert!(incremental.data().bound.borrow().is_empty());
        assert!(incremental.data().flat_items.get().is_none());
    }

    #[test]
    fn changing_the_namespace_rebinds_the_shared_items() {
        let content = markdown::Content::parse("# Heading\n\n> quote");
        let mut builder = Builder::default();
        let first_id = Arc::from("item:1");
        let second_id = Arc::from("item:2");
        let before = builder.snapshot(&content, 0, &first_id, &[0]);
        let after = builder.snapshot(&content, before.items.len(), &second_id, &[1]);
        assert!(Arc::ptr_eq(&before.items[1], &after.items[1]));
        assert_ne!(
            before.blocks[1].bound.as_ref().unwrap()[0].identity,
            after.blocks[1].bound.as_ref().unwrap()[0].identity,
        );
        let after = Document::new(after, drop);
        let bound = after.logical_ranges(&second_id, &[1], &[1, 0], false);
        assert_eq!(
            bound.iter().next().unwrap().identity,
            virtualized::logical_identity(&second_id, &[1, 1, 0]),
        );
        let alternative = after.logical_ranges(&first_id, &[0], &[1, 0], false);
        assert_eq!(
            alternative.iter().next().unwrap().identity,
            virtualized::logical_identity(&first_id, &[0, 1, 0]),
        );
        assert_eq!(after.bindings(), 2);
    }

    #[test]
    fn a_table_measures_each_column_by_its_widest_line_and_word() {
        let source = "| # | Draft PR | What it fixes |\n|---|---|---|\n| 1 | [#17752](https://github.com/o/r/pull/17752) | Batches deletes |\n| 12 | `MAIN-11849` | 表を直す supercalifragilistic words |\n";
        let document = Document::new(Data::snapshot(&markdown::Content::parse(source)), drop);
        assert_eq!(
            document.columns(&[0]),
            [
                Measure { line: 2, word: 2 },
                Measure { line: 10, word: 10 },
                // A wide character counts two.
                Measure { line: 35, word: 20 },
            ],
        );
        assert!(document.columns(&[0, 1]).is_empty(), "a row is no table");
    }

    #[test]
    fn columns_take_what_their_text_wants_and_share_what_is_left_when_it_does_not_fit() {
        let measure = |line, word| Measure { line, word };
        let short = [measure(2, 2), measure(10, 10), measure(8, 8)];
        let wide = column_widths(&short, 10.0, 20.0, 720.0);
        let text = |columns: f32| 20.0 + 6.0 * (columns + 1.0);
        assert_eq!(
            wide,
            [text(2.0), text(10.0), text(8.0)],
            "a short table hugs its text"
        );

        // The screenshot's table: a description wider than the reading measure.
        let long = [
            measure(2, 2),
            measure(18, 6),
            measure(10, 10),
            measure(300, 12),
        ];
        for available in [720.0, 420.0] {
            let widths = column_widths(&long, 10.0, 20.0, available);
            assert!(
                widths.iter().sum::<f32>() <= available,
                "{widths:?} fit {available}"
            );
            assert_eq!(
                widths[0],
                text(2.0),
                "{available}: a column without slack keeps its width"
            );
            assert_eq!(
                widths[2],
                text(10.0),
                "{available}: an identifier never wraps"
            );
            assert!(
                widths[3] > widths[1],
                "{available}: the long text takes the room"
            );
        }
        let widths = column_widths(&long, 10.0, 20.0, 720.0);
        assert_eq!(widths[1], text(18.0), "a short column gets its line first");

        // Narrower than the columns' longest words, the table scrolls.
        let narrow = column_widths(&long, 10.0, 20.0, 100.0);
        assert_eq!(narrow, [text(2.0), text(6.0), text(10.0), text(12.0)]);
        // A URL past two dozen columns wraps by glyph instead.
        assert_eq!(
            column_widths(&[measure(90, 90)], 10.0, 20.0, 100.0),
            [20.0 + 6.0 * 24.0]
        );
    }

    #[test]
    fn composite_rows_share_one_outline_binding_per_namespace() {
        let source = "# Heading\n\n> before **bold**\n>\n> - one\n> - two\n\n| First | Second |\n| --- | --- |\n| cell one | cell two |\n\n![alt text](https://example.test/image \"literal title\")\n\n```text\nfirst\nsecond\n```\n";
        let data = std::thread::spawn(move || {
            let parsed = markdown::Content::parse(source);
            Data::snapshot(&parsed)
        })
        .join()
        .unwrap();
        let document = Document::new(data, drop);
        let id: Arc<str> = Arc::from("opaque:item");
        let actual = document
            .logical_ranges(&id, &[0], &[], false)
            .iter()
            .map(|logical| (logical.identity, logical.bytes.end))
            .collect::<Vec<_>>();
        let code = document
            .items()
            .iter()
            .position(|item| matches!(item, markdown::Item::CodeBlock { .. }))
            .unwrap();
        assert_eq!(
            document.stats(&[code as u32]).code_rows,
            2,
            "physical terminal newline does not invent another code row"
        );
        let table = document
            .items()
            .iter()
            .position(|item| matches!(item, markdown::Item::Table { .. }))
            .unwrap();
        let chunk = document.logical_ranges(&id, &[0], &[table as u32, 0, 0], true);
        assert!(chunk.iter().all(|logical| logical.chunk));
        assert!(chunk.iter().all(|logical| {
            actual
                .iter()
                .any(|(identity, _)| *identity == logical.identity)
        }));
        assert_eq!(
            document.0.data.as_ref().unwrap().bound.borrow().len(),
            1,
            "all composite rows reuse the same first namespace binding"
        );
        let first = document
            .0
            .data
            .as_ref()
            .unwrap()
            .bound
            .borrow()
            .values()
            .next()
            .unwrap()
            .clone();
        drop(document.logical_ranges(&id, &[0], &[], false));
        let second = document
            .0
            .data
            .as_ref()
            .unwrap()
            .bound
            .borrow()
            .values()
            .next()
            .unwrap()
            .clone();
        assert!(
            Arc::ptr_eq(&first, &second),
            "view rebuilds share the immutable outline allocation"
        );
    }
}
