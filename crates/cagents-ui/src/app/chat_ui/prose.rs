//! The transcript's Markdown, drawn into widgets that own what they show.
//!
//! iced's own `markdown::view` ties every element to the parsed items it was
//! built from. That is fine for a view rebuilt from scratch on every frame, but
//! it is exactly what stops a finished exchange from being kept between frames:
//! a retained element cannot borrow from a cache that the next refresh is free
//! to change. Everything here is built from shared, immutable pieces instead -
//! the styled spans iced already caches per paragraph behind an `Arc`, and the
//! highlighted spans this module caches per fenced block - so the result can
//! outlive the borrow it was built under.
//!
//! The layout follows iced's defaults item for item, so moving an answer onto
//! this renderer changes what it costs, not what it looks like. The
//! deliberate differences are the shell's own surfaces: a fenced block is one
//! paragraph rather than one text widget per line, and it, an image's
//! alternative text and a wide table use the transcript's sunken surface and
//! scrollbar rather than iced's stock ones.

use super::*;
use iced::widget::text::Span;

/// How a link in an answer reaches the surface.
#[cfg(test)]
fn link(target: Target, uri: markdown::Uri) -> Message {
    action(Action::OpenSharedDocument(target, uri))
}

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
pub(super) struct CodeBlock {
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
pub(super) struct Highlight(Arc<Runs>);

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
    pub(super) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Whether this highlighting is still held anywhere, asked later.
    #[cfg(test)]
    pub(super) fn watch(&self) -> impl Fn() -> bool + use<> {
        let weak = Arc::downgrade(&self.0);
        move || weak.strong_count() > 0
    }

    fn retained_bytes(&self) -> usize {
        std::mem::size_of_val(&*self.0.runs) + std::mem::size_of_val(&*self.0.styles)
    }

    /// The spans that draw all of `text`, the block this highlights; the
    /// same ones each time for a block short enough to be [one
    /// paragraph](CodeBlock::PARAGRAPH).
    pub(super) fn all(&self, text: &str) -> Arc<[Span<'static, markdown::Uri>]> {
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
    pub(super) fn spans(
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

/// A palette's runs as a block is written: the runs and the styles they
/// name, each style once.
#[derive(Default)]
struct Writer {
    runs: Vec<Run>,
    styles: Vec<Style>,
}

impl Writer {
    fn resume(highlight: &Highlight, runs: usize) -> Self {
        Self {
            runs: highlight.0.runs[..runs].to_vec(),
            styles: highlight.0.styles.to_vec(),
        }
    }

    /// Ends the run `span` starts at `end`, a byte of the block.
    fn push(&mut self, end: usize, span: &Span<'_>) {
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
        self.runs.push(Run {
            end: u32::try_from(end).expect("a highlighted block is within the highlight limit"),
            style: u16::try_from(index).expect("a theme has fewer styles than a block has bytes"),
        });
    }

    fn finish(self) -> Highlight {
        Highlight(Arc::new(Runs {
            highlighted: true,
            runs: self.runs.into(),
            styles: self.styles.into(),
            all: Default::default(),
        }))
    }
}

impl CodeBlock {
    /// Owned highlighting storage. A plain block's palettes share one
    /// backing; count it once. Highlighter state is not estimated.
    pub(super) fn retained_bytes(&self) -> usize {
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
    pub(super) fn settled_clone(&self) -> Self {
        Self {
            palettes: self.palettes.clone(),
            tail: None,
        }
    }

    pub(super) fn is_settled(&self) -> bool {
        self.tail.is_none()
    }

    /// The font a block's paragraph is set in. Its spans name their own only
    /// where highlighting or [`monospace`] chose one, relative to this.
    pub(super) const FONT: iced::Font = iced::Font::MONOSPACE;

    /// The most bytes of a block drawn as one paragraph; a longer one is drawn
    /// a row per line.
    pub(super) const PARAGRAPH: usize = 2048;

    /// A block that will not change.
    pub(super) fn new(
        language: Option<&str>,
        code: &str,
        theme: crate::settings::EditorSyntaxTheme,
    ) -> Self {
        let mut block = Self::open(language, code, theme);
        block.settle();
        block
    }

    /// A block that more text may be [added to](Self::extend).
    pub(super) fn open(
        language: Option<&str>,
        code: &str,
        theme: crate::settings::EditorSyntaxTheme,
    ) -> Self {
        let mut block = Self {
            palettes: Default::default(),
            tail: Some(Tail {
                language: language.map(str::to_owned),
                highlighter: language
                    .filter(|_| Self::highlighted(code))
                    .map(|language| crate::diff_view::SnippetHighlighter::new(language, theme)),
                text: String::new(),
                runs: [0; 2],
            }),
        };
        block.write(code);
        block
    }

    /// Whether a block holding `code` is small enough to highlight.
    fn highlighted(code: &str) -> bool {
        code.len() <= CachedItem::HIGHLIGHT_LIMIT
    }

    /// Makes this the block for `code`, and says whether it could: `code` has
    /// to be the same fence with the same whole lines and anything at all
    /// after them. A block that could not is left as it was.
    ///
    /// The lines are compared rather than assumed, because the caller only
    /// knows that this was the last fence it saw, not that the Markdown still
    /// reads the same text into it.
    pub(super) fn extend(&mut self, language: Option<&str>, code: &str) -> bool {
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
    pub(super) fn settle(&mut self) {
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
        let mut palettes =
            [0, 1].map(|index| Writer::resume(&self.palettes[index], tail.runs[index]));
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
            }
        }
        self.palettes = palettes.map(Writer::finish);
    }

    /// The block's highlighting in the palette the current appearance uses.
    pub(super) fn highlight(&self, dark: bool) -> &Highlight {
        &self.palettes[usize::from(dark)]
    }

    /// All of `code` drawn in each palette, for text short enough to keep
    /// drawn rather than draw from its runs every time it is shown.
    pub(super) fn drawn(
        language: Option<&str>,
        code: &str,
        theme: crate::settings::EditorSyntaxTheme,
    ) -> [Arc<[Span<'static, markdown::Uri>]>; 2] {
        let block = Self::new(language, code, theme);
        let light = block.highlight(false).all(code);
        // A plain block is the same in both palettes.
        let dark = if block.highlight(true).0.highlighted {
            block.highlight(true).all(code)
        } else {
            light.clone()
        };
        [light, dark]
    }
}

/// The language a fence's info string names: its first word.
///
/// What follows the language is for whatever runs the block - `rust,ignore`,
/// `ts title="x.ts"` - and is neither a grammar to look up nor a caption.
pub(super) fn fence_language(info: &str) -> Option<&str> {
    info.split(|character: char| character == ',' || character.is_whitespace())
        .find(|word| !word.is_empty())
}

pub(super) type PaletteMap = HashMap<u64, Highlight>;
pub(super) type Palettes = [Arc<PaletteMap>; 2];
pub(super) fn palettes(blocks: &HashMap<u64, CodeBlock>) -> Palettes {
    std::array::from_fn(|dark| {
        Arc::new(
            blocks
                .iter()
                .map(|(key, block)| (*key, block.highlight(dark != 0).clone()))
                .collect(),
        )
    })
}

/// The theme's colours that Markdown settings carry into what they build.
///
/// A row or block built once per fingerprint keeps these until its
/// fingerprint changes, so the fingerprint has to hold them: an accent change,
/// or a switch between two dark app themes, leaves `dark` as it was (#3583).
pub(super) fn inks(style: &markdown::Style) -> impl std::hash::Hash + use<> {
    let rgba = |color: iced::Color| color.into_rgba8();
    let highlight = &style.inline_code_highlight;
    (
        rgba(style.link_color),
        style.inline_code_color.map(rgba),
        match highlight.background {
            iced::Background::Color(color) => Some(rgba(color)),
            iced::Background::Gradient(_) => None,
        },
        rgba(highlight.border.color),
    )
}

fn palette(cached: &CachedItem, dark: bool) -> Arc<PaletteMap> {
    cached
        .palette_views
        .as_ref()
        .map(|palettes| palettes[usize::from(dark)].clone())
        .unwrap_or_else(|| {
            Arc::new(
                cached
                    .blocks
                    .iter()
                    .map(|(key, block)| (*key, block.highlight(dark).clone()))
                    .collect(),
            )
        })
}

/// An item's parsed Markdown as an element that owns what it draws.
pub(super) fn view(
    cached: &CachedItem,
    settings: markdown::Settings,
    target: Target,
    find: Option<&str>,
) -> Element<'static, Message> {
    if cached.placeholder {
        return widget::text::caption("Loading message…").into();
    }
    Renderer {
        document: cached.document.clone().expect("prepared prose document"),
        root_path: 1,
        target,
        blocks: palette(cached, cosmic::theme::is_dark()),
        revision: cached.revision,
        flow_cache: cached.flow_cache.clone(),
        reader_memory: cached.reader_memory.clone(),
        reader_context: cached.reader_context.clone(),
        figures: cached.figures.clone(),
        item: cached
            .item
            .as_ref()
            .map_or_else(
                || format!("unbound-{}", cached.revision),
                |item| item.id.clone(),
            )
            .into(),
        path: vec![0],
        dark: cosmic::theme::is_dark(),
        find: find.map(|_| find_navigation::render_revision(target)),
    }
    .items(cached.markdown.items(), settings)
}

/// Markdown the item carries beside its own body, such as a message an
/// agent sent, drawn as the body is and with its fences highlighted from the
/// item's cache.
pub(super) fn content_view(
    cached: &CachedItem,
    content: &markdown::Content,
    settings: markdown::Settings,
    target: Target,
    find: Option<&str>,
) -> Element<'static, Message> {
    Renderer {
        document: cached
            .coordination
            .as_ref()
            .and_then(|value| value.document(content))
            .expect("prepared coordinated document")
            .clone(),
        root_path: 2,
        target,
        blocks: palette(cached, cosmic::theme::is_dark()),
        revision: cached.revision,
        flow_cache: cached.flow_cache.clone(),
        reader_memory: cached.reader_memory.clone(),
        reader_context: cached.reader_context.clone(),
        figures: cached.figures.clone(),
        item: cached
            .item
            .as_ref()
            .map_or_else(
                || format!("unbound-{}", cached.revision),
                |item| item.id.clone(),
            )
            .into(),
        path: vec![
            1,
            cached
                .coordination
                .as_ref()
                .and_then(|coordinated| {
                    coordinated
                        .contents()
                        .position(|candidate| std::ptr::eq(candidate, content))
                })
                .unwrap_or_default() as u32,
        ],
        dark: cosmic::theme::is_dark(),
        find: find.map(|_| find_navigation::render_revision(target)),
    }
    .items(content.items(), settings)
}

#[cfg(test)]
pub(super) fn items_for_test(
    cached: &CachedItem,
    items: &[markdown::Item],
    target: Target,
) -> Element<'static, Message> {
    renderer_for_test(cached, items, target).items(
        items,
        design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT),
    )
}

