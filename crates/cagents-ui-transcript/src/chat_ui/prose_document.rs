//! Immutable publication roots shared by UI factories without cloning subtrees.
//!
//! Text has UI-local caches, so roots use Rc rather than claiming Sync. Only
//! the raw Send graph leaves the UI thread: at its final release it goes to
//! the root's [`Retire`] function, such as a reclaimer on another thread.
use super::{image_preview, markdown, virtualized};
use crate::design;
use cosmic::iced;
use std::collections::HashMap;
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
    outline: std::ops::Range<usize>,
    children: Vec<Metadata>,
    code_lines: Option<virtualized::LineRanges>,
}
struct Leaf {
    path: Box<[u32]>,
    bytes: usize,
}
#[derive(Hash, PartialEq, Eq)]
struct Binding {
    item: Arc<str>,
    prefix: Box<[u32]>,
}
impl Metadata {
    fn items(items: &[markdown::Item], path: &mut Vec<u32>, outline: &mut Vec<Leaf>) -> Self {
        let start = outline.len();
        let mut stats = Stats::default();
        let children = items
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
            outline: start..outline.len(),
            children,
            code_lines: None,
        }
    }
    fn text(bytes: usize, path: &[u32], outline: &mut Vec<Leaf>) -> Self {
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
            outline: start..outline.len(),
            children: vec![],
            code_lines: None,
        }
    }
    fn item(item: &markdown::Item, path: &mut Vec<u32>, outline: &mut Vec<Leaf>) -> Self {
        use markdown::Item;
        let start = outline.len();
        match item {
            Item::Paragraph(text) | Item::Heading(_, text) => Self::text(text.len(), path, outline),
            Item::CodeBlock { code, source, .. } => {
                let mut metadata = Self::text(code.len(), path, outline);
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
            Item::Quote(items) => Self::items(items, path, outline),
            Item::List { bullets, .. } => {
                let mut stats = Stats::default();
                let children = bullets
                    .iter()
                    .enumerate()
                    .map(|(index, bullet)| {
                        let (markdown::Bullet::Point { items }
                        | markdown::Bullet::Task { items, .. }) = bullet;
                        path.push(index as u32);
                        let metadata = Self::items(items, path, outline);
                        path.pop();
                        stats.vertical(metadata.stats);
                        metadata
                    })
                    .collect();
                stats.nodes = stats.nodes.saturating_add(1);
                Self {
                    stats,
                    outline: start..outline.len(),
                    children,
                    code_lines: None,
                }
            }
            Item::Table { columns, rows } => {
                let mut stats = Stats::default();
                let children = (0..=rows.len())
                    .map(|row| {
                        path.push(row as u32);
                        let row_start = outline.len();
                        let mut row_stats = Stats::default();
                        let cells = columns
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
                            outline: row_start..outline.len(),
                            children: cells,
                            code_lines: None,
                        }
                    })
                    .collect();
                stats.nodes = stats.nodes.saturating_add(1);
                Self {
                    stats,
                    outline: start..outline.len(),
                    children,
                    code_lines: None,
                }
            }
            Item::Image {
                url,
                title,
                title_text,
                ..
            } => {
                // The alternative text is drawn as no text of its own: it
                // names the preview or its link. The title is a caption.
                let mut children = vec![Self::default()];
                let mut stats = Stats::default();
                path.push(1);
                let caption = if title.is_empty() {
                    Self::default()
                } else {
                    Self::text(title_text.len(), path, outline)
                };
                path.pop();
                stats.vertical(caption.stats);
                children.push(caption);
                if image_preview::previewed(url) {
                    stats.previews = stats.previews.saturating_add(1);
                } else {
                    stats.prose_rows = stats.prose_rows.saturating_add(1);
                }
                stats.nodes = stats.nodes.saturating_add(1);
                Self {
                    stats,
                    outline: start..outline.len(),
                    children,
                    code_lines: None,
                }
            }
            Item::Rule => Self {
                stats: Stats {
                    nodes: 1,
                    prose_rows: 1,
                    blocks: 1,
                    ..Stats::default()
                },
                outline: start..start,
                children: vec![],
                code_lines: None,
            },
        }
    }
}

