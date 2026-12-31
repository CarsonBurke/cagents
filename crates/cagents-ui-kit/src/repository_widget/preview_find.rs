//! Find over a rendered preview.
//!
//! The preview shows the document's rendered text, not its source, so Find
//! searches what is on screen: `**bold**` is found as "bold", and a match
//! never lands on Markdown syntax the reader cannot see. Matches are byte
//! ranges of each rendered text block, keyed by the block's address in the
//! parsed items, which the view looks up while it draws those same blocks.

use std::{
    collections::HashMap,
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

use cosmic::iced::{
    self, Rectangle, Vector,
    advanced::widget::{Id, Operation, operation},
};
use cosmic::widget::markdown;

use crate::{
    editor_search::{FindOptions, find_in_lines},
    text_selection::{FindBlock, FindTarget, Marks},
};

/// What the preview must scroll to once Find has searched it, the stronger
/// request winning when two arrive before the next update ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Reveal {
    #[default]
    Nothing,
    /// The current match, which a step just moved.
    Current,
    /// The first match from where the reader is looking: a new search, or
    /// one that the preview has just come back to.
    FromView,
}

/// The address that keys a rendered text block's matches.
pub(super) fn text_key(text: &markdown::Text) -> usize {
    std::ptr::from_ref(text).addr()
}

/// The address that keys a fence's matches: its code's, which the parsed
/// item owns for as long as the items live.
pub(super) fn code_key(code: &str) -> usize {
    code.as_ptr().addr()
}

static GENERATION: AtomicU64 = AtomicU64::new(1);

/// A generation no preview has had, for a document whose preview text or
/// parse was just renewed. Unique across documents, so a search kept from
/// another file is never mistaken for this one's.
pub(super) fn next_generation() -> u64 {
    GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// What a preview's text was read from: the generation of its text and
/// parse, and whether it was drawn as Markdown or as plain text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Source {
    generation: u64,
    markdown: bool,
}

/// The rendered text of a preview, every block on its own lines, and where
/// each block starts in it.
#[derive(Debug, Default)]
struct Corpus {
    text: String,
    /// Each block's key and starting byte in `text`, in reading order.
    blocks: Vec<(usize, usize)>,
    /// The bytes of each formula's TeX in `text`, in reading order.
    formulas: Vec<Range<usize>>,
}

impl Corpus {
    fn push(&mut self, key: usize, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self.text.is_empty() {
            // Blocks never share a line, so no match spans two of them.
            self.text.push('\n');
        }
        self.blocks.push((key, self.text.len()));
        self.text.push_str(text);
    }

    fn walk(&mut self, items: &[markdown::Item], style: markdown::Style) {
        for item in items {
            match item {
                markdown::Item::Heading(_, text) | markdown::Item::Paragraph(text) => {
                    let spans = text.spans(style);
                    let plain: String = spans.iter().map(|span| span.text.as_ref()).collect();
                    self.push(text_key(text), &plain);
                    let start = self.text.len() - plain.len();
                    self.formulas.extend(
                        crate::code_fence::math::formula_bytes(text)
                            .into_iter()
                            .map(|bytes| start + bytes.start..start + bytes.end),
                    );
                }
                markdown::Item::CodeBlock { language, code, .. } => {
                    // A diagram draws as a picture; its source is not text
                    // on screen.
                    if !language
                        .as_deref()
                        .is_some_and(|language| language.eq_ignore_ascii_case("mermaid"))
                    {
                        self.push(code_key(code), &crate::code_fence::plain(code));
                    }
                }
                markdown::Item::List { bullets, .. } => {
                    for bullet in bullets {
                        let (markdown::Bullet::Point { items }
                        | markdown::Bullet::Task { items, .. }) = bullet;
                        self.walk(items, style);
                    }
                }
                markdown::Item::Quote(items) => self.walk(items, style),
                markdown::Item::Table { columns, rows } => {
                    for column in columns {
                        self.walk(&column.header, style);
                    }
                    for row in rows {
                        for cell in &row.cells {
                            self.walk(cell, style);
                        }
                    }
                }
                markdown::Item::Image { .. } | markdown::Item::Rule => {}
            }
        }
    }
}