#[cfg(test)]
fn renderer_for_test(cached: &CachedItem, items: &[markdown::Item], target: Target) -> Renderer {
    Renderer {
        document: prose_document::Document::from_items(items),
        root_path: 1,
        target,
        blocks: palette(cached, cosmic::theme::is_dark()),
        revision: cached.revision,
        flow_cache: cached.flow_cache.clone(),
        reader_memory: cached.reader_memory.clone(),
        reader_context: cached.reader_context.clone(),
        figures: cached.figures.clone(),
        item: cached
            .item
            .as_ref()
            .map_or_else(
                || format!("unbound-{}", cached.revision),
                |item| item.id.clone(),
            )
            .into(),
        path: vec![0],
        dark: true,
        find: None,
    }
}

#[derive(Clone)]
struct Renderer {
    document: prose_document::Document,
    root_path: usize,
    flow_cache: flow_layout::Cache,
    reader_memory: scroll::Memory,
    reader_context: Option<String>,
    figures: images::figure::Shared,
    item: Arc<str>,
    path: Vec<u32>,
    find: Option<u64>,
    target: Target,
    blocks: Arc<PaletteMap>,
    revision: u64,
    dark: bool,
}

impl Renderer {
    fn logical_descendants(&self, _items: &[markdown::Item]) -> virtualized::LogicalRanges {
        self.descendants(false)
    }
    fn descendants(&self, chunk: bool) -> virtualized::LogicalRanges {
        self.document.logical_ranges(
            &self.item,
            &self.path[..self.root_path],
            &self.path[self.root_path..],
            chunk,
        )
    }
    fn stats(&self) -> prose_document::Stats {
        self.document.stats(&self.path[self.root_path..])
    }
    fn child(&self, index: u32) -> Self {
        let mut path = self.path.clone();
        path.push(index);
        Self {
            document: self.document.clone(),
            root_path: self.root_path,
            flow_cache: self.flow_cache.clone(),
            item: self.item.clone(),
            path,
            find: self.find,
            target: self.target,
            reader_memory: self.reader_memory.clone(),
            reader_context: self.reader_context.clone(),
            figures: self.figures.clone(),
            blocks: self.blocks.clone(),
            revision: self.revision,
            dark: self.dark,
        }
    }
    fn node(&self) -> prose_document::Node<'_> {
        self.document
            .node(&self.path[self.root_path..])
            .expect("immutable renderer path")
    }
    fn item_at(&self, index: usize, settings: markdown::Settings) -> Element<'static, Message> {
        let prose_document::Node::Item(item) = self.node() else {
            unreachable!("item path")
        };
        self.item(item, index, settings)
    }
    /// What every block of this document is kept by, before anything a
    /// block adds of its own, colours included.
    fn block_revision(&self, settings: &markdown::Settings) -> crate::fingerprint::Hasher {
        use std::hash::Hash;
        let mut revision = crate::fingerprint::hasher();
        (
            self.revision,
            settings.text_size.0.to_bits(),
            settings.style.font,
            &self.find,
            self.dark,
            inks(&settings.style),
        )
            .hash(&mut revision);
        revision
    }

    fn items_at(&self, settings: markdown::Settings) -> Element<'static, Message> {
        let prose_document::Node::Items(items) = self.node() else {
            unreachable!("items path")
        };
        self.items(items, settings)
    }
    fn logical(&self, _text: Arc<str>, start: usize) -> selectable_prose::Logical {
        self.logical_identity(start)
    }
    fn logical_identity(&self, start: usize) -> selectable_prose::Logical {
        selectable_prose::Logical {
            identity: selection::logical_identity(&self.item, &self.path),
            start,
        }
    }
    fn items(
        &self,
        items: &[markdown::Item],
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        if items.len() <= 4 && self.stats().inline() {
            return widget::column::with_children(
                items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| self.child(index as u32).item(item, index, settings))
                    .collect::<Vec<_>>(),
            )
            .spacing(settings.spacing.0)
            .into();
        }
        let rows = items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                use std::hash::{Hash, Hasher};
                let renderer = self.child(index as u32);
                let key = selection::logical_identity(&renderer.item, &renderer.path);
                let mut revision = self.block_revision(&settings);
                // A block showing an image draws again once its preview is
                // decoded, released or found missing.
                if markdown::shows_image(item) {
                    self.figures.version().hash(&mut revision);
                }
                let revision = revision.finish();
                let estimate = renderer.stats().estimate(settings)
                    + if index == 0 { 0.0 } else { settings.spacing.0 };
                let logical_len = match item {
                    markdown::Item::Paragraph(text) | markdown::Item::Heading(_, text) => {
                        Some(text.len())
                    }
                    markdown::Item::CodeBlock { code, .. } => Some(code.len()),
                    _ => None,
                };
                let descendants = if logical_len.is_none() {
                    renderer.descendants(false)
                } else {
                    Default::default()
                };
                let mut row = virtualized::Row::new(key, revision, estimate, None, move || {
                    let renderer = renderer.clone();
                    retained::kept(revision, move || {
                        widget::container(renderer.item_at(index, settings))
                            .padding(iced::Padding::ZERO.top(if index == 0 {
                                0.0
                            } else {
                                settings.spacing.0
                            }))
                            .into()
                    })
                });
                row.anchor = true;
                row.descendants = descendants;
                row.logical = logical_len.map(|len| virtualized::LogicalRange {
                    identity: key,
                    bytes: 0..len,
                    chunk: false,
                });
                row
            })
            .collect();
        virtualized::column(rows, Default::default())
    }

    fn item(
        &self,
        item: &markdown::Item,
        index: usize,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        use markdown::Item;
        match item {
            Item::Heading(level, text) => heading(
                settings,
                *level,
                text,
                index,
                self.target,
                self.find.map(|_| ""),
                Some(self.logical_identity(0)),
                Some(&self.flow_cache),
            ),
            Item::Paragraph(text) => paragraph(
                settings,
                text,
                self.target,
                self.find.map(|_| ""),
                Some(self.logical_identity(0)),
                Some(&self.flow_cache),
            ),
            Item::CodeBlock {
                language,
                code,
                source,
                reader_source,
                ..
            } => self.code_block(settings, language.as_deref(), code, source, reader_source),
            Item::List { start, bullets } => self.list(settings, *start, bullets),
            Item::Quote(items) => {
                iced::widget::row![iced::widget::rule::vertical(4), self.items(items, settings),]
                    .height(Length::Shrink)
                    .spacing(settings.spacing.0)
                    .into()
            }
            Item::Rule => iced::widget::rule::horizontal(2).into(),
            Item::Table { columns, rows } => self.table(settings, columns, rows),
            Item::Image {
                url,
                title,
                title_text,
                alt,
            } => {
                let figure = self.figures.view(self.target, url, &alt.plain());
                if title.is_empty() {
                    return figure;
                }
                // The title is the image's caption, beneath its preview or
                // link, and selectable and found as the answer's other text.
                let caption = paragraph(
                    markdown::Settings {
                        text_size: design::TEXT_CAPTION.into(),
                        style: markdown::Style {
                            font: iced::Font::default(),
                            ..settings.style
                        },
                        ..settings
                    },
                    title_text,
                    self.target,
                    self.find.map(|_| ""),
                    Some(self.child(1).logical_identity(0)),
                    Some(&self.flow_cache),
                );
                widget::column::with_children(vec![figure, caption])
                    .spacing(step::GAP_XS)
                    .into()
            }
        }
    }

    fn list(
        &self,
        settings: markdown::Settings,
        start: Option<u64>,
        bullets: &[markdown::Bullet],
    ) -> Element<'static, Message> {
        let nested = markdown::Settings {
            spacing: settings.spacing * 0.6,
            ..settings
        };
        let digits = start.map(|start| {
            ((start + bullets.len() as u64).max(1) as f32)
                .log10()
                .ceil()
        });
        let rows = bullets
            .iter()
            .enumerate()
            .map(|(index, bullet)| {
                let renderer = self.child(index as u32);
                let (markdown::Bullet::Point { items } | markdown::Bullet::Task { items, .. }) =
                    bullet;
                let descendants = renderer.logical_descendants(items);
                let key = selection::logical_identity(&self.item, &self.child(index as u32).path);
                let mut descriptor = virtualized::Row::new(
                    key,
                    self.revision,
                    renderer.stats().estimate(nested) + settings.spacing.0 * 0.75,
                    None,
                    move || {
                        let prose_document::Node::Bullet(bullet) = renderer.node() else {
                            unreachable!("bullet path")
                        };
                        let (items, task): (_, Option<Element<'static, Message>>) = match bullet {
                            markdown::Bullet::Point { items } => (items, None),
                            markdown::Bullet::Task { items, done } => (
                                items,
                                Some(
                                    widget::container(
                                        iced::widget::checkbox(*done).size(settings.text_size),
                                    )
                                    .center_y(
                                        iced::widget::text::LineHeight::default()
                                            .to_absolute(settings.text_size),
                                    )
                                    .into(),
                                ),
                            ),
                        };
                        let number: Option<Element<'static, Message>> = start.map(|start| {
                            iced::widget::text(format!("{}.", index as u64 + start))
                                .font(settings.style.font)
                                .size(settings.text_size)
                                .align_x(iced::alignment::Horizontal::Right)
                                .width(
                                    settings.text_size
                                        * ((digits.unwrap_or(1.0) / 2.0).ceil() + 1.0),
                                )
                                .into()
                        });
                        let marker = match (number, task) {
                            (Some(number), Some(task)) => iced::widget::row![number, task]
                                .spacing(settings.spacing.0)
                                .into(),
                            (Some(marker), None) | (None, Some(marker)) => marker,
                            (None, None) => iced::widget::text("•")
                                .font(settings.style.font)
                                .size(settings.text_size)
                                .into(),
                        };
                        let mut prefix = start.map_or_else(
                            || "-".to_owned(),
                            |start| format!("{}.", index as u64 + start),
                        );
                        if let markdown::Bullet::Task { done, .. } = bullet {
                            prefix.push_str(if *done { " [x]" } else { " [ ]" });
                        }
                        widget::container(
                            iced::widget::row![
                                marker,
                                selection::wrap(
                                    renderer.items(items, nested),
                                    selection::Kind::ListItem(prefix)
                                )
                            ]
                            .spacing(settings.spacing.0),
                        )
                        .padding(iced::Padding::ZERO.bottom(settings.spacing.0 * 0.75))
                        .into()
                    },
                );
                descriptor.descendants = descendants;
                descriptor.anchor = true;
                descriptor
            })
            .collect();
        widget::container(virtualized::column(rows, Default::default()))
            .padding(if start.is_none() {
                iced::Padding::ZERO
                    .left(settings.spacing.0)
                    .right(settings.spacing.0)
            } else {
                iced::Padding::ZERO
            })
            .into()
    }

    fn table(
        &self,
        settings: markdown::Settings,
        columns: &[markdown::Column],
        rows: &[markdown::Row],
    ) -> Element<'static, Message> {
        // Stable column widths let independently mounted rows agree without
        // shaping every hidden cell to discover its natural width.
        let width = 240.0;
        let alignments: Arc<[_]> = columns.iter().map(alignment).collect::<Vec<_>>().into();
        let descriptors = (0..=rows.len())
            .map(|row| {
                let renderer = self.child(row as u32);
                let key = selection::logical_identity(&self.item, &renderer.path);
                let descendants = renderer.descendants(false);
                let estimate = renderer.stats().estimate(settings) + settings.spacing.0;
                let alignments = alignments.clone();
                let mut descriptor =
                    virtualized::Row::new(key, self.revision, estimate, None, move || {
                        let descriptors = alignments
                            .iter()
                            .enumerate()
                            .map(|(column, alignment)| {
                                let renderer = renderer.child(column as u32);
                                let key =
                                    selection::logical_identity(&renderer.item, &renderer.path);
                                let alignment = *alignment;
                                let prose_document::Node::Items(_items) = renderer.node() else {
                                    unreachable!("cell path")
                                };
                                let descendants = renderer.descendants(true);
                                let mut descriptor = virtualized::Row::new(
                                    key,
                                    renderer.revision,
                                    width,
                                    None,
                                    move || {
                                        widget::container(selection::wrap(
                                            renderer.items_at(settings),
                                            selection::Kind::Cell { row, column },
                                        ))
                                        .width(width)
                                        .align_x(alignment)
                                        .padding([settings.spacing.0 / 2.0, settings.spacing.0])
                                        .into()
                                    },
                                );
                                descriptor.descendants = descendants;
                                descriptor
                            })
                            .collect();
                        virtualized::row(descriptors, estimate, Default::default())
                    });
                descriptor.descendants = descendants;
                descriptor.anchor = true;
                descriptor
            })
            .collect();
        let table = widget::container(virtualized::column(descriptors, Default::default()))
            .width(width * columns.len().max(1) as f32);
        scroll::block(
            iced::widget::scrollable(selection::wrap(
                table,
                selection::Kind::Table {
                    columns: columns.len(),
                    rows: rows.len() + 1,
                },
            ))
            .direction(iced::widget::scrollable::Direction::Horizontal(
                design::scrollbar(),
            ))
            .id(scroll::block_id(
                self.target,
                self.reader_context.as_deref(),
                selection::logical_identity(&self.item, &self.path),
            ))
            .spacing(settings.spacing.0 / 2.0),
            self.reader_memory.clone(),
            self.reader_context.clone(),
            selection::logical_identity(&self.item, &self.path),
            false,
        )
    }

    /// A fenced block on the sunken surface commands and outputs use, drawn
    /// from its cached spans in the palette the editor's syntax theme chose
    /// for the current appearance.
    fn code_block(
        &self,
        settings: markdown::Settings,
        language: Option<&str>,
        code: &Arc<str>,
        source: &Arc<str>,
        reader_source: &super::reader_source::Source,
    ) -> Element<'static, Message> {
        let highlight = (code.len() <= CachedItem::HIGHLIGHT_LIMIT)
            .then(|| {
                self.blocks
                    .get(&fence_key(language.unwrap_or_default(), code))
            })
            .flatten()
            .cloned();
        let text = code_text(
            source.clone(),
            highlight,
            settings.code_size,
            CodeBlock::FONT,
            self.target,
            self.find.map(|_| ""),
            Some(self.logical(Arc::from(""), 0)),
            Some(self.flow_cache.clone()),
            Some(reader_source.clone()),
        );
        step::code_frame(
            scroll::block_source(
                widget::scrollable(scroll::minimum_width(
                    widget::container(text).padding([step::GAP_S as u16, step::GAP_M as u16]),
                    self.reader_memory.reader_width_for(
                        self.reader_context.as_deref(),
                        selection::logical_identity(&self.item, &self.path),
                        reader_source,
                    ),
                ))
                .direction(iced::widget::scrollable::Direction::Horizontal(
                    design::scrollbar(),
                ))
                .id(scroll::block_id(
                    self.target,
                    self.reader_context.as_deref(),
                    selection::logical_identity(&self.item, &self.path),
                )),
                self.reader_memory.clone(),
                self.reader_context.clone(),
                selection::logical_identity(&self.item, &self.path),
                false,
                Some(reader_source.clone()),
            ),
            Some(
                language
                    .and_then(fence_language)
                    .unwrap_or("Code")
                    .to_owned(),
            ),
            Some(Action::CopySharedCode(self.target, code.clone())),
            super::text_copy::CopyState::Ready,
        )
    }
}

