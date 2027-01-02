//! Native editor with an in-viewport gutter and scrollbar.
//!
//! Editing/IME handling is adapted from iced_widget's text_editor at libcosmic
//! caec74c2559924443f12fc6faf97a5bcefe6271d (MIT, Copyright 2019 Iced contributors).
//! The upstream Content hides the renderer buffer and offers no viewport hook;
//! keeping its state machine here lets chrome use the actual scroll position,
//! including caret reveal, without duplicating text or shaping the whole file.
//
// Copyright 2019 Héctor Ramón, Iced contributors
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of
// this software and associated documentation files (the "Software"), to deal in
// the Software without restriction, including without limitation the rights to
// use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of
// the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS
// FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
// COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
// IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
// CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
use crate::editor_history::{self as history, Excerpt, TextChange};
use cosmic::iced::advanced::text::{
    Blink,
    editor::Editor as _,
    highlighter::{self, Highlighter},
};
use cosmic::iced::advanced::{
    InputMethod, Shell,
    clipboard::{self, Clipboard},
    input_method,
    layout::{self, Layout},
    mouse, overlay, renderer,
    text::{self, Ellipsize, LineHeight, Text, Wrapping},
    widget::{self, Widget, operation},
};
use cosmic::iced::widget::scrollable;
pub use cosmic::iced::widget::text_editor::{
    Action, Binding, Cursor, Edit, KeyPress, Line, LineEnding, Motion, Position, Selection,
};
use cosmic::iced::widget::text_editor::{Catalog, Status, Style, StyleFn};
use cosmic::iced::{
    Border, Element, Event, Length, Padding, Pixels, Point, Rectangle, Size, Vector, alignment,
    keyboard, window,
};
use std::{
    borrow::Cow,
    cell::RefCell,
    fmt,
    ops::{self, DerefMut},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[path = "editor_widget/snapshot.rs"]
mod snapshot;
pub use snapshot::TextSnapshot;
#[path = "editor_widget/match_index.rs"]
mod match_index;
pub(crate) use match_index::MatchBuilder;
pub use match_index::{MatchIndex, Matches};

#[cfg(test)]
thread_local! { static TEXT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[cfg(test)]
pub(crate) fn take_text_call_count() -> usize {
    TEXT_CALLS.with(|count| count.replace(0))
}

/// A diagnostic mapped once to the renderer's byte-addressed line positions.
#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub start: Position,
    pub end: Position,
    pub severity: crate::lsp::LspSeverity,
}

/// Sorted diagnostics augmented with subtree maximum end-lines so `draw()`
/// visits only diagnostics overlapping a visible line in O(log D + K) time,
/// including multi-line diagnostics starting above the viewport.
#[derive(Debug, Clone, Default)]
pub struct Diagnostics {
    items: Vec<Diagnostic>,
    subtree_max_end: Vec<usize>,
}

impl Diagnostics {
    pub fn new(mut items: Vec<Diagnostic>) -> Self {
        items.sort_by_key(|diagnostic| {
            (
                diagnostic.start.line,
                diagnostic.start.column,
                diagnostic.end.line,
                diagnostic.end.column,
            )
        });
        let mut subtree_max_end = vec![0; items.len()];
        Self::build_subtree_max_end(&items, &mut subtree_max_end, 0, items.len());
        Self {
            items,
            subtree_max_end,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn as_slice(&self) -> &[Diagnostic] {
        &self.items
    }

    /// Visits every diagnostic whose `[start.line, end.line]` interval covers
    /// `line`, in sorted order.
    pub fn for_line<'a>(&'a self, line: usize, mut visit: impl FnMut(&'a Diagnostic)) {
        self.visit_overlapping(0, self.items.len(), line, &mut visit);
    }

    fn build_subtree_max_end(
        items: &[Diagnostic],
        subtree_max_end: &mut [usize],
        lo: usize,
        hi: usize,
    ) -> usize {
        if lo >= hi {
            return 0;
        }
        let mid = lo + (hi - lo) / 2;
        let left = Self::build_subtree_max_end(items, subtree_max_end, lo, mid);
        let right = Self::build_subtree_max_end(items, subtree_max_end, mid + 1, hi);
        let max_end = items[mid].end.line.max(left).max(right);
        subtree_max_end[mid] = max_end;
        max_end
    }

    fn visit_overlapping<'a>(
        &'a self,
        lo: usize,
        hi: usize,
        line: usize,
        visit: &mut impl FnMut(&'a Diagnostic),
    ) {
        if lo >= hi {
            return;
        }
        let mid = lo + (hi - lo) / 2;
        if self.subtree_max_end[mid] < line {
            return;
        }
        self.visit_overlapping(lo, mid, line, visit);
        let diagnostic = &self.items[mid];
        if diagnostic.start.line <= line {
            if diagnostic.end.line >= line {
                visit(diagnostic);
            }
            self.visit_overlapping(mid + 1, hi, line, visit);
        }
    }

    #[cfg(test)]
    fn visit_overlapping_counted<'a>(
        &'a self,
        lo: usize,
        hi: usize,
        line: usize,
        visited_nodes: &mut usize,
        visit: &mut impl FnMut(&'a Diagnostic),
    ) {
        if lo >= hi {
            return;
        }
        *visited_nodes += 1;
        let mid = lo + (hi - lo) / 2;
        if self.subtree_max_end[mid] < line {
            return;
        }
        self.visit_overlapping_counted(lo, mid, line, visited_nodes, visit);
        let diagnostic = &self.items[mid];
        if diagnostic.start.line <= line {
            if diagnostic.end.line >= line {
                visit(diagnostic);
            }
            self.visit_overlapping_counted(mid + 1, hi, line, visited_nodes, visit);
        }
    }
}

impl From<Vec<Diagnostic>> for Diagnostics {
    fn from(items: Vec<Diagnostic>) -> Self {
        Self::new(items)
    }
}

impl std::ops::Deref for Diagnostics {
    type Target = [Diagnostic];

    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

/// Immutable native lines captured in constant time, without taking a renderer
/// or font-system lock. Search walks these lines on its background worker;
/// only an explicit replacement needs the complete source string.
#[derive(Debug)]
pub(crate) struct SearchSnapshot {
    source: TextSnapshot,
}

impl SearchSnapshot {
    fn lines(&self) -> impl Iterator<Item = Cow<'_, str>> {
        (0..self.source.line_count())
            .filter_map(|index| self.source.line(index).map(|line| line.text))
    }

    #[cfg(test)]
    pub(crate) fn find_matches(
        &self,
        query: &str,
        cancelled: impl Fn() -> bool,
    ) -> Option<MatchIndex> {
        find_in_lines(self.lines(), query, cancelled)
    }

    pub(crate) fn find_matches_with(
        &self,
        query: &str,
        options: crate::editor_search::FindOptions,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<MatchIndex>, String> {
        crate::editor_search::find_in_lines(self.lines(), query, options, cancelled)
    }

    /// Validates sparse replacements against one immutable revision before
    /// any native mutation. Higher ranges can then be applied first.
    pub(crate) fn replacement_edits(
        &self,
        matches: impl IntoIterator<Item = impl std::borrow::Borrow<(Position, Position)>>,
        query: &str,
        replacement: &str,
        options: crate::editor_search::FindOptions,
        preserve: bool,
    ) -> Result<Vec<(Position, Position, String)>, String> {
        self.replacement_edits_bounded(
            matches,
            query,
            replacement,
            options,
            preserve,
            crate::editor_search::replacement_budget(self.source.len()),
        )
    }

    fn replacement_edits_bounded(
        &self,
        matches: impl IntoIterator<Item = impl std::borrow::Borrow<(Position, Position)>>,
        query: &str,
        replacement: &str,
        options: crate::editor_search::FindOptions,
        preserve: bool,
        limit: usize,
    ) -> Result<Vec<(Position, Position, String)>, String> {
        let replacement =
            crate::editor_search::Replacement::new(query, replacement, options, preserve)?;
        let matches = matches.into_iter();
        let mut edits = Vec::with_capacity(matches.size_hint().0);
        let mut copied = 0;
        let mut output_bytes = 0;
        for item in matches {
            let &(start, end) = std::borrow::Borrow::borrow(&item);
            if start.line != end.line {
                return Err("A search match crosses a line boundary.".into());
            }
            let line = self
                .source
                .line(start.line)
                .ok_or("The selected match is outside the document.")?;
            let from = self
                .source
                .byte_offset(start)
                .ok_or("Invalid search position.")?;
            let to = self
                .source
                .byte_offset(end)
                .ok_or("Invalid search position.")?;
            if to < from || from < copied {
                return Err("Search matches overlap.".into());
            }
            output_bytes =
                crate::editor_search::checked_output_size(output_bytes, from - copied, limit)?;
            let inserted = replacement.expand_bounded(
                &line.text,
                start.column,
                end.column,
                limit - output_bytes,
            )?;
            output_bytes =
                crate::editor_search::checked_output_size(output_bytes, inserted.len(), limit)?;
            if line.text.get(start.column..end.column) != Some(inserted.as_str()) {
                edits.push((start, end, inserted));
            }
            copied = to;
        }
        crate::editor_search::checked_output_size(output_bytes, self.source.len() - copied, limit)?;
        Ok(edits)
    }

    #[cfg(test)]
    pub(crate) fn replace_matches_with(
        &self,
        matches: impl IntoIterator<Item = impl std::borrow::Borrow<(Position, Position)>>,
        query: &str,
        replacement: &str,
        options: crate::editor_search::FindOptions,
        preserve: bool,
    ) -> Result<String, String> {
        self.replace_matches_with_cancellation(
            matches,
            query,
            replacement,
            options,
            preserve,
            || false,
        )
    }

    #[cfg(test)]
    pub(crate) fn replace_matches_with_cancellation(
        &self,
        matches: impl IntoIterator<Item = impl std::borrow::Borrow<(Position, Position)>>,
        query: &str,
        replacement: &str,
        options: crate::editor_search::FindOptions,
        preserve: bool,
        cancelled: impl Fn() -> bool,
    ) -> Result<String, String> {
        self.replace_matches_bounded(
            matches,
            query,
            replacement,
            options,
            preserve,
            cancelled,
            crate::editor_search::replacement_budget(self.source.len()),
        )
    }

    /// Like [`Self::replace_matches_with_cancellation`], also carrying each
    /// byte offset in `marks` from the source to the replaced text.
    ///
    /// A mark before or between matches keeps its distance from the text
    /// around it; one inside a match keeps its distance from the match's
    /// start, clamped to the replacement. That is how a caret and the top of
    /// the view stay on the same text when Replace all rewrites the buffer.
    pub(crate) fn replace_matches_carrying(
        &self,
        matches: impl IntoIterator<Item = impl std::borrow::Borrow<(Position, Position)>>,
        query: &str,
        replacement: &str,
        options: crate::editor_search::FindOptions,
        preserve: bool,
        cancelled: impl Fn() -> bool,
        marks: &mut [usize],
    ) -> Result<String, String> {
        self.replace_matches_mapped(
            matches,
            query,
            replacement,
            options,
            preserve,
            cancelled,
            crate::editor_search::replacement_budget(self.source.len()),
            marks,
        )
    }

    /// The byte offset of `position` in the snapshot's text.
    pub(crate) fn byte_offset(&self, position: Position) -> Option<usize> {
        self.source.byte_offset(position)
    }

    #[cfg(test)]
    fn replace_matches_bounded(
        &self,
        matches: impl IntoIterator<Item = impl std::borrow::Borrow<(Position, Position)>>,
        query: &str,
        replacement: &str,
        options: crate::editor_search::FindOptions,
        preserve: bool,
        cancelled: impl Fn() -> bool,
        limit: usize,
    ) -> Result<String, String> {
        self.replace_matches_mapped(
            matches,
            query,
            replacement,
            options,
            preserve,
            cancelled,
            limit,
            &mut [],
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn replace_matches_mapped(
        &self,
        matches: impl IntoIterator<Item = impl std::borrow::Borrow<(Position, Position)>>,
        query: &str,
        replacement: &str,
        options: crate::editor_search::FindOptions,
        preserve: bool,
        cancelled: impl Fn() -> bool,
        limit: usize,
        marks: &mut [usize],
    ) -> Result<String, String> {
        // Marks still waiting for the match after them. Every one of them is
        // at or past `copied`, the source consumed so far.
        let mut pending: Vec<usize> = (0..marks.len()).collect();
        if cancelled() {
            return Err("Replacement cancelled.".into());
        }
        let replacement =
            crate::editor_search::Replacement::new(query, replacement, options, preserve)?;
        let text = self.source.text();
        let mut result = String::new();
        let mut copied = 0;
        let mut cached_line: Option<(usize, Line<'_>, usize)> = None;
        for (index, item) in matches.into_iter().enumerate() {
            if index % 256 == 0 && cancelled() {
                return Err("Replacement cancelled.".into());
            }
            let &(start, end) = std::borrow::Borrow::borrow(&item);
            if start.line != end.line {
                return Err("A search match crosses a line boundary.".into());
            }
            if cached_line
                .as_ref()
                .is_none_or(|(number, _, _)| *number != start.line)
            {
                let line = self
                    .source
                    .line(start.line)
                    .ok_or("The selected match is outside the document.")?;
                let offset = self
                    .source
                    .byte_offset(Position {
                        line: start.line,
                        column: 0,
                    })
                    .ok_or("Invalid search position.")?;
                cached_line = Some((start.line, line, offset));
            }
            let (_, line, offset) = cached_line.as_ref().unwrap();
            line.text
                .get(start.column..end.column)
                .ok_or("Invalid search position.")?;
            let from = offset + start.column;
            let to = offset + end.column;
            if to < from || from < copied {
                return Err("Search matches overlap.".into());
            }
            let gap = result.len();
            crate::editor_search::append_output(
                &mut result,
                text.get(copied..from).ok_or("Invalid search position.")?,
                limit,
            )?;
            let inserted = result.len();
            replacement.append_bounded(&line.text, start.column, end.column, &mut result, limit)?;
            pending.retain(|&index| {
                let mark = marks[index];
                // A mark at an empty match is past what it inserts, as the
                // one-edit-per-match path leaves a caret there.
                if mark < from || (mark == from && from < to) {
                    marks[index] = gap + (mark - copied);
                } else if mark < to {
                    marks[index] = inserted + (mark - from).min(result.len() - inserted);
                } else {
                    return true;
                }
                false
            });
            copied = to;
        }
        for index in pending {
            marks[index] = result.len() + (marks[index] - copied);
        }
        crate::editor_search::append_output(
            &mut result,
            text.get(copied..).ok_or("Invalid search position.")?,
            limit,
        )?;
        Ok(result)
    }

    /// Build a replacement in source order: each source byte is copied once.
    #[cfg(test)]
    pub(crate) fn replace_matches(
        &self,
        matches: impl IntoIterator<Item = impl std::borrow::Borrow<(Position, Position)>>,
        replacement: &str,
    ) -> Option<String> {
        let text = self.source.text();
        let mut result = String::with_capacity(text.len());
        let mut copied = 0;
        for item in matches {
            let &(start, end) = std::borrow::Borrow::borrow(&item);
            let start = self.source.byte_offset(start)?;
            let end = self.source.byte_offset(end)?;
            if end < start || start < copied {
                return None;
            }
            result.push_str(text.get(copied..start)?);
            result.push_str(replacement);
            copied = end;
        }
        result.push_str(text.get(copied..)?);
        Some(result)
    }
}

pub(crate) fn find_in_lines<T: AsRef<str>>(
    lines: impl Iterator<Item = T>,
    query: &str,
    cancelled: impl Fn() -> bool,
) -> Option<MatchIndex> {
    let mut matches = MatchBuilder::default();
    visit_matches(lines, query, cancelled, |line, _, start, end| {
        matches.push(
            Position {
                line,
                column: start,
            },
            Position { line, column: end },
        )
    })
    .then(|| matches.finish())
}

pub(crate) fn visit_matches<T: AsRef<str>>(
    lines: impl Iterator<Item = T>,
    query: &str,
    cancelled: impl Fn() -> bool,
    mut emit: impl FnMut(usize, &str, usize, usize),
) -> bool {
    use unicode_casefold::UnicodeCaseFold;
    if query.is_empty() {
        return true;
    }
    let query: String = query.case_fold().collect();
    // Reuse scratch space rather than allocating two buffers per source line.
    let mut folded = String::new();
    let mut boundaries = Vec::new();
    for (line, text) in lines.enumerate() {
        let text = text.as_ref();
        if cancelled() {
            return false;
        }
        folded.clear();
        boundaries.clear();
        if text.is_ascii() {
            // ASCII case folding preserves every byte boundary. Most source
            // lines take this path and need no boundary map at all.
            folded.push_str(text);
            folded.make_ascii_lowercase();
            for (index, (offset, _)) in folded.match_indices(&query).enumerate() {
                if index % 1024 == 0 && cancelled() {
                    return false;
                }
                emit(line, text, offset, offset + query.len());
            }
            continue;
        }
        for (index, (offset, character)) in text.char_indices().enumerate() {
            if index % 1024 == 0 && cancelled() {
                return false;
            }
            let start = folded.len();
            folded.extend(std::iter::once(character).case_fold());
            boundaries.resize(folded.len(), None);
            // NonZero's niche keeps each optional source boundary one
            // machine word, rather than a separate usize plus discriminant.
            boundaries[start] = std::num::NonZeroUsize::new(offset + 1);
        }
        boundaries.push(std::num::NonZeroUsize::new(text.len() + 1));
        let mut cursor = 0;
        let mut candidates = 0;
        while cursor + query.len() <= folded.len() {
            if candidates % 1024 == 0 && cancelled() {
                return false;
            }
            candidates += 1;
            // Reject impossible source boundaries before building a substring
            // searcher, including repeated partial expansion hits on long lines.
            if boundaries[cursor].is_none() || boundaries[cursor + query.len()].is_none() {
                cursor += folded[cursor..].chars().next().unwrap().len_utf8();
                continue;
            }
            let Some(found) = folded[cursor..].find(&query) else {
                break;
            };
            let offset = cursor + found;
            let end = offset + query.len();
            if let (Some(start), Some(end_column)) = (boundaries[offset], boundaries[end]) {
                emit(line, text, start.get() - 1, end_column.get() - 1);
                cursor = end;
            } else {
                // Rejected partial case-fold expansions must not consume a
                // later whole-character match that overlaps their folded bytes.
                cursor = offset + folded[offset..].chars().next().unwrap().len_utf8();
            }
        }
    }
    true
}
type NativeEditor = <cosmic::Renderer as text::Renderer>::Editor;
type NativeParagraph = <cosmic::Renderer as text::Renderer>::Paragraph;

const GUTTER_CACHE_LIMIT: usize = 512;

/// Cached single-line gutter number paragraphs keyed by 0-based line index,
/// invalidated only when font, size, or line height changes so cursor blinks
/// and edits avoid reshaping ~50 line numbers per frame.
struct GutterNumberCache<P> {
    font: Option<cosmic::iced::Font>,
    size: Option<Pixels>,
    line_height: Option<LineHeight>,
    entries: std::collections::HashMap<usize, P>,
    #[cfg(test)]
    builds: usize,
}

impl<P> Default for GutterNumberCache<P> {
    fn default() -> Self {
        Self {
            font: None,
            size: None,
            line_height: None,
            entries: std::collections::HashMap::new(),
            #[cfg(test)]
            builds: 0,
        }
    }
}

impl<P> fmt::Debug for GutterNumberCache<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GutterNumberCache")
            .field("font", &self.font)
            .field("size", &self.size)
            .field("line_height", &self.line_height)
            .field("len", &self.entries.len())
            .finish()
    }
}

impl<P: text::Paragraph<Font = cosmic::iced::Font>> GutterNumberCache<P> {
    fn prepare(&mut self, font: cosmic::iced::Font, size: Pixels, line_height: LineHeight) {
        if self.font != Some(font)
            || self.size != Some(size)
            || self.line_height != Some(line_height)
        {
            self.entries.clear();
            self.font = Some(font);
            self.size = Some(size);
            self.line_height = Some(line_height);
        }
    }

    fn get_or_insert(
        &mut self,
        line_i: usize,
        font: cosmic::iced::Font,
        size: Pixels,
        line_height: LineHeight,
    ) -> &P {
        #[cfg(test)]
        let builds = &mut self.builds;
        self.entries.entry(line_i).or_insert_with(|| {
            #[cfg(test)]
            {
                *builds += 1;
            }
            let number = (line_i + 1).to_string();
            P::with_text(Text {
                content: number.as_str(),
                bounds: Size::new(f32::INFINITY, f32::INFINITY),
                size,
                line_height,
                font,
                align_x: text::Alignment::Default,
                align_y: alignment::Vertical::Top,
                shaping: text::Shaping::Basic,
                wrapping: Wrapping::None,
                ellipsize: Ellipsize::None,
            })
        })
    }

    fn trim(&mut self, first_visible: usize, last_visible: usize) {
        if self.entries.len() > GUTTER_CACHE_LIMIT {
            let low = first_visible.saturating_sub(128);
            let high = last_visible.saturating_add(128);
            self.entries.retain(|&line, _| (low..=high).contains(&line));
        }
    }
}

/// Each fragment ends at one native line boundary. Recorded boundaries can
/// intentionally separate CR and LF that a fresh parser would pair together.
fn recorded_fragments<'a>(text: &'a str, breaks: &'a [usize]) -> impl Iterator<Item = &'a str> {
    let mut previous = 0;
    breaks
        .iter()
        .copied()
        .chain([text.len()])
        .filter_map(move |end| {
            if end <= previous {
                return None;
            }
            let fragment = &text[previous..end];
            previous = end;
            Some(fragment)
        })
}

fn append_fragment(editor: &mut NativeEditor, text: &str, ending: &str) {
    if text.is_empty() && ending.is_empty() {
        return;
    }
    let mut fragment = String::with_capacity(text.len() + ending.len());
    fragment.push_str(text);
    fragment.push_str(ending);
    editor.perform(Action::Edit(Edit::Paste(Arc::new(fragment))));
}

fn mark_changed_from(editor: &mut NativeEditor, position: Position) {
    let cursor = editor.cursor();
    editor.move_to(Cursor {
        position,
        selection: None,
    });
    editor.perform(Action::Edit(Edit::Paste(Arc::new(String::new()))));
    editor.move_to(cursor);
}
pub struct TextEditor<'a, Highlighter, Message, Theme = cosmic::Theme, Renderer = cosmic::Renderer>
where
    Highlighter: text::Highlighter,
    Theme: Catalog,
    Renderer: text::Renderer<Font = cosmic::iced::Font, Editor = NativeEditor>,
{
    id: Option<widget::Id>,
    content: &'a Content<Renderer>,
    line_digits: u32,
    additions: &'a [usize],
    diagnostics: Option<&'a Diagnostics>,
    popup: Option<Element<'a, Message, Theme, Renderer>>,
    popup_at: Option<Position>,
    on_hover: Option<Box<dyn Fn(Option<Position>) -> Message + 'a>>,
    on_definition: Option<Box<dyn Fn(Position) -> Message + 'a>>,
    on_context_menu: Option<Box<dyn Fn(Option<Position>) -> Message + 'a>>,
    on_focus: Option<Box<dyn Fn(FocusChange) -> Message + 'a>>,
    /// Whether the owner takes the editor to hold focus.
    assumed_focus: bool,
    /// What assistive technology calls the editor, such as its file's name.
    name: Option<String>,
    /// What assistive technology says about the editor after its name, such
    /// as how the keyboard leaves it.
    description: Option<String>,
    find_matches: Option<&'a MatchIndex>,
    current_match: usize,
    matched_brackets: Option<[Position; 2]>,
    placeholder: Option<text::Fragment<'a>>,
    font: Option<Renderer::Font>,
    text_size: Option<Pixels>,
    line_height: LineHeight,
    width: Length,
    height: Length,
    min_height: f32,
    max_height: f32,
    padding: Padding,
    wrapping: Wrapping,
    ellipsize: text::Ellipsize,
    class: Theme::Class<'a>,
    key_binding: Option<Box<dyn Fn(KeyPress) -> Option<Binding<Message>> + 'a>>,
    on_edit: Option<Box<dyn Fn(Action) -> Message + 'a>>,
    highlighter_settings: Highlighter::Settings,
    highlighter_format: fn(&Highlighter::Highlight, &Theme) -> highlighter::Format<Renderer::Font>,
    last_status: Option<Status>,
}

impl<'a, Message, Theme, Renderer> TextEditor<'a, highlighter::PlainText, Message, Theme, Renderer>
where
    Theme: Catalog,
    Renderer: text::Renderer<Font = cosmic::iced::Font, Editor = NativeEditor>,
{
    /// Creates new [`TextEditor`] with the given [`Content`].
    pub fn new(content: &'a Content<Renderer>) -> Self {
        Self {
            id: None,
            content,
            line_digits: content.line_count().max(1).ilog10() + 1,
            additions: &[],
            diagnostics: None,
            popup: None,
            popup_at: None,
            on_hover: None,
            on_definition: None,
            on_context_menu: None,
            on_focus: None,
            assumed_focus: false,
            name: None,
            description: None,
            find_matches: None,
            current_match: 0,
            matched_brackets: None,
            placeholder: None,
            font: None,
            text_size: Some(Pixels(13.0)),
            line_height: LineHeight::default(),
            width: Length::Fill,
            height: Length::Shrink,
            min_height: 0.0,
            max_height: f32::INFINITY,
            padding: Padding::new(5.0),
            wrapping: Wrapping::None,
            class: <Theme as Catalog>::default(),
            ellipsize: Ellipsize::default(),
            key_binding: None,
            on_edit: None,
            highlighter_settings: (),
            highlighter_format: |_highlight, _theme| highlighter::Format::default(),
            last_status: None,
        }
    }

    /// Sets the [`Id`](widget::Id) of the [`TextEditor`].
    pub fn id(mut self, id: impl Into<widget::Id>) -> Self {
        self.id = Some(id.into());
        self
    }
}

impl<'a, Highlighter, Message, Theme, Renderer>
    TextEditor<'a, Highlighter, Message, Theme, Renderer>
where
    Highlighter: text::Highlighter,
    Theme: Catalog,
    Renderer: text::Renderer<Font = cosmic::iced::Font, Editor = NativeEditor>,
{
    /// Sets the height of the [`TextEditor`].
    pub fn height(mut self, height: impl Into<Length>) -> Self {
        self.height = height.into();
        self
    }
    /// Sets the message that should be produced when some action is performed in
    /// the [`TextEditor`].
    ///
    /// If this method is not called, the [`TextEditor`] will be disabled.
    pub fn on_action(mut self, on_edit: impl Fn(Action) -> Message + 'a) -> Self {
        self.on_edit = Some(Box::new(on_edit));
        self
    }

    /// Zero-based source lines the unsaved buffer has added, sorted once when
    /// the working diff completes.
    pub fn added_lines(mut self, additions: &'a [usize]) -> Self {
        self.additions = additions;
        self
    }

    pub fn diagnostics(mut self, diagnostics: &'a Diagnostics) -> Self {
        self.diagnostics = Some(diagnostics);
        self
    }

    pub fn popup(
        mut self,
        popup: Option<Element<'a, Message, Theme, Renderer>>,
        at: Option<Position>,
    ) -> Self {
        self.popup = popup;
        self.popup_at = at;
        self
    }

    pub fn on_hover(mut self, on_hover: impl Fn(Option<Position>) -> Message + 'a) -> Self {
        self.on_hover = Some(Box::new(on_hover));
        self
    }

    pub fn on_definition(mut self, on_definition: impl Fn(Position) -> Message + 'a) -> Self {
        self.on_definition = Some(Box::new(on_definition));
        self
    }

    pub fn on_context_menu(
        mut self,
        on_context_menu: impl Fn(Option<Position>) -> Message + 'a,
    ) -> Self {
        self.on_context_menu = Some(Box::new(on_context_menu));
        self
    }

    /// Reports the editor taking the keyboard, and how, or losing it.
    ///
    /// Focus that keyboard traversal or a command moves here arrives between
    /// events, so the report comes with the next event the editor sees, such
    /// as the release of the Tab that moved it.
    pub fn on_focus(mut self, on_focus: impl Fn(FocusChange) -> Message + 'a) -> Self {
        self.on_focus = Some(Box::new(on_focus));
        self
    }

    /// Whether the owner takes the editor to hold focus, as its last
    /// [`on_focus`](Self::on_focus) report left it. A newly mounted editor,
    /// or one handed another document, reports only where this is wrong.
    pub fn assumed_focus(mut self, assumed_focus: bool) -> Self {
        self.assumed_focus = assumed_focus;
        self
    }

    /// Names the editor to assistive technology, which announces it as a
    /// multi-line text field. It needs an [`id`](Self::id) to be published.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Describes the editor to assistive technology, after its name.
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Sets the [`Font`] of the [`TextEditor`].
    ///
    /// [`Font`]: text::Renderer::Font
    pub fn font(mut self, font: impl Into<Renderer::Font>) -> Self {
        self.font = Some(font.into());
        self
    }

    pub fn find_matches(mut self, matches: Option<&'a MatchIndex>, current: usize) -> Self {
        self.find_matches = matches;
        self.current_match = current;
        self
    }

    /// Where the bracket beside the caret and the one it pairs with start,
    /// outlined while the editor has the keyboard.
    pub fn matched_brackets(mut self, brackets: Option<[Position; 2]>) -> Self {
        self.matched_brackets = brackets;
        self
    }

    /// Sets the text size of the [`TextEditor`].
    pub fn size(mut self, size: impl Into<Pixels>) -> Self {
        self.text_size = Some(size.into());
        self
    }

    /// Sets the [`text::LineHeight`] of the [`TextEditor`].
    pub fn line_height(mut self, line_height: impl Into<text::LineHeight>) -> Self {
        self.line_height = line_height.into();
        self
    }

    /// Sets the [`Padding`] of the [`TextEditor`].
    pub fn padding(mut self, padding: impl Into<Padding>) -> Self {
        self.padding = padding.into();
        self
    }

    /// Sets the [`Wrapping`] strategy of the [`TextEditor`].
    pub fn wrapping(mut self, wrapping: Wrapping) -> Self {
        self.wrapping = wrapping;
        self
    }
    /// Highlights the [`TextEditor`] with the given [`Highlighter`] and
    /// a strategy to turn its highlights into some text format.
    pub fn highlight_with<H: text::Highlighter>(
        self,
        settings: H::Settings,
        to_format: fn(&H::Highlight, &Theme) -> highlighter::Format<Renderer::Font>,
    ) -> TextEditor<'a, H, Message, Theme, Renderer> {
        TextEditor {
            id: self.id,
            content: self.content,
            line_digits: self.line_digits,
            additions: self.additions,
            diagnostics: self.diagnostics,
            popup: self.popup,
            popup_at: self.popup_at,
            on_hover: self.on_hover,
            on_definition: self.on_definition,
            on_context_menu: self.on_context_menu,
            on_focus: self.on_focus,
            assumed_focus: self.assumed_focus,
            name: self.name,
            description: self.description,
            find_matches: self.find_matches,
            current_match: self.current_match,
            matched_brackets: self.matched_brackets,
            placeholder: self.placeholder,
            font: self.font,
            text_size: self.text_size,
            line_height: self.line_height,
            width: self.width,
            height: self.height,
            min_height: self.min_height,
            max_height: self.max_height,
            padding: self.padding,
            wrapping: self.wrapping,
            ellipsize: self.ellipsize,
            class: self.class,
            key_binding: self.key_binding,
            on_edit: self.on_edit,
            highlighter_settings: settings,
            highlighter_format: to_format,
            last_status: self.last_status,
        }
    }

    /// Sets the closure to produce key bindings on key presses.
    ///
    /// See [`Binding`] for the list of available bindings.
    pub fn key_binding(
        mut self,
        key_binding: impl Fn(KeyPress) -> Option<Binding<Message>> + 'a,
    ) -> Self {
        self.key_binding = Some(Box::new(key_binding));
        self
    }

    /// Sets the style of the [`TextEditor`].
    #[must_use]
    pub fn style(mut self, style: impl Fn(&Theme, Status) -> Style + 'a) -> Self
    where
        Theme::Class<'a>: From<StyleFn<'a, Theme>>,
    {
        self.class = (Box::new(style) as StyleFn<'a, Theme>).into();
        self
    }

    fn text_padding(&self) -> Padding {
        Padding {
            left: self.padding.left
                + self.line_digits as f32 * self.text_size.unwrap_or(Pixels(16.0)).0 * 0.7
                + 16.0,
            right: self.padding.right + crate::design::SCROLLBAR_GUTTER,
            ..self.padding
        }
    }

    fn scroll_geometry(&self, bounds: Rectangle) -> ScrollGeometry {
        let internal = self.content.0.borrow();
        let buffer = internal.editor.buffer();
        let text_bounds = bounds.shrink(self.text_padding());
        let line_height = buffer.metrics().line_height.max(1.0);
        let scroll = buffer.scroll();
        let wrapped_rows = buffer
            .lines
            .get(scroll.line)
            .and_then(|line| line.layout_opt())
            .map_or(1, Vec::len)
            .max(1) as f32;
        let first = scroll.line as f32 + scroll.vertical / (line_height * wrapped_rows);
        let mut visible = 0.0;
        for run in buffer.layout_runs() {
            let rows = buffer.lines[run.line_i]
                .layout_opt()
                .map_or(1, Vec::len)
                .max(1) as f32;
            let pixels = ((run.line_top + run.line_height).min(text_bounds.height)
                - run.line_top.max(0.0))
            .max(0.0);
            visible += pixels / (line_height * rows);
        }
        let visible = visible.max(1.0 / wrapped_rows);
        let (canvas_width, offset) = if internal.wrapping == Wrapping::None {
            (internal.canvas_width, internal.horizontal)
        } else {
            // Wrapped text has no canvas wider than its viewport, so there is
            // nothing to pan and nothing to draw a track for.
            (0.0, 0.0)
        };
        ScrollGeometry::new(
            bounds,
            text_bounds,
            buffer.lines.len().max(1) as f32,
            first,
            visible,
            canvas_width,
            offset,
        )
    }

    /// Pans the unwrapped canvas by `delta` logical pixels, answering whether
    /// the offset moved.
    ///
    /// The reachable range is the canvas the layout pass has already measured,
    /// which covers every line the viewport has shown. Offering more would
    /// mean shaping the document's unvisited lines just to learn how wide they
    /// are, which is exactly what the canvas exists to avoid.
    fn pan_horizontally(&self, bounds: Rectangle, delta: f32) -> bool {
        if self.wrapping != Wrapping::None || !delta.is_finite() {
            return false;
        }
        let viewport = bounds.shrink(self.text_padding());
        let mut internal = self.content.0.borrow_mut();
        let maximum = (internal.canvas_width - viewport.width).max(0.0);
        let horizontal = (internal.horizontal + delta).clamp(0.0, maximum);
        if horizontal == internal.horizontal {
            return false;
        }
        internal.horizontal = horizontal;
        // The caret did not move, so nothing should pull the view back to it.
        internal.reveal_horizontal = false;
        true
    }

    fn input_method<'b>(
        &self,
        state: &'b State<Highlighter, Theme, Renderer::Paragraph>,
        renderer: &Renderer,
        layout: Layout<'_>,
    ) -> InputMethod<&'b str> {
        let Some(Focus {
            is_window_focused: true,
            ..
        }) = &state.focus
        else {
            return InputMethod::Disabled;
        };

        let bounds = layout.bounds();
        let internal = self.content.0.borrow_mut();

        let text_bounds = bounds.shrink(self.text_padding());
        let translation = text_bounds.position() - Point::ORIGIN
            + Vector::new(internal.horizontal_translation(), 0.0);

        let cursor = match internal.selection() {
            Selection::Caret(position) => position,
            Selection::Range(ranges) => ranges.first().cloned().unwrap_or_default().position(),
        };

        let line_height = self
            .line_height
            .to_absolute(self.text_size.unwrap_or_else(|| renderer.default_size()));

        let position = cursor + translation;

        InputMethod::Enabled {
            cursor: Rectangle::new(position, Size::new(1.0, f32::from(line_height))),
            purpose: input_method::Purpose::Normal,
            preedit: state.preedit.as_ref().map(input_method::Preedit::as_ref),
        }
    }
}

pub use crate::text_selection::deletion_for;
#[cfg(test)]
use crate::text_selection::deletion_motion_for;

#[cfg(test)]
fn deletion_motion(modifiers: keyboard::Modifiers, key: &keyboard::Key) -> Option<Motion> {
    deletion_motion_for(modifiers, key, cfg!(target_os = "macos"))
}

/// Whether `press` is a chord the window around the editor switches tabs or
/// panes with: Ctrl+Page Up/Down, and on Linux and Windows Alt and a digit.
/// The buffer leaves them alone rather than also paging, or typing the
/// digit, in the file being left. iced reads Ctrl+Page Down as Page Down.
/// With Shift they stay the buffer's, as selecting by page.
pub fn switches_tabs(press: &KeyPress) -> bool {
    use keyboard::key::Named;
    let modifiers = press.modifiers;
    match press.key.as_ref() {
        keyboard::Key::Named(Named::PageUp | Named::PageDown) => {
            modifiers.control() && !modifiers.alt() && !modifiers.logo() && !modifiers.shift()
        }
        _ => alt_digit(&press.key, press.physical_key, modifiers).is_some(),
    }
}

/// The digit of an Alt and digit chord, which windows switch tabs or panes
/// with. The digit row counts on layouts, such as AZERTY, whose unshifted
/// row types symbols. None on macOS, where Option and a digit types a
/// character.
pub fn alt_digit(
    key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
    modifiers: keyboard::Modifiers,
) -> Option<u32> {
    use keyboard::key::{Code, Physical};
    if cfg!(target_os = "macos")
        || !modifiers.alt()
        || modifiers.control()
        || modifiers.logo()
        || modifiers.shift()
    {
        return None;
    }
    crate::interaction::latin_key(key, physical_key)
        .and_then(|key| key.to_digit(10))
        .or(match physical_key {
            Physical::Code(Code::Digit0) => Some(0),
            Physical::Code(Code::Digit1) => Some(1),
            Physical::Code(Code::Digit2) => Some(2),
            Physical::Code(Code::Digit3) => Some(3),
            Physical::Code(Code::Digit4) => Some(4),
            Physical::Code(Code::Digit5) => Some(5),
            Physical::Code(Code::Digit6) => Some(6),
            Physical::Code(Code::Digit7) => Some(7),
            Physical::Code(Code::Digit8) => Some(8),
            Physical::Code(Code::Digit9) => Some(9),
            _ => None,
        })
}

/// What Backspace or Delete does with the platform's word or line modifier in
/// the focused editor, whose text is `selected` or not; `None` for any other
/// press.
///
/// With a selection it deletes that and nothing more, as the bare key does.
/// Without one it selects what the chord reaches and deletes it with the
/// chord's own key, which at either end of the text finds nothing to delete
/// rather than a character on the caret's other side.
pub fn deletion<Message>(press: &KeyPress, selected: bool) -> Option<Binding<Message>> {
    deletion_for(press, selected, cfg!(target_os = "macos"))
}

/// The platform's word and line deletions (see [`deletion`]), then the usual
/// iced editor chords (copy/cut/paste/select-all and caret motion), in an
/// editor whose text is `selected` or not.
pub fn default_bindings<Message>(press: KeyPress, selected: bool) -> Option<Binding<Message>> {
    // Every editor on screen sees every key press. Only the focused one may
    // act on it, or Ctrl+Backspace typed anywhere else would delete a word
    // from each unfocused buffer too.
    if !matches!(press.status, Status::Focused { .. }) || switches_tabs(&press) {
        return None;
    }
    deletion(&press, selected).or_else(|| Binding::from_key_press(press))
}

/// A step through the edit history that a chord asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryCommand {
    Undo,
    Redo,
}

/// Recognizes Ctrl+Z as undo, and both Ctrl+Shift+Z and Ctrl+Y as redo, in
/// the focused editor.
///
/// Letters are read through the physical key as well, so the chords stay
/// where they are on a non-Latin keyboard layout.
pub fn history_command(press: &KeyPress) -> Option<HistoryCommand> {
    matches!(press.status, Status::Focused { .. })
        .then(|| history_chord(&press.key, press.physical_key, press.modifiers))
        .flatten()
}

/// The same chords, for a surface that shows a buffer without its editor.
pub fn history_chord(
    key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
    modifiers: keyboard::Modifiers,
) -> Option<HistoryCommand> {
    if !modifiers.command() || modifiers.alt() {
        return None;
    }
    match crate::interaction::latin_key(key, physical_key)? {
        'z' if modifiers.shift() => Some(HistoryCommand::Redo),
        'z' => Some(HistoryCommand::Undo),
        'y' if !modifiers.shift() => Some(HistoryCommand::Redo),
        _ => None,
    }
}

/// Recognizes Tab as indent and Shift+Tab as outdent in the focused editor.
///
/// An editor that binds these takes Tab from the window's focus traversal,
/// so only an editable buffer should: an unfocused editor answers `None` and
/// Tab moves on through the window as before. Chords with Ctrl, Alt or the
/// logo key are left to the application, which switches tabs with them.
pub fn indentation_edit(press: &KeyPress) -> Option<Edit> {
    use keyboard::key::Named;
    if !matches!(press.status, Status::Focused { .. })
        || press.modifiers.control()
        || press.modifiers.alt()
        || press.modifiers.logo()
        || !matches!(press.key.as_ref(), keyboard::Key::Named(Named::Tab))
    {
        return None;
    }
    Some(if press.modifiers.shift() {
        Edit::Unindent
    } else {
        Edit::Indent
    })
}

/// The editor taking the keyboard, or losing it: see [`TextEditor::on_focus`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusChange {
    /// From the keyboard, such as Tab, or a command run from it.
    Keyboard,
    /// From the pointer: a click in the text, or its motion into a pane that
    /// focus follows it to.
    Pointer,
    Lost,
}

/// A small logical anchor independent of the document's text allocation.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ScrollPosition {
    pub line: usize,
    pub vertical: f32,
    pub horizontal: f32,
}

#[derive(Debug, Clone, Copy)]
enum ScrollTarget {
    Fraction { fraction: f32, visible: f32 },
    Position(ScrollPosition),
}

/// Tolerance absorbing f32 residue where a captured offset meets a visual-row
/// boundary: our own captures read back ~1e-4px below exact row multiples,
/// and flooring that noise aims a whole line off and traps the seek in a
/// two-position oscillation. Hundreds of times below a visible pixel.
const SEEK_ROW_EPSILON: f32 = 0.05;

/// Canonicalize a scroll position so captures round-trip: scrolling by lines
/// accumulates ~1e-4px residue that flips line attribution at boundaries
/// (reporting line 24 + 19.5999px instead of line 25 + 0px for the same
/// viewport). Snapping sub-pixel straddles to the boundary they round to
/// keeps restore, capture, and read-back on one stable representation;
/// genuine mid-row offsets are untouched.
fn canonical_scroll(
    position: ScrollPosition,
    line_height: f32,
    single_row: bool,
) -> ScrollPosition {
    let line_height = line_height.max(1.0);
    let mut line = position.line;
    let mut vertical = position.vertical;
    if vertical.is_finite() && vertical >= 0.0 {
        if single_row {
            // No visual rows to index: a whole line height of offset is
            // smooth scroll resting between lines — carry it into the line.
            let carry = ((vertical + SEEK_ROW_EPSILON) / line_height)
                .floor()
                .max(0.0);
            line = line.saturating_add(carry as usize);
            vertical -= carry * line_height;
            if vertical.abs() < SEEK_ROW_EPSILON {
                vertical = 0.0;
            }
        } else {
            // Wrapped lines: the offset indexes visual rows, so only absorb
            // residue onto the row grid and never carry into the line.
            let row = vertical / line_height;
            let snapped = row.round();
            if (row - snapped).abs() * line_height < SEEK_ROW_EPSILON {
                vertical = snapped * line_height;
            }
        }
    }
    ScrollPosition {
        line,
        vertical,
        horizontal: position.horizontal,
    }
}

/// The native renderer exposes relative visual-row scrolling, not a mutable
/// buffer or logical seek. Shape and observe each step until the logical target
/// is reached. Each step consumes at least the rest of the current wrapped line
/// without scanning unshaped prefixes or moving the caret/selection.
fn seek_scroll(
    editor: &mut NativeEditor,
    target: ScrollTarget,
    wrapping: Wrapping,
    mut shape: impl FnMut(&mut NativeEditor),
) {
    let line_height = editor.buffer().metrics().line_height.max(1.0);
    // Canonicalize the target the same way captures are canonicalized: a
    // vertical offset at or past a full line height addresses the following
    // line, and without the carry the seek aims a whole line above the
    // captured viewport and then oscillates against it.
    let target = match target {
        ScrollTarget::Position(position) => {
            let single_row = wrapping == Wrapping::None;
            ScrollTarget::Position(canonical_scroll(position, line_height, single_row))
        }
        other => other,
    };
    let position = match target {
        ScrollTarget::Fraction { fraction, visible } => {
            (editor.buffer().lines.len() as f32 - visible).max(0.0) * fraction.clamp(0.0, 1.0)
        }
        ScrollTarget::Position(position) => position.line as f32,
    };
    let target_line =
        (position.floor() as usize).min(editor.buffer().lines.len().saturating_sub(1));
    let mut previous = None;
    loop {
        let buffer = editor.buffer();
        let scroll = buffer.scroll();
        let before = (scroll.line, scroll.vertical);
        let line_height = buffer.metrics().line_height.max(1.0);
        let current_row = scroll.vertical / line_height;
        // Shaping is lazy: lines below the shaped frontier have no layout yet.
        // Stepping estimates can assume a single row, but the target row must
        // not clamp to unknown information — an unshaped wrapped line reads
        // as one row and would pin every restore to its top.
        let shaped_rows = buffer
            .lines
            .get(scroll.line)
            .and_then(|line| line.layout_opt())
            .map(Vec::len);
        let rows = shaped_rows.unwrap_or(1).max(1) as f32;
        let delta = if matches!(target, ScrollTarget::Fraction { fraction, .. } if fraction <= 0.0)
        {
            -i32::MAX
        } else if matches!(target, ScrollTarget::Fraction { fraction, .. } if fraction >= 1.0) {
            i32::MAX
        } else if scroll.line < target_line {
            // Every intervening logical line occupies at least one row.
            // Unlike summing guessed layout sizes, this is a progress bound,
            // not an assumption that the first step reaches the destination.
            (rows - current_row + (target_line - scroll.line - 1) as f32)
                .ceil()
                .max(1.0)
                .min(i32::MAX as f32) as i32
        } else if scroll.line > target_line {
            -(current_row + (scroll.line - target_line) as f32)
                .ceil()
                .max(1.0)
                .min(i32::MAX as f32) as i32
        } else {
            let mut target_row = match target {
                ScrollTarget::Fraction { .. } => position.fract() * rows,
                ScrollTarget::Position(position) => {
                    (position.vertical + SEEK_ROW_EPSILON) / line_height
                }
            }
            .floor();
            if let Some(shaped) = shaped_rows {
                target_row = target_row.min(shaped.max(1) as f32 - 1.0);
            }
            (target_row - current_row).round() as i32
        };
        if delta == 0 {
            return;
        }
        editor.perform(Action::Scroll { lines: delta });
        shape(editor);
        let after = editor.buffer().scroll();
        // Native endpoint clamping cannot advance, and fractional pixel
        // rounding must not trap a seek in a two-position cycle.
        if (after.line, after.vertical) == before || previous == Some((after.line, after.vertical))
        {
            return;
        }
        previous = Some(before);
    }
}

/// Scrolls so the caret's row sits in the middle of a viewport `height`
/// pixels tall, or as near it as the document's ends allow, and in any case
/// on screen.
///
/// The view first starts at the caret's own visual row, which on a wrapped
/// line may be several rows below the line's top. Where the caret then shows
/// is measured rather than assumed, since near the end the view stops short
/// of that row, and the view moves by the difference to the middle row.
fn center_caret(
    editor: &mut NativeEditor,
    height: f32,
    wrapping: Wrapping,
    mut shape: impl FnMut(&mut NativeEditor),
) {
    let line_height = editor.buffer().metrics().line_height.max(1.0);
    let line = editor.cursor().position.line;
    let seek =
        |editor: &mut NativeEditor, vertical: f32, shape: &mut dyn FnMut(&mut NativeEditor)| {
            seek_scroll(
                editor,
                ScrollTarget::Position(ScrollPosition {
                    line,
                    vertical,
                    horizontal: 0.0,
                }),
                wrapping,
                shape,
            );
        };
    seek(editor, 0.0, &mut shape);
    // The line is shaped now that the view reaches it.
    let row = caret_row_in_line(editor).unwrap_or(0);
    if row > 0 {
        seek(editor, row as f32 * line_height, &mut shape);
    }
    let rows = (height / line_height).floor().max(1.0) as i32;
    if let Some(top) = caret_top(editor, height) {
        let delta = (top / line_height).round() as i32 - rows / 2;
        if delta != 0 {
            editor.perform(Action::Scroll { lines: delta });
            shape(editor);
        }
    }
    let visible =
        caret_top(editor, height).is_some_and(|top| top >= 0.0 && top + line_height <= height);
    if !visible {
        // Put the caret's row at the top: where nothing above can be shown,
        // the caret is still on screen.
        seek(editor, row as f32 * line_height, &mut shape);
    }
}

/// Which visual row of its wrapped line the caret is on, once that line is
/// shaped.
fn caret_row_in_line(editor: &NativeEditor) -> Option<usize> {
    let position = editor.cursor().position;
    let layout = editor.buffer().lines.get(position.line)?.layout_opt()?;
    Some(
        layout
            .iter()
            .rposition(|row| {
                row.glyphs
                    .first()
                    .is_some_and(|glyph| glyph.start <= position.column)
            })
            .unwrap_or(0),
    )
}

/// How far below the top of the view the caret's row starts: negative when
/// it is above the view, and `None` when the rows between aren't shaped.
fn caret_top(editor: &NativeEditor, height: f32) -> Option<f32> {
    let buffer = editor.buffer();
    let line_height = buffer.metrics().line_height.max(1.0);
    let line = editor.cursor().position.line;
    let row = caret_row_in_line(editor)?;
    let scroll = buffer.scroll();
    if scroll.line > line {
        return Some(-line_height);
    }
    let mut top = -scroll.vertical;
    for between in scroll.line..line {
        top += buffer.lines.get(between)?.layout_opt()?.len().max(1) as f32 * line_height;
        if top >= height {
            // Below the view already; the exact distance doesn't matter.
            return Some(top);
        }
    }
    Some(top + row as f32 * line_height)
}

/// Give a fresh buffer real bounds and the prior viewport before native
/// hit-testing or caret reveal. The final caret remains pending, just as after
/// native Paste; queued Scroll/Click/Drag therefore retain native ordering.
fn seed_splice_viewport(
    editor: &mut NativeEditor,
    previous: ScrollPosition,
    wrapping: Wrapping,
    mut shape: impl FnMut(&mut NativeEditor),
) {
    let cursor = editor.cursor();
    editor.move_to(Cursor {
        position: Position {
            line: previous.line.min(editor.line_count().saturating_sub(1)),
            column: 0,
        },
        selection: None,
    });
    shape(editor);
    seek_scroll(
        editor,
        ScrollTarget::Position(previous),
        wrapping,
        &mut shape,
    );
    // None preserves the native selection mode and anchor. Restoring the
    // reported Some(anchor) would turn a Word/Line selection into Normal.
    editor.move_to(Cursor {
        position: cursor.position,
        selection: None,
    });
}

fn shape_after_splice(
    editor: &mut NativeEditor,
    previous: Option<ScrollPosition>,
    scroll_lines: i32,
    wrapping: Wrapping,
    mut shape: impl FnMut(&mut NativeEditor),
) {
    if let Some(previous) = previous {
        seed_splice_viewport(editor, previous, wrapping, &mut shape);
        if scroll_lines != 0 {
            editor.perform(Action::Scroll {
                lines: scroll_lines,
            });
        }
    }
    shape(editor);
}

#[derive(Clone, Copy)]
struct EditorLayout {
    bounds: Size,
    font: cosmic::iced::Font,
    size: Pixels,
    line_height: LineHeight,
    wrapping: Wrapping,
}

impl EditorLayout {
    fn prepare(&self, editor: &mut NativeEditor, previous: ScrollPosition) {
        seed_splice_viewport(editor, previous, self.wrapping, |editor| {
            editor.update(
                self.bounds,
                self.font,
                self.size,
                self.line_height,
                self.wrapping,
                &mut highlighter::PlainText::new(&()),
            );
        });
        // PlainText consumed native's changed-line notification. The actual
        // widget highlighter must still invalidate its full prior document.
        mark_changed_from(editor, Position { line: 0, column: 0 });
    }
}

/// The content of a [`TextEditor`].
pub struct Content<R = cosmic::Renderer>(RefCell<Internal<R>>)
where
    R: text::Renderer<Font = cosmic::iced::Font, Editor = NativeEditor>;

struct Internal<R>
where
    R: text::Renderer<Font = cosmic::iced::Font, Editor = NativeEditor>,
{
    identity: u64,
    editor: R::Editor,
    snapshot: TextSnapshot,
    snapshot_edit_depth: usize,
    layout: Option<EditorLayout>,
    reset_highlighter: bool,
    pending_scroll: Option<ScrollPosition>,
    // A rebuilt buffer first needs the old viewport, then ordinary caret
    // reveal. Seeding this after real metrics are known avoids eager shaping.
    pending_edit_scroll: Option<ScrollPosition>,
    pending_edit_scroll_lines: i32,
    // A jump asked for its caret in the middle of the viewport, as go-to-line
    // shows it, rather than at the nearest edge ordinary reveal settles for.
    center_caret: bool,
    // Native glyphs/hit tests use document X, but its scroll setter is private.
    // Own the viewport over a real unwrapped canvas so renderer damage bounds
    // cover visible glyphs even when the viewport is far along a long line.
    horizontal: f32,
    reveal_horizontal: bool,
    // The canvas the last layout shaped: the widest of the measured lines and
    // the viewport at the current offset.
    canvas_width: f32,
    // The widest line any layout has shaped, plus one caret width past the
    // line. The viewport is kept out of it, so a pane that was once wider
    // leaves no overflow behind. It is measured again from scratch when the
    // font, its size or the wrapping changes, since those change every width,
    // and when an edit changes the line that set it.
    line_width: f32,
    // The line that set `line_width`, followed as edits above it move it.
    widest_line: usize,
    wrapping: Wrapping,
}

impl<R> Internal<R>
where
    R: text::Renderer<Font = cosmic::iced::Font, Editor = NativeEditor>,
{
    fn finish_layout(&mut self, highlighter: &mut impl Highlighter) {
        // A new buffer needs a fresh highlighter pass, including when its
        // viewport was prepared using PlainText in place of this highlighter.
        if std::mem::take(&mut self.reset_highlighter) {
            highlighter.change_line(0);
        }
    }

    fn horizontal_translation(&self) -> f32 {
        let displayed = if self.wrapping == Wrapping::None {
            self.horizontal
        } else {
            0.0
        };
        -displayed
    }

    fn caret_position(&self) -> Option<Point> {
        use cosmic::iced::advanced::graphics::text::cosmic_text;
        let position = self.editor.cursor().position;
        let cursor = cosmic_text::Cursor::new_with_affinity(
            position.line,
            position.column,
            cosmic_text::Affinity::Before,
        );
        self.editor.buffer().layout_runs().find_map(|run| {
            run.cursor_position(&cursor)
                .map(|x| Point::new(x, run.line_top))
        })
    }

    fn selection(&self) -> Selection {
        let selection = self.editor.selection();
        // Avoid upstream's viewport-width clamp; use the same raw glyph
        // coordinate for the caret, reveal, hit testing, and IME placement.
        if matches!(selection, Selection::Caret(_))
            && let Some(point) = self.caret_position()
        {
            return Selection::Caret(point);
        }
        selection
    }
}

impl<R> Content<R>
where
    R: text::Renderer<Font = cosmic::iced::Font, Editor = NativeEditor>,
{
    /// Creates an empty [`Content`].
    pub fn new() -> Self {
        Self::with_text("")
    }

    /// Creates a [`Content`] with the given text.
    pub fn with_text(text: &str) -> Self {
        static NEXT_IDENTITY: AtomicU64 = AtomicU64::new(0);

        // The vendored native constructor leaves every line unshaped until the
        // first viewport is laid out (vendor/iced-graphics/README.cagents.md).
        let mut editor = R::Editor::with_text(text);
        // Native edits remember the latest changed line for highlighting.
        // Mark the start, without changing text, so the first viewport
        // highlights from line zero.
        mark_changed_from(&mut editor, Position { line: 0, column: 0 });
        let count = editor.line_count();
        let snapshot = TextSnapshot::from_lines((0..count).map(|index| {
            let ending = editor.line(index).expect("native line exists").ending;
            (
                editor.buffer().lines[index].text(),
                ending,
                terminator(ending, index + 1 == count),
            )
        }));
        Self(RefCell::new(Internal {
            identity: NEXT_IDENTITY.fetch_add(1, Ordering::Relaxed),
            editor,
            snapshot,
            snapshot_edit_depth: 0,
            layout: None,
            reset_highlighter: true,
            pending_scroll: None,
            pending_edit_scroll: None,
            pending_edit_scroll_lines: 0,
            center_caret: false,
            horizontal: 0.0,
            reveal_horizontal: true,
            canvas_width: 0.0,
            line_width: 0.0,
            widest_line: 0,
            wrapping: Wrapping::None,
        }))
    }

    /// Performs an [`Action`] on the [`Content`].
    pub fn perform(&mut self, action: Action) {
        let editing = matches!(action, Action::Edit(_));
        let window = (editing && self.0.borrow().snapshot_edit_depth == 0)
            .then(|| self.snapshot_edit_window());
        if editing {
            self.0.get_mut().snapshot_edit_depth += 1;
        }
        self.perform_native(action);
        if editing {
            self.0.get_mut().snapshot_edit_depth -= 1;
        }
        if let Some(window) = window {
            self.refresh_snapshot(window);
        }
    }

    fn perform_native(&mut self, mut action: Action) {
        let internal = self.0.get_mut();
        internal.pending_scroll = None;
        if let Action::Scroll { lines } = action
            && internal.pending_edit_scroll.is_some()
        {
            internal.pending_edit_scroll_lines =
                internal.pending_edit_scroll_lines.saturating_add(lines);
            return;
        }
        match &mut action {
            Action::Click(position) | Action::Drag(position) => {
                position.x -= internal.horizontal_translation();
            }
            _ => {}
        }
        if matches!(
            action,
            Action::Move(_) | Action::Select(_) | Action::Edit(_)
        ) {
            internal.reveal_horizontal = true;
        }

        internal.editor.perform(action);
    }

    fn snapshot_edit_window(&self) -> (usize, usize, usize) {
        let cursor = self.cursor();
        let anchor = cursor.selection.unwrap_or(cursor.position);
        let count = self.line_count();
        (
            cursor.position.line.min(anchor.line).saturating_sub(1),
            (cursor.position.line.max(anchor.line) + 1).min(count.saturating_sub(1)),
            count,
        )
    }

    fn refresh_snapshot(&mut self, (first, last, before_count): (usize, usize, usize)) {
        let internal = self.0.get_mut();
        if internal.snapshot_edit_depth != 0 {
            return;
        }
        let after_count = internal.editor.line_count();
        let after_last = (last + after_count)
            .saturating_sub(before_count)
            .max(first)
            .min(after_count.saturating_sub(1));
        let editor = &internal.editor;
        if internal.widest_line > last {
            internal.widest_line =
                (internal.widest_line + after_count).saturating_sub(before_count);
        } else if internal.widest_line >= first {
            // The window reaches past what the edit changed, so look for the
            // line in it before forgetting its width.
            let widest = internal.snapshot.line(internal.widest_line);
            let kept = widest.and_then(|widest| {
                (first..=after_last)
                    .find(|&index| editor.buffer().lines[index].text() == widest.text)
            });
            match kept {
                Some(index) => internal.widest_line = index,
                // The next layout measures the lines on screen, not lines
                // nobody has looked at.
                None => internal.line_width = 0.0,
            }
        }
        internal.snapshot.replace_lines(
            first,
            last + 1,
            (first..=after_last).map(|index| {
                let ending = editor.line(index).expect("native line exists").ending;
                (
                    editor.buffer().lines[index].text(),
                    ending,
                    terminator(ending, index + 1 == after_count),
                )
            }),
        );
    }

    /// Clone an immutable, Send snapshot in constant time. Its complete text
    /// is materialized once on whichever worker actually needs it.
    pub fn text_snapshot(&self) -> TextSnapshot {
        self.0.borrow().snapshot.clone()
    }

    /// Replay a large edit whose recorded line boundaries need separate
    /// native pastes. Rebuild once to avoid shifting a long suffix per
    /// fragment. Near the end, retain the existing styled prefix.
    fn try_splice_recorded(&mut self, replacement: &str, breaks: &[usize]) -> bool {
        const MAX_DIRECT_REPLAY_ROWS: usize = 128;
        const MAX_STREAMED_TAIL: usize = 32;
        let cursor = self.cursor();
        let anchor = cursor.selection.unwrap_or(cursor.position);
        let inserted_rows = recorded_fragments(replacement, breaks)
            .filter(|fragment| {
                fragment
                    .as_bytes()
                    .last()
                    .is_some_and(|byte| matches!(byte, b'\r' | b'\n'))
            })
            .count();
        if inserted_rows <= MAX_DIRECT_REPLAY_ROWS
            && cursor.position.line.abs_diff(anchor.line) <= MAX_DIRECT_REPLAY_ROWS
        {
            return false;
        }
        let count = self.line_count();
        let selection = self.selected_cursor();
        let anchor = selection.selection.unwrap_or(selection.position);
        let (start, end) = if (anchor.line, anchor.column)
            <= (selection.position.line, selection.position.column)
        {
            (anchor, selection.position)
        } else {
            (selection.position, anchor)
        };
        let internal = self.0.get_mut();
        internal.pending_scroll = None;
        internal.reveal_horizontal = true;
        if end.line - start.line <= MAX_DIRECT_REPLAY_ROWS
            && count.saturating_sub(end.line + 1) <= MAX_STREAMED_TAIL
            && end.column == internal.editor.buffer().lines[end.line].text().len()
        {
            for fragment in recorded_fragments(replacement, breaks) {
                append_fragment(&mut internal.editor, fragment, "");
            }
            mark_changed_from(&mut internal.editor, start);
            return true;
        }

        let scroll = internal.editor.buffer().scroll();
        let previous_view = ScrollPosition {
            line: scroll.line,
            vertical: scroll.vertical,
            horizontal: internal.horizontal,
        };
        let mut editor = NativeEditor::with_text("");
        let lines = &internal.editor.buffer().lines;
        for line in &lines[..start.line] {
            append_fragment(&mut editor, line.text(), line.ending().as_str());
        }
        append_fragment(&mut editor, &lines[start.line].text()[..start.column], "");
        for fragment in recorded_fragments(replacement, breaks) {
            append_fragment(&mut editor, fragment, "");
        }
        let caret = editor.cursor();
        let suffix = &lines[end.line];
        append_fragment(
            &mut editor,
            &suffix.text()[end.column..],
            suffix.ending().as_str(),
        );
        for line in &lines[end.line + 1..] {
            append_fragment(&mut editor, line.text(), line.ending().as_str());
        }
        editor.move_to(caret);
        mark_changed_from(&mut editor, Position { line: 0, column: 0 });
        if let Some(layout) = internal.layout {
            layout.prepare(
                &mut editor,
                internal.pending_edit_scroll.unwrap_or(previous_view),
            );
            internal.pending_edit_scroll = None;
        } else {
            internal.pending_edit_scroll.get_or_insert(previous_view);
        }
        internal.editor = editor;
        internal.reset_highlighter = true;
        true
    }

    /// Moves the current cursor to reflect the given one.
    pub fn move_to(&mut self, cursor: Cursor) {
        let internal = self.0.get_mut();
        internal.pending_scroll = None;
        internal.center_caret = false;
        internal.reveal_horizontal = true;

        internal.editor.move_to(cursor);
    }

    /// Scrolls the caret's line to the middle of the viewport at the next
    /// layout, as a jump to a named line shows it. Unlike a restored scroll
    /// position, this waits for the viewport's height, which only layout
    /// knows; a later caret move or scroll restore cancels it.
    pub fn center_caret(&mut self) {
        let internal = self.0.get_mut();
        internal.pending_scroll = None;
        internal.center_caret = true;
        internal.reveal_horizontal = true;
    }

    /// Reads the native viewport without copying or shaping document text.
    pub fn scroll_position(&self) -> ScrollPosition {
        let internal = self.0.borrow();
        internal
            .pending_scroll
            .or(internal.pending_edit_scroll)
            .unwrap_or_else(|| {
                let scroll = internal.editor.buffer().scroll();
                let line_height = internal.editor.buffer().metrics().line_height;
                canonical_scroll(
                    ScrollPosition {
                        line: scroll.line,
                        vertical: scroll.vertical,
                        horizontal: internal.horizontal,
                    },
                    line_height,
                    internal.wrapping == Wrapping::None,
                )
            })
    }

    /// Restores after layout knows the current font, wrapping, and viewport.
    /// A subsequent explicit edit/caret move takes precedence over restoration.
    pub fn restore_scroll_position(&mut self, position: ScrollPosition) {
        self.0.get_mut().pending_edit_scroll_lines = 0;
        self.0.get_mut().center_caret = false;
        self.0.get_mut().pending_scroll = Some(ScrollPosition {
            line: position.line,
            vertical: if position.vertical.is_finite() {
                position.vertical.max(0.0)
            } else {
                0.0
            },
            horizontal: if position.horizontal.is_finite() {
                position.horizontal.max(0.0)
            } else {
                0.0
            },
        });
    }

    /// Returns the current cursor position of the [`Content`].
    pub fn cursor(&self) -> Cursor {
        self.0.borrow().editor.cursor()
    }

    /// Returns the amount of lines of the [`Content`].
    pub fn line_count(&self) -> usize {
        self.0.borrow().editor.line_count()
    }
    /// Diff rows count LF-delimited source lines; the native buffer also splits
    /// bare CR. Map source lines without serializing or cloning line text.
    pub fn source_line_ranges(&self) -> Vec<std::ops::Range<usize>> {
        let internal = self.0.borrow();
        let count = internal.editor.line_count();
        let mut ranges = Vec::new();
        let mut start = 0;
        for index in 0..count {
            let Some(line) = internal.editor.line(index) else {
                break;
            };
            if index + 1 == count || line.ending.as_str().contains('\n') {
                ranges.push(start..index + 1);
                start = index + 1;
            }
        }
        ranges
    }

    /// Returns the text of the line at the given index, if it exists.
    pub fn line(&self, index: usize) -> Option<Line<'_>> {
        let internal = self.0.borrow();
        let line = internal.editor.line(index)?;

        Some(Line {
            text: Cow::Owned(line.text.into_owned()),
            ending: line.ending,
        })
    }

    /// Borrows one line's text in place, together with its line ending.
    ///
    /// [`Content::line`] has to clone the line into a `Cow::Owned` because the
    /// borrow it would otherwise hand out lives inside this type's `RefCell`.
    /// Callers that only read the text — mapping a caret to a byte offset, for
    /// instance — walk every line of the document, so that clone is one heap
    /// allocation and one copy per line of the file on every keystroke. A
    /// closure keeps the borrow alive for exactly as long as it is needed and
    /// allocates nothing.
    ///
    /// Returns `None` for an out-of-range index, like [`Content::line`].
    pub fn with_line<T>(&self, index: usize, f: impl FnOnce(&str, LineEnding) -> T) -> Option<T> {
        let internal = self.0.borrow();
        let line = internal.editor.line(index)?;
        Some(f(&line.text, line.ending))
    }

    /// Search Unicode text a line at a time, retaining source byte positions.
    pub fn find_matches(&self, query: &str) -> MatchIndex {
        let internal = self.0.borrow();
        // NativeEditor borrows these lines in place; no whole-buffer snapshot
        // is needed for the synchronous, bounded small-file search.
        let lines =
            (0..internal.editor.line_count()).filter_map(|index| internal.editor.line(index));
        find_in_lines(lines.map(|line| line.text), query, || false).unwrap_or_default()
    }

    pub fn find_matches_with(
        &self,
        query: &str,
        options: crate::editor_search::FindOptions,
    ) -> Result<MatchIndex, String> {
        let internal = self.0.borrow();
        let lines =
            (0..internal.editor.line_count()).filter_map(|index| internal.editor.line(index));
        crate::editor_search::find_in_lines(lines.map(|line| line.text), query, options, || false)
            .map(Option::unwrap_or_default)
    }

    pub(crate) fn search_snapshot(&self) -> SearchSnapshot {
        SearchSnapshot {
            source: self.text_snapshot(),
        }
    }

    /// Byte length of the text [`Content::text`] would produce, without
    /// building it.
    ///
    /// This is a length, not a fingerprint: equal lengths do not imply equal
    /// text, so it can only rule a change *in*, never out.
    pub fn text_len(&self) -> usize {
        self.0.borrow().snapshot.len()
    }

    /// Returns an iterator of the text of the lines in the [`Content`].
    pub fn lines(&self) -> impl Iterator<Item = Line<'_>> {
        (0..)
            .map(|i| self.line(i))
            .take_while(Option::is_some)
            .flatten()
    }

    /// Returns the text of the [`Content`].
    pub fn text(&self) -> String {
        #[cfg(test)]
        TEXT_CALLS.with(|count| count.set(count.get() + 1));
        let internal = self.0.borrow();
        let count = internal.editor.line_count();
        let mut contents = String::new();
        for index in 0..count {
            let Some(line) = internal.editor.line(index) else {
                break;
            };
            contents.push_str(&line.text);
            contents.push_str(terminator(line.ending, index + 1 == count));
        }

        contents
    }

    /// Returns the selected text of the [`Content`].
    pub fn selection(&self) -> Option<String> {
        self.0.borrow().editor.copy()
    }

    /// Returns the kind of [`LineEnding`] used for separating lines in the [`Content`].
    pub fn line_ending(&self) -> Option<LineEnding> {
        Some(self.line(0)?.ending)
    }

    /// Returns whether or not the the [`Content`] is empty.
    pub fn is_empty(&self) -> bool {
        self.0.borrow().editor.is_empty()
    }

    /// Performs one edit and reports exactly what it replaced, or `None`
    /// when it changed nothing, such as Backspace at the start of the file.
    ///
    /// The change is measured rather than predicted: the lines the edit can
    /// reach — those under the caret and selection, and one either side for
    /// a delete that joins lines — are read before and after, and compared.
    /// That costs a copy of those few lines, not of the document.
    pub fn perform_edit(&mut self, edit: Edit) -> Option<RecordedEdit> {
        let selection = self.selected_cursor();
        let anchor = selection.selection.unwrap_or(selection.position);
        let count = self.line_count();
        let first = selection.position.line.min(anchor.line).saturating_sub(1);
        let last = (selection.position.line.max(anchor.line) + 1).min(count.saturating_sub(1));
        let before = self.excerpt(first, last);
        // The edit begins no later than the selection or the caret —
        // Backspace one character before it — which settles where a change
        // beside a repeated character is recorded.
        let offset = |position| before.offset(position).unwrap_or(usize::MAX);
        let caret_at = offset(selection.position);
        let changed_from = match selection.selection {
            Some(anchor) => caret_at.min(offset(anchor)),
            None if matches!(edit, Edit::Backspace) => before
                .text()
                .get(..caret_at)
                .and_then(|text| text.chars().next_back())
                .map_or(caret_at, |character| caret_at - character.len_utf8()),
            None => caret_at,
        };
        self.perform(Action::Edit(edit));
        // Lines past the window only move; how far is how many the edit added
        // or removed.
        let after_count = self.line_count();
        let after_last = (last + after_count)
            .saturating_sub(count)
            .max(first)
            .min(after_count.saturating_sub(1));
        let after = self.excerpt(first, after_last);
        history::replacement(&before, &after, changed_from).map(|change| RecordedEdit {
            change,
            before: selection,
        })
    }

    /// The caret with the exact span it has selected, including a native
    /// word or line selection, whose [`Self::cursor`] reports only the points
    /// it was made between. A selection of nothing is no selection.
    pub(crate) fn selected_cursor(&self) -> Cursor {
        self.0.borrow().editor.selection_span()
    }

    /// Serializes lines `first..=last` exactly as [`Content::text`] would.
    pub(crate) fn excerpt(&self, first: usize, last: usize) -> Excerpt {
        let internal = self.0.borrow();
        let count = internal.editor.line_count();
        let mut excerpt = Excerpt::new(first);
        for index in first..=last.min(count.saturating_sub(1)) {
            let Some(line) = internal.editor.line(index) else {
                break;
            };
            excerpt.push_line(&line.text, terminator(line.ending, index + 1 == count));
        }
        if count == 0 {
            excerpt.push_line("", "");
        }
        excerpt
    }

    /// Where `expected` ends if the buffer holds it at `start`, and `None`
    /// when it does not.
    ///
    /// Reads the lines in place, so checking a range costs its own length.
    pub fn range_end(&self, start: Position, expected: &str) -> Option<Position> {
        let internal = self.0.borrow();
        let count = internal.editor.line_count();
        let mut position = start;
        let mut rest = expected;
        loop {
            let line = internal.editor.line(position.line)?;
            let segment = line.text.get(position.column..)?;
            if segment.starts_with(rest) {
                return Some(Position {
                    line: position.line,
                    column: position.column + rest.len(),
                });
            }
            rest = rest.strip_prefix(segment)?;
            let ending = terminator(line.ending, position.line + 1 == count);
            if ending.is_empty() {
                return None;
            }
            rest = rest.strip_prefix(ending)?;
            position = Position {
                line: position.line + 1,
                column: 0,
            };
            if rest.is_empty() {
                return Some(position);
            }
        }
    }

    pub fn replace_range_recorded(
        &mut self,
        start: Position,
        end: Position,
        replacement: &str,
    ) -> Option<TextChange> {
        self.set_cursor(Cursor {
            position: end,
            selection: ((start.line, start.column) != (end.line, end.column)).then_some(start),
        });
        self.perform_edit(if replacement.is_empty() {
            Edit::Delete
        } else {
            Edit::Paste(Arc::new(replacement.to_owned()))
        })
        .map(|edit| edit.change)
    }

    /// Replays native line fragments separately. Combining their bytes into
    /// one paste can join LF and CR into a different pair of line endings.
    pub fn replace_range_with_breaks(
        &mut self,
        start: Position,
        end: Position,
        replacement: &str,
        breaks: &[usize],
    ) {
        let empty = (start.line, start.column) == (end.line, end.column);
        self.perform(Action::ClearSelection);
        self.move_to(Cursor {
            position: end,
            selection: (!empty).then_some(start),
        });
        if !replacement.is_empty() {
            if history::canonical_breaks(replacement, breaks) {
                self.perform(Action::Edit(Edit::Paste(Arc::new(replacement.to_owned()))));
                return;
            }
            let window = self.snapshot_edit_window();
            if self.try_splice_recorded(replacement, breaks) {
                self.refresh_snapshot(window);
                return;
            }
            for fragment in recorded_fragments(replacement, breaks) {
                self.perform(Action::Edit(Edit::Paste(Arc::new(fragment.to_owned()))));
            }
        } else if !empty {
            self.perform(Action::Edit(Edit::Delete));
        }
    }

    /// Places the caret and selection, clamped into the buffer, and replaces
    /// any selection there was.
    pub fn set_cursor(&mut self, cursor: Cursor) {
        let clamp = |position: Position| {
            let internal = self.0.borrow();
            let line = position
                .line
                .min(internal.editor.line_count().saturating_sub(1));
            let column = internal.editor.line(line).map_or(0, |text| {
                let mut column = position.column.min(text.text.len());
                while !text.text.is_char_boundary(column) {
                    column -= 1;
                }
                column
            });
            Position { line, column }
        };
        let position = clamp(cursor.position);
        // A selection of nothing would swallow the next Backspace or Delete.
        let selection = cursor
            .selection
            .map(clamp)
            .filter(|anchor| (anchor.line, anchor.column) != (position.line, position.column));
        let cursor = Cursor {
            position,
            selection,
        };
        self.perform(Action::ClearSelection);
        self.move_to(cursor);
    }
}