/// One block's matches, and the ordinal of its first among all of them.
#[derive(Debug)]
pub(super) struct Block {
    ranges: Vec<Range<usize>>,
    first: usize,
}

/// The query a preview was searched for, and what it found.
#[derive(Debug, PartialEq)]
struct Query {
    text: String,
    options: FindOptions,
}

#[derive(Debug, Default)]
pub(super) struct PreviewFind {
    corpus: Option<(Source, Corpus)>,
    query: Option<Query>,
    blocks: HashMap<usize, Block>,
    total: usize,
    current: usize,
    error: Option<String>,
    /// Counts searches, so an answer about where matches sit on screen is
    /// dropped once the matches it numbered are gone.
    revision: u64,
}

impl PreviewFind {
    /// Searches the preview of `items` (or of `text`, for a document drawn
    /// as plain text) for `query`, unless it already has. Returns whether
    /// the query changed, which moves the reader to its first match; a
    /// document that changed under the same query keeps the reader's place.
    pub(super) fn sync(
        &mut self,
        generation: u64,
        items: &[markdown::Item],
        text: &str,
        markdown: bool,
        style: markdown::Style,
        query: &str,
        options: FindOptions,
    ) -> bool {
        let source = Source {
            generation,
            markdown,
        };
        let corpus_current = self
            .corpus
            .as_ref()
            .is_some_and(|(current, _)| *current == source);
        let wanted = Query {
            text: query.to_owned(),
            options,
        };
        let same_query = self.query.as_ref() == Some(&wanted);
        if corpus_current && same_query {
            return false;
        }
        let place = self.current;
        if !corpus_current {
            let mut corpus = Corpus::default();
            if markdown {
                corpus.walk(items, style);
            } else {
                corpus.push(text.as_ptr().addr(), text);
            }
            self.corpus = Some((source, corpus));
        }
        let (_, corpus) = self.corpus.as_ref().expect("corpus was just read");
        self.blocks.clear();
        self.total = 0;
        self.current = 0;
        self.error = None;
        self.revision += 1;
        match find_in_lines(corpus.text.split('\n'), query, options, || false) {
            Ok(Some(matches)) => {
                let mut starts = vec![0];
                starts.extend(
                    corpus
                        .text
                        .bytes()
                        .enumerate()
                        .filter(|(_, byte)| *byte == b'\n')
                        .map(|(index, _)| index + 1),
                );
                let matches: Vec<_> = matches
                    .iter()
                    .map(|(start, end)| {
                        starts[start.line] + start.column..starts[end.line] + end.column
                    })
                    .collect();
                // A formula is one box, so what is found in it is all of it,
                // and once.
                for Range { start, end } in crate::math::whole(&matches, &corpus.formulas)
                    .iter()
                    .cloned()
                {
                    // A preview of nothing, or of pictures alone, has no block
                    // for a pattern that matches empty text to fall in.
                    let Some(block) = corpus
                        .blocks
                        .partition_point(|(_, first)| *first <= start)
                        .checked_sub(1)
                    else {
                        continue;
                    };
                    let (key, first) = corpus.blocks[block];
                    let total = self.total;
                    self.blocks
                        .entry(key)
                        .or_insert_with(|| Block {
                            ranges: Vec::new(),
                            first: total,
                        })
                        .ranges
                        .push(start - first..end - first);
                    self.total += 1;
                }
            }
            Ok(None) => {}
            Err(error) => self.error = Some(error),
        }
        self.query = Some(wanted);
        if same_query {
            self.current = place.min(self.total.saturating_sub(1));
        }
        !same_query
    }

    pub(super) fn total(&self) -> usize {
        self.total
    }

    pub(super) fn current(&self) -> usize {
        self.current
    }

    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    /// Makes match `occurrence` of the search numbered `revision` current.
    /// Returns whether it still exists.
    pub(super) fn select(&mut self, revision: u64, occurrence: usize) -> bool {
        if revision != self.revision || occurrence >= self.total {
            return false;
        }
        self.current = occurrence;
        true
    }

