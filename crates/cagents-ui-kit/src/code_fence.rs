//! Fenced code in the Markdown the application renders with iced: the file
//! view's preview, a language server's hover, a pull request's discussion and
//! a plan waiting for approval.
//!
//! iced draws a fence on a fixed near-black ground in one dark palette, so in
//! the light theme the words that palette leaves unstyled took the theme's dark
//! ink on that ground and all but vanished (#3430). Here a fence sits on the
//! sunken surface the transcript's fences use, in the palette the editor's
//! syntax theme chose for the current appearance. A syntax theme the reader
//! chose that is dark in the light appearance, or light in the dark one, keeps
//! its own background instead, so the ground always suits the palette. The
//! Markdown parser's output is indexed before it is shown. The syntax worker
//! fills in the palettes while the document is already readable.

use cosmic::{
    Element,
    iced::{self, Length, widget::text::Span},
    widget::{self, markdown},
};
use std::{
    collections::{HashMap, HashSet},
    future::ready,
    mem::{size_of, size_of_val},
    sync::{Arc, LazyLock, Mutex, Weak},
    time::{Duration, Instant},
};

use iced::futures::{Stream, StreamExt, stream};

use crate::{design, diff_view::SnippetHighlighter, settings::SyntaxTheme, text_selection};

mod cache;

/// The longest fence highlighted; a longer one is drawn plain.
const HIGHLIGHT_LIMIT: usize = 64 * 1024;
const INLINE_BYTES: usize = 4 * 1024;
const INLINE_FENCES: usize = 8;
const INLINE_LINE_BYTES: usize = 512;
/// Check between lines because syntect parses each line as a unit.
const INLINE_TIME: Duration = Duration::from_millis(4);
/// Reserve one worker for compact previews and cold hovers.
const INTERACTIVE_BYTES: usize = 24 * 1024;
const INTERACTIVE_FENCES: usize = 32;
/// Only a compact comment's finished palettes outlive its mounted preview.
const HIDDEN_PREVIEW_BYTES: usize = 512 * 1024;

/// Every highlighted fence of some Markdown, in both palettes of one syntax
/// theme.
#[derive(Debug, Default)]
pub struct Fences {
    pending: Option<Arc<Job>>,
    cache: Option<cache::Owner>,
    theme: Option<SyntaxTheme>,
    /// The ground each palette needs instead of the sunken surface, if any.
    papers: [Option<Paper>; 2],
    blocks: HashMap<BlockId, blake3::Hash>,
    /// Pin the strings whose addresses key `blocks` for as long as it exists.
    documents: Vec<Arc<[markdown::Item]>>,
}

/// Identity within a published parse. Each eligible block has its own nonempty
/// info string, including when it has an empty body or duplicates another block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct BlockId(usize);

impl BlockId {
    fn of(info: &str) -> Self {
        Self(info.as_ptr() as usize)
    }
}

#[derive(Debug)]
struct Source {
    key: blake3::Hash,
    language: Box<str>,
    code: Box<str>,
}

#[derive(Debug)]
struct Job {
    cache: cache::Id,
    theme: SyntaxTheme,
    sources: Mutex<Vec<Source>>,
}

// A queued request retains no source or spans after its owner is dropped.
struct Queue {
    send: async_channel::Sender<Weak<Job>>,
    receive: async_channel::Receiver<Weak<Job>>,
    slot: Arc<tokio::sync::Semaphore>,
}

impl Default for Queue {
    fn default() -> Self {
        let (send, receive) = async_channel::unbounded();
        Self {
            send,
            receive,
            slot: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }
}

impl Queue {
    fn updates(
        &self,
        run: impl Fn(Weak<Job>) -> bool + Clone + Send + 'static,
    ) -> impl Stream<Item = ()> + Send + 'static {
        let slot = self.slot.clone();
        self.receive
            .clone()
            .filter(|job| ready(job.strong_count() != 0))
            .then(move |job| {
                let slot = slot.clone();
                let run = run.clone();
                async move {
                    let permit = slot.acquire_owned().await.expect("queue stays open");
                    if job.strong_count() == 0 {
                        return false;
                    }
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        run(job)
                    })
                    .await
                    .unwrap_or_else(|error| {
                        tracing::warn!(%error, "Markdown syntax worker failed");
                        false
                    })
                }
            })
            .filter_map(|published| ready(published.then_some(())))
    }
}

#[derive(Default)]
struct Scheduler {
    interactive: Queue,
    bulk: Queue,
}

impl Scheduler {
    fn submit(&self, job: &Arc<Job>, interactive: bool) {
        let queue = if interactive {
            &self.interactive
        } else {
            &self.bulk
        };
        queue
            .send
            .try_send(Arc::downgrade(job))
            .expect("unbounded queue");
    }

    fn updates(
        &self,
        run: impl Fn(Weak<Job>) -> bool + Clone + Send + 'static,
    ) -> impl Stream<Item = ()> + Send + 'static {
        stream::select(
            self.interactive.updates(run.clone()),
            self.bulk.updates(run),
        )
    }
}

static JOBS: LazyLock<Scheduler> = LazyLock::new(Scheduler::default);

/// Redraw after a live parse receives prepared highlights.
pub fn updates() -> impl Stream<Item = ()> + Send + 'static {
    JOBS.updates(Job::run)
}

impl Job {
    fn run(owner: Weak<Self>) -> bool {
        let Some(job) = owner.upgrade() else {
            return false;
        };
        let cache = job.cache;
        let theme = job.theme;
        let sources = std::mem::take(&mut *job.sources.lock().expect("no work under lock"));
        drop(job);
        let current = || owner.strong_count() != 0;
        if sources.is_empty() || !current() {
            return false;
        }
        let _syntax = crate::diff_view::syntax_lease();
        let mut published = false;
        for Source {
            key,
            language,
            code,
        } in sources
        {
            if !current() {
                return false;
            }
            let syntax = SnippetHighlighter::new(&language, theme);
            let Some(fence) = Fence::highlight(&code, syntax, current, Some(&language)) else {
                return false;
            };
            if !cache.insert(key, fence) {
                break;
            }
            published = true;
        }
        published && current()
    }
}

