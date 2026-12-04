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

use crate::{design, diff_view::SnippetHighlighter, settings::EditorSyntaxTheme};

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

/// Every highlighted fence of some Markdown, in both palettes of one syntax
/// theme.
#[derive(Debug, Default)]
pub struct Fences {
    pending: Option<Arc<Job>>,
    cache: Option<cache::Owner>,
    theme: Option<EditorSyntaxTheme>,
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
    theme: EditorSyntaxTheme,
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
    fn of(theme: EditorSyntaxTheme, dark: bool) -> Option<Self> {
        let settings = &crate::diff_view::syntect_theme(theme, dark).settings;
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
        theme: EditorSyntaxTheme,
        documents: impl IntoIterator<Item = &'a Arc<[markdown::Item]>>,
    ) {
        self.sync_with(theme, documents, &JOBS);
    }

    fn sync_with<'a>(
        &mut self,
        theme: EditorSyntaxTheme,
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
    pub fn theme(&self) -> Option<EditorSyntaxTheme> {
        self.theme
    }

    pub(crate) fn was_evicted(&self) -> bool {
        self.cache.as_ref().is_some_and(cache::Owner::was_evicted)
    }

    /// Draws a fence from the given parsed Markdown item. For a highlighting
    /// lookup, pass the original info string borrowed from the item.
    pub fn view<'a, Message: 'a>(
        &'a self,
        settings: markdown::Settings,
        language: Option<&str>,
        code: &'a str,
    ) -> Element<'a, Message> {
        let palette = usize::from(cosmic::theme::is_dark());
        let spans = self
            .highlight(language)
            .map(|fence| VisibleSpans { fence, palette });
        code_block(settings, spans, code, self.papers[palette])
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

/// Parses Markdown for this viewer, which supplies its own code highlighting.
pub fn parse(source: &str) -> Arc<[markdown::Item]> {
    markdown::parse_with_raw_code(source).collect()
}

/// Draws Markdown whose fences are `fences`.
pub fn view<'a>(
    items: &'a [markdown::Item],
    settings: markdown::Settings,
    fences: &'a Fences,
) -> Element<'a, markdown::Uri> {
    markdown::view_with(items, settings, &Viewer(fences))
}

/// Draws Markdown with its fences drawn by [`Fences::view`].
pub struct Viewer<'a>(pub &'a Fences);

impl<'a> markdown::Viewer<'a, markdown::Uri, cosmic::Theme, cosmic::Renderer> for Viewer<'a> {
    fn on_link_click(uri: markdown::Uri) -> markdown::Uri {
        uri
    }

    fn code_block(
        &self,
        settings: markdown::Settings,
        language: Option<&'a str>,
        code: &'a str,
        _lines: &'a [markdown::Text],
    ) -> Element<'a, markdown::Uri> {
        self.0.view(settings, language, code)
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
) -> Element<'a, Message> {
    let text: Element<'a, Message> = match spans {
        Some(spans) => iced::widget::rich_text(spans)
            .font(settings.style.code_block_font)
            .size(settings.code_size)
            .wrapping(iced::widget::text::Wrapping::None)
            .into(),
        None => widget::text(body(code))
            .font(settings.style.code_block_font)
            .size(settings.code_size)
            .wrapping(iced::widget::text::Wrapping::None)
            .into(),
    };
    widget::container(
        widget::scrollable(widget::container(text).padding([design::space::S, design::space::M]))
            .direction(iced::widget::scrollable::Direction::Horizontal(
                design::scrollbar(),
            )),
    )
    .width(Length::Fill)
    .class(match paper {
        None => design::surface(Some(design::sunken), [design::RADIUS_S; 4], true),
        Some(paper) => cosmic::theme::Container::custom(move |theme| widget::container::Style {
            background: Some(paper.background.into()),
            text_color: Some(paper.ink),
            border: iced::Border {
                radius: design::RADIUS_S.into(),
                width: design::BORDER_WIDTH,
                color: design::hairline(theme),
            },
            ..Default::default()
        }),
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
        for &syntax in EditorSyntaxTheme::ALL {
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
        fences.sync(EditorSyntaxTheme::Auto, [&items]);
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
        fences.sync(EditorSyntaxTheme::Auto, [&before]);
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
        fences.sync(EditorSyntaxTheme::Auto, [&after]);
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
        fences.sync(EditorSyntaxTheme::Mocha, [&after]);
        assert_eq!(fences.theme(), Some(EditorSyntaxTheme::Mocha));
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
        fences.sync(EditorSyntaxTheme::Auto, [&items]);
        fences.finish();
        let fence = fence_at(&fences, &items, 0).expect("the fence is highlighted");
        for palette in &fence.0 {
            let text: String = palette.iter().map(|span| &*span.text).collect();
            assert_eq!(text, "fn a() {}\nfn b() {}");
        }
    }

    #[test]
    fn ineligible_fences_are_neither_indexed_nor_queued() {
        let code = "x\n".repeat(HIGHLIGHT_LIMIT);
        let items = parse(&format!("```rust\n{code}```\n\n```\nliteral output\n```\n"));
        let mut fences = Fences::default();
        fences.sync(EditorSyntaxTheme::Auto, [&items]);
        assert!(fences.blocks.is_empty());
        assert!(fences.cache.is_none());
        assert!(fences.pending.is_none());
    }

    fn queued_document(scheduler: &Scheduler, lines: usize) -> Fences {
        let items = parse(&format!(
            "```rust\n{}```\n",
            "let number = 42;\n".repeat(lines)
        ));
        let mut fences = Fences::default();
        fences.sync_with(EditorSyntaxTheme::Auto, [&items], scheduler);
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
}