/// One edit as the history records it.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedEdit {
    /// What the edit replaced.
    pub change: TextChange,
    /// The caret and the exact span selected before the edit.
    pub before: Cursor,
}

/// What [`Content::text`] writes after a line: nothing after the last one,
/// and the default newline for an unterminated line in the middle.
fn terminator(ending: LineEnding, last: bool) -> &'static str {
    if last {
        ""
    } else if ending == LineEnding::None {
        LineEnding::default().as_str()
    } else {
        ending.as_str()
    }
}

impl<R> history::EditBuffer for Content<R>
where
    R: text::Renderer<Font = cosmic::iced::Font, Editor = NativeEditor>,
{
    fn replace(
        &mut self,
        start: Position,
        expected: &str,
        replacement: &str,
        replacement_breaks: &[usize],
    ) -> bool {
        let Some(end) = self.range_end(start, expected) else {
            return false;
        };
        self.replace_range_with_breaks(start, end, replacement, replacement_breaks);
        true
    }

    fn set_cursor(&mut self, cursor: Cursor) {
        Content::set_cursor(self, cursor);
    }
}

impl<Renderer> Clone for Content<Renderer>
where
    Renderer: text::Renderer<Font = cosmic::iced::Font, Editor = NativeEditor>,
{
    fn clone(&self) -> Self {
        Self::with_text(&self.text())
    }
}