/// A palette's own background and default ink, for a palette that would not
/// read on the appearance's sunken surface.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Paper {
    background: iced::Color,
    ink: iced::Color,
}

impl Paper {
    /// The paper `theme`'s palette for the `dark` appearance is drawn on, if
    /// that palette is not of the appearance: Mocha in the light appearance,
    /// say. Choosing to match the app, the default, never needs one.
    fn of(theme: SyntaxTheme, dark: bool) -> Option<Self> {
        let settings = &crate::syntax_theme::syntect_theme(theme, dark).settings;
        let color = |color: two_face::re_exports::syntect::highlighting::Color| {
            iced::Color::from_rgba8(color.r, color.g, color.b, f32::from(color.a) / 255.0)
        };
        let paper = Self {
            background: color(settings.background?),
            ink: color(settings.foreground?),
        };
        let palette_dark = paper.background.relative_luminance() < paper.ink.relative_luminance();
        (palette_dark != dark).then_some(paper)
    }
}

/// One fence's spans, indexed by whether the appearance is dark.
#[derive(Debug)]
struct Fence([Box<[Span<'static>]>; 2]);

impl Fences {
    /// Makes these the fences of `documents` in `theme`.
    ///
    /// Reuses settled highlights in the same theme. A little warm syntax
    /// work can finish inline, and the worker handles the rest.
    pub fn sync<'a>(
        &mut self,
        theme: SyntaxTheme,
        documents: impl IntoIterator<Item = &'a Arc<[markdown::Item]>>,
    ) {
        self.sync_with(theme, documents, &JOBS);
    }

    fn sync_with<'a>(
        &mut self,
        theme: SyntaxTheme,
        documents: impl IntoIterator<Item = &'a Arc<[markdown::Item]>>,
        scheduler: &Scheduler,
    ) {
        self.pending = None;
        self.blocks.clear();
        self.documents.clear();
        let same_theme = self.theme.replace(theme) == Some(theme);
        if !same_theme {
            self.papers = [false, true].map(|dark| Paper::of(theme, dark));
        }
        let mut seen = HashSet::new();
        let mut sources = Vec::new();
        for items in documents {
            let before = self.blocks.len();
            code_blocks(items, &mut |info, code| {
                if code.len() > HIGHLIGHT_LIMIT {
                    return;
                }
                let Some((info, language)) =
                    info.and_then(|info| Some((info, fence_language(info)?)))
                else {
                    return;
                };
                let key = content_key(language, code);
                if seen.insert(key) {
                    sources.push((key, language, code));
                }
                self.blocks.insert(BlockId::of(info), key);
            });
            if self.blocks.len() != before {
                self.documents.push(items.clone());
            }
        }
        if sources.is_empty() {
            self.cache = None;
            return;
        }

        let cache =
            cache::Owner::replace(self.cache.as_ref(), |key| same_theme && seen.contains(key));
        sources.retain(|(key, ..)| cache.get(key).is_none());
        let bytes = sources
            .iter()
            .map(|(_, language, code)| language.len() + code.len())
            .sum::<usize>();
        let inline = bytes <= INLINE_BYTES && sources.len() <= INLINE_FENCES;
        let deadline = Instant::now() + INLINE_TIME;
        let id = cache.id();
        let mut queued = Vec::new();
        let mut queued_bytes = 0;
        for (key, language, code) in sources {
            if inline
                && Instant::now() < deadline
                && code.lines().all(|line| line.len() <= INLINE_LINE_BYTES)
                && let Some(syntax) = SnippetHighlighter::try_warm(language, theme)
                && let Some(fence) =
                    Fence::highlight(code, syntax, || Instant::now() < deadline, None)
            {
                if !id.insert(key, fence) {
                    break;
                }
                continue;
            }
            queued_bytes += language.len() + code.len();
            queued.push(Source {
                key,
                language: language.into(),
                code: code.into(),
            });
        }
        self.cache = Some(cache);
        if !queued.is_empty() {
            let interactive =
                queued_bytes <= INTERACTIVE_BYTES && queued.len() <= INTERACTIVE_FENCES;
            let job = Arc::new(Job {
                cache: id,
                theme,
                sources: Mutex::new(queued),
            });
            scheduler.submit(&job, interactive);
            self.pending = Some(job);
        }
    }

    /// Drops every fence, for Markdown that is gone.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Releases a comment's parsed Markdown and pending work. A small cache
    /// of finished colours can be reused if the reader reopens the preview.
    pub(crate) fn close_comment_preview(&mut self) {
        self.pending = None;
        self.blocks = HashMap::new();
        self.documents = Vec::new();
        self.cache = self
            .cache
            .as_ref()
            .and_then(|cache| cache.retain_compact(HIDDEN_PREVIEW_BYTES));
    }

    /// How many fences are indexed.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.blocks.len()
    }

    /// How many indexed blocks can already draw their palettes.
    #[cfg(any(test, feature = "test-support"))]
    pub fn highlighted_blocks(&self) -> usize {
        self.blocks
            .values()
            .filter(|key| {
                self.cache
                    .as_ref()
                    .and_then(|cache| cache.get(key))
                    .is_some()
            })
            .count()
    }

    #[cfg(test)]
    fn finish(&self) {
        if let Some(job) = &self.pending {
            Job::run(Arc::downgrade(job));
        }
    }

    /// The theme these fences were highlighted in, if any.
    pub fn theme(&self) -> Option<SyntaxTheme> {
        self.theme
    }

    pub(crate) fn was_evicted(&self) -> bool {
        self.cache.as_ref().is_some_and(cache::Owner::was_evicted)
    }

    /// Draws a fence from the given parsed Markdown item. For a highlighting
    /// lookup, pass the original info string borrowed from the item.
    ///
    /// `marks` are find matches in [`plain`]'s text of `code`. While one of
    /// them is current, the fence's sideways scroll takes `scroll`, so the
    /// match can be scrolled into view along a line too long for the width.
    pub fn view<'a, Message: 'a>(
        &'a self,
        settings: markdown::Settings,
        language: Option<&str>,
        code: &'a str,
        marks: Option<text_selection::Marks<'a>>,
        scroll: Option<&iced::widget::Id>,
    ) -> Element<'a, Message> {
        self.view_with_scrollbar(settings, language, code, marks, scroll, true)
    }

    fn view_with_scrollbar<'a, Message: 'a>(
        &'a self,
        settings: markdown::Settings,
        language: Option<&str>,
        code: &'a str,
        marks: Option<text_selection::Marks<'a>>,
        scroll: Option<&iced::widget::Id>,
        interactive: bool,
    ) -> Element<'a, Message> {
        let palette = usize::from(cosmic::theme::is_dark());
        let spans = self
            .highlight(language)
            .map(|fence| VisibleSpans { fence, palette });
        let scroll = scroll.filter(|_| marks.is_some_and(|marks| marks.current.is_some()));
        code_block(
            settings,
            spans,
            code,
            self.papers[palette],
            marks,
            scroll,
            interactive,
        )
    }

    fn highlight(&self, info: Option<&str>) -> Option<Arc<Fence>> {
        self.cache
            .as_ref()?
            .get(self.blocks.get(&BlockId::of(info?))?)
    }
}