    /// Moves to the next or previous match, wrapping at either end.
    /// Returns whether there was one to move to.
    pub(super) fn step(&mut self, forward: bool) -> bool {
        if self.total == 0 {
            return false;
        }
        self.current = if forward {
            (self.current + 1) % self.total
        } else {
            self.current.checked_sub(1).unwrap_or(self.total - 1)
        };
        true
    }

    /// The marks the block keyed `key` paints, reported to operations
    /// under `target`.
    pub(super) fn marks<'a>(&'a self, key: usize, target: &'a Id) -> Option<Marks<'a>> {
        let block = self.blocks.get(&key)?;
        Some(Marks {
            ranges: &block.ranges,
            first: block.first,
            current: self
                .current
                .checked_sub(block.first)
                .filter(|index| *index < block.ranges.len()),
            target,
        })
    }
}

/// How far from the viewport's edges a match must sit to count as in view.
const MARGIN: f32 = 24.0;

/// The offset along one axis that shows `start..start + extent` of
/// content inside a viewport `visible` long, now scrolled to `offset`, or
/// `None` while it is already in view. A match out of view is centred.
fn reveal(start: f32, extent: f32, offset: f32, visible: f32, content: f32) -> Option<f32> {
    let margin = MARGIN.min((visible - extent).max(0.0) / 2.0);
    if start >= offset + margin && start + extent <= offset + visible - margin {
        return None;
    }
    let travel = (content - visible).max(0.0);
    Some((start - (visible - extent) / 2.0).clamp(0.0, travel))
}

/// Scrolls the preview, and the fence holding the match if it is wider than
/// its box, until the current match is in view.
pub(super) fn scroll_to_current<T: Send + 'static>(
    scroll: Id,
    fence: Id,
    target: Id,
) -> iced::Task<T> {
    #[derive(Clone, Copy)]
    struct Frame {
        viewport: Rectangle,
        content: Rectangle,
        offset: Vector,
    }
    struct Find {
        scroll: Id,
        fence: Id,
        target: Id,
        page: Option<Frame>,
        line: Option<Frame>,
        found: Option<Rectangle>,
    }
    impl<T: 'static> Operation<T> for Find {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&Id>,
            viewport: Rectangle,
            content: Rectangle,
            offset: Vector,
            _: &mut dyn operation::Scrollable,
        ) {
            let frame = Some(Frame {
                viewport,
                content,
                offset,
            });
            if id == Some(&self.scroll) {
                self.page = frame;
            } else if id == Some(&self.fence) {
                self.line = frame;
            }
        }
        fn custom(&mut self, id: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
            if id == Some(&self.target)
                && let Some(FindTarget(bounds)) = state.downcast_ref::<FindTarget>()
            {
                self.found = Some(*bounds);
            }
        }
        fn finish(&self) -> operation::Outcome<T> {
            let Some(found) = self.found else {
                return operation::Outcome::None;
            };
            let y = self.page.and_then(|page| {
                reveal(
                    found.y - page.content.y,
                    found.height,
                    page.offset.y,
                    page.viewport.height,
                    page.content.height,
                )
            });
            let x = self.line.and_then(|line| {
                reveal(
                    found.x - line.content.x,
                    found.width,
                    line.offset.x,
                    line.viewport.width,
                    line.content.width,
                )
            });
            if x.is_none() && y.is_none() {
                return operation::Outcome::None;
            }
            operation::Outcome::Chain(Box::new(Scroll {
                page: y.map(|y| (self.scroll.clone(), y)),
                line: x.map(|x| (self.fence.clone(), x)),
            }))
        }
    }
    struct Scroll {
        page: Option<(Id, f32)>,
        line: Option<(Id, f32)>,
    }
    impl<T> Operation<T> for Scroll {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&Id>,
            _: Rectangle,
            _: Rectangle,
            _: Vector,
            state: &mut dyn operation::Scrollable,
        ) {
            if let Some((_, y)) = self.page.as_ref().filter(|(page, _)| Some(page) == id) {
                state.scroll_to(operation::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(*y),
                });
            }
            if let Some((_, x)) = self.line.as_ref().filter(|(line, _)| Some(line) == id) {
                state.scroll_to(operation::scrollable::AbsoluteOffset {
                    x: Some(*x),
                    y: None,
                });
            }
        }
    }
    iced::advanced::widget::operate(Find {
        scroll,
        fence,
        target,
        page: None,
        line: None,
        found: None,
    })
}

