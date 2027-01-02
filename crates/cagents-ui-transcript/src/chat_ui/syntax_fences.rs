//! Prepared syntax for the transcript's fenced code.
//!
//! The transcript owns each fence's two palettes and any inline continuation.
//! Worker publications share only settled highlights with the renderer.

use super::{markdown, monospace, prose_document};
use crate::settings::SyntaxTheme;
use cosmic::iced::{self, widget::text::Span};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// Larger fences are drawn plain instead of synchronously highlighting their full source.
pub const MAX_BYTES: usize = 64 * 1024;

/// A fenced block ready to draw: its highlighting in each palette, in the
/// order [`crate::diff_view::SyntaxLines`] uses.
///
/// Built once when the block's text changes, so a frame costs a reference
/// count rather than a pass over the block's lines. The highlighting is kept
/// as [runs](Highlight) over the block's text rather than as spans: an answer
/// holds every fence it has for as long as it is open, while only the rows on
/// screen draw one. A block opened to be [extended](Self::extend) keeps where
/// its last whole line left the highlighter, so the fence an answer is still
/// writing costs a refresh the lines that arrived in it rather than every
/// line it has.
pub struct CodeBlock {
    palettes: [Highlight; 2],
    /// Where the block resumes if its text grows, for as long as it may.
    tail: Option<Tail>,
}

/// A block as its last whole line left it. Anything after that line is drawn
/// provisionally and done again when more of it arrives.
struct Tail {
    /// The fence's info string, which chooses the grammar.
    language: Option<String>,
    /// The grammar's state after the whole lines; `None` for a block drawn
    /// plain.
    highlighter: Option<crate::diff_view::SnippetHighlighter>,
    /// The whole lines a highlighted block was continued from, which more of
    /// the same fence starts with. Empty for a plain block, whose drawing
    /// depends on nothing but the text it is given.
    text: String,
    /// How many of each palette's runs draw them.
    runs: [usize; 2],
    /// Incremental fingerprint hashers at the end of those settled runs.
    hashers: [cagents_ui_kit::fingerprint::Hasher; 2],
}

/// One palette's highlighting of a block: where each token of its text ends
/// and the style it is set in, without the text itself.
///
/// A token costs a few bytes here rather than a span and a copy of its text
/// (#1072). [`Self::spans`] turns a range of the block's text back into the
/// spans the block always drew, for the rows that are being drawn. Line
/// endings are not tokens: a run's text starts where the one before it ended,
/// and spans are cut at each line. A plain block keeps no runs at all.
#[derive(Clone, Debug, Default)]
pub struct Highlight(Arc<Runs>);