impl<Renderer> Default for Content<Renderer>
where
    Renderer: text::Renderer<Font = cosmic::iced::Font, Editor = NativeEditor>,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<Renderer> fmt::Debug for Content<Renderer>
where
    Renderer: text::Renderer<Font = cosmic::iced::Font, Editor = NativeEditor>,
    Renderer::Editor: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let internal = self.0.borrow();

        f.debug_struct("Content")
            .field("editor", &internal.editor)
            .finish()
    }
}

/// The state of a [`TextEditor`].
#[derive(Debug)]
pub struct State<Highlighter: text::Highlighter, Theme = cosmic::Theme, Paragraph = NativeParagraph>
{
    focus: Option<Focus>,
    content_identity: u64,
    pending_paste: clipboard::PendingText,
    preedit: Option<input_method::Preedit>,
    last_click: Option<mouse::Click>,
    drag_click: Option<mouse::click::Kind>,
    /// Whether the keyboard has selected text here since the primary
    /// selection was last published.
    keyboard_selection: bool,
    partial_scroll: f32,
    /// The last modifier state the compositor reported, because a wheel event
    /// carries none of its own and the Shift axis swap has to know.
    modifiers: keyboard::Modifiers,
    scrollbar_grab: Option<f32>,
    horizontal_grab: Option<f32>,
    scrollbar_target: Option<ScrollTarget>,
    /// The theme the buffer's highlights were last formatted against. Its
    /// name alone does not identify its colours: a system theme keeps its
    /// name when the accent changes (#3583).
    last_theme: RefCell<Option<Theme>>,
    highlighter: RefCell<Highlighter>,
    highlighter_settings: Highlighter::Settings,
    highlighter_format_address: usize,
    pending_edit: Option<Action>,
    hover: Option<(Position, Instant, bool)>,
    /// The published hover whose popup is on screen. The pointer leaving it
    /// across text may be reaching for the popup, so it stays until the
    /// pointer rests elsewhere.
    shown_hover: Option<Position>,
    /// Where the pointer keeps the popup open: the popup and the gap between
    /// it and its anchor's line, in the editor's layout space.
    popup_bounds: Option<Rectangle>,
    /// Whether [`TextEditor::on_focus`] last said the editor holds focus;
    /// `None` for a newly mounted editor, or one handed another document,
    /// which takes [`TextEditor::assumed_focus`] as said.
    reported_focus: Option<bool>,
    gutter_cache: RefCell<GutterNumberCache<Paragraph>>,
}