pub struct Data {
    items: Vec<markdown::Item>,
    metadata: Metadata,
    outline: Vec<Leaf>,
    bound: std::cell::RefCell<HashMap<Binding, Arc<[virtualized::LogicalRange]>>>,
    #[cfg(any(test, feature = "test-support"))]
    pub created_on: std::thread::ThreadId,
    #[cfg(any(test, feature = "test-support"))]
    disposed: Option<std::sync::mpsc::Sender<(std::thread::ThreadId, usize)>>,
}
impl Data {
    /// A copy of `content`'s items with their stats and outline. A caller
    /// publishing large prose builds it on a worker thread; this does not
    /// bound the supplied graph.
    pub fn snapshot(content: &markdown::Content) -> Self {
        Self::items(content.items().to_vec())
    }
    pub fn items(items: Vec<markdown::Item>) -> Self {
        let mut outline = Vec::new();
        let metadata = Metadata::items(&items, &mut Vec::new(), &mut outline);
        Self {
            items,
            metadata,
            outline,
            bound: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            created_on: std::thread::current().id(),
            #[cfg(any(test, feature = "test-support"))]
            disposed: None,
        }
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
        // This is the actual graph, not an unrelated lease/token. Reclaimer
        // batches drop raw Data inline; no nested retirement can bypass a FIFO
        // generation barrier or release admission before these destructors.
        drop(items);
        drop(std::mem::take(&mut self.metadata));
        drop(std::mem::take(&mut self.outline));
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
    /// A root for `data`, which `retire` receives when the last clone of
    /// the root is dropped.
    pub fn new(data: Data, retire: Retire) -> Self {
        Self(Rc::new(Owner {
            data: Some(data),
            retire,
        }))
    }
    /// A root for a copy of `content`, built on this thread. It clones the
    /// supplied graph, so large prose is better built as [`Data`] on a worker
    /// and given to [`Self::new`]. Clones of a root share it rather than
    /// copying the graph.
    pub fn snapshot(content: &markdown::Content, retire: Retire) -> Self {
        Self::new(Data::snapshot(content), retire)
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_items(items: &[markdown::Item], retire: Retire) -> Self {
        Self::new(Data::items(items.to_vec()), retire)
    }
    pub fn items(&self) -> &[markdown::Item] {
        &self.0.data.as_ref().expect("live document root").items
    }
    fn metadata(&self, path: &[u32]) -> Option<&Metadata> {
        let mut metadata = &self.0.data.as_ref()?.metadata;
        for &index in path {
            metadata = metadata.children.get(index as usize)?;
        }
        Some(metadata)
    }
    /// Text bytes, nodes and code rows under the root.
    pub fn census(&self) -> [usize; 3] {
        let stats = self.stats(&[]);
        [stats.bytes, stats.nodes, stats.code_rows]
    }
    pub fn stats(&self, path: &[u32]) -> Stats {
        self.metadata(path)
            .map_or_else(Stats::default, |metadata| metadata.stats)
    }
    pub fn code_lines(&self, path: &[u32]) -> Option<virtualized::LineRanges> {
        self.metadata(path)?.code_lines.clone()
    }
    /// Logical identities depend on the caller's item/root prefix. Bind the
    /// worker's flat outline once per immutable document and namespace; future
    /// rows share slices rather than walking or cloning the complete graph.
    /// The first bind remains O(logical metadata) UI work, without body scans.
    pub fn logical_ranges(
        &self,
        item: &Arc<str>,
        prefix: &[u32],
        path: &[u32],
        chunk: bool,
    ) -> virtualized::LogicalRanges {
        let Some(metadata) = self.metadata(path) else {
            return Default::default();
        };
        let data = self.0.data.as_ref().expect("live document");
        let key = Binding {
            item: item.clone(),
            prefix: prefix.into(),
        };
        let mut bound = data.bound.borrow_mut();
        let source = bound
            .entry(key)
            .or_insert_with(|| {
                data.outline
                    .iter()
                    .map(|leaf| {
                        let mut path = Vec::with_capacity(prefix.len() + leaf.path.len());
                        path.extend_from_slice(prefix);
                        path.extend_from_slice(&leaf.path);
                        virtualized::LogicalRange {
                            identity: virtualized::logical_identity(item, &path),
                            bytes: 0..leaf.bytes,
                            chunk: false,
                        }
                    })
                    .collect::<Vec<_>>()
                    .into()
            })
            .clone();
        virtualized::LogicalRanges::shared(source, metadata.outline.clone(), chunk)
    }
    pub fn node(&self, path: &[u32]) -> Option<Node<'_>> {
        fn descend<'a>(items: &'a [markdown::Item], path: &[u32]) -> Option<Node<'a>> {
            let Some((&index, rest)) = path.split_first() else {
                return Some(Node::Items(items));
            };
            let item = items.get(index as usize)?;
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
        descend(self.items(), path)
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
        inspect(&data.items, &mut small, &mut four);
        assert!(small > 500 && four > 200);
        assert_eq!(data.metadata.stats.leaves, small);
        assert!(!data.metadata.stats.inline());
        assert_eq!(data.outline.len(), small);
        let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
        assert!(
            data.metadata.stats.estimate(settings) > 800.0 * 10.0,
            "large composite estimates prevent each nested initial window mounting its complete tree"
        );
        assert!(data.metadata.stats.estimate(settings).is_finite());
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