fn heading(
    settings: markdown::Settings,
    level: markdown::HeadingLevel,
    text: &markdown::Text,
    index: usize,
    target: Target,
    find: Option<&str>,
    logical: Option<selectable_prose::Logical>,
    flow_cache: Option<&flow_layout::Cache>,
) -> Element<'static, Message> {
    use markdown::HeadingLevel;
    widget::container(paragraph(
        markdown::Settings {
            text_size: match level {
                HeadingLevel::H1 => settings.h1_size,
                HeadingLevel::H2 => settings.h2_size,
                HeadingLevel::H3 => settings.h3_size,
                HeadingLevel::H4 => settings.h4_size,
                HeadingLevel::H5 => settings.h5_size,
                HeadingLevel::H6 => settings.h6_size,
            },
            style: heading_style(settings, level),
            ..settings
        },
        text,
        target,
        find,
        logical,
        flow_cache,
    ))
    .padding(iced::Padding::ZERO.top(if index > 0 {
        settings.text_size.0 / 2.0
    } else {
        0.0
    }))
    .into()
}

/// The style a heading's text is set in.
///
/// The three largest levels are told from a paragraph by their size. The
/// scale is compact, so the three smallest are the body's own size, and
/// without a weight of their own a `####` heading read as one more line of
/// the paragraph under it.
fn heading_style(settings: markdown::Settings, level: markdown::HeadingLevel) -> markdown::Style {
    use markdown::HeadingLevel;
    match level {
        HeadingLevel::H1 | HeadingLevel::H2 | HeadingLevel::H3 => settings.style,
        HeadingLevel::H4 | HeadingLevel::H5 | HeadingLevel::H6 => markdown::Style {
            font: iced::Font {
                weight: iced::font::Weight::Semibold,
                ..settings.style.font
            },
            ..settings.style
        },
    }
}

fn leaf_text(
    spans: Arc<[Span<'static, markdown::Uri>]>,
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<&str>,
    logical: Option<selectable_prose::Logical>,
) -> Element<'static, Message> {
    if let Some(logical) = logical {
        selectable_prose::logical_text(spans, size, font, target, find, logical)
    } else {
        selectable_prose::text(spans, size, font, target, find)
    }
}

/// Read-only code shares one source, and only styles/shapes bounded mounted
/// ranges. The logical block keeps source newlines intact for selection/copy.
pub(super) fn code_text(
    text: Arc<str>,
    highlight: Option<Highlight>,
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<&str>,
    logical: Option<selectable_prose::Logical>,
    flow_cache: Option<flow_layout::Cache>,
    reader_source: Option<reader_source::Source>,
) -> Element<'static, Message> {
    if text.len() <= CodeBlock::PARAGRAPH {
        let spans = highlight
            .map(|highlight| highlight.all(&text))
            .filter(|spans| !spans.is_empty())
            .unwrap_or_else(|| vec![Span::new(text.to_string())].into());
        return leaf_text(spans, size, font, target, find, logical);
    }
    let find = find.map(|_| find_navigation::render_revision(target));
    let mut ranges = Vec::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        ranges.push(start..start + line.len());
        start += line.len();
    }
    let rows = ranges
        .into_iter()
        .map(|range| {
            let line_height = iced::widget::text::LineHeight::default()
                .to_absolute(size)
                .0;
            use std::hash::{Hash, Hasher};
            let mut key = crate::fingerprint::hasher();
            (
                logical.as_ref().map(|logical| logical.identity),
                range.start,
            )
                .hash(&mut key);
            let key = key.finish();
            let mut revision = crate::fingerprint::hasher();
            (
                Arc::as_ptr(&text) as *const u8 as usize,
                &range,
                &find,
                font,
                size.0.to_bits(),
            )
                .hash(&mut revision);
            let revision = revision.finish();
            let text = text.clone();
            let highlight = highlight.clone();
            let flow_cache = flow_cache.clone();
            let reader_source = reader_source.clone();
            let descriptor = logical.as_ref().map(|logical| virtualized::LogicalRange {
                identity: logical.identity,
                bytes: logical.start + range.start..logical.start + range.end,
                chunk: false,
            });
            let logical = logical.clone().map(|mut logical| {
                logical.start += range.start;
                logical
            });
            let mut row = virtualized::Row::new(key, revision, line_height, None, move || {
                // Keep the real LF/CRLF ending in this physical row.
                // Rich native shaping gives it no extra visual paragraph;
                // retaining the bytes also makes source-end carets exact.
                let display = range.clone();
                if matches!(&text[display.clone()], "\n" | "\r\n") {
                    // Empty physical lines still own a logical caret position,
                    // including the final newline. A Space cannot participate
                    // in pointer selection or copy across that source boundary.
                    return cosmic::widget::container(leaf_text(
                        vec![Span::new(text[display.clone()].to_owned())].into(),
                        size,
                        font,
                        target,
                        find.map(|_| ""),
                        logical.clone(),
                    ))
                    .height(line_height)
                    .into();
                }
                code_line(
                    text.clone(),
                    highlight.clone(),
                    display,
                    size,
                    font,
                    target,
                    find,
                    logical.clone(),
                    flow_cache.clone(),
                    reader_source.clone(),
                )
            });
            row.anchor = true;
            row.logical = descriptor;
            row
        })
        .collect();
    virtualized::column(rows, Default::default())
}