#[derive(Debug, Clone)]
struct Focus {
    updated_at: Instant,
    now: Instant,
    is_window_focused: bool,
}

impl Focus {
    fn now() -> Self {
        let now = Instant::now();

        Self {
            updated_at: now,
            now,
            is_window_focused: true,
        }
    }

    fn is_cursor_visible(&self) -> bool {
        self.is_window_focused && Blink::current().visible(self.now - self.updated_at)
    }
}

impl<Highlighter: text::Highlighter, Theme, Paragraph> State<Highlighter, Theme, Paragraph> {
    /// Leaves native focus without turning an outside pointer press into an
    /// editor action. External result controls still own the selected buffer.
    fn blur(&mut self) {
        self.focus = None;
        self.pending_paste.clear();
        self.drag_click = None;
        self.keyboard_selection = false;
    }

    /// Clears focus, selection, and all interaction state.
    pub fn clear_focus(&mut self) {
        self.blur();
        self.pending_edit = Some(Action::ClearSelection);
    }
}

impl<Highlighter: text::Highlighter, Theme, Paragraph> operation::Focusable
    for State<Highlighter, Theme, Paragraph>
{
    fn is_focused(&self) -> bool {
        self.focus.is_some()
    }

    fn focus(&mut self) {
        self.focus = Some(Focus::now());
    }

    fn unfocus(&mut self) {
        self.clear_focus();
    }
}