/// The match a search that starts where the reader is looking lands on: the
/// first that begins at or below the top of the preview's viewport, or the
/// first of all when none does, as a browser's find does. `None` when no
/// match is laid out.
pub(super) fn first_in_view(scroll: Id, target: Id) -> iced::Task<Option<usize>> {
    iced::advanced::widget::operate(FirstInView::new(scroll, target))
}

/// The operation behind [`first_in_view`].
struct FirstInView {
    scroll: Id,
    target: Id,
    top: Option<f32>,
    tops: Vec<(usize, f32)>,
}

impl FirstInView {
    fn new(scroll: Id, target: Id) -> Self {
        Self {
            scroll,
            target,
            top: None,
            tops: Vec::new(),
        }
    }
}

impl Operation<Option<usize>> for FirstInView {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<Option<usize>>)) {
        visit(self);
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        _: Rectangle,
        content: Rectangle,
        offset: Vector,
        _: &mut dyn operation::Scrollable,
    ) {
        if id == Some(&self.scroll) {
            self.top = Some(content.y + offset.y);
        }
    }

    fn custom(&mut self, id: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
        if id == Some(&self.target)
            && let Some(block) = state.downcast_ref::<FindBlock>()
        {
            self.tops.extend(
                block
                    .tops
                    .iter()
                    .enumerate()
                    .filter_map(|(index, top)| Some((block.first + index, (*top)?))),
            );
        }
    }

    fn finish(&self) -> operation::Outcome<Option<usize>> {
        let top = self.top.unwrap_or(f32::NEG_INFINITY);
        let first = self.tops.iter().map(|(occurrence, _)| *occurrence).min();
        let in_view = self
            .tops
            .iter()
            .filter(|(_, y)| *y >= top)
            .map(|(occurrence, _)| *occurrence)
            .min();
        operation::Outcome::Some(in_view.or(first))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn style() -> markdown::Style {
        crate::design::markdown_settings(&cosmic::Theme::dark(), 14.0).style
    }

    fn search(
        source: &str,
        query: &str,
        options: FindOptions,
    ) -> (Arc<[markdown::Item]>, PreviewFind) {
        let items = crate::code_fence::parse(source);
        let mut find = PreviewFind::default();
        find.sync(
            next_generation(),
            &items,
            source,
            true,
            style(),
            query,
            options,
        );
        (items, find)
    }

    #[test]
    fn finds_rendered_text_rather_than_markdown_source() {
        let (items, find) = search(
            "# Title\n\nSome **bold** text and `code`.\n\n```rust\nlet bold = 1;\n```\n",
            "bold text",
            FindOptions::default(),
        );
        assert_eq!(find.total(), 1, "the asterisks are not on screen");
        let markdown::Item::Paragraph(text) = &items[1] else {
            panic!("expected the paragraph");
        };
        let target = Id::unique();
        let marks = find.marks(text_key(text), &target).unwrap();
        assert_eq!(marks.ranges, &[5..14]);
        assert_eq!(marks.current, Some(0));
    }

    #[test]
    fn a_formula_is_found_once_and_marked_whole() {
        let (items, find) = search("Take $x+x+x$ and x.\n", "x", FindOptions::default());
        assert_eq!(find.total(), 2, "a formula is one box");
        let markdown::Item::Paragraph(text) = &items[0] else {
            panic!("expected the paragraph");
        };
        let target = Id::unique();
        let marks = find.marks(text_key(text), &target).unwrap();
        assert_eq!(marks.ranges, &[5..10, 15..16]);
    }

    #[test]
    fn a_pattern_matching_nothing_finds_nothing_where_no_text_is_shown() {
        let regex = FindOptions {
            regex: true,
            ..FindOptions::default()
        };
        for source in ["", "![A picture](picture.png)\n", "---\n"] {
            let (_, find) = search(source, ".*", regex);
            assert_eq!(find.total(), 0, "{source:?}");
            assert!(find.error.is_none(), "{source:?}");
        }
        assert!(search("", "(", regex).1.error.is_some());
    }

    #[test]
    fn a_match_in_bold_text_addresses_the_bold_span() {
        let source = "# Release\n\nBefore tagging, confirm the **release notes** mention every change and that the\nchangelog links each release to its pull request.\n";
        let (items, find) = search(source, "release", FindOptions::default());
        let markdown::Item::Paragraph(text) = &items[1] else {
            panic!("expected the paragraph");
        };
        let plain: String = text
            .spans(style())
            .iter()
            .map(|span| span.text.as_ref())
            .collect();
        let target = Id::unique();
        let marks = find.marks(text_key(text), &target).unwrap();
        let found: Vec<&str> = marks
            .ranges
            .iter()
            .map(|range| &plain[range.clone()])
            .collect();
        assert_eq!(
            found,
            ["release", "release"],
            "{plain:?} {:?}",
            marks.ranges
        );
    }

    #[test]
    fn orders_matches_across_nested_blocks_and_fences_and_wraps() {
        let source = "Alpha one\n\n- alpha two\n  > ALPHA three\n\n```\nalpha four\r\nalpha five\n```\n\n| h |\n|---|\n| alpha six |\n";
        let (items, mut find) = search(source, "alpha", FindOptions::default());
        assert_eq!(find.total(), 6);
        let markdown::Item::CodeBlock { code, .. } = &items[2] else {
            panic!("expected the fence, got {:?}", items[2]);
        };
        let target = Id::unique();
        let fence = find.marks(code_key(code), &target).unwrap();
        // CRLF is read as the fence draws it, one byte per line break.
        assert_eq!(fence.ranges, &[0..5, 11..16]);
        assert!(fence.current.is_none());
        for _ in 0..3 {
            assert!(find.step(true));
        }
        assert_eq!(
            find.marks(code_key(code), &target).unwrap().current,
            Some(0)
        );
        assert!(find.step(false) && find.step(false) && find.step(false) && find.step(false));
        assert_eq!(
            find.current(),
            5,
            "Previous from the first wraps to the last"
        );
    }

    #[test]
    fn diagrams_are_not_searched_and_options_apply() {
        let source = "```mermaid\nflowchart LR; Alpha-->B\n```\n\nalphabet Alpha\n";
        let (_, find) = search(
            source,
            "alpha",
            FindOptions {
                case_sensitive: true,
                ..Default::default()
            },
        );
        assert_eq!(find.total(), 1, "only the lowercase prose match");
        let (_, find) = search(
            source,
            "alpha",
            FindOptions {
                whole_word: true,
                ..Default::default()
            },
        );
        assert_eq!(find.total(), 1, "alphabet is not the whole word");
        let (_, find) = search(
            source,
            "(",
            FindOptions {
                regex: true,
                ..Default::default()
            },
        );
        assert_eq!(find.total(), 0);
        assert!(find.error().is_some());
    }

    #[test]
    fn resyncs_only_when_the_query_or_rendered_document_changes() {
        let any = FindOptions::default();
        let source = "one two one";
        let items = crate::code_fence::parse(source);
        let first = next_generation();
        let mut find = PreviewFind::default();
        assert!(find.sync(first, &items, source, true, style(), "one", any));
        assert_eq!(find.total(), 2);
        find.step(true);
        assert!(!find.sync(first, &items, source, true, style(), "one", any));
        assert_eq!(find.current(), 1, "an unchanged search keeps its place");
        let edited = crate::code_fence::parse("one one one");
        let reloaded = next_generation();
        assert!(!find.sync(reloaded, &edited, "one one one", true, style(), "one", any));
        assert_eq!(
            (find.total(), find.current()),
            (3, 1),
            "a reload under the same query keeps the reader's place"
        );
        let shorter = crate::code_fence::parse("one");
        let shortened = next_generation();
        find.sync(shortened, &shorter, "one", true, style(), "one", any);
        assert_eq!((find.total(), find.current()), (1, 0));
        assert!(find.sync(shortened, &shorter, "one", true, style(), "on", any));
    }

    #[test]
    fn plain_text_previews_are_one_block_and_follow_new_text() {
        let any = FindOptions::default();
        let text = "fn main() {}\n// main\n";
        let mut find = PreviewFind::default();
        find.sync(next_generation(), &[], text, false, style(), "main", any);
        let target = Id::unique();
        assert_eq!(
            find.marks(text.as_ptr().addr(), &target).unwrap().ranges,
            &[3..7, 16..20]
        );
        // Plain text parses to no items at all, so only the generation says
        // the text was replaced.
        let edited = "main";
        find.sync(next_generation(), &[], edited, false, style(), "main", any);
        assert_eq!(find.total(), 1);
        assert_eq!(
            find.marks(edited.as_ptr().addr(), &target).unwrap().ranges,
            &[0..4]
        );
    }

    #[test]
    fn reveal_centres_only_a_match_out_of_view() {
        assert_eq!(reveal(100.0, 20.0, 0.0, 500.0, 2000.0), None);
        assert_eq!(reveal(900.0, 20.0, 0.0, 500.0, 2000.0), Some(660.0));
        assert_eq!(reveal(1990.0, 10.0, 0.0, 500.0, 2000.0), Some(1500.0));
        assert_eq!(reveal(5.0, 10.0, 300.0, 500.0, 2000.0), Some(0.0));
    }

    /// A long preview scrolled partway down, one match per paragraph,
    /// answering where a search from the viewport lands.
    fn first_in_view_after_scrolling(
        paragraphs: usize,
        marked: usize,
        offset: f32,
    ) -> Option<usize> {
        use cosmic::iced::advanced::widget::operation::scrollable::{AbsoluteOffset, scroll_to};
        use cosmic::iced::runtime::user_interface::{Cache, UserInterface};
        use cosmic::iced::{Size, widget as iced_widget};
        let texts: Vec<String> = (0..paragraphs)
            .map(|n| format!("paragraph {n} match"))
            .collect();
        let ranges: Vec<std::ops::Range<usize>> = texts
            .iter()
            .map(|text| text.len() - "match".len()..text.len())
            .collect();
        let scroll = Id::unique();
        let target = Id::unique();
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let column =
            iced_widget::Column::with_children(texts.iter().enumerate().map(|(n, text)| {
                crate::text_selection::rich::<(), ()>([iced::widget::text::Span::new(
                    text.as_str(),
                )])
                .marks((n < marked).then(|| Marks {
                    ranges: std::slice::from_ref(&ranges[n]),
                    first: n,
                    current: None,
                    target: &target,
                }))
                .into()
            }));
        let mut ui: UserInterface<'_, (), cosmic::Theme, cosmic::Renderer> = UserInterface::build(
            iced_widget::scrollable(column).id(scroll.clone()),
            Size::new(480.0, 200.0),
            Cache::new(),
            &mut renderer,
        );
        let mut scrolled = scroll_to::<()>(
            scroll.clone(),
            AbsoluteOffset {
                x: None,
                y: Some(offset),
            },
        );
        ui.operate(&renderer, &mut scrolled);
        let mut anchor = FirstInView::new(scroll, target.clone());
        ui.operate(&renderer, &mut operation::black_box(&mut anchor));
        match anchor.finish() {
            operation::Outcome::Some(found) => found,
            _ => panic!("the search from the viewport always answers"),
        }
    }

    #[test]
    fn a_search_from_the_viewport_lands_on_the_first_match_below_its_top() {
        assert_eq!(first_in_view_after_scrolling(60, 60, 0.0), Some(0));
        let landed = first_in_view_after_scrolling(60, 60, 400.0).expect("a match");
        assert!(
            (10..30).contains(&landed),
            "scrolled 400px down, the search starts below the top, not at {landed}"
        );
        assert_eq!(
            first_in_view_after_scrolling(60, 5, 400.0),
            Some(0),
            "with every match above the view, the search wraps to the first"
        );
    }
}