fn code_line(
    text: Arc<str>,
    highlight: Option<Highlight>,
    range: std::ops::Range<usize>,
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<u64>,
    logical: Option<selectable_prose::Logical>,
    flow_cache: Option<flow_layout::Cache>,
    reader_source: Option<reader_source::Source>,
) -> Element<'static, Message> {
    if range.len() > 2048
        && let (Some(cache), Some(source)) = (flow_cache, reader_source)
    {
        // The worker shapes the complete physical line with its original
        // ligatures, Bidi context and tab stops; display projection may cull
        // glyphs but never introduces an artificial source boundary.
        use std::hash::{Hash, Hasher};
        let mut key = crate::fingerprint::hasher();
        (
            "code-line",
            logical.as_ref().map(|logical| logical.identity),
            logical
                .as_ref()
                .map_or(range.start, |logical| logical.start),
        )
            .hash(&mut key);
        let flow = cache.code_entry(key.finish(), text, range, highlight, source);
        return selectable_prose::flow_source_optional(
            size,
            font,
            target,
            find.map(|_| ""),
            logical,
            flow,
        );
    }
    let styled = match highlight {
        Some(highlight) => highlight.spans(&text, range),
        None => vec![Span::new(text[range].to_owned())].into(),
    };
    leaf_text(styled, size, font, target, find.map(|_| ""), logical)
}

/// A bounded visual chunk. Copy and selection keep the original logical
/// paragraph, so splitting here introduces no whitespace into clipboard text.
#[cfg(test)]
pub(super) fn chunk_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    const BYTES: usize = 2048;
    const LINES: usize = 40;
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + BYTES).min(text.len());
        use unicode_segmentation::UnicodeSegmentation;
        let boundary = text[start..]
            .grapheme_indices(true)
            .map(|(at, _)| start + at)
            .chain(std::iter::once(text.len()))
            .take_while(|at| *at <= end)
            .last()
            .unwrap_or(start);
        if boundary > start {
            end = boundary;
        } else {
            end = start + text[start..].graphemes(true).next().map_or(0, str::len);
        }
        if let Some((line, _)) = text[start..end].match_indices('\n').nth(LINES - 1) {
            end = start + line + 1;
        }
        // Prefer a source whitespace boundary near the cap. A giant token is
        // still bounded and wraps with the same glyph fallback as short prose.
        if end < text.len()
            && let Some((at, grapheme)) = text[start..end]
                .grapheme_indices(true)
                .rev()
                .find(|(_, grapheme)| grapheme.chars().all(char::is_whitespace))
        {
            let boundary = start + at + grapheme.len();
            if boundary >= start + BYTES / 2 {
                end = boundary;
            }
        }
        ranges.push(start..end);
        start = end;
    }
    ranges
}

pub(super) fn paragraph(
    settings: markdown::Settings,
    text: &markdown::Text,
    target: Target,
    find: Option<&str>,
    logical: Option<selectable_prose::Logical>,
    flow_cache: Option<&flow_layout::Cache>,
) -> Element<'static, Message> {
    if text.len() > 2048
        && let Some(cache) = flow_cache
        && let Some(logical) = logical.clone()
    {
        let flow = cache.markdown_entry(logical.identity, text.clone(), settings.style);
        return selectable_prose::flow_source(
            settings.text_size,
            settings.style.font,
            target,
            find,
            logical,
            flow,
        );
    }
    let (spans, geometry) = if flow_cache.is_some() && text.len() <= 2048 {
        let (spans, geometry) = text.spans_with_geometry(settings.style);
        (spans, Some(geometry))
    } else {
        (text.spans(settings.style), None)
    };
    selectable_prose::labelled_text(
        spans,
        text.inlines(),
        settings.text_size,
        settings.style.font,
        target,
        find,
        logical,
        geometry,
    )
}