impl<Highlighter, Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for TextEditor<'_, Highlighter, Message, Theme, Renderer>
where
    Highlighter: text::Highlighter,
    Theme: Catalog + Clone + PartialEq + 'static,
    Renderer: text::Renderer<Font = cosmic::iced::Font, Editor = NativeEditor>,
{
    fn tag(&self) -> widget::tree::Tag {
        widget::tree::Tag::of::<State<Highlighter, Theme, Renderer::Paragraph>>()
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(State::<Highlighter, Theme, Renderer::Paragraph> {
            focus: None,
            content_identity: self.content.0.borrow().identity,
            pending_paste: clipboard::PendingText::default(),
            preedit: None,
            last_click: None,
            drag_click: None,
            keyboard_selection: false,
            partial_scroll: 0.0,
            modifiers: keyboard::Modifiers::default(),
            scrollbar_grab: None,
            horizontal_grab: None,
            scrollbar_target: None,
            last_theme: RefCell::default(),
            highlighter: RefCell::new(Highlighter::new(&self.highlighter_settings)),
            highlighter_settings: self.highlighter_settings.clone(),
            highlighter_format_address: self.highlighter_format as usize,
            pending_edit: None,
            hover: None,
            shown_hover: None,
            popup_bounds: None,
            reported_focus: None,
            gutter_cache: RefCell::new(GutterNumberCache::default()),
        })
    }

    fn size(&self) -> Size<Length> {
        Size {
            width: self.width,
            height: self.height,
        }
    }

    fn children(&self) -> Vec<widget::Tree> {
        self.popup.iter().map(widget::Tree::new).collect()
    }

    fn diff(&mut self, tree: &mut widget::Tree) {
        let state = tree
            .state
            .downcast_mut::<State<Highlighter, Theme, Renderer::Paragraph>>();
        let identity = self.content.0.borrow().identity;
        // The named editor keeps its widget tree when a different file loads.
        if state.content_identity != identity || self.on_edit.is_none() {
            // A different document hears where focus is, as the one before
            // it may have been told it held it.
            if state.content_identity != identity {
                state.reported_focus = None;
            }
            state.content_identity = identity;
            state.pending_paste.clear();
        }
        if let Some(popup) = &mut self.popup {
            if tree.children.is_empty() {
                tree.children.push(widget::Tree::new(&*popup));
            }
            tree.children[0].diff(popup);
            tree.children.truncate(1);
        } else {
            tree.children.clear();
        }
    }

    fn layout(
        &mut self,
        tree: &mut widget::Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let mut internal = self.content.0.borrow_mut();
        let state = tree
            .state
            .downcast_mut::<State<Highlighter, Theme, Renderer::Paragraph>>();

        if state.highlighter_format_address != self.highlighter_format as usize {
            state.highlighter.borrow_mut().change_line(0);

            state.highlighter_format_address = self.highlighter_format as usize;
        }

        if state.highlighter_settings != self.highlighter_settings {
            state
                .highlighter
                .borrow_mut()
                .update(&self.highlighter_settings);

            state.highlighter_settings = self.highlighter_settings.clone();
        }

        let limits = limits
            .width(self.width)
            .height(self.height)
            .min_height(self.min_height)
            .max_height(self.max_height);

        let restored = internal.pending_scroll.take().map(ScrollTarget::Position);
        let target = state.scrollbar_target.take().or(restored);
        let viewport = limits.shrink(self.text_padding()).max();
        let unwrapped = self.wrapping == Wrapping::None;
        if let Some(ScrollTarget::Position(position)) = restored {
            internal.horizontal = position.horizontal;
            internal.reveal_horizontal = false;
        }
        internal.wrapping = self.wrapping;
        let font = self.font.unwrap_or_else(|| renderer.default_font());
        let size = self.text_size.unwrap_or_else(|| renderer.default_size());
        if internal.layout.as_ref().is_some_and(|layout| {
            layout.font != font || layout.size != size || layout.wrapping != self.wrapping
        }) {
            internal.line_width = 0.0;
        }
        let mut canvas = viewport;
        if unwrapped {
            canvas.width = internal
                .line_width
                .max((viewport.width + internal.horizontal).min(f32::MAX));
        }
        internal.layout = Some(EditorLayout {
            bounds: canvas,
            font,
            size,
            line_height: self.line_height,
            wrapping: self.wrapping,
        });
        let shape = |editor: &mut NativeEditor, bounds| {
            editor.update(
                bounds,
                self.font.unwrap_or_else(|| renderer.default_font()),
                self.text_size.unwrap_or_else(|| renderer.default_size()),
                self.line_height,
                self.wrapping,
                state.highlighter.borrow_mut().deref_mut(),
            );
        };
        let pending_edit_scroll = internal.pending_edit_scroll.take();
        let pending_lines = std::mem::take(&mut internal.pending_edit_scroll_lines);
        shape_after_splice(
            &mut internal.editor,
            pending_edit_scroll,
            pending_lines,
            self.wrapping,
            |editor| shape(editor, canvas),
        );
        if std::mem::take(&mut internal.center_caret) {
            center_caret(
                &mut internal.editor,
                viewport.height,
                self.wrapping,
                |editor| shape(editor, canvas),
            );
        } else if let Some(target) = target {
            seek_scroll(&mut internal.editor, target, self.wrapping, |editor| {
                shape(editor, canvas)
            });
        }
        if unwrapped {
            // The remembered line width grows only for newly shaped wider
            // lines; never scan/shape the document's unvisited prefix or copy
            // its text to measure it.
            let (widest_line, width) = internal
                .editor
                .buffer()
                .layout_runs()
                .map(|run| (run.line_i, run.line_w + 1.0))
                .fold(
                    (internal.widest_line, internal.line_width),
                    |widest, run| if run.1 > widest.1 { run } else { widest },
                );
            internal.widest_line = widest_line;
            internal.line_width = width;
            // An editor that widened while scrolled right would otherwise keep
            // its old offset as a range with nothing in it. A restored offset
            // is kept for this layout, since it was taken over lines that may
            // not be on screen yet.
            if restored.is_none() {
                internal.horizontal = internal.horizontal.min((width - viewport.width).max(0.0));
            }
            let fitted = width.max((viewport.width + internal.horizontal).min(f32::MAX));
            if fitted != canvas.width {
                canvas.width = fitted;
                shape(&mut internal.editor, canvas);
            }
            if let Some(layout) = &mut internal.layout {
                layout.bounds = canvas;
            }
            internal.canvas_width = canvas.width;
            if internal.reveal_horizontal
                && let Some(caret) = internal.caret_position()
            {
                internal.horizontal = internal
                    .horizontal
                    .min(caret.x)
                    .max(caret.x + 1.0 - viewport.width)
                    .max(0.0);
            }
        } else if internal.reveal_horizontal {
            internal.horizontal = 0.0;
        }
        internal.reveal_horizontal = false;
        internal.finish_layout(state.highlighter.borrow_mut().deref_mut());

        match self.height {
            Length::Fill | Length::FillPortion(_) | Length::Fixed(_) => {
                layout::Node::new(limits.max())
            }
            Length::Shrink => {
                let min_bounds = internal.editor.min_bounds();

                layout::Node::new(
                    limits
                        .height(min_bounds.height)
                        .max()
                        .expand(Size::new(0.0, self.text_padding().y())),
                )
            }
        }
    }

    fn update(
        &mut self,
        tree: &mut widget::Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let geometry = self.scroll_geometry(layout.bounds());
        let state = tree
            .state
            .downcast_mut::<State<Highlighter, Theme, Renderer::Paragraph>>();
        if let Some(on_focus) = &self.on_focus
            && *state.reported_focus.get_or_insert(self.assumed_focus) != state.focus.is_some()
        {
            state.reported_focus = Some(state.focus.is_some());
            shell.publish(on_focus(if state.focus.is_none() {
                FocusChange::Lost
            } else if crate::interaction::pointer_used_last() {
                FocusChange::Pointer
            } else {
                FocusChange::Keyboard
            }));
        }
        // Assistive technology moves focus here as Tab does.
        if let Event::A11y(target, request) = event
            && request.action == iced_accessibility::accesskit::Action::Focus
            && self.id.as_ref() == Some(target)
        {
            if state.focus.is_none() {
                state.focus = Some(Focus::now());
            }
            shell.request_redraw();
            shell.capture_event();
            return;
        }
        // Every later branch may return early, and the wheel needs the current
        // modifiers no matter which one does, so record them first. Losing
        // window focus also loses the key release that would clear Shift, so a
        // stale modifier must not survive it.
        match event {
            Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                state.modifiers = *modifiers;
            }
            Event::Window(window::Event::Unfocused) => {
                state.modifiers = keyboard::Modifiers::default();
                state.pending_paste.clear();
            }
            _ => {}
        }
        if !geometry.scrollable {
            state.scrollbar_grab = None;
            state.scrollbar_target = None;
        }
        if geometry.horizontal.is_none() {
            state.horizontal_grab = None;
        }
        let pointer = cursor.position().filter(|point| _viewport.contains(*point));
        // Layout can extend behind an adjacent pane or a clipped parent. New
        // pointer interactions belong only to the visible editor; keep the
        // original cursor for an already-owned drag below.
        let visible_cursor = if pointer.is_some() {
            cursor
        } else {
            mouse::Cursor::Unavailable
        };
        if self.popup.is_none() {
            state.popup_bounds = None;
        }
        if self.on_hover.is_some() || self.on_definition.is_some() {
            let text_bounds = layout.bounds().shrink(self.text_padding());
            // Hit testing walks the buffer's layout, so only the events
            // that read the character under the pointer pay for it.
            let hit = || {
                pointer
                    .filter(|point| text_bounds.contains(*point))
                    .and_then(|point| {
                        let internal = self.content.0.borrow();
                        let point = point
                            - text_bounds.position()
                            - Vector::new(internal.horizontal_translation(), 0.0);
                        let cursor = internal.editor.buffer().hit(point.x, point.y)?;
                        Some(Position {
                            line: cursor.line,
                            column: cursor.index,
                        })
                    })
            };
            // A hover needs ending only when the application has something
            // to dismiss: the hover was published, or a popup is anchored in
            // the text, such as a diagnostic the keyboard opened. Otherwise a
            // hover still dwelling never reached the application, and ending
            // it would publish a message for every character the pointer
            // crosses.
            let popup_shown = self.popup.is_some() && self.popup_at.is_some();
            if !popup_shown {
                state.shown_hover = None;
            } else if let Some((at, _, true)) = state.hover {
                state.shown_hover = Some(at);
            }
            let end_hover = |state: &mut State<Highlighter, Theme, Renderer::Paragraph>,
                             shell: &mut Shell<'_, Message>| {
                state.shown_hover = None;
                if let Some((_, _, sent)) = state.hover.take()
                    && (sent || popup_shown)
                    && let Some(on_hover) = &self.on_hover
                {
                    shell.publish(on_hover(None));
                }
            };
            match event {
                Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                    // Over the popup itself the cursor levitates: the overlay
                    // above the editor owns it. Landing it keeps a pointer on
                    // the popup's controls from reading as leaving the hover.
                    if cursor.land().position().is_some_and(|point| {
                        state
                            .popup_bounds
                            .is_some_and(|bounds| bounds.contains(point))
                    }) {
                        // The popup keeps showing its own hover, not one the
                        // pointer began over text on the way.
                        if let Some(at) = state.shown_hover {
                            state.hover = Some((at, Instant::now(), true));
                        }
                        return;
                    }
                    let hit = hit();
                    if state.hover.map(|hover| hover.0) != hit {
                        match (hit, state.shown_hover) {
                            // Crossing text, the pointer may be on its way to
                            // the popup's controls: the popup stays until the
                            // pointer rests on other text, whose hover then
                            // replaces it.
                            (Some(at), Some(shown)) => {
                                state.hover = Some((at, Instant::now(), at == shown));
                            }
                            _ => {
                                end_hover(state, shell);
                                state.hover = hit.map(|at| (at, Instant::now(), false));
                            }
                        }
                    }
                    if let Some((_, started, false)) = state.hover {
                        shell.request_redraw_at(started + Duration::from_millis(500));
                    }
                }
                Event::Window(window::Event::RedrawRequested(now)) => {
                    if let Some((at, started, sent)) = &mut state.hover
                        && !*sent
                        && *now >= *started + Duration::from_millis(500)
                        && let Some(on_hover) = &self.on_hover
                    {
                        *sent = true;
                        shell.publish(on_hover(Some(*at)));
                    }
                }
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                    if state.modifiers.command() && self.on_definition.is_some() =>
                {
                    if let Some(at) = hit() {
                        shell.publish(self.on_definition.as_ref().unwrap()(at));
                        shell.capture_event();
                        return;
                    }
                }
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    ..
                }) if popup_shown => {
                    // Let the editor's key binding (when focused) or the hosting
                    // application's Escape handler (when unfocused) dismiss the
                    // visible popup once, rather than clearing hover uncaptured
                    // and letting the same Escape also close a panel beneath it.
                    // Keep `state.hover` intact so that if a modal or another
                    // pane took Escape instead, CursorLeft/Unfocused/typing can
                    // still dismiss the hover cleanly.
                }
                Event::Keyboard(keyboard::Event::KeyPressed { .. })
                | Event::Mouse(mouse::Event::CursorLeft)
                | Event::Window(window::Event::Unfocused) => end_hover(state, shell),
                _ => {}
            }
        }
        let drag = match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                if self.on_edit.is_some()
                    && geometry.scrollable
                    && pointer.is_some_and(|point| geometry.track.contains(point)) =>
            {
                let point = pointer.unwrap();
                let grab = if geometry.thumb.contains(point) {
                    point.y - geometry.thumb.y
                } else {
                    geometry.thumb.height / 2.0
                };
                state.scrollbar_grab = Some(grab);
                Some((point.y, grab))
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) if state.scrollbar_grab.is_some() => {
                cursor
                    .position()
                    .map(|point| (point.y, state.scrollbar_grab.unwrap()))
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
                if state.scrollbar_grab.take().is_some() =>
            {
                shell.capture_event();
                shell.request_redraw();
                return;
            }
            Event::Window(window::Event::Unfocused) => {
                state.scrollbar_grab = None;
                None
            }
            _ => None,
        };
        if let Some((y, grab)) = drag {
            state.scrollbar_target = Some(ScrollTarget::Fraction {
                fraction: geometry.fraction_at(y, grab),
                visible: geometry.visible,
            });
            shell.invalidate_layout();
            shell.capture_event();
            shell.request_redraw();
            return;
        }
        // The horizontal thumb is dragged the same way, but it writes the
        // canvas offset directly: the native editor has no horizontal scroll
        // action to publish, and `draw` reads the offset as it is.
        match event {
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
                if state.horizontal_grab.take().is_some() =>
            {
                shell.capture_event();
                shell.request_redraw();
                return;
            }
            Event::Window(window::Event::Unfocused) => state.horizontal_grab = None,
            _ => {}
        }
        let pan = geometry.horizontal.and_then(|scroll| match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                if self.on_edit.is_some()
                    && pointer.is_some_and(|point| scroll.track.contains(point)) =>
            {
                let point = pointer?;
                let grab = if scroll.thumb.contains(point) {
                    point.x - scroll.thumb.x
                } else {
                    scroll.thumb.width / 2.0
                };
                state.horizontal_grab = Some(grab);
                Some(scroll.offset_at(point.x, grab))
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                let grab = state.horizontal_grab?;
                cursor
                    .position()
                    .map(|point| scroll.offset_at(point.x, grab))
            }
            _ => None,
        });
        if let Some(offset) = pan {
            let mut internal = self.content.0.borrow_mut();
            if internal.horizontal != offset {
                internal.horizontal = offset;
                internal.reveal_horizontal = false;
            }
            drop(internal);
            shell.capture_event();
            shell.request_redraw();
            return;
        }
        // Focus-loss on clicks outside, and the right click that opens the
        // host's context menu.
        {
            let state = tree
                .state
                .downcast_mut::<State<Highlighter, Theme, Renderer::Paragraph>>();
            let text_bounds = layout.bounds();

            if matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(_))
                    | Event::Touch(cosmic::iced::touch::Event::FingerPressed { .. })
            ) && visible_cursor.position_over(text_bounds).is_none()
            {
                state.blur();
            }

            if let Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)) = event
                && let Some(pos) = visible_cursor.position_over(text_bounds)
            {
                if state.focus.is_none() {
                    state.focus = Some(Focus::now());
                }
                if let Some(on_context_menu) = &self.on_context_menu {
                    let content_bounds = layout.bounds().shrink(self.text_padding());
                    let hit = content_bounds
                        .contains(pos)
                        .then(|| {
                            let internal = self.content.0.borrow();
                            let local = pos
                                - content_bounds.position()
                                - Vector::new(internal.horizontal_translation(), 0.0);
                            let cursor = internal.editor.buffer().hit(local.x, local.y)?;
                            Some(Position {
                                line: cursor.line,
                                column: cursor.index,
                            })
                        })
                        .flatten();
                    shell.publish(on_context_menu(hit));
                }
                shell.capture_event();
                return;
            }
        }

        // Process pending edits from context menu
        // publishes via on_edit so the app calls content.perform().
        {
            let state = tree
                .state
                .downcast_mut::<State<Highlighter, Theme, Renderer::Paragraph>>();
            if let Some(action) = state.pending_edit.take()
                && let Some(on_edit) = self.on_edit.as_ref()
            {
                shell.publish((on_edit)(action));
            }
        }

        let Some(on_edit) = self.on_edit.as_ref() else {
            return;
        };

        let state = tree
            .state
            .downcast_mut::<State<Highlighter, Theme, Renderer::Paragraph>>();
        let is_redraw = matches!(event, Event::Window(window::Event::RedrawRequested(_now)),);

        if is_redraw {
            for text in state.pending_paste.drain_ready() {
                shell.publish(on_edit(Action::Edit(Edit::Paste(Arc::new(text)))));
                if let Some(focus) = &mut state.focus {
                    focus.updated_at = Instant::now();
                }
            }
        }

        match event {
            Event::Window(window::Event::Unfocused) => {
                if let Some(focus) = &mut state.focus {
                    focus.is_window_focused = false;
                }
            }
            Event::Window(window::Event::Focused) => {
                if let Some(focus) = &mut state.focus {
                    focus.is_window_focused = true;
                    focus.updated_at = Instant::now();

                    shell.request_redraw();
                }
            }
            Event::Window(window::Event::RedrawRequested(now)) => {
                if let Some(focus) = &mut state.focus
                    && focus.is_window_focused
                {
                    focus.now = *now;

                    if let Some(next) = Blink::current().next_frame(focus.now - focus.updated_at) {
                        shell.request_redraw_at(focus.now + next);
                    }
                }
            }
            // A keyboard selection becomes the primary selection as one made
            // with the pointer does. It is finished when its key comes up, by
            // when the content holds it: once for Shift held down over a
            // large selection, rather than once for every repeat.
            Event::Keyboard(keyboard::Event::KeyReleased { .. })
                if std::mem::take(&mut state.keyboard_selection) && state.focus.is_some() =>
            {
                if let Some(selection) = self.content.selection().filter(|text| !text.is_empty()) {
                    clipboard.write(clipboard::Kind::Primary, selection);
                }
            }
            _ => {}
        }

        let input_cursor = if matches!(event, Event::Mouse(mouse::Event::CursorMoved { .. }))
            && state.drag_click.is_some()
        {
            // A drag admitted in the viewport keeps its existing movement
            // and release contract after crossing the clip boundary.
            cursor
        } else {
            visible_cursor
        };
        if let Some(update) = Update::from_event(
            event,
            state,
            layout.bounds(),
            self.text_padding(),
            input_cursor,
            self.key_binding.as_deref(),
        ) {
            match update {
                Update::Click(click) => {
                    // With Shift every press moves the selection's end, as a
                    // drag does, and none is the first of a double click.
                    let extends = state.modifiers.shift();
                    let action = match click.kind() {
                        _ if extends => Action::Drag(click.position()),
                        mouse::click::Kind::Single => Action::Click(click.position()),
                        mouse::click::Kind::Double => Action::SelectWord,
                        mouse::click::Kind::Triple => Action::SelectLine,
                    };

                    state.focus = Some(Focus::now());
                    state.last_click = (!extends).then_some(click);
                    state.drag_click = Some(if extends {
                        mouse::click::Kind::Single
                    } else {
                        click.kind()
                    });

                    shell.publish(on_edit(action));
                    shell.capture_event();
                }
                Update::Drag(position) => {
                    shell.publish(on_edit(Action::Drag(position)));
                }
                Update::Release => {
                    // X11 and Wayland both expect a finished selection to
                    // become the primary selection, which middle click pastes.
                    // Every pane receives the release; only its gesture owner
                    // may publish a selection, including outside its viewport.
                    if state.drag_click.take().is_some()
                        && let Some(selection) = self
                            .content
                            .selection()
                            .filter(|selection| !selection.is_empty())
                    {
                        clipboard.write(clipboard::Kind::Primary, selection);
                    }
                }
                Update::PastePrimary(position) => {
                    // Middle click moves the caret first, exactly as it does
                    // everywhere else on this platform, and then inserts.
                    shell.publish(on_edit(Action::Click(position)));
                    state
                        .pending_paste
                        .request(clipboard, clipboard::Kind::Primary);
                    state.focus = Some(Focus::now());
                    shell.capture_event();
                }
                Update::Scroll {
                    lines,
                    horizontal,
                    redirected,
                } => {
                    let bounds = self.content.0.borrow().editor.bounds();

                    if bounds.height >= i32::MAX as f32 {
                        return;
                    }

                    let panned = self.pan_horizontally(layout.bounds(), horizontal);
                    if panned {
                        shell.request_redraw();
                        shell.capture_event();
                    }
                    // Shift makes the gesture horizontal, so the vertical
                    // delta is spent whether or not the pan had anywhere to
                    // go. A redirect the horizontal axis cannot absorb - the
                    // left or right bound, a wrapped buffer, a document whose
                    // longest line already fits - used to fall back to
                    // scrolling the document, which moved it along an axis the
                    // user had explicitly modified away from.
                    let lines = if redirected { 0.0 } else { lines } + state.partial_scroll;
                    state.partial_scroll = lines.fract();

                    shell.publish(on_edit(Action::Scroll {
                        lines: lines as i32,
                    }));
                    shell.capture_event();
                }
                Update::InputMethod(update) => match update {
                    Ime::Toggle(is_open) => {
                        state.preedit = is_open.then(input_method::Preedit::new);

                        shell.request_redraw();
                    }
                    Ime::Preedit { content, selection } => {
                        state.preedit = Some(input_method::Preedit {
                            content,
                            selection,
                            text_size: self.text_size,
                        });

                        shell.request_redraw();
                    }
                    Ime::Commit(text) => {
                        shell.publish(on_edit(Action::Edit(Edit::Paste(Arc::new(text)))));

                        if let Some(focus) = &mut state.focus {
                            focus.updated_at = Instant::now();
                        }
                    }
                },
                Update::Binding(binding) => {
                    fn apply_binding<
                        H: text::Highlighter,
                        R: text::Renderer<Font = cosmic::iced::Font, Editor = NativeEditor>,
                        Message,
                        T,
                    >(
                        binding: Binding<Message>,
                        content: &Content<R>,
                        state: &mut State<H, T, R::Paragraph>,
                        on_edit: &dyn Fn(Action) -> Message,
                        clipboard: &mut dyn Clipboard,
                        shell: &mut Shell<'_, Message>,
                    ) {
                        let mut publish = |action| shell.publish(on_edit(action));

                        match binding {
                            Binding::Unfocus => {
                                state.focus = None;
                                state.drag_click = None;
                                state.keyboard_selection = false;
                                state.pending_paste.clear();
                            }
                            Binding::Copy => {
                                if let Some(selection) = content.selection() {
                                    clipboard.write(clipboard::Kind::Standard, selection);
                                }
                            }
                            Binding::Cut => {
                                if let Some(selection) = content.selection() {
                                    clipboard.write(clipboard::Kind::Standard, selection);

                                    publish(Action::Edit(Edit::Delete));
                                }
                            }
                            Binding::Paste => {
                                state
                                    .pending_paste
                                    .request(clipboard, clipboard::Kind::Standard);
                            }
                            Binding::Move(motion) => {
                                publish(Action::Move(motion));
                            }
                            Binding::Select(motion) => {
                                state.keyboard_selection = true;
                                publish(Action::Select(motion));
                            }
                            Binding::SelectWord => {
                                state.keyboard_selection = true;
                                publish(Action::SelectWord);
                            }
                            Binding::SelectLine => {
                                state.keyboard_selection = true;
                                publish(Action::SelectLine);
                            }
                            Binding::SelectAll => {
                                state.keyboard_selection = true;
                                publish(Action::SelectAll);
                            }
                            Binding::Insert(c) => {
                                publish(Action::Edit(Edit::Insert(c)));
                            }
                            Binding::Enter => {
                                publish(Action::Edit(Edit::Enter));
                            }
                            Binding::Backspace => {
                                publish(Action::Edit(Edit::Backspace));
                            }
                            Binding::Delete => {
                                publish(Action::Edit(Edit::Delete));
                            }
                            Binding::DeleteWordBackward => {
                                if content.selection().is_none() {
                                    publish(Action::Select(Motion::PreviousWord));
                                }
                                publish(Action::Edit(Edit::Backspace));
                            }
                            Binding::DeleteWordForward => {
                                if content.selection().is_none() {
                                    publish(Action::Select(Motion::NextWord));
                                }
                                publish(Action::Edit(Edit::Delete));
                            }
                            Binding::DeleteLineBackward => {
                                if content.selection().is_none() {
                                    publish(Action::Select(Motion::Home));
                                }
                                publish(Action::Edit(Edit::Backspace));
                            }
                            Binding::DeleteLineForward => {
                                if content.selection().is_none() {
                                    publish(Action::Select(Motion::End));
                                }
                                publish(Action::Edit(Edit::Delete));
                            }
                            Binding::Sequence(sequence) => {
                                for binding in sequence {
                                    apply_binding(
                                        binding, content, state, on_edit, clipboard, shell,
                                    );
                                }
                            }
                            Binding::Custom(message) => {
                                shell.publish(message);
                            }
                        }
                    }

                    if matches!(binding, Binding::Unfocus) {
                        // Escape leaves the editor its place in the Tab
                        // order: the next Tab or Shift+Tab moves on from
                        // here, rather than from the window's first control.
                        if let Some(id) = &self.id {
                            crate::interaction::continue_tab_from(id.clone());
                        }
                    } else {
                        shell.capture_event();
                    }

                    apply_binding(binding, self.content, state, on_edit, clipboard, shell);

                    if let Some(focus) = &mut state.focus {
                        focus.updated_at = Instant::now();
                    }
                }
            }
        }

        let status = {
            let is_disabled = self.on_edit.is_none();
            let is_hovered = cursor.is_over(layout.bounds());

            if is_disabled {
                Status::Disabled
            } else if state.focus.is_some() {
                Status::Focused { is_hovered }
            } else if is_hovered {
                Status::Hovered
            } else {
                Status::Active
            }
        };

        if is_redraw {
            self.last_status = Some(status);

            shell.request_input_method(&self.input_method(state, renderer, layout));
        } else if self
            .last_status
            .is_some_and(|last_status| status != last_status)
        {
            shell.request_redraw();
        }
    }

    fn draw(
        &self,
        tree: &widget::Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        _defaults: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();

        let mut internal = self.content.0.borrow_mut();
        let state = tree
            .state
            .downcast_ref::<State<Highlighter, Theme, Renderer::Paragraph>>();

        let font = self.font.unwrap_or_else(|| renderer.default_font());

        if theme_changed(&state.last_theme, theme) {
            state.highlighter.borrow_mut().change_line(0);
        }

        internal.editor.highlight(
            font,
            state.highlighter.borrow_mut().deref_mut(),
            |highlight| (self.highlighter_format)(highlight, theme),
        );

        let style = theme.style(&self.class, self.last_status.unwrap_or(Status::Active));

        renderer.fill_quad(
            renderer::Quad {
                bounds,
                border: style.border,
                ..renderer::Quad::default()
            },
            style.background,
        );

        let text_bounds = bounds.shrink(self.text_padding());
        // Paint the added lines under selection and glyphs, using only shaped
        // visible runs. Wrapped continuations share their logical source
        // annotation.
        if !self.additions.is_empty() {
            let cosmic_theme = resolve_cosmic_theme(theme);
            let wash = crate::design::added_line_wash(&cosmic_theme);
            for run in internal.editor.buffer().layout_runs() {
                if self.additions.binary_search(&run.line_i).is_err() {
                    continue;
                }
                let row = Rectangle::new(
                    Point::new(text_bounds.x, text_bounds.y + run.line_top),
                    Size::new(text_bounds.width, run.line_height),
                );
                if let Some(bounds) = text_bounds.intersection(&row) {
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds,
                            ..renderer::Quad::default()
                        },
                        wash,
                    );
                }
            }
        }

        let horizontal = Vector::new(internal.horizontal_translation(), 0.0);
        if let Some(matches) = self.find_matches.filter(|matches| !matches.is_empty()) {
            let mut normal_color = style.selection;
            normal_color.a *= 0.18;
            let mut current_color = style.selection;
            current_color.a *= 0.55;
            for run in internal.editor.buffer().layout_runs() {
                emit_find_match_quads(
                    &run,
                    matches,
                    self.current_match,
                    text_bounds,
                    horizontal.x,
                    |bounds, current| {
                        renderer.fill_quad(
                            renderer::Quad {
                                bounds,
                                ..Default::default()
                            },
                            if current { current_color } else { normal_color },
                        );
                    },
                );
            }
        }
        if let Some(brackets) = self.matched_brackets.filter(|_| state.focus.is_some()) {
            let mut outline = style.value;
            outline.a *= 0.45;
            for run in internal.editor.buffer().layout_runs() {
                for bracket in brackets.iter().filter(|at| at.line == run.line_i) {
                    let Some(glyph) = run
                        .glyphs
                        .iter()
                        .find(|glyph| glyph.start == bracket.column)
                    else {
                        continue;
                    };
                    let bounds = Rectangle::new(
                        Point::new(
                            text_bounds.x + horizontal.x + glyph.x,
                            text_bounds.y + run.line_top,
                        ),
                        Size::new(glyph.w, run.line_height),
                    );
                    if let Some(bounds) = text_bounds.intersection(&bounds) {
                        renderer.fill_quad(
                            renderer::Quad {
                                bounds,
                                border: Border {
                                    color: outline,
                                    width: 1.0,
                                    radius: 2.0.into(),
                                },
                                ..Default::default()
                            },
                            cosmic::iced::Color::TRANSPARENT,
                        );
                    }
                }
            }
        }
        let translation = text_bounds.position() - Point::ORIGIN + horizontal;
        // A caret says where typing goes, so it needs the keyboard; selected
        // text stays marked without it, as when a search shows a match here.
        let selection = Some(internal.selection())
            .filter(|selection| state.focus.is_some() || matches!(selection, Selection::Range(_)));
        if let Some(Selection::Range(ranges)) = &selection {
            let mut selection_color = style.selection;
            selection_color.a *= 0.24;
            for range in ranges
                .iter()
                .filter_map(|range| text_bounds.intersection(&(*range + translation)))
            {
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: range,
                        ..renderer::Quad::default()
                    },
                    selection_color,
                );
            }
        }

        if internal.editor.is_empty() {
            if let Some(placeholder) = self.placeholder.clone() {
                renderer.fill_text(
                    Text {
                        content: placeholder.into_owned(),
                        bounds: text_bounds.size(),
                        size: self.text_size.unwrap_or_else(|| renderer.default_size()),
                        line_height: self.line_height,
                        font,
                        align_x: text::Alignment::Default,
                        align_y: alignment::Vertical::Top,
                        shaping: text::Shaping::Advanced,
                        wrapping: self.wrapping,
                        ellipsize: self.ellipsize,
                    },
                    text_bounds.position(),
                    style.placeholder,
                    text_bounds,
                );
            }
        } else {
            renderer.fill_editor(
                &internal.editor,
                text_bounds.position() + horizontal,
                style.value,
                text_bounds,
            );
        }

        if let Some(diagnostics) = self.diagnostics.filter(|d| !d.is_empty()) {
            use cosmic::iced::advanced::graphics::text::cosmic_text;
            let theme = resolve_cosmic_theme(theme);
            let error_color = crate::design::destructive_color(&theme);
            let warning_color = crate::design::warning_color(&theme);
            let info_color = crate::design::accent_color(&theme);
            let hint_color = crate::design::muted_color(&theme);
            for run in internal.editor.buffer().layout_runs() {
                diagnostics.for_line(run.line_i, |diagnostic| {
                    let color = match diagnostic.severity {
                        crate::lsp::LspSeverity::Error => error_color,
                        crate::lsp::LspSeverity::Warning => warning_color,
                        crate::lsp::LspSeverity::Information => info_color,
                        crate::lsp::LspSeverity::Hint => hint_color,
                    };
                    let start = if run.line_i == diagnostic.start.line {
                        diagnostic.start.column
                    } else {
                        0
                    };
                    let end = if run.line_i == diagnostic.end.line {
                        diagnostic.end.column
                    } else {
                        run.text.len()
                    };
                    let spans = run.highlight(
                        cosmic_text::Cursor::new(run.line_i, start),
                        cosmic_text::Cursor::new(run.line_i, end),
                    );
                    for (left, width) in spans {
                        let y = text_bounds.y + run.line_top + run.line_height - 2.0;
                        let left = left + text_bounds.x + horizontal.x;
                        let mut x = left.max(text_bounds.x);
                        let right = (left + width).min(text_bounds.x + text_bounds.width);
                        if x >= right
                            || y + 2.0 <= text_bounds.y
                            || y >= text_bounds.y + text_bounds.height
                        {
                            continue;
                        }
                        let mut raised = false;
                        while x < right {
                            let mark = Rectangle::new(
                                Point::new(x, y + if raised { 0.0 } else { 1.0 }),
                                Size::new(2.0_f32.min(right - x), 1.0),
                            );
                            if let Some(bounds) = text_bounds.intersection(&mark) {
                                renderer.fill_quad(
                                    renderer::Quad {
                                        bounds,
                                        ..Default::default()
                                    },
                                    color,
                                );
                            }
                            x += 2.0;
                            raised = !raised;
                        }
                    }
                    let dot = Rectangle::new(
                        Point::new(
                            bounds.x + 2.0,
                            text_bounds.y + run.line_top + run.line_height / 2.0 - 2.0,
                        ),
                        Size::new(4.0, 4.0),
                    );
                    if let Some(bounds) = bounds.intersection(&dot) {
                        renderer.fill_quad(
                            renderer::Quad {
                                bounds,
                                border: Border {
                                    radius: 2.0.into(),
                                    ..Default::default()
                                },
                                ..Default::default()
                            },
                            color,
                        );
                    }
                });
            }
        }

        if let (Some(focus), Some(selection)) = (state.focus.as_ref(), selection) {
            match selection {
                Selection::Caret(position) if focus.is_cursor_visible() => {
                    let cursor = Rectangle::new(
                        position + translation,
                        Size::new(
                            1.0,
                            self.line_height
                                .to_absolute(
                                    self.text_size.unwrap_or_else(|| renderer.default_size()),
                                )
                                .into(),
                        ),
                    );

                    if let Some(clipped_cursor) = text_bounds.intersection(&cursor) {
                        renderer.fill_quad(
                            renderer::Quad {
                                bounds: clipped_cursor,
                                ..renderer::Quad::default()
                            },
                            style.value,
                        );
                    }
                }
                Selection::Range(_) | Selection::Caret(_) => {}
            }
        }

        let gutter_right = text_bounds.x - 12.0;
        let gutter_clip = Rectangle {
            x: bounds.x,
            width: (gutter_right - bounds.x).max(0.0),
            y: text_bounds.y,
            height: text_bounds.height,
        };
        let gutter_size = self.text_size.unwrap_or_else(|| renderer.default_size());
        let mut gutter_cache = state.gutter_cache.borrow_mut();
        gutter_cache.prepare(font, gutter_size, self.line_height);
        let mut first_visible = None;
        let mut last_visible = 0;
        let mut previous = None;
        let mut number_color = style.value;
        number_color.a *= 0.48;
        for run in internal.editor.buffer().layout_runs() {
            if previous == Some(run.line_i) {
                continue;
            }
            previous = Some(run.line_i);
            first_visible.get_or_insert(run.line_i);
            last_visible = run.line_i;
            let paragraph =
                gutter_cache.get_or_insert(run.line_i, font, gutter_size, self.line_height);
            renderer.fill_paragraph(
                paragraph,
                Point::new(
                    gutter_right - text::Paragraph::min_width(paragraph),
                    text_bounds.y + run.line_top,
                ),
                number_color,
                gutter_clip,
            );
        }
        if let Some(first) = first_visible {
            gutter_cache.trim(first, last_visible);
        }
        drop(gutter_cache);
        drop(internal);
        let geometry = self.scroll_geometry(bounds);
        let vertical = geometry.scrollable.then_some(geometry.thumb);
        let horizontal = geometry.horizontal.map(|scroll| scroll.thumb);
        if vertical.is_some() || horizontal.is_some() {
            let theme = resolve_cosmic_theme(theme);
            for thumb in vertical.into_iter().chain(horizontal) {
                scrollable::draw_scroller(renderer, theme.as_ref(), thumb);
            }
        }
    }

    fn mouse_interaction(
        &self,
        tree: &widget::Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        let is_disabled = self.on_edit.is_none();
        let state = tree
            .state
            .downcast_ref::<State<Highlighter, Theme, Renderer::Paragraph>>();
        if state.scrollbar_grab.is_some() || state.horizontal_grab.is_some() {
            return mouse::Interaction::Scroller;
        }
        let Some(point) = cursor.position().filter(|point| _viewport.contains(*point)) else {
            return mouse::Interaction::default();
        };
        // The rails lie in the padding around the text.
        if !cursor.is_over(layout.bounds().shrink(self.text_padding())) {
            return if !is_disabled && self.scroll_geometry(layout.bounds()).over_thumb(point) {
                mouse::Interaction::Scroller
            } else {
                mouse::Interaction::default()
            };
        }
        if cursor.is_over(layout.bounds()) {
            if is_disabled {
                mouse::Interaction::NotAllowed
            } else {
                mouse::Interaction::Text
            }
        } else {
            mouse::Interaction::default()
        }
    }

    fn operate(
        &mut self,
        tree: &mut widget::Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        let state = tree
            .state
            .downcast_mut::<State<Highlighter, Theme, Renderer::Paragraph>>();

        operation.focusable(self.id.as_ref(), layout.bounds(), state);
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut widget::Tree,
        layout: Layout<'b>,
        _renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let internal = self.content.0.borrow();
        let point = if let Some(at) = self.popup_at {
            use cosmic::iced::advanced::graphics::text::cosmic_text;
            internal.editor.buffer().layout_runs().find_map(|run| {
                if run.line_i != at.line {
                    return None;
                }
                let cursor = cosmic_text::Cursor::new(run.line_i, at.column);
                run.cursor_position(&cursor)
                    .map(|x| Point::new(x, run.line_top))
            })
        } else {
            internal.caret_position()
        }?;
        let origin = layout.bounds().shrink(self.text_padding()).position();
        let anchor = origin + Vector::new(point.x + internal.horizontal_translation(), point.y);
        // Workspace layouts are in content space during the overlay pass;
        // the camera translation places their anchors in the screen-space viewport.
        let anchor = anchor + translation;
        if !viewport.contains(anchor) {
            return None;
        }
        let height = self
            .line_height
            .to_absolute(self.text_size.unwrap_or(Pixels(13.0)))
            .0;
        let popup = self.popup.as_mut()?;
        Some(overlay::Element::new(Box::new(EditorPopup {
            content: popup,
            tree: &mut tree.children[0],
            bounds: &mut tree
                .state
                .downcast_mut::<State<Highlighter, Theme, Renderer::Paragraph>>()
                .popup_bounds,
            anchor: Rectangle::new(anchor, Size::new(1.0, height)),
            translation,
        })))
    }

    fn id(&self) -> Option<widget::Id> {
        self.id.clone()
    }
    fn set_id(&mut self, id: widget::Id) {
        self.id = Some(id);
    }

    /// A multi-line text field with the name and description the shell
    /// gave it, published under the editor's [`id`](TextEditor::id) so the
    /// window reports it as the focus while the editor holds the keyboard.
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        _tree: &widget::Tree,
        _cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        use iced_accessibility::accesskit::{Action as A11yAction, Node, Rect, Role};
        let Some(id) = &self.id else {
            return iced_accessibility::A11yTree::default();
        };
        let bounds = layout.bounds() - layout.virtual_offset();
        let mut node = Node::new(Role::MultilineTextInput);
        node.add_action(A11yAction::Focus);
        node.set_bounds(Rect::new(
            f64::from(bounds.x),
            f64::from(bounds.y),
            f64::from(bounds.x + bounds.width),
            f64::from(bounds.y + bounds.height),
        ));
        if let Some(name) = &self.name {
            node.set_label(name.as_str());
        }
        if let Some(description) = &self.description {
            node.set_description(description.as_str());
        }
        if self.on_edit.is_none() {
            node.set_read_only();
        }
        iced_accessibility::A11yTree::leaf(node, id.clone())
    }
}