/// The widget holds its palette for this frame even if a worker evicts the
/// cache entry. Iced accepts the shared spans without copying their text.
struct VisibleSpans {
    fence: Arc<Fence>,
    palette: usize,
}

impl<'a> AsRef<[Span<'a>]> for VisibleSpans {
    fn as_ref(&self) -> &[Span<'a>] {
        &self.fence.0[self.palette]
    }
}

impl Fence {
    fn retained_bytes(&self) -> usize {
        size_of::<Self>()
            + self
                .0
                .iter()
                .map(|spans| {
                    size_of_val(spans.as_ref())
                        + spans
                            .iter()
                            .map(|span| match &span.text {
                                std::borrow::Cow::Owned(text) => text.capacity(),
                                std::borrow::Cow::Borrowed(_) => 0,
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
    }

    /// Both palettes for `code`, while the caller's work is still current.
    fn highlight(
        code: &str,
        mut highlighter: SnippetHighlighter,
        current: impl Fn() -> bool,
        remember: Option<&str>,
    ) -> Option<Self> {
        if !current() {
            return None;
        }
        let mut palettes: [Vec<Span<'static>>; 2] = Default::default();
        for (index, line) in body(code).split_inclusive('\n').enumerate() {
            if !current() {
                return None;
            }
            let syntax = highlighter.line(line);
            let text = line
                .strip_suffix("\r\n")
                .or_else(|| line.strip_suffix('\n'))
                .unwrap_or(line);
            for (spans, syntax) in palettes.iter_mut().zip(&syntax) {
                if index > 0 {
                    spans.push(Span::new("\n"));
                }
                spans.extend(
                    crate::diff_view::syntax_spans(text, syntax)
                        .into_iter()
                        .map(Span::to_static),
                );
            }
        }
        if !current() {
            return None;
        }
        if let Some(language) = remember {
            highlighter.remember_syntax(language);
        }
        Some(Self(palettes.map(Vec::into_boxed_slice)))
    }
}

/// How deep lists and quotes nest before a text is shown as it was typed.
/// Drawing and dropping one recurse, and anyone can write a comment.
const MAX_NESTING: usize = 32;

/// Parses Markdown for this viewer, which supplies its own code highlighting.
pub fn parse(source: &str) -> Arc<[markdown::Item]> {
    if nests_too_deep(source, markdown::OPTIONS) {
        return Arc::from([as_typed(source)]);
    }
    markdown::parse_with_raw_code(source).collect()
}

/// `source` as one paragraph, for a text that can't be read as Markdown.
pub fn as_typed(source: &str) -> markdown::Item {
    markdown::Item::Paragraph(markdown::Text::from_runs([markdown::Run {
        text: source.to_owned(),
        ..markdown::Run::default()
    }]))
}

/// Reads `source` with the `options` it will be parsed with: front matter
/// read as text can hold a fence that hides everything after it.
fn nests_too_deep(source: &str, options: pulldown_cmark::Options) -> bool {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};

    let mut depth = 0usize;
    Parser::new_ext(source, options).any(|event| {
        match event {
            Event::Start(Tag::BlockQuote(_) | Tag::List(_) | Tag::Item) => depth += 1,
            Event::End(TagEnd::BlockQuote(_) | TagEnd::List(_) | TagEnd::Item) => depth -= 1,
            _ => {}
        }
        depth > MAX_NESTING
    })
}

/// Parses Markdown for custom code-fence rendering and records each top-level
/// item's inclusive 1-based source line range (`start..=end`), for aligning
/// Markdown Edit and Preview scroll positions (#7819).
pub fn parse_with_lines(
    source: &str,
) -> (Arc<[markdown::Item]>, Arc<[std::ops::RangeInclusive<u32>]>) {
    let mut line_starts = vec![0usize];
    for (index, byte) in source.bytes().enumerate() {
        if byte == b'\n' {
            line_starts.push(index + 1);
        }
    }
    let line_of = |offset: usize| -> u32 {
        let one_based = line_starts.partition_point(|&start| start <= offset);
        u32::try_from(one_based.max(1)).unwrap_or(u32::MAX)
    };
    if nests_too_deep(source, markdown::OPTIONS | markdown::FRONT_MATTER) {
        return (
            Arc::from([as_typed(source)]),
            Arc::from([1..=line_of(source.len().saturating_sub(1))]),
        );
    }
    let mut items = Vec::new();
    let mut lines = Vec::new();
    for (item, range) in markdown::parse_with_raw_code_and_ranges(source) {
        let start = line_of(range.start);
        // Trim trailing newlines so a block ending with `\n` ends on its last
        // content line rather than the blank line beneath it.
        let mut end_offset = range.end;
        let bytes = source.as_bytes();
        while end_offset > range.start && matches!(bytes.get(end_offset - 1), Some(b'\n' | b'\r')) {
            end_offset -= 1;
        }
        let end = line_of(end_offset.saturating_sub(1).max(range.start)).max(start);
        items.push(item);
        lines.push(start..=end);
    }
    (Arc::from(items), Arc::from(lines))
}

/// Draws Markdown whose fences are `fences`, its text selectable and
/// copyable as one document (see [`text_selection::scope`]).
pub fn view<'a>(
    items: &'a [markdown::Item],
    settings: markdown::Settings,
    fences: &'a Fences,
) -> Element<'a, markdown::Uri> {
    text_selection::scope(markdown::view_with(
        items,
        settings,
        &MarkdownViewer {
            fences,
            interactive: true,
        },
    ))
}

/// Draws Markdown for a non-interactive preview (such as the Resume chat
/// picker): fences keep their horizontal overflow fade while hiding scrollbars
/// that pointer input cannot drag.
pub fn view_preview<'a>(
    items: &'a [markdown::Item],
    settings: markdown::Settings,
    fences: &'a Fences,
) -> Element<'a, markdown::Uri> {
    text_selection::scope(markdown::view_with(
        items,
        settings,
        &MarkdownViewer {
            fences,
            interactive: false,
        },
    ))
}