/// A table column's alignment as the layout takes it.
///
/// iced hands the alignment over as `pulldown_cmark`'s own type without
/// re-exporting it, and naming it would make the parser a dependency of this
/// crate for the sake of one match; its variant names are the contract.
fn alignment(column: &markdown::Column) -> iced::alignment::Horizontal {
    match format!("{:?}", column.alignment).as_str() {
        "Center" => iced::alignment::Horizontal::Center,
        "Right" => iced::alignment::Horizontal::Right,
        _ => iced::alignment::Horizontal::Left,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A block is kept apart from its row, so it needs the accent too: a
    /// rebuilt row would otherwise reuse a block's old link colours (#3583).
    #[test]
    fn a_new_accent_builds_each_block_again() {
        use cosmic::cosmic_theme::palette::Srgba;
        use std::hash::Hasher;
        let cached = CachedItem::new(
            &ItemContent::Text {
                text: "A [link](https://example.com) and `code`.".into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            crate::settings::EditorSyntaxTheme::Auto,
        );
        let renderer = renderer_for_test(
            &cached,
            &[],
            Target {
                card: CardId::new(),
                generation: 0,
            },
        );
        let revision = |accent: Srgba| {
            let mut theme = cosmic::Theme::dark().cosmic().clone();
            theme.accent.base = accent;
            theme.accent_text = Some(accent);
            let theme = cosmic::Theme::system(Arc::new(theme));
            renderer
                .block_revision(&design::markdown_settings(&theme, design::TEXT_TRANSCRIPT))
                .finish()
        };
        let blue = Srgba::new(0.2, 0.4, 0.9, 1.0);
        assert_eq!(revision(blue), revision(blue));
        assert_ne!(revision(blue), revision(Srgba::new(0.9, 0.5, 0.1, 1.0)));
    }

    #[test]
    fn a_new_block_is_settled_and_an_open_one_is_not() {
        let theme = crate::settings::EditorSyntaxTheme::Mocha;
        let code = "let value = 1;";
        assert!(CodeBlock::new(Some("rust"), code, theme).is_settled());
        assert!(!CodeBlock::open(Some("rust"), code, theme).is_settled());
    }

    #[test]
    fn ordered_tasks_keep_native_numbers_checked_state_and_copied_markers() {
        use iced::advanced::{Layout, layout, widget::Tree};
        use iced_accessibility::accesskit::Role;

        let source = "8. [x] Finished\n9. [ ] Pending\n   1. [x] Nested finished\n   2. Ordinary nested item\n\n- [ ] Unordered pending\n- Ordinary bullet\n";
        let cached = CachedItem::new(
            &ItemContent::Text {
                text: source.into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            crate::settings::EditorSyntaxTheme::Auto,
        );
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
            for width in [360.0, 900.0] {
                let mut element = view(
                    &cached,
                    design::markdown_settings(&theme, design::TEXT_TRANSCRIPT),
                    target,
                    None,
                );
                let mut tree = Tree::new(element.as_widget());
                let renderer = crate::app::tests::headless_renderer();
                let node = element.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 1200.0)),
                );
                let accessible = element.as_widget().a11y_nodes(
                    Layout::new(&node),
                    &tree,
                    iced::mouse::Cursor::Unavailable,
                );
                let nodes: Vec<_> = accessible
                    .root()
                    .iter()
                    .chain(accessible.children())
                    .collect();
                assert_eq!(
                    nodes
                        .iter()
                        .filter(|node| node.node().role() == Role::CheckBox)
                        .map(|node| node.node().is_selected())
                        .collect::<Vec<_>>(),
                    [Some(true), Some(false), Some(true), Some(false)],
                    "ordered, nested and unordered tasks retain their real native checkbox states"
                );
                for marker in ["8.", "9.", "1.", "2.", "•"] {
                    assert!(
                        nodes.iter().any(|node| node.node().label() == Some(marker)),
                        "numbering and ordinary list markers remain visible: {marker}"
                    );
                }
            }
        }

        // Native app defaults come from the desktop interface font; Markdown
        // carries its own explicit font. Make that mismatch deliberate rather
        // than letting the usual default SansSerif mask a missing marker font.
        use iced::advanced::{renderer::Headless, text::Paragraph as _, widget::tree::Tag};
        type Paragraph = <cosmic::Renderer as iced::advanced::text::Renderer>::Paragraph;
        type TextState = iced::advanced::widget::text::State<Paragraph>;
        fn markers(tree: &Tree, out: &mut Vec<(String, iced::Font, f32)>) {
            if tree.tag == Tag::of::<TextState>() {
                let state = tree.state.downcast_ref::<TextState>();
                let content = state.paragraph.content();
                if matches!(content, "8." | "9." | "1." | "2." | "•") {
                    out.push((
                        content.to_owned(),
                        state.paragraph.raw().font(),
                        state.paragraph.raw().size().0,
                    ));
                }
            }
            for child in &tree.children {
                markers(child, out);
            }
        }
        let default_font = iced::Font::MONOSPACE;
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(cosmic::Renderer::new(
                default_font,
                iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .expect("actual headless renderer with a distinct interface font");
        let mut tree = None;
        for font in [
            iced::Font::DEFAULT,
            iced::Font {
                family: iced::font::Family::Serif,
                ..iced::Font::DEFAULT
            },
        ] {
            let mut settings =
                design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
            settings.style.font = font;
            assert_ne!(font, default_font, "fixture must expose renderer fallback");
            let mut element = view(&cached, settings, target, None);
            let tree = tree.get_or_insert_with(|| Tree::new(element.as_widget()));
            element.as_widget_mut().diff(tree);
            let _ = element.as_widget_mut().layout(
                tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(520.0, 1200.0)),
            );
            let mut actual = Vec::new();
            markers(tree, &mut actual);
            assert_eq!(
                actual
                    .iter()
                    .map(|marker| marker.0.as_str())
                    .collect::<Vec<_>>(),
                ["8.", "9.", "1.", "2.", "•"]
            );
            for (marker, actual_font, size) in actual {
                assert_eq!(
                    actual_font, font,
                    "native marker {marker} follows the prose family"
                );
                assert_eq!(
                    size, settings.text_size.0,
                    "existing marker size remains unchanged"
                );
            }
        }

        let mut builder = selection::Catalog::builder();
        builder.markdown("checklist", &[0], cached.markdown.items());
        let catalog = builder.finish();
        let (start, end) = catalog.endpoints().unwrap();
        let expected = "8. [x] Finished\n9. [ ] Pending\n   1. [x] Nested finished\n   2. Ordinary nested item\n- [ ] Unordered pending\n- Ordinary bullet";
        assert_eq!(catalog.copy(start, end).as_deref(), Some(expected));
        assert_eq!(catalog.copy(end, start).as_deref(), Some(expected));
    }

    #[test]
    fn ordered_wrapped_tasks_align_markers_with_first_line_and_keep_authored_state() {
        use iced::advanced::{Layout, Shell, clipboard, layout, widget::Tree};
        use iced::{Event, Point, Rectangle, Size, mouse};
        use iced_accessibility::accesskit::Role;

        let label = "Pending wrapped follow-up: review the wide conversation transcript, then resize to the narrow window and confirm that this deliberately long checklist label wraps onto multiple lines while its number and unchecked box stay aligned with the first line; nested completed tasks and ordinary numbered items must remain readable and unchanged.";
        let source = format!(
            "Ordered checklist\n\n8. [x] Finished\n9. [ ] Pending\n   1. [x] Nested finished\n   2. Ordinary nested item\n\n10. [ ] {label}\n\n- [ ] Unordered pending\n- Ordinary bullet\n\nThe numbered checklist must show both numbering and completion state. Task markers are read-only transcript content.\n"
        );
        let cached = CachedItem::new(
            &ItemContent::Text {
                text: source,
                thinking: false,
                phase: chat::Phase::Final,
            },
            crate::settings::EditorSyntaxTheme::Auto,
        );
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
            let settings = design::markdown_settings(&theme, design::TEXT_TRANSCRIPT);
            let line = iced::widget::text::LineHeight::default()
                .to_absolute(settings.text_size)
                .0 as f64;
            let mut heights = Vec::new();
            for width in [360.0, 900.0] {
                let mut element = view(&cached, settings, target, None);
                let mut tree = Tree::new(element.as_widget());
                let renderer = crate::app::tests::headless_renderer();
                let viewport = Rectangle::with_size(Size::new(width, 1200.0));
                let node = element.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(iced::Size::ZERO, viewport.size()),
                );
                let accessible = element.as_widget().a11y_nodes(
                    Layout::new(&node),
                    &tree,
                    mouse::Cursor::Unavailable,
                );
                let nodes: Vec<_> = accessible
                    .root()
                    .iter()
                    .chain(accessible.children())
                    .collect();
                let checks: Vec<_> = nodes
                    .iter()
                    .filter(|node| node.node().role() == Role::CheckBox)
                    .map(|node| node.node().bounds().expect("actual checkbox geometry"))
                    .collect();
                assert_eq!(checks.len(), 5);
                for (index, number, body) in [
                    (0, "8.", "Finished"),
                    (1, "9.", "Pending"),
                    (2, "1.", "Nested finished"),
                    (3, "10.", label),
                ] {
                    let number = nodes
                        .iter()
                        .find(|node| node.node().label() == Some(number))
                        .unwrap()
                        .node()
                        .bounds()
                        .expect("actual ordered number geometry");
                    let text = nodes
                        .iter()
                        .find(|node| node.node().value() == Some(body))
                        .unwrap()
                        .node()
                        .bounds()
                        .expect("actual selectable body geometry");
                    let check = checks[index];
                    assert!(number.x1 <= check.x0 && check.x1 < text.x0);
                    assert!(text.x1 <= f64::from(width) + 0.01);
                    assert!(check.y0 >= text.y0 - 0.01);
                    assert!(check.y1 <= text.y0 + line + 0.01);
                    assert!((number.y0 - text.y0).abs() <= 0.01);
                    if index == 3 {
                        assert!(text.y1 - text.y0 > line, "the label must actually wrap");
                        heights.push(text.y1 - text.y0);
                    }
                }
                assert!(
                    checks[2].x0 > checks[0].x0,
                    "nested task retains its indent"
                );
                // Transcript checkboxes have no edit callback. Exercise the
                // real widget's pointer path and re-read authored state.
                let mut messages = Vec::new();
                for check in checks {
                    let cursor = mouse::Cursor::Available(Point::new(
                        ((check.x0 + check.x1) / 2.0) as f32,
                        ((check.y0 + check.y1) / 2.0) as f32,
                    ));
                    for event in [
                        mouse::Event::ButtonPressed(mouse::Button::Left),
                        mouse::Event::ButtonReleased(mouse::Button::Left),
                    ] {
                        element.as_widget_mut().update(
                            &mut tree,
                            &Event::Mouse(event),
                            Layout::new(&node),
                            cursor,
                            &renderer,
                            &mut clipboard::Null,
                            &mut Shell::new(&mut messages),
                            &viewport,
                        );
                    }
                }
                let after = element.as_widget().a11y_nodes(
                    Layout::new(&node),
                    &tree,
                    mouse::Cursor::Unavailable,
                );
                assert_eq!(
                    after
                        .root()
                        .iter()
                        .chain(after.children())
                        .filter(|node| node.node().role() == Role::CheckBox)
                        .map(|node| node.node().is_selected())
                        .collect::<Vec<_>>(),
                    [
                        Some(true),
                        Some(false),
                        Some(true),
                        Some(false),
                        Some(false)
                    ],
                );
            }
            assert!(
                heights[0] > heights[1],
                "narrower layout adds wrapped lines"
            );
        }
    }

    #[test]
    fn prepared_palette_maps_are_shared_across_views_in_both_appearances() {
        let theme = crate::settings::EditorSyntaxTheme::Auto;
        let blocks = (0..200)
            .map(|key| (key, CodeBlock::new(Some("rust"), "let value = 1;", theme)))
            .collect();
        let prepared = palettes(&blocks);
        let mut cached = CachedItem::new(
            &ItemContent::Text {
                text: "body".into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            theme,
        );
        cached.blocks = blocks;
        cached.palette_views = Some(prepared.clone());
        for _ in 0..1000 {
            for dark in [false, true] {
                assert!(Arc::ptr_eq(
                    &palette(&cached, dark),
                    &prepared[usize::from(dark)]
                ));
            }
        }
        let weak = Arc::downgrade(&prepared[0]);
        drop(prepared);
        drop(cached);
        preparation::retirement_barrier();
        assert!(weak.upgrade().is_none());
    }
    #[test]
    fn a_remounted_paragraph_reuses_only_matching_geometry() {
        use iced::Size;
        use iced::advanced::{layout, widget::Tree};

        let content = markdown::Content::parse(
            "A **settled** paragraph with [a link](https://example.com) and enough words to wrap.",
        );
        let markdown::Item::Paragraph(text) = &content.items()[0] else {
            panic!("paragraph fixture")
        };
        let cache = flow_layout::Cache::default();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let renderer = crate::app::tests::headless_renderer();
        let identity = 7;
        let link_byte = "A settled paragraph with ".len();
        let mount = |width, settings| {
            let mut element = paragraph(
                settings,
                text,
                target,
                None,
                Some(selectable_prose::Logical { identity, start: 0 }),
                Some(&cache),
            );
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(width, f32::INFINITY)),
            );
            let state = tree.state.downcast_ref::<selectable_prose::State>();
            let bounds = state.logical_byte_bounds(identity, link_byte).unwrap();
            let point = iced::Point::new(
                bounds.x + bounds.width / 2.0,
                bounds.y + bounds.height / 2.0,
            );
            let link = state.link(point).expect("mounted link");
            (node.size(), bounds, state.hit(point), link)
        };
        let shapes = || selectable_prose::SHAPES.with(std::cell::Cell::get);
        let before = shapes();
        let budget = selectable_prose::ParagraphCache::budget();
        let initial_permits = budget.available_permits();
        let dark = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
        let light = design::markdown_settings(&cosmic::Theme::light(), design::TEXT_TRANSCRIPT);
        let wide = mount(720.0, dark);
        assert_eq!(shapes() - before, 1);
        assert!(budget.available_permits() < initial_permits);
        assert_eq!(mount(720.0, dark), wide);
        assert_eq!(shapes() - before, 1);

        let narrow = mount(220.0, dark);
        assert!(narrow.0.height > wide.0.height);
        assert_eq!(shapes() - before, 2);
        assert_eq!(mount(220.0, dark), narrow);
        assert_eq!(shapes() - before, 2);
        mount(220.0, light);
        assert_eq!(shapes() - before, 3);
        let flow_source = text.flow_source();
        drop(content);
        assert_eq!(budget.available_permits(), initial_permits);
        drop(flow_source);
    }

    #[test]
    fn huge_inline_paragraph_does_not_materialize_presentation_on_ui_layout() {
        use iced::advanced::{layout, widget::Tree};
        let source =
            "**bold** ordinary *emphasis* [link](https://example.com) `code` ".repeat(4000);
        let content = markdown::Content::parse(&source);
        let markdown::Item::Paragraph(text) = &content.items()[0] else {
            panic!("paragraph fixture")
        };
        let before = markdown::materialized_bytes();
        let cache = flow_layout::Cache::default();
        let mut element = paragraph(
            design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT),
            text,
            Target {
                card: CardId::new(),
                generation: 0,
            },
            None,
            Some(selectable_prose::Logical {
                identity: 7,
                start: 0,
            }),
            Some(&cache),
        );
        let mut tree = Tree::new(&element);
        element.as_widget_mut().layout(
            &mut tree,
            &crate::app::tests::headless_renderer(),
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, f32::INFINITY)),
        );
        assert_eq!(
            markdown::materialized_bytes(),
            before,
            "UI realization must not copy full plain text or style thousands of inline spans"
        );
    }

    #[test]
    fn admitted_recursive_small_quotes_mount_only_native_viewport_leaves_with_find() {
        use iced::advanced::{layout, widget::Tree};
        use iced::futures::StreamExt;
        fn residents(tree: &Tree) -> (usize, usize) {
            let own = usize::from(
                tree.tag == iced::advanced::widget::tree::Tag::of::<selectable_prose::State>(),
            );
            tree.children
                .iter()
                .fold((1, own), |(widgets, leaves), child| {
                    let (nested, prose) = residents(child);
                    (widgets + nested, leaves + prose)
                })
        }
        let source = prose_document::recursive_quote_fixture(8);
        let source_bytes = source.len();
        let (mut runtime, handle) = view::prepared_runtime_for_test(&[]);
        let target = runtime.target;
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.generation += 1;
        snapshot.items.push(Arc::new(chat::Item {
            id: "recursive-small-quotes".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Text {
                text: source,
                thinking: false,
                phase: chat::Phase::Final,
            },
            at: None,
            started_at: None,
        }));
        handle.publish_delta_snapshot_for_test(snapshot);
        let parsed_on_ui = markdown::parser_work_bytes_on_thread();
        let copied_on_ui = markdown::cloned_items();
        runtime.refresh();
        assert!(runtime.cache["recursive-small-quotes"].placeholder);
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let subscriptions = runtime.preparation.subscriptions(target);
        app.cards
            .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
        let mut completed = 0;
        for subscription in subscriptions {
            for recipe in iced::advanced::subscription::into_recipes(subscription) {
                let message = executor.block_on(async {
                    let mut stream = recipe.stream(iced::futures::stream::empty().boxed());
                    tokio::time::timeout(Duration::from_secs(10), stream.next())
                        .await
                        .unwrap()
                        .unwrap()
                });
                assert!(
                    matches!(message, Message::ChatUi(Action::MarkdownPrepared(..))),
                    "actual admitted parser subscription completion"
                );
                if let Message::ChatUi(action) = message {
                    drop(app.handle_chat_ui(action));
                }
                completed += 1;
            }
        }
        assert_eq!(completed, 1);
        assert!(!app.chat_runtime_mut(target).unwrap().cache["recursive-small-quotes"].placeholder);
        drop(find_navigation::find_for_test(
            &mut app,
            target,
            "FW16_RECURSIVE_NEEDLE".into(),
        ));
        assert_eq!(app.chat_runtime_mut(target).unwrap().find_matches.len(), 1);
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::empty();
        let materialized = markdown::materialized_bytes();
        let rows = virtualized::constructed_rows();
        for _ in 0..2 {
            let runtime = app.chat_runtime_mut(target).unwrap();
            let cached = &runtime.cache["recursive-small-quotes"];
            let mut element = view(
                cached,
                design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT),
                target,
                runtime.find.as_deref(),
            );
            tree.diff(&mut element);
            element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, f32::INFINITY)),
            );
            let (widgets, leaves) = residents(&tree);
            assert!(
                leaves > 0 && leaves < 64,
                "native short-leaf aggregate escaped the viewport: {leaves}"
            );
            assert!(
                widgets < 1500,
                "recursive native widget construction escaped viewport: {widgets}"
            );
        }
        assert!(
            virtualized::constructed_rows() - rows < 100,
            "recursive row factories remain bounded across a rebuild"
        );
        assert!(
            markdown::materialized_bytes() - materialized < source_bytes / 4,
            "only mounted native short leaves may materialize spans"
        );
        assert_eq!(
            markdown::parser_work_bytes_on_thread(),
            parsed_on_ui,
            "real parser subscriptions do not parse on the UI thread"
        );
        assert_eq!(
            markdown::cloned_items(),
            copied_on_ui,
            "native factories retain the admitted immutable graph"
        );
    }

    #[test]
    fn giant_single_list_table_and_heading_keep_only_viewport_widget_trees() {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree, operation},
        };
        fn residents(tree: &Tree) -> (usize, usize) {
            let prose = usize::from(
                tree.tag == iced::advanced::widget::tree::Tag::of::<selectable_prose::State>(),
            );
            tree.children
                .iter()
                .fold((1, prose), |(widgets, prose), child| {
                    let (children, leaves) = residents(child);
                    (widgets + children, prose + leaves)
                })
        }
        // Observe mounted State geometry through the same native clipping and
        // scroll translations as UpdateViewport. This does not assert that a
        // giant Flow source has already been shaped by its background worker.
        #[derive(Default)]
        struct Visible {
            translation: iced::Vector,
            pending: Option<(iced::Rectangle, iced::Vector)>,
            clip: Option<iced::Rectangle>,
            states: usize,
        }
        impl Operation for Visible {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                let previous = self.translation;
                let clip = self.clip;
                if let Some((bounds, translation)) = self.pending.take() {
                    let bounds = iced::Rectangle {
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
                _: Option<&iced::advanced::widget::Id>,
                bounds: iced::Rectangle,
                _: iced::Rectangle,
                translation: iced::Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                self.pending = Some((bounds, translation));
            }
            fn custom(
                &mut self,
                _: Option<&iced::advanced::widget::Id>,
                bounds: iced::Rectangle,
                state: &mut dyn std::any::Any,
            ) {
                if state.is::<selectable_prose::State>() {
                    let bounds = iced::Rectangle {
                        x: bounds.x - self.translation.x,
                        y: bounds.y - self.translation.y,
                        ..bounds
                    };
                    if self
                        .clip
                        .and_then(|clip| clip.intersection(&bounds))
                        .is_some_and(|visible| visible.width > 0.0 && visible.height > 0.0)
                    {
                        self.states += 1;
                    }
                }
            }
        }
        let renderer = crate::app::tests::headless_renderer();
        let viewport = iced::Rectangle::with_size(iced::Size::new(720.0, 400.0));
        let limits = layout::Limits::new(iced::Size::ZERO, viewport.size());
        let sources = [
            "- list row with meaningful text\n".repeat(20_000),
            format!(
                "| First | Second |\n| --- | --- |\n{}",
                "| table cell | other cell |\n".repeat(20_000)
            ),
            format!("# {}", "heading-word ".repeat(40_000)),
        ];
        for source in sources {
            let cached = CachedItem::new(
                &ItemContent::Text {
                    text: source,
                    thinking: false,
                    phase: chat::Phase::Final,
                },
                crate::settings::EditorSyntaxTheme::Auto,
            );
            assert_eq!(
                cached.markdown.items().len(),
                1,
                "adversarial single top-level item"
            );
            let target = Target {
                card: CardId::new(),
                generation: 0,
            };
            let mut element = scroll::transcript(
                view(
                    &cached,
                    design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT),
                    target,
                    None,
                ),
                target,
                None,
                vec![],
                true,
                vec![],
            );
            let mut tree = Tree::new(&element);
            let mut node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let mut converged = false;
            for _ in 0..8 {
                let mut observed = virtualized::UpdateViewport::default();
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut observed,
                );
                if !observed.changed {
                    converged = true;
                    break;
                }
                node = element
                    .as_widget_mut()
                    .layout(&mut tree, &renderer, &limits);
            }
            assert!(converged, "real finite native viewport windows converge");
            let mut visible = Visible {
                clip: Some(viewport),
                ..Visible::default()
            };
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut visible);
            assert!(
                visible.states > 0,
                "finite viewport intersects mounted selectable States"
            );
            let (widgets, prose) = residents(&tree);
            assert!(
                prose > 0,
                "resident bound cannot pass by evicting every State"
            );
            assert!(
                prose < 100,
                "hidden leaf shaping escaped viewport bound: {prose}"
            );
            assert!(
                widgets < 2000,
                "hidden widget construction escaped viewport bound: {widgets}"
            );
        }
    }

    #[test]
    fn physical_code_lines_keep_height_and_horizontal_extent() {
        use iced::advanced::{layout, widget::Tree};
        let renderer = crate::app::tests::headless_renderer();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let size: iced::Pixels = 14.0.into();
        let limits = layout::Limits::new(
            iced::Size::ZERO,
            iced::Size::new(f32::INFINITY, f32::INFINITY),
        );
        for source in [
            "a".repeat(6000),
            format!("{}e\u{301}{}", "a".repeat(2047), "z".repeat(4000)),
            format!("{}👩‍💻{}", "a".repeat(2047), "z".repeat(4000)),
            format!("{}\t{}", "a".repeat(2047), "z".repeat(4000)),
            format!("{}العربية עברית{}", "a".repeat(2047), "z".repeat(4000)),
            "line\n".repeat(1000),
            "first\n\nthird\n".repeat(400),
            "first\r\nsecond\r\n".repeat(400),
        ] {
            let mut reference = leaf_text(
                vec![Span::new(source.clone())].into(),
                size,
                CodeBlock::FONT,
                target,
                None,
                None,
            );
            let mut reference_tree = Tree::new(&reference);
            let reference_node =
                reference
                    .as_widget_mut()
                    .layout(&mut reference_tree, &renderer, &limits);
            for logical in [
                None,
                Some(selectable_prose::Logical {
                    identity: 0xabba,
                    start: 0,
                }),
            ] {
                let mut actual = code_text(
                    Arc::from(source.as_str()),
                    None,
                    size,
                    CodeBlock::FONT,
                    target,
                    None,
                    logical,
                    None,
                    None,
                );
                let mut tree = Tree::new(&actual);
                let node = actual.as_widget_mut().layout(&mut tree, &renderer, &limits);
                assert!(
                    (node.size().height - reference_node.size().height).abs() < 1.0,
                    "physical line count changed: {:?} vs {:?}",
                    node.size(),
                    reference_node.size()
                );
                if !source.contains('\n') {
                    assert!(
                        node.size().width > 3000.0 * size.0,
                        "one physical line must extend horizontally: {:?}",
                        node.size()
                    );
                    assert!(
                        (node.size().width / reference_node.size().width - 1.0).abs() < 0.03,
                        "horizontal estimates must preserve physical extent"
                    );
                }
            }
        }
    }

    #[test]
    fn physical_terminal_newline_keeps_exact_native_extent_endpoint_copy_and_accessibility() {
        use iced::advanced::{
            layout,
            widget::{Operation, Tree},
        };
        let renderer = crate::app::tests::headless_renderer();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let identity = selection::logical_identity("code", &[0, 0]);
        for (ending, blank_rows, with_flow) in ["\n", "\r\n"].into_iter().flat_map(|ending| {
            [0, 2]
                .into_iter()
                .flat_map(move |blanks| [false, true].map(move |flow| (ending, blanks, flow)))
        }) {
            let source: Arc<str> =
                format!("{}{}", "x".repeat(4096), ending.repeat(1 + blank_rows)).into();
            let logical = selectable_prose::Logical { identity, start: 0 };
            let mut catalog = selection::Catalog::builder();
            catalog.plain("code", &[0, 0], source.clone());
            let catalog = catalog.finish();
            let (first, last) = catalog.endpoints().unwrap();
            assert_eq!(
                catalog.copy(first, last).as_deref(),
                Some(source.as_ref()),
                "physical readers copy every original LF/CRLF source byte"
            );
            let limits = layout::Limits::new(
                iced::Size::ZERO,
                iced::Size::new(f32::INFINITY, f32::INFINITY),
            );
            let mut reference = leaf_text(
                vec![Span::new(source.to_string())].into(),
                14.0.into(),
                CodeBlock::FONT,
                target,
                None,
                Some(logical.clone()),
            );
            let mut reference_tree = Tree::new(&reference);
            let reference_node =
                reference
                    .as_widget_mut()
                    .layout(&mut reference_tree, &renderer, &limits);
            let flow_cache = flow_layout::Cache::default();
            let mut element = code_text(
                source.clone(),
                None,
                14.0.into(),
                CodeBlock::FONT,
                target,
                None,
                Some(logical),
                with_flow.then(|| flow_cache.clone()),
                with_flow.then(|| reader_source::Source::new(&source)),
            );
            let mut tree = Tree::new(&element);
            let mut node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            if with_flow {
                assert!(
                    flow_cache.complete_fixture(),
                    "the actual code Flow source must shape"
                );
                node = element
                    .as_widget_mut()
                    .layout(&mut tree, &renderer, &limits);
            }
            assert!(
                (node.size().height - reference_node.size().height).abs() < 1.0,
                "terminal source ending adds no invented visual row"
            );
            struct Caret {
                identity: u64,
                end: usize,
                found: bool,
                last_plain: String,
                ready_flow: bool,
            }
            impl Operation for Caret {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                    visit(self);
                }
                fn custom(
                    &mut self,
                    _: Option<&iced::advanced::widget::Id>,
                    bounds: iced::Rectangle,
                    state: &mut dyn std::any::Any,
                ) {
                    if let Some(prose) = state.downcast_ref::<selectable_prose::State>() {
                        self.ready_flow |= prose.flow_readiness() == Some(true);
                        if let Some(caret) = prose.logical_byte_bounds(self.identity, self.end) {
                            assert!(bounds.height > 0.0 && caret.height > 0.0);
                            assert!(
                                caret.y + caret.height <= bounds.height + 0.5,
                                "terminal caret remains inside the last real native row"
                            );
                            self.found = true;
                            self.last_plain = prose.plain.to_string();
                        }
                    }
                }
            }
            let mut caret = Caret {
                identity,
                end: source.len(),
                found: false,
                last_plain: String::new(),
                ready_flow: false,
            };
            element.as_widget_mut().operate(
                &mut tree,
                iced::advanced::Layout::new(&node),
                &renderer,
                &mut caret,
            );
            assert!(
                caret.found,
                "source-end caret resolves on a real mounted physical row"
            );
            assert_eq!(
                caret.last_plain,
                if blank_rows == 0 {
                    source.as_ref()
                } else {
                    ending
                },
                "terminal physical row retains its original newline bytes"
            );
            assert_eq!(
                caret.ready_flow, with_flow,
                "the Flow variant uses actual current geometry"
            );
            let accessible = element.as_widget().a11y_nodes(
                iced::advanced::Layout::new(&node),
                &tree,
                iced::mouse::Cursor::Unavailable,
            );
            assert!(
                accessible
                    .root()
                    .iter()
                    .chain(accessible.children())
                    .any(|node| node.node().value() == Some(caret.last_plain.as_str())),
                "the actual terminal physical row exposes its exact source to accessibility"
            );
        }
    }

    #[test]
    fn long_carriage_return_sources_keep_actual_flow_admission_without_inline_body_copy() {
        use iced::advanced::{
            layout,
            widget::{Operation, Tree},
        };
        let renderer = crate::app::tests::headless_renderer();
        for prefix in ["", "x"] {
            let source: Arc<str> = format!("{prefix}{}\n", "\r".repeat(65_536)).into();
            let cache = flow_layout::Cache::default();
            let mut element = code_text(
                source.clone(),
                None,
                14.0.into(),
                CodeBlock::FONT,
                Target {
                    card: CardId::new(),
                    generation: 0,
                },
                None,
                Some(selectable_prose::Logical {
                    identity: 0xabba,
                    start: 0,
                }),
                Some(cache),
                Some(reader_source::Source::new(&source)),
            );
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(
                    iced::Size::ZERO,
                    iced::Size::new(f32::INFINITY, f32::INFINITY),
                ),
            );
            #[derive(Default)]
            struct Probe {
                pending: usize,
                plain_bytes: usize,
            }
            impl Operation for Probe {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                    visit(self);
                }
                fn custom(
                    &mut self,
                    _: Option<&iced::advanced::widget::Id>,
                    _: iced::Rectangle,
                    state: &mut dyn std::any::Any,
                ) {
                    if let Some(prose) = state.downcast_ref::<selectable_prose::State>() {
                        self.pending += usize::from(prose.flow_readiness() == Some(false));
                        self.plain_bytes += prose.plain.len();
                    }
                }
            }
            let mut probe = Probe::default();
            element.as_widget_mut().operate(
                &mut tree,
                iced::advanced::Layout::new(&node),
                &renderer,
                &mut probe,
            );
            assert_eq!(
                probe.pending, 1,
                "long carriage-return source retains actual Flow admission"
            );
            assert_eq!(
                probe.plain_bytes, 0,
                "an unprepared CR source is never materialized into inline UI spans"
            );
        }
    }

    #[test]
    fn chunk_boundaries_preserve_complete_graphemes() {
        use unicode_segmentation::UnicodeSegmentation;
        for seam in ["e\u{301}", "👩‍💻", "🇨🇦", "\r\n", " \u{301}"] {
            let source = format!(
                "{}{seam}{}",
                "a".repeat(if seam.starts_with(' ') { 1500 } else { 2047 }),
                "z".repeat(4096)
            );
            let boundaries: HashSet<_> = source
                .grapheme_indices(true)
                .map(|(at, _)| at)
                .chain(std::iter::once(source.len()))
                .collect();
            let ranges = chunk_ranges(&source);
            assert_eq!(
                ranges
                    .iter()
                    .map(|range| &source[range.clone()])
                    .collect::<String>(),
                source
            );
            for range in ranges {
                assert!(boundaries.contains(&range.start) && boundaries.contains(&range.end));
            }
        }
    }

    #[test]
    fn wide_table_only_shapes_cells_near_horizontal_viewport() {
        use iced::advanced::{layout, widget::Tree};
        let source = format!(
            "|{}|\n|{}|\n|{}|",
            "cell|".repeat(10000),
            "---|".repeat(10000),
            "value|".repeat(10000)
        );
        let cached = CachedItem::new(
            &ItemContent::Text {
                text: source,
                thinking: false,
                phase: chat::Phase::Final,
            },
            crate::settings::EditorSyntaxTheme::Auto,
        );
        let mut element = view(
            &cached,
            design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT),
            Target {
                card: CardId::new(),
                generation: 0,
            },
            None,
        );
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(&element);
        let before = virtualized::constructed_rows();
        element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, f32::INFINITY)),
        );
        assert!(
            virtualized::constructed_rows() - before < 100,
            "wide rows must not instantiate all cells"
        );
    }

    #[test]
    fn long_inline_uri_shares_worker_source_through_native_hit_and_scoped_action() {
        use iced::advanced::{layout, widget::Tree};
        let uri = format!("https://example.test/{}#L22", "destination".repeat(100_000));
        let expected = uri.clone();
        let (content, data) = std::thread::spawn(move || {
            let content = markdown::Content::parse(&format!("[x]({uri})"));
            let data = prose_document::Data::snapshot(&content);
            (content, data)
        })
        .join()
        .unwrap();
        let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
        let markdown::Item::Paragraph(text) = &content.items()[0] else {
            panic!("short linked paragraph")
        };
        assert_eq!(
            text.len(),
            1,
            "a large destination must preserve the native short reader"
        );
        let canonical = text.spans(settings.style)[0].link.as_ref().unwrap().clone();
        assert_eq!(canonical.as_ref(), expected);
        let document = prose_document::Document::new(data);
        let markdown::Item::Paragraph(snapshot) = &document.items()[0] else {
            panic!("worker snapshot")
        };
        assert!(Arc::ptr_eq(
            snapshot.spans(settings.style)[0].link.as_ref().unwrap(),
            &canonical
        ));
        let target = Target {
            card: CardId::new(),
            generation: 17,
        };
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::empty();
        for _ in 0..3 {
            let mut element = paragraph(settings, text, target, None, None, None);
            tree.diff(&mut element);
            element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, 100.0)),
            );
            let state = tree.state.downcast_ref::<selectable_prose::State>();
            assert!(
                Arc::ptr_eq(
                    state.spans.as_ref().unwrap()[0].link.as_ref().unwrap(),
                    &canonical
                ),
                "native styled spans share the canonical URI rather than cloning its bytes"
            );
            let hit = (0..30)
                .find_map(|x| state.link(iced::Point::new(x as f32, 10.0)))
                .expect("actual native glyph link hit");
            assert!(Arc::ptr_eq(&hit, &canonical));
            let Message::ChatUi(Action::OpenSharedDocument(found, source)) = link(target, hit)
            else {
                panic!("shared reader action")
            };
            assert_eq!(found, target);
            assert!(
                Arc::ptr_eq(&source, &canonical),
                "action retains the same complete destination through explicit activation"
            );
            assert_eq!(source.as_ref(), expected);
        }
    }

    #[test]
    fn markdown_images_without_a_preview_link_their_scoped_source() {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, widget::Tree};
        use cosmic::iced::{Event, Point, Rectangle, Size, mouse};
        use iced_accessibility::accesskit::Role;

        let long_uri = format!(
            "https://example.test/{}#L22",
            "image-destination".repeat(70_000)
        );
        let long_source = format!("![shared image]({long_uri})");
        // A local image not loaded yet, a web image without alternative text,
        // which is named by its address, and a very long web address.
        for (source, uri, name) in [
            (
                "![diagram](docs/diagram.png \"Architecture\")",
                "docs/diagram.png",
                "diagram",
            ),
            (
                "![](https://example.com/image.png)",
                "https://example.com/image.png",
                "https://example.com/image.png",
            ),
            (long_source.as_str(), long_uri.as_str(), "shared image"),
        ] {
            let target = Target {
                card: CardId::new(),
                generation: 17,
            };
            let cached = CachedItem::new(
                &ItemContent::Text {
                    text: source.to_owned(),
                    thinking: false,
                    phase: chat::Phase::Final,
                },
                crate::settings::EditorSyntaxTheme::Auto,
            );
            assert!(matches!(
                cached.markdown.items(),
                [markdown::Item::Image { .. }]
            ));
            let settings =
                design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
            let mut element = view(&cached, settings, target, None);
            let renderer = crate::app::tests::headless_renderer();
            let mut tree = Tree::new(element.as_widget());
            let viewport = Rectangle::with_size(Size::new(520.0, 1000.0));
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            let accessible = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            let nodes: Vec<_> = accessible
                .root()
                .iter()
                .chain(accessible.children())
                .collect();
            let button = nodes
                .iter()
                .find(|node| {
                    node.node().role() == Role::Button && node.node().label() == Some(name)
                })
                .expect("the image's source link is named for the image");
            let bounds = button.node().bounds().unwrap();
            let cursor = mouse::Cursor::Available(Point::new(
                ((bounds.x0 + bounds.x1) / 2.0) as f32,
                ((bounds.y0 + bounds.y1) / 2.0) as f32,
            ));
            let mut messages = Vec::new();
            for event in [
                mouse::Event::ButtonPressed(mouse::Button::Left),
                mouse::Event::ButtonReleased(mouse::Button::Left),
            ] {
                element.as_widget_mut().update(
                    &mut tree,
                    &Event::Mouse(event),
                    Layout::new(&node),
                    cursor,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
            }
            assert!(
                matches!(messages.as_slice(), [Message::ChatUi(Action::OpenSharedDocument(found, path))]
                if *found == target && path.as_ref() == uri),
                "source action must retain its card/generation and exact URI"
            );
            let markdown::Item::Image { url, .. } = &cached.markdown.items()[0] else {
                unreachable!()
            };
            let Message::ChatUi(Action::OpenSharedDocument(_, shared)) = &messages[0] else {
                unreachable!()
            };
            assert!(
                Arc::ptr_eq(url, shared),
                "the actual image button action shares its full prepared destination"
            );
            let origin = Some(PathBuf::from("/producing/worktree/.chat"));
            let captured =
                super::super::view::capture_document_link(messages.remove(0), target, &origin);
            assert!(
                matches!(captured, Message::ChatUi(Action::OpenDocumentFrom(found, Some(path), raw))
                if found == target && path == Path::new("/producing/worktree/.chat") && raw == uri),
                "the native source action must retain its rendered origin across later selection changes"
            );
        }
    }

    #[test]
    fn fenced_copy_button_retains_the_original_raw_arc_instead_of_its_display_projection() {
        use cosmic::iced::advanced::{
            Layout, Shell, clipboard, layout,
            widget::{Operation, Tree, operation},
        };
        use cosmic::iced::{Event, Point, Rectangle, Size, mouse};
        let raw: Arc<str> = "  original λ é *literal*\r\ntrailing\n".repeat(3000).into();
        let display: Arc<str> = "DISPLAY PROJECTION".into();
        let target = Target {
            card: CardId::new(),
            generation: 71,
        };
        let cached = CachedItem::new(
            &ItemContent::Text {
                text: String::new(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            crate::settings::EditorSyntaxTheme::Auto,
        );
        let item = markdown::Item::CodeBlock {
            language: None,
            code: raw.clone(),
            source: display.clone(),
            reader_source: Box::new(reader_source::Source::new(&display)),
        };
        let mut element = items_for_test(&cached, &[item], target);
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(&element);
        let viewport = Rectangle::with_size(Size::new(640.0, 600.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        // iced::widget::hover forwards native operations to its two real
        // children, but currently does not forward their accessibility nodes.
        // This isolated fence has exactly one focusable native control: Copy.
        // Obtain its actual layout bounds, then click that button through the
        // production event path rather than constructing its Action in a test.
        #[derive(Default)]
        struct Controls(Vec<Rectangle>);
        impl Operation for Controls {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn focusable(
                &mut self,
                _: Option<&iced::advanced::widget::Id>,
                bounds: Rectangle,
                _: &mut dyn operation::Focusable,
            ) {
                self.0.push(bounds);
            }
        }
        let mut controls = Controls::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut controls);
        assert_eq!(
            controls.0.len(),
            1,
            "actual fenced source Copy button is the sole focusable control"
        );
        let bounds = controls.0[0];
        let cursor = mouse::Cursor::Available(Point::new(bounds.center_x(), bounds.center_y()));
        let mut messages = Vec::new();
        for event in [
            mouse::Event::ButtonPressed(mouse::Button::Left),
            mouse::Event::ButtonReleased(mouse::Button::Left),
        ] {
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(event),
                Layout::new(&node),
                cursor,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
        }
        let (actual_target, actual) = messages
            .iter()
            .find_map(|message| match message {
                Message::ChatUi(Action::CopySharedCode(target, text)) => Some((*target, text)),
                _ => None,
            })
            .expect("button emits the shared raw source action");
        assert_eq!(actual_target, target);
        assert!(
            Arc::ptr_eq(actual, &raw),
            "view and button retain the exact immutable source allocation"
        );
        assert_ne!(actual.as_ref(), display.as_ref());
        assert!(actual.ends_with("trailing\n"));
    }

    const THEMES: [crate::settings::EditorSyntaxTheme; 2] = [
        crate::settings::EditorSyntaxTheme::Auto,
        crate::settings::EditorSyntaxTheme::SolarizedDark,
    ];

    /// Every heading level is told from body text by its size or its weight.
    #[test]
    fn every_heading_level_differs_from_a_paragraph() {
        use markdown::HeadingLevel;
        let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
        for (level, size) in [
            (HeadingLevel::H1, settings.h1_size),
            (HeadingLevel::H2, settings.h2_size),
            (HeadingLevel::H3, settings.h3_size),
            (HeadingLevel::H4, settings.h4_size),
            (HeadingLevel::H5, settings.h5_size),
            (HeadingLevel::H6, settings.h6_size),
        ] {
            let style = heading_style(settings, level);
            assert!(
                size.0 > settings.text_size.0 || style.font.weight != settings.style.font.weight,
                "{level:?}"
            );
            // A heading keeps the family and the colours of the text around it.
            assert_eq!(style.font.family, settings.style.font.family);
            assert_eq!(style.link_color, settings.style.link_color);
        }
    }

    #[test]
    fn code_selection_preserves_source_line_endings_and_trailing_newlines() {
        for code in ["", "line", "line\n", "first\r\nsecond\r\n", "\n\n"] {
            for language in [None, Some("rust")] {
                let block =
                    CodeBlock::new(language, code, crate::settings::EditorSyntaxTheme::Auto);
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
    /// at a time. The fonts are then named where [`line`] names them, which
    /// is the one thing it adds.
    fn reference(
        language: Option<&str>,
        code: &str,
        theme: crate::settings::EditorSyntaxTheme,
    ) -> [Vec<Span<'static, markdown::Uri>>; 2] {
        let syntax = language
            .filter(|_| code.len() <= CachedItem::HIGHLIGHT_LIMIT)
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
        let theme = crate::settings::EditorSyntaxTheme::Auto;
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
        let theme = crate::settings::EditorSyntaxTheme::Auto;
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
        let theme = crate::settings::EditorSyntaxTheme::Auto;
        let line = "let value = cache.get(&key).map(|entry| entry.len());\n";
        let small = line.repeat(CachedItem::HIGHLIGHT_LIMIT / line.len());
        let large = format!("{small}{line}");
        assert!(small.len() <= CachedItem::HIGHLIGHT_LIMIT && large.len() > small.len());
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
        let theme = crate::settings::EditorSyntaxTheme::Auto;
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
        assert!(code.len() <= CachedItem::HIGHLIGHT_LIMIT);
        let block = CodeBlock::new(
            Some("rust"),
            &code,
            crate::settings::EditorSyntaxTheme::Auto,
        );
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
}