struct EditorPopup<'a, 'b, Message, Theme, Renderer> {
    content: &'a mut Element<'b, Message, Theme, Renderer>,
    tree: &'a mut widget::Tree,
    anchor: Rectangle,
    /// Screen space less the editor's own: [`State::popup_bounds`] is kept
    /// in the space the editor's cursor arrives in.
    translation: Vector,
    bounds: &'a mut Option<Rectangle>,
}

impl<Message, Theme, Renderer> overlay::Overlay<Message, Theme, Renderer>
    for EditorPopup<'_, '_, Message, Theme, Renderer>
where
    Renderer: cosmic::iced::advanced::Renderer,
{
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> layout::Node {
        let node = self.content.as_widget_mut().layout(
            self.tree,
            renderer,
            &layout::Limits::new(Size::ZERO, bounds),
        );
        let size = node.size();
        let x = self
            .anchor
            .x
            .clamp(0.0, (bounds.width - size.width).max(0.0));
        let below = self.anchor.y + self.anchor.height + 4.0;
        let y = if below + size.height <= bounds.height {
            below
        } else {
            self.anchor.y - size.height - 4.0
        };
        let position = Point::new(x, y.clamp(0.0, (bounds.height - size.height).max(0.0)));
        // The pointer crosses the gap between the anchor's line and the popup
        // on its way to the popup's controls. Over that gap it reads the next
        // line's text, which would end the hover and close the popup before
        // the pointer reached it, so the gap counts as the popup's.
        let popup = Rectangle::new(position, size);
        let line_bottom = self.anchor.y + self.anchor.height;
        let (top, bottom) = if position.y >= line_bottom {
            (line_bottom, position.y)
        } else {
            let popup_bottom = position.y + size.height;
            (popup_bottom.min(self.anchor.y), self.anchor.y)
        };
        let gap = Rectangle::new(
            Point::new(position.x, top),
            Size::new(size.width, (bottom - top).max(0.0)),
        );
        *self.bounds = Some(popup.union(&gap) - self.translation);
        node.move_to(position)
    }
    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) {
        self.content.as_widget().draw(
            self.tree,
            renderer,
            theme,
            style,
            layout,
            cursor,
            &layout.bounds(),
        );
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
        self.content.as_widget_mut().update(
            self.tree,
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            &layout.bounds(),
        );
    }
    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            self.tree,
            layout,
            cursor,
            &layout.bounds(),
            renderer,
        )
    }
    fn operate(
        &mut self,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(self.tree, layout, renderer, operation);
    }
}