/// Draws Markdown with its fences drawn by [`Fences::view`] and its text
/// selectable inside a [`text_selection::scope`].
pub struct Viewer<'a>(pub &'a Fences);

struct MarkdownViewer<'a> {
    fences: &'a Fences,
    interactive: bool,
}

impl<'a> markdown::Viewer<'a, markdown::Uri, cosmic::Theme, cosmic::Renderer>
    for MarkdownViewer<'a>
{
    fn on_link_click(uri: markdown::Uri) -> markdown::Uri {
        uri
    }

    fn heading(
        &self,
        settings: markdown::Settings,
        level: &'a markdown::HeadingLevel,
        text: &'a markdown::Text,
        index: usize,
    ) -> Element<'a, markdown::Uri> {
        text_selection::markdown_blocks::heading(
            settings,
            level,
            text,
            index,
            None,
            Self::on_link_click,
        )
    }

    fn paragraph(
        &self,
        settings: markdown::Settings,
        text: &markdown::Text,
    ) -> Element<'a, markdown::Uri> {
        text_selection::markdown_blocks::paragraph(settings, text, None, Self::on_link_click)
    }

    fn image(
        &self,
        settings: markdown::Settings,
        _url: &'a markdown::Uri,
        _title: &'a str,
        alt: &markdown::Text,
    ) -> Element<'a, markdown::Uri> {
        text_selection::markdown_blocks::image(settings, alt, Self::on_link_click)
    }

    fn task(&self, settings: markdown::Settings, done: bool) -> Element<'a, markdown::Uri> {
        text_selection::markdown_blocks::task(settings, done)
    }

    fn list_item(
        &self,
        number: Option<u64>,
        bullet: &'a markdown::Bullet,
        contents: Element<'a, markdown::Uri>,
    ) -> Element<'a, markdown::Uri> {
        text_selection::markdown_blocks::list_item(number, bullet, contents)
    }

    fn table_cell(
        &self,
        column: usize,
        contents: Element<'a, markdown::Uri>,
    ) -> Element<'a, markdown::Uri> {
        text_selection::markdown_blocks::table_cell(column, contents)
    }

    fn table(
        &self,
        settings: markdown::Settings,
        columns: &'a [markdown::Column],
        rows: &'a [markdown::Row],
    ) -> Element<'a, markdown::Uri> {
        text_selection::markdown_blocks::table(markdown::table(self, settings, columns, rows))
    }

    fn code_block(
        &self,
        settings: markdown::Settings,
        language: Option<&'a str>,
        code: &'a str,
        _lines: &'a [markdown::Text],
    ) -> Element<'a, markdown::Uri> {
        self.fences
            .view_with_scrollbar(settings, language, code, None, None, self.interactive)
    }
}