#[derive(Debug, Default)]
struct Runs {
    /// Whether the block is highlighted at all: an empty highlighted line
    /// draws nothing but its ending, where a plain one draws an empty span.
    highlighted: bool,
    runs: Box<[Run]>,
    styles: Box<[Style]>,
    /// The whole block drawn, for as long as a row drawing it holds it. A
    /// block short enough to be one paragraph is drawn whole every time its
    /// row is built, and a paragraph shapes again whenever its spans are new
    /// ones; a row scrolled away lets them go.
    all: std::sync::Mutex<Option<std::sync::Weak<[Span<'static, markdown::Uri>]>>>,
    /// What [`Highlight::fingerprint`] gives, worked out once the runs are
    /// written, which they never are again.
    fingerprint: std::sync::OnceLock<u64>,
}

/// Runs draw the same where they end at the same bytes in the same styles,
/// whatever order a block streamed in pieces first met those styles in.
impl PartialEq for Runs {
    fn eq(&self, other: &Self) -> bool {
        self.highlighted == other.highlighted
            && self.runs.len() == other.runs.len()
            && self.runs.iter().zip(&other.runs).all(|(run, theirs)| {
                run.end == theirs.end
                    && self.styles[usize::from(run.style)]
                        == other.styles[usize::from(theirs.style)]
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Run {
    end: u32,
    style: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Style {
    color: Option<iced::Color>,
    font: Option<iced::Font>,
}

impl PartialEq for Highlight {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

impl Highlight {
    /// Draws each line of `text` whole, in the colour `tone` gives it.
    pub fn lines(text: &str, tone: impl Fn(&str) -> Option<iced::Color>) -> Self {
        let mut writer = Writer::new();
        let mut end = 0;
        for line in text.split_inclusive('\n') {
            end += line.len();
            writer.push(end, &Span::new("").color_maybe(tone(line)));
        }
        writer.finish()
    }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Whether this highlighting is still held anywhere, asked later.
    #[cfg(any(test, feature = "test-support"))]
    pub fn watch(&self) -> impl Fn() -> bool + use<> {
        let weak = Arc::downgrade(&self.0);
        move || weak.strong_count() > 0
    }

    /// A hash of how this draws its block, equal for highlights that
    /// [compare](PartialEq) equal, so a kept block can tell a recoloured
    /// fence, such as after the syntax theme changes, from the same one.
    pub fn fingerprint(&self) -> u64 {
        *self.0.fingerprint.get_or_init(|| {
            use std::hash::{Hash, Hasher};
            let Runs {
                highlighted,
                runs,
                styles,
                ..
            } = &*self.0;
            let mut hasher = cagents_ui_kit::fingerprint::hasher();
            highlighted.hash(&mut hasher);
            for run in runs {
                let Style { color, font } = styles[usize::from(run.style)];
                (run.end, color.map(iced::Color::into_rgba8), font).hash(&mut hasher);
            }
            runs.len().hash(&mut hasher);
            hasher.finish()
        })
    }

    /// A hash of how this highlight draws `text[range]` alone, independent of
    /// lines outside `range`. Appending new lines to a growing code block
    /// leaves earlier settled lines' fingerprints unchanged.
    pub fn line_fingerprint(&self, text: &str, range: std::ops::Range<usize>) -> u64 {
        use std::hash::{Hash, Hasher};
        let Runs {
            highlighted,
            runs,
            styles,
            ..
        } = &*self.0;
        let source = &text[range.clone()];
        let line = source
            .strip_suffix("\r\n")
            .or_else(|| source.strip_suffix('\n'))
            .unwrap_or(source);
        let content_end = range.start + line.len();
        let mut hasher = cagents_ui_kit::fingerprint::hasher();
        (*highlighted, source).hash(&mut hasher);
        if *highlighted && range.start < content_end {
            let mut at = runs.partition_point(|run| (run.end as usize) <= range.start);
            while let Some(run) = runs.get(at) {
                let style = styles[usize::from(run.style)];
                let end = (run.end as usize).min(content_end);
                (
                    end - range.start,
                    style.color.map(iced::Color::into_rgba8),
                    style.font,
                )
                    .hash(&mut hasher);
                if (run.end as usize) >= content_end {
                    break;
                }
                at += 1;
            }
        }
        hasher.finish()
    }

    fn retained_bytes(&self) -> usize {
        std::mem::size_of_val(&*self.0.runs) + std::mem::size_of_val(&*self.0.styles)
    }

    /// The spans that draw all of `text`, the block this highlights; the
    /// same ones each time for a block short enough to be [one
    /// paragraph](CodeBlock::PARAGRAPH).
    pub fn all(&self, text: &str) -> Arc<[Span<'static, markdown::Uri>]> {
        if text.len() > CodeBlock::PARAGRAPH {
            return self.spans(text, 0..text.len());
        }
        let mut all = self
            .0
            .all
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(drawn) = all.as_ref().and_then(std::sync::Weak::upgrade) {
            debug_assert_eq!(
                drawn.iter().map(|span| span.text.len()).sum::<usize>(),
                text.len(),
                "a highlight draws the one block it was made for"
            );
            return drawn;
        }
        let drawn = self.spans(text, 0..text.len());
        *all = Some(Arc::downgrade(&drawn));
        drawn
    }

    /// The spans that draw `range` of `text`, the block this highlights:
    /// each line's tokens in their styles, then its ending on its own. A line
    /// the monospace face covers names that face, so shaping does not rank
    /// every installed face for it. `range` starts and ends at lines.
    pub fn spans(
        &self,
        text: &str,
        range: std::ops::Range<usize>,
    ) -> Arc<[Span<'static, markdown::Uri>]> {
        let Runs {
            highlighted,
            runs,
            styles,
            ..
        } = &*self.0;
        let mut spans = Vec::new();
        let mut run = runs.partition_point(|run| (run.end as usize) <= range.start);
        let mut start = range.start;
        for source in text[range].split_inclusive('\n') {
            let (line, ending) = if let Some(line) = source.strip_suffix("\r\n") {
                (line, "\r\n")
            } else if let Some(line) = source.strip_suffix('\n') {
                (line, "\n")
            } else {
                (source, "")
            };
            let first = spans.len();
            if !highlighted {
                spans.push(Span::new(line.to_owned()));
            } else {
                let end = start + line.len();
                let mut at = start;
                while at < end {
                    while runs.get(run).is_some_and(|run| (run.end as usize) <= at) {
                        run += 1;
                    }
                    let (until, style) = runs.get(run).map_or((end, Style::default()), |run| {
                        ((run.end as usize).min(end), styles[usize::from(run.style)])
                    });
                    let mut span = Span::new(text[at..until].to_owned());
                    span.color = style.color;
                    span.font = style.font;
                    spans.push(span);
                    at = until;
                }
            }
            if monospace::covers(line) {
                for span in &mut spans[first..] {
                    span.font = Some(monospace::concrete(span.font.unwrap_or(CodeBlock::FONT)));
                }
            }
            if !ending.is_empty() {
                spans.push(Span::new(ending));
            }
            start += source.len();
        }
        spans.into()
    }
}

fn highlighted_hasher() -> cagents_ui_kit::fingerprint::Hasher {
    use std::hash::Hash;
    let mut hasher = cagents_ui_kit::fingerprint::hasher();
    true.hash(&mut hasher);
    hasher
}

/// A palette's runs as a block is written: the runs and the styles they
/// name, each style once.
struct Writer {
    runs: Vec<Run>,
    styles: Vec<Style>,
    hasher: cagents_ui_kit::fingerprint::Hasher,
}

impl Writer {
    fn new() -> Self {
        Self {
            runs: Vec::new(),
            styles: Vec::new(),
            hasher: highlighted_hasher(),
        }
    }

    fn resume(
        highlight: &Highlight,
        runs: usize,
        hasher: &cagents_ui_kit::fingerprint::Hasher,
    ) -> Self {
        Self {
            runs: highlight.0.runs[..runs].to_vec(),
            styles: highlight.0.styles.to_vec(),
            hasher: hasher.clone(),
        }
    }

    /// Ends the run `span` starts at `end`, a byte of the block.
    fn push(&mut self, end: usize, span: &Span<'_>) {
        use std::hash::Hash;
        let style = Style {
            color: span.color,
            font: span.font,
        };
        let index = self
            .styles
            .iter()
            .position(|known| *known == style)
            .unwrap_or_else(|| {
                self.styles.push(style);
                self.styles.len() - 1
            });
        let end = u32::try_from(end).expect("a highlighted block is within the highlight limit");
        self.runs.push(Run {
            end,
            style: u16::try_from(index).expect("a theme has fewer styles than a block has bytes"),
        });
        (end, style.color.map(iced::Color::into_rgba8), style.font).hash(&mut self.hasher);
    }

    fn finish(mut self) -> Highlight {
        use std::hash::{Hash, Hasher};
        self.runs.len().hash(&mut self.hasher);
        let value = self.hasher.finish();
        let fingerprint = std::sync::OnceLock::new();
        let _ = fingerprint.set(value);
        Highlight(Arc::new(Runs {
            highlighted: true,
            runs: self.runs.into(),
            styles: self.styles.into(),
            all: Default::default(),
            fingerprint,
        }))
    }
}

impl CodeBlock {
    /// Owned highlighting storage. A plain block's palettes share one
    /// backing; count it once. Highlighter state is not estimated.
    pub fn retained_bytes(&self) -> usize {
        self.palettes[0].retained_bytes()
            + if self.palettes[0].ptr_eq(&self.palettes[1]) {
                0
            } else {
                self.palettes[1].retained_bytes()
            }
            + self.tail.as_ref().map_or(0, |tail| tail.text.capacity())
    }

    /// Share immutable prepared palettes across worker snapshots. Streaming
    /// highlighter continuations are never cloned or transferred this way.
    fn settled_clone(&self) -> Self {
        Self {
            palettes: self.palettes.clone(),
            tail: None,
        }
    }

    fn is_settled(&self) -> bool {
        self.tail.is_none()
    }

    /// The font a block's paragraph is set in. Its spans name their own only
    /// where highlighting or [`monospace`] chose one, relative to this.
    pub const FONT: iced::Font = iced::Font::MONOSPACE;

    /// The most bytes of a block drawn as one paragraph; a longer one is drawn
    /// a row per line.
    pub const PARAGRAPH: usize = prose_document::INLINE_CODE_BYTES;

    /// A block that will not change.
    pub fn new(language: Option<&str>, code: &str, theme: SyntaxTheme) -> Self {
        let Some(language) = language.filter(|_| Self::highlighted(code)) else {
            return Self {
                palettes: Default::default(),
                tail: None,
            };
        };
        let mut highlighter = crate::diff_view::SnippetHighlighter::new(language, theme);
        let mut palettes = [Writer::new(), Writer::new()];
        let mut start = 0;
        for source in code.split_inclusive('\n') {
            let syntax = highlighter.line(source);
            let line = source
                .strip_suffix("\r\n")
                .or_else(|| source.strip_suffix('\n'))
                .unwrap_or(source);
            for (writer, syntax) in palettes.iter_mut().zip(&syntax) {
                let mut end = start;
                for span in crate::diff_view::syntax_spans(line, syntax) {
                    end += span.text.len();
                    writer.push(end, &span);
                }
            }
            start += source.len();
        }
        Self {
            palettes: palettes.map(Writer::finish),
            tail: None,
        }
    }

    /// A block that more text may be [added to](Self::extend).
    fn open(language: Option<&str>, code: &str, theme: SyntaxTheme) -> Self {
        let mut block = Self {
            palettes: Default::default(),
            tail: Some(Tail {
                language: language.map(str::to_owned),
                highlighter: language
                    .filter(|_| Self::highlighted(code))
                    .map(|language| crate::diff_view::SnippetHighlighter::new(language, theme)),
                text: String::new(),
                runs: [0; 2],
                hashers: [highlighted_hasher(), highlighted_hasher()],
            }),
        };
        block.write(code);
        block
    }

    /// Bytes already committed as whole lines in this block's continuation.
    fn settled_bytes(&self) -> usize {
        self.tail.as_ref().map_or(0, |tail| tail.text.len())
    }

    /// Whether a block holding `code` is small enough to highlight.
    fn highlighted(code: &str) -> bool {
        code.len() <= MAX_BYTES
    }

    /// Makes this the block for `code`, and says whether it could: `code` has
    /// to be the same fence with the same whole lines and anything at all
    /// after them. A block that could not is left as it was.
    ///
    /// The lines are compared rather than assumed, because the caller only
    /// knows that this was the last fence it saw, not that the Markdown still
    /// reads the same text into it.
    fn extend(&mut self, language: Option<&str>, code: &str) -> bool {
        let Some(tail) = &self.tail else {
            return false;
        };
        let wanted = language.is_some() && Self::highlighted(code);
        if tail.language.as_deref() != language
            || tail.highlighter.is_some() != wanted
            || !code.starts_with(tail.text.as_str())
        {
            return false;
        }
        self.write(code);
        true
    }

    /// Gives up the state a block is extended from, once it will not be.
    fn settle(&mut self) {
        self.tail = None;
    }

    /// Highlights everything in `code` past the block's whole lines.
    fn write(&mut self, code: &str) {
        let Some(tail) = &mut self.tail else {
            return;
        };
        let Some(highlighter) = &mut tail.highlighter else {
            // A plain block has no runs in either palette, but what it drew
            // whole was its old text.
            self.palettes = Default::default();
            return;
        };
        let mut palettes = [0, 1].map(|index| {
            Writer::resume(
                &self.palettes[index],
                tail.runs[index],
                &tail.hashers[index],
            )
        });
        let mut start = tail.text.len();
        for source in code[start..].split_inclusive('\n') {
            let whole = source.ends_with('\n');
            let syntax = if whole {
                highlighter.line(source)
            } else {
                highlighter.unfinished(source)
            };
            let line = source
                .strip_suffix("\r\n")
                .or_else(|| source.strip_suffix('\n'))
                .unwrap_or(source);
            for (writer, syntax) in palettes.iter_mut().zip(&syntax) {
                let mut end = start;
                for span in crate::diff_view::syntax_spans(line, syntax) {
                    end += span.text.len();
                    writer.push(end, &span);
                }
            }
            start += source.len();
            if whole {
                tail.text.push_str(source);
                tail.runs = [palettes[0].runs.len(), palettes[1].runs.len()];
                tail.hashers = [palettes[0].hasher.clone(), palettes[1].hasher.clone()];
            }
        }
        self.palettes = palettes.map(Writer::finish);
    }

    /// The block's highlighting in the palette the current appearance uses.
    pub fn highlight(&self, dark: bool) -> &Highlight {
        &self.palettes[usize::from(dark)]
    }
}

pub use cagents_ui_kit::code_fence::fence_language;

/// Immutable highlights for one appearance, shared by retained rows.
#[derive(Clone)]
pub struct Palette(PaletteBlocks);

#[derive(Clone)]
enum PaletteBlocks {
    Inline(Arc<HashMap<u64, Highlight>>),
    Published(Arc<PublishedBlocks>, bool),
}

type PublishedBlocks = imbl::HashMap<u64, Arc<CodeBlock>>;

impl Palette {
    fn lookup(&self, key: u64) -> Option<&Highlight> {
        match &self.0 {
            PaletteBlocks::Inline(blocks) => blocks.get(&key),
            PaletteBlocks::Published(blocks, dark) => Some(blocks.get(&key)?.highlight(*dark)),
        }
    }

    pub fn get(&self, language: Option<&str>, code: &str) -> Option<&Highlight> {
        if code.len() > MAX_BYTES {
            return None;
        }
        self.lookup(fence_key(language, code))
    }

    /// The [fingerprint](Highlight::fingerprint) of the fence whose
    /// [key](fence_key) is `fence`, or `None` when it is drawn plain.
    pub fn fingerprint(&self, fence: u64) -> Option<u64> {
        self.lookup(fence).map(Highlight::fingerprint)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (PaletteBlocks::Inline(a), PaletteBlocks::Inline(b)) => Arc::ptr_eq(a, b),
            (PaletteBlocks::Published(a, dark), PaletteBlocks::Published(b, other_dark)) => {
                dark == other_dark && Arc::ptr_eq(a, b)
            }
            _ => false,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn watch(&self) -> Box<dyn Fn() -> bool> {
        match &self.0 {
            PaletteBlocks::Inline(blocks) => {
                let weak = Arc::downgrade(blocks);
                Box::new(move || weak.strong_count() > 0)
            }
            PaletteBlocks::Published(blocks, _) => {
                let weak = Arc::downgrade(blocks);
                Box::new(move || weak.strong_count() > 0)
            }
        }
    }
}

/// Syntax associated with one parsed item, including any presentation it carries.
#[derive(Default)]
pub struct Fences {
    blocks: HashMap<u64, CodeBlock>,
    /// Only the final admitted inline fence can be continued on the next update.
    open: Option<u64>,
    published: Option<Arc<PublishedBlocks>>,
}

/// The worker retains finished blocks plus an optional open continuation for
/// the last growing fence. Published snapshots share only settled blocks.
#[derive(Default)]
pub struct WorkerFences {
    blocks: Arc<PublishedBlocks>,
    index: Option<FenceIndex>,
    open: Option<WorkerTail>,
}

struct WorkerTail {
    key: u64,
    theme: SyntaxTheme,
    block: CodeBlock,
}

#[derive(Default)]
struct FenceIndex {
    items: usize,
    // Only positions that contain admitted fences need entries.
    keys_by_item: Vec<(usize, Vec<u64>)>,
    occurrences: HashMap<u64, usize>,
}

impl WorkerFences {
    pub fn prepare<'a>(
        &mut self,
        items: impl IntoIterator<Item = &'a markdown::Item>,
        theme: SyntaxTheme,
        cancelled: &AtomicBool,
    ) -> Work {
        self.refresh(0, items, theme, false, cancelled)
    }

    /// Update from an exact unchanged prefix and the new items after it.
    /// The previous state must describe the same prefix in the same theme.
    pub fn prepare_publication<'a>(
        &mut self,
        unchanged: usize,
        total: usize,
        changed: impl IntoIterator<Item = &'a markdown::Item>,
        theme: SyntaxTheme,
        growing: bool,
        cancelled: &AtomicBool,
    ) -> Work {
        let work = self.refresh(unchanged, changed, theme, growing, cancelled);
        debug_assert!(
            cancelled.load(Ordering::Relaxed)
                || self
                    .index
                    .as_ref()
                    .is_some_and(|index| index.items == total)
        );
        work
    }

    fn refresh<'a>(
        &mut self,
        unchanged: usize,
        items: impl IntoIterator<Item = &'a markdown::Item>,
        theme: SyntaxTheme,
        growing: bool,
        cancelled: &AtomicBool,
    ) -> Work {
        // Reusing a published map seeds the drawing cache without asserting
        // that its block positions belong to this parser.
        let seed = self
            .index
            .is_none()
            .then(|| std::mem::take(&mut self.blocks));
        let mut open = self.open.take().filter(|tail| tail.theme == theme);
        let index = self.index.get_or_insert_with(FenceIndex::default);
        debug_assert!(unchanged <= index.items);
        index.items = unchanged;
        let mut removed = Vec::new();
        let boundary = index
            .keys_by_item
            .partition_point(|(item, _)| *item < unchanged);
        for (_, keys) in index.keys_by_item.drain(boundary..) {
            for key in keys {
                let count = index.occurrences.get_mut(&key).expect("indexed fence");
                *count -= 1;
                if *count == 0 {
                    removed.push(key);
                }
            }
        }
        let mut work = Work::default();
        // Keep one lazy job owner so adjacent fences share the grammar lease.
        let mut syntax_job = None;
        let mut items = items.into_iter().peekable();
        let mut saw_item = false;
        let mut last_fence_key = None;
        while let Some(item) = items.next() {
            if cancelled.load(Ordering::Relaxed) {
                break;
            }
            saw_item = true;
            last_fence_key = None;
            let is_last_item = items.peek().is_none();
            let mut keys = Vec::new();
            for_each_fence([item], &mut |language, code| {
                if cancelled.load(Ordering::Relaxed) || code.len() > MAX_BYTES {
                    return;
                }
                let key = fence_key(language, code);
                last_fence_key = Some(key);
                keys.push(key);
                let count = index.occurrences.entry(key).or_default();
                *count += 1;
                if *count != 1 || self.blocks.contains_key(&key) {
                    return;
                }
                if let Some(block) = seed.as_ref().and_then(|blocks| blocks.get(&key)).cloned() {
                    Arc::make_mut(&mut self.blocks).insert(key, block);
                    return;
                }
                let language = language.and_then(fence_language);
                if language.is_some() {
                    syntax_job.get_or_insert_with(crate::diff_view::syntax_lease);
                }
                let prev_settled = open.as_ref().map_or(0, |tail| tail.block.settled_bytes());
                if let Some(tail) = &mut open
                    && tail.block.extend(language, code)
                {
                    work.prepared(code.len().saturating_sub(prev_settled));
                    tail.key = key;
                    Arc::make_mut(&mut self.blocks)
                        .insert(key, Arc::new(tail.block.settled_clone()));
                    return;
                }
                work.prepared(code.len());
                let block = if growing && is_last_item {
                    let opened = CodeBlock::open(language, code, theme);
                    let settled = Arc::new(opened.settled_clone());
                    open = Some(WorkerTail {
                        key,
                        theme,
                        block: opened,
                    });
                    settled
                } else {
                    Arc::new(CodeBlock::new(language, code, theme))
                };
                Arc::make_mut(&mut self.blocks).insert(key, block);
            });
            if !keys.is_empty() {
                index.keys_by_item.push((index.items, keys));
            }
            index.items += 1;
        }
        // Reopening a suffix may leave some of its earlier keys in the new
        // suffix. Keep their blocks, and any still used by the prefix.
        for &key in &removed {
            if index.occurrences.get(&key) == Some(&0) {
                index.occurrences.remove(&key);
                Arc::make_mut(&mut self.blocks).remove(&key);
            }
        }
        self.open = if growing && !cancelled.load(Ordering::Relaxed) {
            if saw_item {
                open.filter(|tail| last_fence_key == Some(tail.key))
            } else if removed.is_empty() {
                open
            } else {
                None
            }
        } else {
            None
        };
        work
    }

    /// Share settled highlights while the canonical state stays on the worker.
    pub fn snapshot(&self) -> Self {
        Self {
            blocks: self.blocks.clone(),
            index: None,
            open: None,
        }
    }

    /// Transfer the settled blocks once the worker has finished with them.
    pub fn publish(self) -> Fences {
        Fences {
            published: Some(self.blocks),
            ..Fences::default()
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }
}

/// Inline parsing can append to its last fence or recolour the same document.
pub enum InlineEdit {
    Update,
    Recolour,
}

#[derive(Default)]
pub struct Work {
    #[cfg(any(test, feature = "test-support"))]
    counts: (usize, usize),
}

impl Work {
    fn prepared(&mut self, _bytes: usize) {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.counts.0 += 1;
            self.counts.1 += _bytes;
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn counts(&self) -> (usize, usize) {
        self.counts
    }
}

impl Fences {
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
            && self
                .published
                .as_ref()
                .is_none_or(|blocks| blocks.is_empty())
    }

    pub fn retained_bytes(&self) -> usize {
        if let Some(blocks) = &self.published {
            blocks.values().map(|block| block.retained_bytes()).sum()
        } else {
            self.blocks.values().map(CodeBlock::retained_bytes).sum()
        }
    }

    pub fn palette(&self, dark: bool) -> Palette {
        if let Some(blocks) = &self.published {
            return Palette(PaletteBlocks::Published(blocks.clone(), dark));
        }
        Palette(PaletteBlocks::Inline(Arc::new(
            self.blocks
                .iter()
                .map(|(key, block)| (*key, block.highlight(dark).clone()))
                .collect(),
        )))
    }

    /// Seed another worker from settled highlights. A last candidate is
    /// excluded even if the same text also occurred in an earlier fence.
    pub fn reusable(&self) -> WorkerFences {
        let blocks = self.published.clone().unwrap_or_else(|| {
            Arc::new(
                self.blocks
                    .iter()
                    .filter(|(key, block)| Some(**key) != self.open && block.is_settled())
                    .map(|(key, block)| (*key, Arc::new(block.settled_clone())))
                    .collect(),
            )
        });
        WorkerFences {
            blocks,
            index: None,
            open: None,
        }
    }

    /// Keep the drawing and release the state used to append to it.
    pub fn settle(&mut self) {
        if let Some(block) = self.open.take().and_then(|key| self.blocks.get_mut(&key)) {
            block.settle();
        }
    }

    pub fn inline<'a>(
        &mut self,
        items: impl IntoIterator<Item = &'a markdown::Item>,
        theme: SyntaxTheme,
        edit: InlineEdit,
    ) {
        let mut published = self.published.take();
        let continuing = match edit {
            InlineEdit::Update => true,
            InlineEdit::Recolour => {
                let continuing = self.open.take().is_some();
                self.blocks.clear();
                published = None;
                continuing
            }
        };
        let mut previous = std::mem::take(&mut self.blocks);
        let mut open = self.open.take();
        let mut last = None;
        for_each_fence(items, &mut |language, code| {
            if code.len() > MAX_BYTES {
                return;
            }
            let key = fence_key(language, code);
            last = Some(key);
            self.blocks.entry(key).or_insert_with(|| {
                let language = language.and_then(fence_language);
                previous
                    .remove(&key)
                    .or_else(|| Some(published.as_ref()?.get(&key)?.settled_clone()))
                    .or_else(|| {
                        if !continuing {
                            return None;
                        }
                        let mut block = previous.remove(&open.take()?)?;
                        block.extend(language, code).then_some(block)
                    })
                    .unwrap_or_else(|| CodeBlock::open(language, code, theme))
            });
        });
        self.open = if continuing { last } else { None };
        for (key, block) in &mut self.blocks {
            if Some(*key) != self.open {
                block.settle();
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn block(&self, language: Option<&str>, code: &str) -> Option<&CodeBlock> {
        if code.len() > MAX_BYTES {
            return None;
        }
        let key = fence_key(language, code);
        if let Some(blocks) = &self.published {
            return blocks.get(&key).map(Arc::as_ref);
        }
        self.blocks.get(&key)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn len(&self) -> usize {
        self.published
            .as_ref()
            .map_or_else(|| self.blocks.len(), |blocks| blocks.len())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn is_settled(&self) -> bool {
        self.open.is_none() && self.blocks.values().all(CodeBlock::is_settled)
    }
}

/// Visits all fences in display order, including those in quotes and lists.
pub fn for_each_fence<'a>(
    items: impl IntoIterator<Item = &'a markdown::Item>,
    visit: &mut impl FnMut(Option<&'a str>, &'a str),
) {
    for item in items {
        match item {
            markdown::Item::CodeBlock { language, code, .. } => visit(language.as_deref(), code),
            markdown::Item::List { bullets, .. } => {
                for bullet in bullets {
                    let (markdown::Bullet::Point { items } | markdown::Bullet::Task { items, .. }) =
                        bullet;
                    for_each_fence(items, visit);
                }
            }
            markdown::Item::Quote(items) => for_each_fence(items, visit),
            _ => {}
        }
    }
}

/// Cache by the full fence info string. Only the grammar uses its first word.
/// What a fence is found by: its info string and code. It names their
/// content, so it also keys a block drawing that fence.
pub(crate) fn fence_key(language: Option<&str>, code: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = cagents_ui_kit::fingerprint::hasher();
    language.unwrap_or_default().hash(&mut hasher);
    code.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_block_is_settled_and_an_open_one_is_not() {
        let theme = SyntaxTheme::Mocha;
        let code = "let value = 1;";
        assert!(CodeBlock::new(Some("rust"), code, theme).is_settled());
        assert!(!CodeBlock::open(Some("rust"), code, theme).is_settled());
    }

    #[test]
    fn worker_reuses_only_unchanged_keys_and_publishes_both_palettes() {
        const THEME: SyntaxTheme = SyntaxTheme::Mocha;
        const FIXED: &str = "let stable = 1;\n";
        const ORIGINAL: &str = "let changed = 2;\n";
        const REPLACEMENT: &str = "let changed = 3;\n";
        let markdown = |tail| {
            markdown::Content::parse(&format!(
                "> ```rust,ignore\n> {FIXED}> ```\n\n```rust\n{tail}```\n"
            ))
        };
        let mut cache = WorkerFences::default();
        let cancelled = AtomicBool::new(false);
        let original = markdown(ORIGINAL);
        let cold = cache.prepare(original.items(), THEME, &cancelled);
        assert_eq!(cold.counts(), (2, FIXED.len() + ORIGINAL.len()));
        let published = cache.snapshot().publish();
        let light = published.palette(false);
        let dark = published.palette(true);
        assert!(light.ptr_eq(&published.palette(false)));
        assert!(dark.ptr_eq(&published.palette(true)));
        assert!(published.is_settled());
        assert!(dark.get(Some("rust"), FIXED).is_none());
        let fixed = dark.get(Some("rust,ignore"), FIXED).unwrap();
        assert!(
            fixed.ptr_eq(
                cache
                    .snapshot()
                    .publish()
                    .block(Some("rust,ignore"), FIXED)
                    .unwrap()
                    .highlight(true)
            )
        );

        assert_eq!(
            cache.prepare(original.items(), THEME, &cancelled).counts(),
            (0, 0)
        );
        let replaced = markdown(REPLACEMENT);
        assert_eq!(
            cache.prepare(replaced.items(), THEME, &cancelled).counts(),
            (1, REPLACEMENT.len())
        );
        let updated = cache.snapshot().publish();
        assert!(updated.block(Some("rust"), ORIGINAL).is_none());
        assert!(
            fixed.ptr_eq(
                updated
                    .block(Some("rust,ignore"), FIXED)
                    .unwrap()
                    .highlight(true)
            )
        );
        assert_draws(
            updated.block(Some("rust"), REPLACEMENT).unwrap(),
            REPLACEMENT,
            &reference(Some("rust"), REPLACEMENT, THEME),
            "replacement",
        );
    }

    #[test]
    fn growing_publications_keep_duplicate_prefix_fences_and_retire_replaced_keys() {
        const THEME: SyntaxTheme = SyntaxTheme::Auto;
        const FIXED: &str = "let stable = 1;\n";
        const OLD: &str = "let removed = 2;\n";
        const NEW: &str = "let added = 3;\n";
        let cancelled = AtomicBool::new(false);
        let first = markdown::Content::parse(&format!(
            "```rust\n{FIXED}```\n\n> ```rust\n> {FIXED}> ```\n\n```rust\n{OLD}```\n"
        ));
        assert_eq!(first.items().len(), 3);
        let mut cache = WorkerFences::default();
        let cold = cache.prepare_publication(0, 3, first.items(), THEME, true, &cancelled);
        assert_eq!(cold.counts(), (2, FIXED.len() + OLD.len()));
        let before = cache.snapshot().publish().palette(true);

        let replacement = markdown::Content::parse(&format!("```rust\n{NEW}```\n"));
        let grown = cache.prepare_publication(1, 2, replacement.items(), THEME, true, &cancelled);
        assert_eq!(grown.counts(), (1, NEW.len()));
        let after = cache.snapshot().publish().palette(true);
        assert!(after.get(Some("rust"), OLD).is_none());
        assert!(after.get(Some("rust"), NEW).is_some());
        assert!(before.get(Some("rust"), OLD).is_some());
        assert!(before.get(Some("rust"), NEW).is_none());
        assert!(
            before
                .get(Some("rust"), FIXED)
                .unwrap()
                .ptr_eq(after.get(Some("rust"), FIXED).unwrap())
        );

        let prose = markdown::Content::parse("More prose.");
        let edited = cache.prepare_publication(2, 3, prose.items(), THEME, true, &cancelled);
        assert_eq!(edited.counts(), (0, 0));
        assert!(after.ptr_eq(&cache.snapshot().publish().palette(true)));

        let truncated = cache.prepare_publication(1, 1, [], THEME, false, &cancelled);
        assert_eq!(truncated.counts(), (0, 0));
        let final_fences = cache.publish();
        assert_eq!(final_fences.len(), 1);
        assert!(final_fences.block(Some("rust"), FIXED).is_some());
        assert!(final_fences.block(Some("rust"), NEW).is_none());
    }

    #[test]
    fn the_last_inline_candidate_is_never_a_worker_seed() {
        const THEME: SyntaxTheme = SyntaxTheme::Auto;
        const FIRST: &str = "```rust\nlet first = 1;\n```\n\n";
        let initial = markdown::Content::parse(&format!("{FIRST}```rust\nlet tail = 2;\n"));
        let mut inline = Fences::default();
        inline.inline(initial.items(), THEME, InlineEdit::Update);
        assert_eq!(inline.len(), 2);
        assert_eq!(inline.reusable().blocks.len(), 1);

        let duplicate = markdown::Content::parse(&format!("{FIRST}{FIRST}"));
        inline.inline(duplicate.items(), THEME, InlineEdit::Update);
        assert!(
            inline
                .block(Some("rust"), "let first = 1;\n")
                .unwrap()
                .is_settled()
        );
        assert_eq!(inline.len(), 1);
        assert!(
            !inline.is_settled(),
            "the last duplicate is still the candidate"
        );
        assert!(inline.reusable().is_empty());

        inline.settle();
        assert!(inline.is_settled());
        assert_eq!(inline.reusable().blocks.len(), 1);
    }

    #[test]
    fn recolouring_an_open_fence_keeps_its_actual_grammar_tail() {
        let open = "/* a comment\n";
        let grown = format!("{open}through the second line */ let count = 2;\n");
        let contents = |code: &str| markdown::Content::parse(&format!("```rust\n{code}"));
        let before = contents(open);
        let mut online = Fences::default();
        let theme = SyntaxTheme::Ocean;
        online.inline(before.items(), SyntaxTheme::Auto, InlineEdit::Update);
        assert!(!online.block(Some("rust"), open).unwrap().is_settled());

        online.inline(before.items(), theme, InlineEdit::Recolour);
        assert!(!online.block(Some("rust"), open).unwrap().is_settled());

        let after = contents(&grown);
        online.inline(after.items(), theme, InlineEdit::Update);
        let block = online.block(Some("rust"), &grown).unwrap();
        assert!(!block.is_settled());
        assert_draws(
            block,
            &grown,
            &reference(Some("rust"), &grown, theme),
            "recoloured tail",
        );
    }

    const THEMES: [SyntaxTheme; 2] = [SyntaxTheme::Auto, SyntaxTheme::SolarizedDark];

    #[test]
    fn code_selection_preserves_source_line_endings_and_trailing_newlines() {
        for code in ["", "line", "line\n", "first\r\nsecond\r\n", "\n\n"] {
            for language in [None, Some("rust")] {
                let block = CodeBlock::new(language, code, SyntaxTheme::Auto);
                for dark in [false, true] {
                    let rendered = block
                        .highlight(dark)
                        .all(code)
                        .iter()
                        .map(|span| span.text.as_ref())
                        .collect::<String>();
                    assert_eq!(rendered, code);
                }
            }
        }
    }

    /// A block highlighted the way it was before it could be continued: the
    /// whole text through [`crate::diff_view::highlight_snippet`], a palette
    /// at a time. The fonts are then named where `Highlight::spans` names them, which
    /// is the one thing it adds.
    fn reference(
        language: Option<&str>,
        code: &str,
        theme: SyntaxTheme,
    ) -> [Vec<Span<'static, markdown::Uri>>; 2] {
        let syntax = language
            .filter(|_| code.len() <= MAX_BYTES)
            .map(|language| crate::diff_view::highlight_snippet(code, language, theme));
        [0, 1].map(|index| {
            let mut spans = Vec::new();
            for (number, source) in code.split_inclusive('\n').enumerate() {
                let line = source
                    .strip_suffix("\r\n")
                    .or_else(|| source.strip_suffix('\n'))
                    .unwrap_or(source);
                let start = spans.len();
                match &syntax {
                    Some(lines) => spans.extend(
                        crate::diff_view::syntax_spans(
                            line,
                            lines[index].get(number).map_or(&[][..], Vec::as_slice),
                        )
                        .into_iter()
                        .map(|span| {
                            let mut owned = Span::new(span.text.into_owned());
                            owned.font = span.font;
                            owned.color = span.color;
                            owned
                        }),
                    ),
                    None => spans.push(Span::new(line.to_owned())),
                }
                if monospace::covers(line) {
                    for span in &mut spans[start..] {
                        span.font = Some(monospace::concrete(span.font.unwrap_or(CodeBlock::FONT)));
                    }
                }
                if source.len() > line.len() {
                    spans.push(Span::new(source[line.len()..].to_owned()));
                }
            }
            spans
        })
    }

    fn assert_draws(
        block: &CodeBlock,
        code: &str,
        expected: &[Vec<Span<'static, markdown::Uri>>; 2],
        case: &str,
    ) {
        for dark in [false, true] {
            assert_eq!(
                block.highlight(dark).all(code).as_ref(),
                expected[usize::from(dark)].as_slice(),
                "{case}, dark: {dark}"
            );
        }
    }

    /// Text whose highlighting depends on the lines before it: a comment and
    /// a string that each run over several lines, so a block continued from
    /// the wrong state colors what follows them wrongly.
    const STATEFUL: &str = "/* a comment\n   that runs on */ fn main() {\n    let text = \"a string\n        over two lines\";\n    // caf\u{e9} \u{2192} done\n\tlet tabbed = 1;\n}\n\n/* open";

    fn sources() -> Vec<(&'static str, String)> {
        vec![
            ("stateful", STATEFUL.to_owned()),
            ("crlf", STATEFUL.replace('\n', "\r\n")),
            ("no final newline", "fn main() {}\nlet x = 1;".to_owned()),
            ("blank lines", "\n\nfn a() {}\n\n\n".to_owned()),
            (
                "a very long line",
                format!(
                    "let long = \"{}\";\nlet next = {}1;\n",
                    "x".repeat(3_000),
                    "1 + ".repeat(300)
                ),
            ),
        ]
    }

    /// Whether a source is short enough to cut finely and check at every
    /// piece; an unfinished line is highlighted again for each piece of it.
    fn short(code: &str) -> bool {
        code.len() < 512
    }

    /// The ways of cutting `code` into the pieces a stream delivers: where a
    /// fixed sequence scatters the cuts, in frames of a set size, and for a
    /// short source a character at a time.
    fn splits(code: &str) -> Vec<Vec<usize>> {
        let boundaries: Vec<usize> = (1..=code.len())
            .filter(|end| code.is_char_boundary(*end))
            .collect();
        let every = |step: usize| -> Vec<usize> {
            boundaries
                .iter()
                .copied()
                .filter(|end| end % step == 0 || *end == code.len())
                .collect()
        };
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let sparse = if short(code) { 61 } else { 56 };
        let scattered = boundaries
            .iter()
            .copied()
            .filter(|end| {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                seed >> sparse == 0 || *end == code.len()
            })
            .collect();
        if short(code) {
            vec![boundaries.clone(), every(7), every(48), scattered]
        } else {
            vec![every(251), scattered]
        }
    }

    /// A fence streamed in any pieces is the fence highlighted in one go, in
    /// both palettes, at every point on the way.
    #[test]
    fn a_block_continued_in_pieces_draws_what_the_whole_block_does() {
        for theme in THEMES {
            for (name, code) in sources() {
                for language in [Some("rust"), Some("no-such-language"), None] {
                    for ends in splits(&code) {
                        let mut block = CodeBlock::open(language, "", theme);
                        for end in ends {
                            let prefix = &code[..end];
                            assert!(block.extend(language, prefix), "{name} at {end}");
                            if short(&code) || end == code.len() {
                                assert_draws(
                                    &block,
                                    prefix,
                                    &reference(language, prefix, theme),
                                    &format!("{name} {language:?} at {end}"),
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// Built in one go, a block is what it was before blocks could be
    /// continued.
    #[test]
    fn a_whole_block_draws_what_it_always_did() {
        for theme in THEMES {
            for (name, code) in sources() {
                for language in [Some("rust"), Some("sh"), None] {
                    assert_draws(
                        &CodeBlock::new(language, &code, theme),
                        &code,
                        &reference(language, &code, theme),
                        name,
                    );
                }
            }
        }
    }

    /// The last line of an open fence is whatever the stream has written of
    /// it, including the start of the fence that will close it. When the
    /// rest arrives that line leaves the block, which goes back to its last
    /// whole line rather than starting again.
    #[test]
    fn a_fence_that_closes_mid_piece_gives_back_its_unfinished_line() {
        let theme = SyntaxTheme::Auto;
        let mut block = CodeBlock::open(Some("rust"), "let a = 1;\n/* open\n``", theme);
        assert!(block.extend(Some("rust"), "let a = 1;\n/* open\n"));
        assert_draws(
            &block,
            "let a = 1;\n/* open\n",
            &reference(Some("rust"), "let a = 1;\n/* open\n", theme),
            "the closed fence",
        );
        assert!(block.extend(Some("rust"), "let a = 1;\n/* open\nstill */ b();\n"));
        assert_draws(
            &block,
            "let a = 1;\n/* open\nstill */ b();\n",
            &reference(Some("rust"), "let a = 1;\n/* open\nstill */ b();\n", theme),
            "a fence that carried on instead",
        );
    }

    /// Anything other than more of the same fence is refused, and refusing
    /// leaves the block drawing what it drew.
    #[test]
    fn a_block_is_only_continued_by_its_own_text() {
        let theme = SyntaxTheme::Auto;
        let code = "fn main() {\n    let x = 1;\n";
        let mut block = CodeBlock::open(Some("rust"), code, theme);
        for (language, other) in [
            (Some("rust"), "fn main() {\n    let y = 1;\n}\n"),
            (Some("rust"), "fn main() {\n"),
            (Some("python"), "fn main() {\n    let x = 1;\n}\n"),
            (None, "fn main() {\n    let x = 1;\n}\n"),
        ] {
            assert!(!block.extend(language, other), "{language:?} {other:?}");
            assert_draws(
                &block,
                code,
                &reference(Some("rust"), code, theme),
                "refused",
            );
        }
        let mut settled = CodeBlock::new(Some("rust"), code, theme);
        assert!(!settled.extend(Some("rust"), "fn main() {\n    let x = 1;\n}\n"));
    }

    /// A fence that outgrows what is highlighted is drawn plain from its
    /// first line, as one that arrived that large is.
    #[test]
    fn a_block_that_outgrows_highlighting_starts_again_plain() {
        let theme = SyntaxTheme::Auto;
        let line = "let value = cache.get(&key).map(|entry| entry.len());\n";
        let small = line.repeat(MAX_BYTES / line.len());
        let large = format!("{small}{line}");
        assert!(small.len() <= MAX_BYTES && large.len() > small.len());
        let mut block = CodeBlock::open(Some("rust"), &small[..small.len() / 2], theme);
        assert!(block.extend(Some("rust"), &small));
        assert!(
            block
                .highlight(true)
                .all(&small)
                .iter()
                .any(|span| span.color.is_some())
        );
        assert!(!block.extend(Some("rust"), &large));
        let mut plain = CodeBlock::open(Some("rust"), &large, theme);
        assert_draws(
            &plain,
            &large,
            &reference(Some("rust"), &large, theme),
            "over the limit",
        );
        assert!(
            plain
                .highlight(true)
                .all(&large)
                .iter()
                .all(|span| span.color.is_none())
        );
        let larger = format!("{large}{line}let tail");
        assert!(plain.extend(Some("rust"), &larger));
        assert_draws(
            &plain,
            &larger,
            &reference(Some("rust"), &larger, theme),
            "and growing",
        );
    }

    /// A row draws a line of a block from the block's runs alone. Every line
    /// drawn that way is what the whole block draws for it.
    #[test]
    fn each_line_of_a_block_draws_what_the_whole_block_draws_for_it() {
        for theme in THEMES {
            for (name, code) in sources() {
                for language in [Some("rust"), None] {
                    let block = CodeBlock::new(language, &code, theme);
                    for dark in [false, true] {
                        let highlight = block.highlight(dark);
                        let mut lines = Vec::new();
                        let mut start = 0;
                        for line in code.split_inclusive('\n') {
                            lines.extend(
                                highlight
                                    .spans(&code, start..start + line.len())
                                    .iter()
                                    .cloned(),
                            );
                            start += line.len();
                        }
                        assert_eq!(
                            lines.as_slice(),
                            highlight.all(&code).as_ref(),
                            "{name} {language:?} dark: {dark}"
                        );
                    }
                }
            }
        }
    }

    /// A paragraph shapes again whenever its spans are new ones, so a short
    /// block draws whole from the same spans each time its row is built, for
    /// as long as a row holds them, and from new ones once its text grows.
    #[test]
    fn a_block_draws_whole_from_the_same_spans_until_it_grows() {
        let theme = SyntaxTheme::Auto;
        for language in [Some("rust"), None] {
            let code = "let a = 1;\n";
            let mut block = CodeBlock::open(language, code, theme);
            for dark in [false, true] {
                let first = block.highlight(dark).all(code);
                assert!(
                    Arc::ptr_eq(&first, &block.highlight(dark).all(code)),
                    "{language:?} dark: {dark}"
                );
                assert!(
                    Arc::ptr_eq(&first, &block.highlight(dark).clone().all(code)),
                    "{language:?} dark: {dark}, shared"
                );
                let drawn = Arc::downgrade(&first);
                drop(first);
                assert!(
                    drawn.upgrade().is_none(),
                    "{language:?} dark: {dark}, kept by no row"
                );
            }
            let grown = "let a = 1;\nlet b = 2;\n";
            assert!(block.extend(language, grown));
            for dark in [false, true] {
                let drawn = block
                    .highlight(dark)
                    .all(grown)
                    .iter()
                    .map(|span| span.text.as_ref())
                    .collect::<String>();
                assert_eq!(drawn, grown, "{language:?} dark: {dark}");
            }
        }
    }

    /// An open answer keeps every fence it has, so a fence's highlighting
    /// costs a few bytes for each byte of code rather than a span and a copy
    /// of the text for every token (#1072). Spans exist only for the rows
    /// being drawn.
    #[test]
    fn a_fence_keeps_both_palettes_for_less_than_drawing_one() {
        let code = (0..1_000)
            .map(|line| {
                format!("fn block_{line}(x: u64) -> u64 {{ x.wrapping_mul({line}) ^ 7 }}\n")
            })
            .collect::<String>();
        assert!(code.len() <= MAX_BYTES);
        let block = CodeBlock::new(Some("rust"), &code, SyntaxTheme::Auto);
        let spans = block.highlight(true).all(&code).len();
        assert!(
            spans > 10 * 1_000,
            "the fence is highlighted token by token"
        );
        // What one palette held as spans before #1072, not counting the copy
        // of each token's text they owned.
        let drawn = spans * std::mem::size_of::<Span<'static, markdown::Uri>>();
        assert!(
            4 * block.retained_bytes() <= drawn,
            "{} bytes kept for {} bytes of code; {drawn} bytes drawn in {spans} spans",
            block.retained_bytes(),
            code.len()
        );
    }

    #[test]
    fn worker_fences_extend_growing_code_block_incrementally_with_exact_equivalence() {
        let theme = SyntaxTheme::Mocha;
        let cancelled = AtomicBool::new(false);
        let mut lines = vec![
            "/* multi-line comment\n".to_owned(),
            "   still inside comment */\n".to_owned(),
        ];
        for i in 0..80 {
            lines.push(format!(
                "fn step_{i}(value: usize) -> usize {{ value.wrapping_add({i}) }}\n"
            ));
        }
        lines.push("let tail = \"unfinished".to_owned());
        let full_code: String = lines.concat();
        assert!(full_code.len() > 2 * 1024);

        let mut worker = WorkerFences::default();
        let mut content = markdown::Content::new();
        content.push_str("```rust\n");
        let mut total_work_bytes = 0usize;
        let mut built_code = String::new();
        for (idx, chunk) in lines.iter().enumerate() {
            built_code.push_str(chunk);
            content.push_str(chunk);
            let unchanged = content.take_unchanged_prefix();
            let growing = idx + 1 < lines.len();
            let work = worker.prepare_publication(
                unchanged,
                content.len(),
                content.iter_from(unchanged),
                theme,
                growing,
                &cancelled,
            );
            total_work_bytes += work.counts().1;
            let published = worker.snapshot().publish();
            assert!(published.is_settled());
            let block = published
                .block(Some("rust"), &built_code)
                .expect("published growing fence");
            let fresh = CodeBlock::new(Some("rust"), &built_code, theme);
            for dark in [false, true] {
                assert_eq!(
                    block.highlight(dark).fingerprint(),
                    fresh.highlight(dark).fingerprint(),
                    "fingerprint mismatch at chunk {idx}, dark={dark}"
                );
            }
            if idx == lines.len() - 1 {
                assert_draws(
                    block,
                    &built_code,
                    &reference(Some("rust"), &built_code, theme),
                    "final worker incremental fence",
                );
            }
        }
        // O(N) incremental work rather than O(N^2) re-highlighting from byte 0.
        assert!(
            total_work_bytes <= full_code.len() + 256,
            "expected O(N) work (~{} bytes), got {total_work_bytes} bytes",
            full_code.len()
        );
        // Settled lines (including empty lines) keep identical line_fingerprint
        // regardless of what line or token follows them.
        let base_code = "let settled = 1;\n\n\r\n";
        let with_fn = format!("{base_code}fn alpha() {{}}\n");
        let with_comment = format!("{base_code}// comment line\n");
        let with_string = format!("{base_code}\"string literal\"\n");
        let blocks = [
            base_code,
            with_fn.as_str(),
            with_comment.as_str(),
            with_string.as_str(),
        ]
        .map(|src| (src, CodeBlock::new(Some("rust"), src, theme)));
        let settled_range = 0.."let settled = 1;\n".len();
        let empty_lf = settled_range.end..settled_range.end + 1;
        let empty_crlf = empty_lf.end..empty_lf.end + 2;
        for dark in [false, true] {
            let (first_src, first_block) = &blocks[0];
            for (src, block) in &blocks[1..] {
                for range in [settled_range.clone(), empty_lf.clone(), empty_crlf.clone()] {
                    assert_eq!(
                        first_block
                            .highlight(dark)
                            .line_fingerprint(first_src, range.clone()),
                        block.highlight(dark).line_fingerprint(src, range.clone()),
                        "line_fingerprint must not bleed into next line's token (dark={dark}, range={range:?})"
                    );
                }
            }
        }

        // Closing a fence and appending prose in the same delta drops `open`.
        let mut closed_worker = WorkerFences::default();
        let open_doc = markdown::Content::parse("```rust\nlet x = 1;\n");
        closed_worker.prepare_publication(
            0,
            open_doc.len(),
            open_doc.items(),
            theme,
            true,
            &cancelled,
        );
        assert!(closed_worker.open.is_some());
        let closed_with_prose =
            markdown::Content::parse("```rust\nlet x = 1;\n```\n\nTrailing prose.");
        closed_worker.prepare_publication(
            0,
            closed_with_prose.len(),
            closed_with_prose.items(),
            theme,
            true,
            &cancelled,
        );
        assert!(
            closed_worker.open.is_none(),
            "closing a fence followed by prose in the same delta must drop the open tail"
        );
    }
}