impl<'a, Highlighter, Message, Theme, Renderer>
    From<TextEditor<'a, Highlighter, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Highlighter: text::Highlighter,
    Message: 'a,
    Theme: Catalog + Clone + PartialEq + 'static,
    Renderer: text::Renderer<Font = cosmic::iced::Font, Editor = NativeEditor>,
{
    fn from(text_editor: TextEditor<'a, Highlighter, Message, Theme, Renderer>) -> Self {
        Self::new(text_editor)
    }
}

enum Update<Message> {
    Click(mouse::Click),
    Drag(Point),
    Release,
    /// Middle click: move the caret there, then insert the primary selection.
    PastePrimary(Point),
    Scroll {
        /// Vertical movement, in document lines.
        lines: f32,
        /// Horizontal movement, in logical pixels.
        horizontal: f32,
        /// Whether `horizontal` was produced by redirecting the wheel's
        /// vertical delta rather than by a real horizontal one.
        ///
        /// The handler needs this because only it knows the geometry: a
        /// redirected gesture that the horizontal axis cannot absorb - a
        /// wrapped buffer, or a file whose longest line already fits the
        /// viewport - has to fall back to scrolling vertically, or holding
        /// Shift would appear to freeze the wheel.
        redirected: bool,
    },
    InputMethod(Ime),
    Binding(Binding<Message>),
}