impl<'a> markdown::Viewer<'a, markdown::Uri, cosmic::Theme, cosmic::Renderer> for Viewer<'a> {
    fn on_link_click(uri: markdown::Uri) -> markdown::Uri {
        <MarkdownViewer<'a> as markdown::Viewer<
            'a,
            markdown::Uri,
            cosmic::Theme,
            cosmic::Renderer,
        >>::on_link_click(uri)
    }

    fn heading(
        &self,
        settings: markdown::Settings,
        level: &'a markdown::HeadingLevel,
        text: &'a markdown::Text,
        index: usize,
    ) -> Element<'a, markdown::Uri> {
        markdown::Viewer::heading(
            &MarkdownViewer {
                fences: self.0,
                interactive: true,
            },
            settings,
            level,
            text,
            index,
        )
    }

    fn paragraph(
        &self,
        settings: markdown::Settings,
        text: &markdown::Text,
    ) -> Element<'a, markdown::Uri> {
        markdown::Viewer::paragraph(
            &MarkdownViewer {
                fences: self.0,
                interactive: true,
            },
            settings,
            text,
        )
    }

    fn image(
        &self,
        settings: markdown::Settings,
        url: &'a markdown::Uri,
        title: &'a str,
        alt: &markdown::Text,
    ) -> Element<'a, markdown::Uri> {
        markdown::Viewer::image(
            &MarkdownViewer {
                fences: self.0,
                interactive: true,
            },
            settings,
            url,
            title,
            alt,
        )
    }

    fn task(&self, settings: markdown::Settings, done: bool) -> Element<'a, markdown::Uri> {
        markdown::Viewer::task(
            &MarkdownViewer {
                fences: self.0,
                interactive: true,
            },
            settings,
            done,
        )
    }

    fn list_item(
        &self,
        number: Option<u64>,
        bullet: &'a markdown::Bullet,
        contents: Element<'a, markdown::Uri>,
    ) -> Element<'a, markdown::Uri> {
        markdown::Viewer::list_item(
            &MarkdownViewer {
                fences: self.0,
                interactive: true,
            },
            number,
            bullet,
            contents,
        )
    }

    fn table_cell(
        &self,
        column: usize,
        contents: Element<'a, markdown::Uri>,
    ) -> Element<'a, markdown::Uri> {
        markdown::Viewer::table_cell(
            &MarkdownViewer {
                fences: self.0,
                interactive: true,
            },
            column,
            contents,
        )
    }

    fn table(
        &self,
        settings: markdown::Settings,
        columns: &'a [markdown::Column],
        rows: &'a [markdown::Row],
    ) -> Element<'a, markdown::Uri> {
        markdown::Viewer::table(
            &MarkdownViewer {
                fences: self.0,
                interactive: true,
            },
            settings,
            columns,
            rows,
        )
    }

    fn code_block(
        &self,
        settings: markdown::Settings,
        language: Option<&'a str>,
        code: &'a str,
        lines: &'a [markdown::Text],
    ) -> Element<'a, markdown::Uri> {
        markdown::Viewer::code_block(
            &MarkdownViewer {
                fences: self.0,
                interactive: true,
            },
            settings,
            language,
            code,
            lines,
        )
    }
}

/// A fence on the sunken surface, or on `paper` if its palette needs one, set
/// in `spans` or else in plain ink, with a line too long for the width
/// scrolling sideways rather than wrapping.
fn code_block<'a, Message: 'a>(
    settings: markdown::Settings,
    spans: Option<VisibleSpans>,
    code: &'a str,
    paper: Option<Paper>,
    marks: Option<text_selection::Marks<'a>>,
    scroll: Option<&iced::widget::Id>,
    interactive: bool,
) -> Element<'a, Message> {
    let text: Element<'a, Message> = match spans {
        Some(spans) => text_selection::rich::<(), Message>(spans)
            .font(settings.style.code_block_font)
            .size(settings.code_size)
            .wrapping(iced::widget::text::Wrapping::None)
            .marks(marks)
            .markdown()
            .into(),
        None => text_selection::rich::<(), Message>([Span::new(plain(code))])
            .font(settings.style.code_block_font)
            .size(settings.code_size)
            .wrapping(iced::widget::text::Wrapping::None)
            .marks(marks)
            .markdown()
            .into(),
    };
    let scrollbar = if interactive {
        design::scrollbar()
    } else {
        iced::widget::scrollable::Scrollbar::hidden()
    };
    let content_padding = iced::Padding::from([design::space::S, design::space::M]);
    let content_padding = if interactive {
        design::with_horizontal_rail(content_padding)
    } else {
        content_padding
    };
    let mut lines = widget::scrollable(widget::container(text).padding(content_padding))
        .direction(iced::widget::scrollable::Direction::Horizontal(scrollbar));
    if let Some(scroll) = scroll {
        lines = lines.id(scroll.clone());
    }
    let rail = if interactive {
        design::SCROLLBAR_GUTTER
    } else {
        0.0
    };
    let inner_radius =
        iced::border::Radius::from((design::RADIUS_S - design::BORDER_WIDTH).max(0.0));
    let faded = match paper {
        None => crate::interaction::overflow_fade_x_with_rail_rounded(
            lines,
            design::sunken,
            rail,
            inner_radius,
        ),
        Some(paper) => {
            let background = paper.background;
            crate::interaction::overflow_fade_x_with_rail_rounded(
                lines,
                move |_| background,
                rail,
                inner_radius,
            )
        }
    };
    widget::container(faded)
        .padding(design::BORDER_WIDTH)
        .width(Length::Fill)
        .class(match paper {
            None => design::surface(Some(design::sunken), [design::RADIUS_S; 4], true),
            Some(paper) => {
                cosmic::theme::Container::custom(move |theme| widget::container::Style {
                    background: Some(paper.background.into()),
                    text_color: Some(paper.ink),
                    border: iced::Border {
                        radius: design::RADIUS_S.into(),
                        width: design::BORDER_WIDTH,
                        color: design::hairline(theme),
                    },
                    ..Default::default()
                })
            }
        })
        .into()
}

/// Calls `visit` with the info string and code of every fence in `items`,
/// including those in lists, quotes and tables, in reading order.
pub fn code_blocks<'a>(
    items: &'a [markdown::Item],
    visit: &mut impl FnMut(Option<&'a str>, &'a str),
) {
    for item in items {
        match item {
            markdown::Item::CodeBlock { language, code, .. } => visit(language.as_deref(), code),
            markdown::Item::List { bullets, .. } => {
                for bullet in bullets {
                    let (markdown::Bullet::Point { items } | markdown::Bullet::Task { items, .. }) =
                        bullet;
                    code_blocks(items, visit);
                }
            }
            markdown::Item::Quote(items) => code_blocks(items, visit),
            markdown::Item::Table { columns, rows } => {
                for column in columns {
                    code_blocks(&column.header, visit);
                }
                for row in rows {
                    for cell in &row.cells {
                        code_blocks(cell, visit);
                    }
                }
            }
            _ => {}
        }
    }
}