enum Ime {
    Toggle(bool),
    Preedit {
        content: String,
        selection: Option<ops::Range<usize>>,
    },
    Commit(String),
}

impl<Message> Update<Message> {
    fn from_event<H: Highlighter, Theme, Paragraph>(
        event: &Event,
        state: &State<H, Theme, Paragraph>,
        bounds: Rectangle,
        padding: Padding,
        cursor: mouse::Cursor,
        key_binding: Option<&dyn Fn(KeyPress) -> Option<Binding<Message>>>,
    ) -> Option<Self> {
        let binding = |binding| Some(Update::Binding(binding));

        match event {
            Event::Mouse(event) => match event {
                mouse::Event::ButtonPressed(mouse::Button::Left) => {
                    if let Some(cursor_position) = cursor.position_in(bounds) {
                        let cursor_position =
                            cursor_position - Vector::new(padding.left, padding.top);

                        let click = mouse::Click::new(
                            cursor_position,
                            mouse::Button::Left,
                            state.last_click,
                        );

                        Some(Update::Click(click))
                    } else if state.focus.is_some() {
                        binding(Binding::Unfocus)
                    } else {
                        None
                    }
                }
                mouse::Event::ButtonReleased(mouse::Button::Left) => Some(Update::Release),
                mouse::Event::ButtonPressed(mouse::Button::Middle) => cursor
                    .position_in(bounds)
                    .map(|position| position - Vector::new(padding.left, padding.top))
                    .map(Update::PastePrimary),
                mouse::Event::CursorMoved { .. } => match state.drag_click {
                    Some(mouse::click::Kind::Single) => {
                        let cursor_position =
                            cursor.position_in(bounds)? - Vector::new(padding.left, padding.top);

                        Some(Update::Drag(cursor_position))
                    }
                    _ => None,
                },
                mouse::Event::WheelScrolled { delta } if cursor.is_over(bounds) => {
                    // The horizontal axis is in pixels because that is what the
                    // canvas offset is; the factors are iced's own, so a wheel
                    // notch pans this editor as far as it pans any other
                    // scrollable in the shell.
                    //
                    // Shift routes the wheel's vertical delta onto the
                    // horizontal axis, which is the convention every native
                    // scrollable in the shell already follows and the only way
                    // a wheel that reports nothing but `y` can follow a long
                    // unwrapped line. Only one axis is ever taken, because
                    // `interaction::wheel_as_horizontal` established that
                    // picking an axis is the only safe projection: summing the
                    // two components cancels an opposite-sign diagonal exactly,
                    // discarding the gesture. The axis is chosen by magnitude
                    // rather than by `x == 0`, because a high-resolution
                    // trackpad reports a small nonzero `x` on a two-finger drag
                    // that is plainly vertical, and testing for exact zero
                    // would hand the whole gesture to that jitter.
                    //
                    // Both axes are negated because a positive wheel delta asks
                    // for the content to move right or down, which moves the
                    // viewport the opposite way.
                    //
                    // `lines` stays the plain vertical delta in every case. The
                    // handler suppresses it only once it has confirmed the
                    // horizontal axis absorbed the gesture, so a redirect that
                    // had nowhere to go still scrolls.
                    let shift = state.modifiers.shift();
                    let redirect = move |x: f32, y: f32| shift && y.abs() > x.abs();
                    let pan = move |x: f32, y: f32| -if redirect(x, y) { y } else { x };
                    Some(match *delta {
                        mouse::ScrollDelta::Lines { x, y } => Update::Scroll {
                            lines: if y == 0.0 {
                                0.0
                            } else {
                                y.signum() * -(y.abs() * 4.0).max(1.0)
                            },
                            horizontal: pan(x, y) * 60.0,
                            redirected: redirect(x, y),
                        },
                        mouse::ScrollDelta::Pixels { x, y } => Update::Scroll {
                            lines: -y / 4.0,
                            horizontal: pan(x, y),
                            redirected: redirect(x, y),
                        },
                    })
                }
                _ => None,
            },
            Event::InputMethod(event) => match event {
                input_method::Event::Opened | input_method::Event::Closed => Some(
                    Update::InputMethod(Ime::Toggle(matches!(event, input_method::Event::Opened))),
                ),
                input_method::Event::Preedit(content, selection) if state.focus.is_some() => {
                    Some(Update::InputMethod(Ime::Preedit {
                        content: content.clone(),
                        selection: selection.clone(),
                    }))
                }
                input_method::Event::Commit(content) if state.focus.is_some() => {
                    Some(Update::InputMethod(Ime::Commit(content.clone())))
                }
                _ => None,
            },
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                modified_key,
                physical_key,
                modifiers,
                text,
                repeat,
                ..
            }) => {
                let status = if state.focus.is_some() {
                    Status::Focused {
                        is_hovered: cursor.is_over(bounds),
                    }
                } else {
                    Status::Active
                };

                let key_press = KeyPress {
                    key: key.clone(),
                    modified_key: modified_key.clone(),
                    physical_key: *physical_key,
                    modifiers: *modifiers,
                    text: text.clone(),
                    status,
                    repeat: *repeat,
                    composing: state
                        .preedit
                        .as_ref()
                        .is_some_and(|preedit| !preedit.content.is_empty()),
                };

                if let Some(key_binding) = key_binding {
                    key_binding(key_press)
                } else {
                    Binding::from_key_press(key_press)
                }
                .map(Self::Binding)
            }
            _ => None,
        }
    }
}

/// The editor's bars, as a `Scrollable`'s: each thumb lies in the middle of
/// its rail, and the whole rail grabs it.
#[derive(Debug, Clone, Copy)]
struct ScrollGeometry {
    track: Rectangle,
    thumb: Rectangle,
    visible: f32,
    scrollable: bool,
    /// The horizontal pair, present only while the measured canvas is wider
    /// than the viewport.
    horizontal: Option<HorizontalScroll>,
}

/// A horizontal track, its thumb, and the offset range the thumb spans.
#[derive(Debug, Clone, Copy)]
struct HorizontalScroll {
    track: Rectangle,
    thumb: Rectangle,
    maximum: f32,
}

impl HorizontalScroll {
    /// The canvas offset a thumb grabbed at `grab` represents when the pointer
    /// is at `x`.
    fn offset_at(self, x: f32, grab: f32) -> f32 {
        let travel = self.track.width - self.thumb.width;
        if travel > 0.0 {
            ((x - self.track.x - grab) / travel).clamp(0.0, 1.0) * self.maximum
        } else {
            0.0
        }
    }
}

impl ScrollGeometry {
    /// Whether `point` is beside a thumb in its rail, where a press grabs it.
    fn over_thumb(&self, point: Point) -> bool {
        let vertical = self.scrollable
            && self.track.contains(point)
            && (self.thumb.y..self.thumb.y + self.thumb.height).contains(&point.y);
        vertical
            || self.horizontal.is_some_and(|scroll| {
                scroll.track.contains(point)
                    && (scroll.thumb.x..scroll.thumb.x + scroll.thumb.width).contains(&point.x)
            })
    }

    fn new(
        bounds: Rectangle,
        text: Rectangle,
        total: f32,
        first: f32,
        visible: f32,
        canvas_width: f32,
        offset: f32,
    ) -> Self {
        let track = Rectangle {
            x: bounds.x + bounds.width - crate::design::SCROLLBAR_GUTTER,
            y: text.y,
            width: crate::design::SCROLLBAR_GUTTER,
            height: text.height.max(0.0),
        };
        let height = scrollable::scroller_length(track.height, visible / total).min(track.height);
        let maximum = (total - visible).max(0.0);
        let fraction = if maximum > 0.0 {
            (first / maximum).clamp(0.0, 1.0)
        } else {
            0.0
        };
        Self {
            track,
            thumb: Rectangle {
                x: track.x + crate::design::SCROLLBAR_MARGIN,
                y: track.y + (track.height - height) * fraction,
                width: crate::design::SCROLLBAR_THUMB_WIDTH,
                height,
            },
            visible,
            scrollable: maximum > 0.0,
            horizontal: Self::horizontal(bounds, text, canvas_width, offset),
        }
    }

    fn horizontal(
        bounds: Rectangle,
        text: Rectangle,
        canvas_width: f32,
        offset: f32,
    ) -> Option<HorizontalScroll> {
        let maximum = canvas_width - text.width;
        if maximum <= 0.0 || text.width <= 0.0 {
            return None;
        }
        let track = Rectangle {
            x: text.x,
            y: bounds.y + bounds.height - crate::design::SCROLLBAR_GUTTER,
            width: text.width,
            height: crate::design::SCROLLBAR_GUTTER,
        };
        let width = scrollable::scroller_length(track.width, text.width / canvas_width);
        let fraction = (offset / maximum).clamp(0.0, 1.0);
        Some(HorizontalScroll {
            track,
            thumb: Rectangle {
                x: track.x + (track.width - width) * fraction,
                y: track.y + crate::design::SCROLLBAR_MARGIN,
                width,
                height: crate::design::SCROLLBAR_THUMB_WIDTH,
            },
            maximum,
        })
    }

    fn fraction_at(self, y: f32, grab: f32) -> f32 {
        let travel = self.track.height - self.thumb.height;
        if travel > 0.0 {
            ((y - self.track.y - grab) / travel).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

/// Borrows `theme` directly when it is `cosmic::Theme` (zero lock, zero
/// clone), falling back to the active process theme only for custom generic
/// `Theme` implementations.
fn resolve_cosmic_theme<'a, Theme: 'static>(theme: &'a Theme) -> Cow<'a, cosmic::Theme> {
    if let Some(cosmic) = (theme as &dyn std::any::Any).downcast_ref::<cosmic::Theme>() {
        Cow::Borrowed(cosmic)
    } else {
        Cow::Owned(cosmic::theme::active())
    }
}

/// Emits coalesced find-match highlight quads for one visible layout run.
///
/// Lines without any overlapping match return in O(log M) without touching
/// individual glyphs. On matching lines, contiguous glyphs sharing the same
/// current-match state merge into one quad per match run.
fn emit_find_match_quads(
    run: &cosmic::iced::advanced::graphics::text::cosmic_text::LayoutRun<'_>,
    matches: &MatchIndex,
    current_match: usize,
    text_bounds: Rectangle,
    horizontal_x: f32,
    mut emit: impl FnMut(Rectangle, bool),
) {
    if run.glyphs.is_empty() {
        return;
    }
    let (_, line_matches) = matches.visible(run.line_i, 0, run.text.len());
    if line_matches.len() == 0 {
        return;
    }
    let mut pending: Option<(Rectangle, bool)> = None;
    for glyph in run.glyphs {
        let rect = Rectangle::new(
            Point::new(
                text_bounds.x + horizontal_x + glyph.x,
                text_bounds.y + run.line_top,
            ),
            Size::new(glyph.w, run.line_height),
        );
        let Some(bounds) = text_bounds.intersection(&rect) else {
            if let Some((quad, current)) = pending.take() {
                emit(quad, current);
            }
            continue;
        };
        // Seek by the actual glyph's source bytes, including bidi and
        // ligatures. Match density outside this glyph cannot multiply its
        // paint work or create one quad per hit.
        let (first, overlapping) = matches.visible(run.line_i, glyph.start, glyph.end);
        if overlapping.len() == 0 {
            if let Some((quad, current)) = pending.take() {
                emit(quad, current);
            }
            continue;
        }
        let current = current_match >= first && current_match - first < overlapping.len();
        if let Some((quad, pending_current)) = &mut pending {
            let pending_right = quad.x + quad.width;
            // Coalesce contiguous glyphs sharing the same highlight state into
            // a single quad, allowing tiny float-rounding tolerance without
            // bridging real horizontal gaps.
            if *pending_current == current
                && quad.y == bounds.y
                && quad.height == bounds.height
                && bounds.x >= quad.x
                && bounds.x <= pending_right + 0.5
            {
                let right = pending_right.max(bounds.x + bounds.width);
                quad.width = right - quad.x;
                continue;
            }
            let (quad, current) = pending.take().expect("checked Some");
            emit(quad, current);
        }
        pending = Some((bounds, current));
    }
    if let Some((quad, current)) = pending {
        emit(quad, current);
    }
}

/// Whether `theme` differs from the one the buffer was last highlighted
/// against, remembering it when it does.
///
/// The highlights' formats are resolved from the theme and stored in the
/// buffer, so they are formatted again whenever anything they could have read
/// changes. A theme's name is not enough: a system theme keeps it when its
/// accent or another colour changes. Comparing the theme costs a few hundred
/// colour comparisons a frame, which is nothing beside shaping the text.
fn theme_changed<Theme: Clone + PartialEq>(last: &RefCell<Option<Theme>>, theme: &Theme) -> bool {
    let mut last = last.borrow_mut();
    if last.as_ref() == Some(theme) {
        return false;
    }
    *last = Some(theme.clone());
    true
}

#[cfg(test)]
#[path = "editor_widget/tests.rs"]
mod tests;