/// The language a fence's info string names: its first word.
///
/// What follows the language is for whatever runs the block - `rust,ignore`,
/// `ts title="x.ts"` - and is neither a grammar to look up nor a caption.
pub fn fence_language(info: &str) -> Option<&str> {
    info.split(|character: char| character == ',' || character.is_whitespace())
        .find(|word| !word.is_empty())
}

/// The text a fence of `code` shows, highlighted or not, which find
/// matches in a fence address.
pub fn plain(code: &str) -> std::borrow::Cow<'_, str> {
    let body = body(code);
    if body.contains("\r\n") {
        body.replace("\r\n", "\n").into()
    } else {
        body.into()
    }
}

/// A fence's code without the line ending its last line, which would otherwise
/// draw an empty line at the bottom of the block.
fn body(code: &str) -> &str {
    code.strip_suffix('\n')
        .map(|code| code.strip_suffix('\r').unwrap_or(code))
        .unwrap_or(code)
}

fn content_key(language: &str, code: &str) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(language.as_bytes());
    hasher.update(&[0]);
    hasher.update(code.as_bytes());
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fence_at(fences: &Fences, items: &[markdown::Item], index: usize) -> Option<Arc<Fence>> {
        let mut result = None;
        let mut current = 0;
        code_blocks(items, &mut |info, _| {
            if current == index {
                result = fences.highlight(info);
            }
            current += 1;
        });
        result
    }

    /// #3430: in the light theme the words of `cargo clean && cargo build`
    /// that the palette leaves unstyled were drawn in dark ink on a
    /// near-black ground, at about 1:1.
    ///
    /// The bar is 3:1 rather than 4.5:1 because the palettes are the editor's
    /// own: the light one sets an operator at about 4.4:1 on this ground, as
    /// it does in the transcript's fences.
    #[test]
    fn every_word_of_a_fence_reads_on_its_ground_in_either_appearance() {
        let items = parse(
            "```sh\ncargo clean && cargo build --locked\n```\n\n```rust\nfn main() { let answer = \"42\"; }\n```\n",
        );
        for syntax in crate::settings::EditorSyntaxTheme::ALL
            .iter()
            .map(|&choice| SyntaxTheme::from(choice))
        {
            let mut fences = Fences::default();
            fences.sync(syntax, [&items]);
            fences.finish();
            for (theme, dark) in [
                (cosmic::Theme::light(), false),
                (cosmic::Theme::dark(), true),
            ] {
                let (ground, ink) = fences.papers[usize::from(dark)].map_or_else(
                    || (design::sunken(&theme), theme.current_container().on.into()),
                    |paper| (paper.background, paper.ink),
                );
                for key in fences.blocks.values() {
                    let fence = fences.cache.as_ref().unwrap().get(key).unwrap();
                    for span in fence.0[usize::from(dark)].iter() {
                        if span.text.trim().is_empty() {
                            continue;
                        }
                        let contrast = span.color.unwrap_or(ink).relative_contrast(ground);
                        assert!(
                            contrast >= 3.0,
                            "{:?} at {contrast:.2}:1 in {syntax:?} when {}",
                            span.text,
                            if dark { "dark" } else { "light" }
                        );
                    }
                }
            }
        }
        let mut fences = Fences::default();
        fences.sync(SyntaxTheme::Auto, [&items]);
        assert_eq!(
            fences.papers,
            [None, None],
            "matching the app draws on the sunken surface"
        );
    }

    #[test]
    fn fences_anywhere_in_a_document_are_highlighted_once_and_kept_across_edits() {
        let kept = "let kept = 1;\n";
        let mut fences = Fences::default();
        let before = parse(&format!(
            "```rust\n{kept}```\n\n- item\n\n  ```sh\n  echo listed\n  ```\n\n> ```py\n> quoted = 1\n> ```\n\n```\nno language\n```\n"
        ));
        fences.sync(SyntaxTheme::Auto, [&before]);
        fences.finish();
        assert_eq!(
            fences.blocks.len(),
            3,
            "a fence naming no language is drawn plain"
        );
        let first = fence_at(&fences, &before, 0).unwrap();
        assert!(fence_at(&fences, &before, 1).is_some());
        assert!(fence_at(&fences, &before, 2).is_some());
        assert!(fence_at(&fences, &before, 3).is_none());

        let new_code = "echo new\n".repeat(INLINE_BYTES / 8);
        let after = parse(&format!(
            "# Edited\n\n```sh\n{new_code}```\n\n```rust,ignore\n{kept}```\n\n```rust\n{kept}```\n"
        ));
        fences.sync(SyntaxTheme::Auto, [&after]);
        assert_eq!(
            fences.blocks.values().collect::<HashSet<_>>().len(),
            2,
            "old fences are dropped and repeated code shares one highlight"
        );
        assert!(fence_at(&fences, &before, 0).is_none());
        assert!(fence_at(&fences, &after, 0).is_none());
        for index in [1, 2] {
            assert!(Arc::ptr_eq(
                &fence_at(&fences, &after, index).unwrap(),
                &first
            ));
        }
        let superseded = Arc::downgrade(fences.pending.as_ref().unwrap());

        let colors = |fences: &Fences| {
            fence_at(fences, &after, 1).unwrap().0[0]
                .iter()
                .map(|span| span.color)
                .collect::<Vec<_>>()
        };
        let auto = colors(&fences);
        fences.sync(SyntaxTheme::Mocha, [&after]);
        assert_eq!(fences.theme(), Some(SyntaxTheme::Mocha));
        assert!(!Job::run(superseded), "a replaced job cannot publish");
        assert!(fence_at(&fences, &after, 1).is_none());
        fences.finish();
        assert_ne!(colors(&fences), auto, "a new theme highlights again");
    }

    #[test]
    fn a_fence_draws_its_lines_without_a_blank_one_after_them() {
        let source = "```rust,ignore\nfn a() {}\r\nfn b() {}\n```\n";
        let items = parse(source);
        let [markdown::Item::CodeBlock { code, lines, .. }] = items.as_ref() else {
            panic!("expected one fence");
        };
        let Some(markdown::Item::CodeBlock {
            code: standard_code,
            lines: standard_lines,
            ..
        }) = markdown::parse(source).next()
        else {
            panic!("expected one fence");
        };
        assert_eq!(code, &standard_code);
        assert!(lines.is_empty());
        assert!(!standard_lines.is_empty());
        let mut fences = Fences::default();
        fences.sync(SyntaxTheme::Auto, [&items]);
        fences.finish();
        let fence = fence_at(&fences, &items, 0).expect("the fence is highlighted");
        for palette in &fence.0 {
            let text: String = palette.iter().map(|span| &*span.text).collect();
            assert_eq!(text, "fn a() {}\nfn b() {}");
        }
    }

    #[test]
    fn a_task_is_announced_as_a_checkbox_that_only_reports_its_state() {
        use iced::advanced::{Layout, layout, mouse, widget::Tree};
        use iced_accessibility::accesskit::{Role, Toggled};

        let items = parse("- [x] Written\n- [ ] Reviewed\n\n1. [x] Merged\n2. Announced\n");
        let fences = Fences::default();
        let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_PROSE);
        let mut document = view(&items, settings, &fences);
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(document.as_widget());
        let node = document.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(400.0, 400.0)),
        );
        let nodes =
            document
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let tasks: Vec<_> = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .map(|node| node.node())
            .filter(|node| node.role() == Role::CheckBox)
            .map(|node| (node.toggled(), node.is_read_only(), node.is_disabled()))
            .collect();
        assert_eq!(
            tasks,
            [
                (Some(Toggled::True), true, false),
                (Some(Toggled::False), true, false),
                (Some(Toggled::True), true, false),
            ],
            "a numbered task has its mark too, and a plain item none"
        );
    }

    #[test]
    fn ineligible_fences_are_neither_indexed_nor_queued() {
        let code = "x\n".repeat(HIGHLIGHT_LIMIT);
        let items = parse(&format!("```rust\n{code}```\n\n```\nliteral output\n```\n"));
        let mut fences = Fences::default();
        fences.sync(SyntaxTheme::Auto, [&items]);
        assert!(fences.blocks.is_empty());
        assert!(fences.cache.is_none());
        assert!(fences.pending.is_none());
    }

    #[test]
    fn a_compact_comment_reopens_with_its_colours_without_retaining_the_parse() {
        let source = "```rust\npub fn find_symbol(&self, name: &str) -> Option<Symbol>\n```\n";
        let items = parse(source);
        let mut fences = Fences::default();
        fences.sync(SyntaxTheme::Auto, [&items]);
        fences.finish();
        let warmed = fence_at(&fences, &items, 0).unwrap();
        let retired = Arc::downgrade(&items);
        drop(items);

        fences.close_comment_preview();
        assert!(retired.upgrade().is_none());
        assert!(fences.blocks.is_empty());
        assert!(fences.pending.is_none());

        let items = parse(source);
        fences.sync(SyntaxTheme::Auto, [&items]);
        assert!(Arc::ptr_eq(&fence_at(&fences, &items, 0).unwrap(), &warmed));
        assert!(fences.pending.is_none());
    }

    /// Run the native preview's parse, admission, and worker publication with
    /// the optimized dev-runtime profile, alone in a fresh test process.
    #[test]
    #[ignore = "measurement of the first plain and coloured preview frames"]
    fn measure_small_preview_highlight_latency() {
        const SAMPLES: usize = 32;
        const HOVER: &str =
            "```rust\npub fn find_symbol(&self, name: &str) -> Option<Symbol>\n```\n";
        let worker = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("document worker runtime");
        let mut updates = std::pin::pin!(updates());
        let sync = |fences: &mut Fences, text: &str| {
            let clock = Instant::now();
            fences.sync(SyntaxTheme::Auto, [&parse(text)]);
            clock.elapsed()
        };
        let mut wait_for_colour = |fences: &Fences| {
            if fences.highlighted_blocks() == 1 {
                return Duration::ZERO;
            }
            let clock = Instant::now();
            worker.block_on(async {
                tokio::time::timeout(Duration::from_secs(30), updates.next())
                    .await
                    .expect("the worker publishes");
            });
            assert_eq!(fences.highlighted_blocks(), 1);
            clock.elapsed()
        };
        let millis = |time: Duration| time.as_secs_f64() * 1e3;
        let mut cold = Fences::default();
        let cold_parse = sync(&mut cold, HOVER);
        let cold_plain = wait_for_colour(&cold);
        println!(
            "cold hover: parse + sync {:.3} ms, plain {:.3} ms",
            millis(cold_parse),
            millis(cold_plain)
        );

        const LINE: &str = "let symbol = resolve(\"test\").expect(\"a symbol\");\n";
        let comment = format!("Suggested change\n\n```rust\n{}```\n", LINE.repeat(16));
        let near_limit = format!("```rust\n{}```\n", LINE.repeat(80));
        for (name, source, reopen) in [
            ("warm hover", HOVER, false),
            (
                "short comment",
                "Suggested change\n\n```rust\nlet found = find_symbol();\nassert!(found.is_some());\n```\n",
                false,
            ),
            ("longer comment", &comment, false),
            ("reopened longer comment", &comment, true),
            ("near inline limit", &near_limit, false),
        ] {
            let mut fences = Fences::default();
            if reopen {
                sync(&mut fences, source);
                wait_for_colour(&fences);
            }
            let mut parse = Vec::new();
            let mut plain = Vec::new();
            for _ in 0..SAMPLES {
                if reopen {
                    fences.close_comment_preview();
                } else {
                    fences.clear();
                }
                parse.push(sync(&mut fences, source));
                plain.push(wait_for_colour(&fences));
            }
            parse.sort_unstable();
            plain.sort_unstable();
            let queued = plain.iter().filter(|duration| !duration.is_zero()).count();
            println!(
                "{name}, {} bytes, {queued}/{SAMPLES} plain first views: parse + sync median {:.3} ms, plain median {:.3} ms, plain max {:.3} ms",
                source.len(),
                millis(parse[(SAMPLES - 1) / 2]),
                millis(plain[(SAMPLES - 1) / 2]),
                millis(plain[SAMPLES - 1])
            );
        }
    }

    fn queued_document(scheduler: &Scheduler, lines: usize) -> Fences {
        let items = parse(&format!(
            "```rust\n{}```\n",
            "let number = 42;\n".repeat(lines)
        ));
        let mut fences = Fences::default();
        fences.sync_with(SyntaxTheme::Auto, [&items], scheduler);
        assert!(fences.pending.is_some());
        assert_eq!(fences.highlighted_blocks(), 0);
        fences
    }

    #[tokio::test]
    async fn background_updates_skip_dropped_owners_and_reserve_a_slot_for_short_jobs() {
        const WAIT: Duration = Duration::from_secs(10);
        let scheduler = Scheduler::default();
        let dropped = queued_document(&scheduler, 1_600);
        let dropped_id = dropped.cache.as_ref().unwrap().id();
        drop(dropped);
        let first_bulk = queued_document(&scheduler, 1_600);
        let first_id = first_bulk.cache.as_ref().unwrap().id();
        let second_bulk = queued_document(&scheduler, 1_600);
        let second_id = second_bulk.cache.as_ref().unwrap().id();
        let (started, starts) = async_channel::unbounded();
        let (release_bulk, bulk_released) = crossbeam_channel::bounded(1);
        let (release_short, short_released) = crossbeam_channel::bounded(1);
        let (published, publications) = async_channel::unbounded();
        let updates = scheduler.updates(move |job| {
            let id = job.upgrade().unwrap().cache;
            started.try_send(id).unwrap();
            if id == first_id {
                bulk_released.recv_timeout(WAIT).unwrap();
            } else if id != second_id && id != dropped_id {
                short_released.recv_timeout(WAIT).unwrap();
            }
            Job::run(job)
        });
        let drive = tokio::spawn(async move {
            let mut updates = std::pin::pin!(updates);
            while updates.next().await.is_some() {
                published.try_send(()).unwrap();
            }
        });

        assert_eq!(
            tokio::time::timeout(WAIT, starts.recv())
                .await
                .unwrap()
                .unwrap(),
            first_id
        );
        let short = queued_document(&scheduler, 320);
        let short_id = short.cache.as_ref().unwrap().id();
        assert_eq!(
            tokio::time::timeout(WAIT, starts.recv())
                .await
                .unwrap()
                .unwrap(),
            short_id
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), starts.recv())
                .await
                .is_err()
        );
        release_short.send(()).unwrap();
        tokio::time::timeout(WAIT, publications.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(short.highlighted_blocks(), 1);
        assert_eq!(first_bulk.highlighted_blocks(), 0);
        assert_eq!(second_bulk.highlighted_blocks(), 0);

        release_bulk.send(()).unwrap();
        assert_eq!(
            tokio::time::timeout(WAIT, starts.recv())
                .await
                .unwrap()
                .unwrap(),
            second_id
        );
        for _ in 0..2 {
            tokio::time::timeout(WAIT, publications.recv())
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(first_bulk.highlighted_blocks(), 1);
        assert_eq!(second_bulk.highlighted_blocks(), 1);
        assert!(publications.try_recv().is_err());
        drive.abort();
    }

    #[test]
    fn a_file_that_nests_without_end_is_shown_as_typed() {
        let source = "- [ ] ".repeat(20_000) + "deep\n\nmore\n";
        let (items, lines) = parse_with_lines(&source);
        assert!(matches!(&items[..], [markdown::Item::Paragraph(_)]));
        assert_eq!(&lines[..], [1..=3]);

        let source = "---\n```\n---\n".to_owned() + &"> ".repeat(20_000) + "deep\n";
        let (items, _) = parse_with_lines(&source);
        assert!(matches!(&items[..], [markdown::Item::Paragraph(_)]));
    }

    #[test]
    fn parse_with_lines_maps_top_level_markdown_blocks_to_source_lines() {
        let source = "# Section 1\n\nIntro line one\nintro line two.\n\n```rust\nlet x = 1;\nlet y = 2;\n```\n\n## Section 2\r\n\r\n- item a\r\n- item b\r\n";
        let (items, lines) = parse_with_lines(source);
        assert_eq!(items.len(), lines.len());
        assert_eq!(lines.as_ref(), &[1..=1, 3..=4, 6..=9, 11..=11, 13..=14]);
    }

    #[test]
    fn code_blocks_render_within_bounds_in_interactive_and_preview_modes() {
        use cosmic::iced::advanced::{layout, widget::Tree};

        let source = "```rust\nlet very_long_identifier = client.refresh_session_token(&existing_token).await.expect(\"token refresh should succeed\");\n```\n";
        let items = parse(source);
        let mut fences = Fences::default();
        fences.sync(SyntaxTheme::Auto, [&items]);
        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_BODY);
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(360.0, 200.0));

        for mut element in [
            view(&items, settings, &fences),
            view_preview(&items, settings, &fences),
        ] {
            let mut tree = Tree::new(element.as_widget());
            let node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            assert!(node.bounds().width <= 360.5, "{:?}", node.bounds());
            assert!(node.bounds().height > 0.0, "{:?}", node.bounds());
        }
    }
}
