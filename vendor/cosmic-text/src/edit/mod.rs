use alloc::sync::Arc;
#[cfg(not(feature = "std"))]
use alloc::{string::String, vec::Vec};
use core::cmp;
use unicode_segmentation::UnicodeSegmentation;

use crate::{AttrsList, BorrowedWithFontSystem, Buffer, Cursor, FontSystem, Motion};

pub use self::editor::*;
mod editor;

#[cfg(feature = "syntect")]
pub use self::syntect::*;
#[cfg(feature = "syntect")]
mod syntect;

#[cfg(feature = "vi")]
pub use self::vi::*;
#[cfg(feature = "vi")]
mod vi;

/// An action to perform on an [`Editor`]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    /// Move the cursor with some motion
    Motion(Motion),
    /// Escape, clears selection
    Escape,
    /// Insert character at cursor
    Insert(char),
    /// Create new line
    Enter,
    /// Delete text behind cursor
    Backspace,
    /// Delete text in front of cursor
    Delete,
    // Indent text (typically Tab)
    Indent,
    // Unindent text (typically Shift+Tab)
    Unindent,
    /// Mouse click at specified position
    Click {
        x: i32,
        y: i32,
    },
    /// Mouse double click at specified position
    DoubleClick {
        x: i32,
        y: i32,
    },
    /// Mouse triple click at specified position
    TripleClick {
        x: i32,
        y: i32,
    },
    /// Mouse drag to specified position
    Drag {
        x: i32,
        y: i32,
    },
    /// Scroll specified number of pixels
    Scroll {
        pixels: f32,
    },
}

#[derive(Debug)]
pub enum BufferRef<'buffer> {
    Owned(Buffer),
    Borrowed(&'buffer mut Buffer),
    Arc(Arc<Buffer>),
}

impl Clone for BufferRef<'_> {
    fn clone(&self) -> Self {
        match self {
            Self::Owned(buffer) => Self::Owned(buffer.clone()),
            Self::Borrowed(buffer) => Self::Owned((*buffer).clone()),
            Self::Arc(buffer) => Self::Arc(buffer.clone()),
        }
    }
}

impl From<Buffer> for BufferRef<'_> {
    fn from(buffer: Buffer) -> Self {
        Self::Owned(buffer)
    }
}

impl<'buffer> From<&'buffer mut Buffer> for BufferRef<'buffer> {
    fn from(buffer: &'buffer mut Buffer) -> Self {
        Self::Borrowed(buffer)
    }
}

impl From<Arc<Buffer>> for BufferRef<'_> {
    fn from(arc: Arc<Buffer>) -> Self {
        Self::Arc(arc)
    }
}

/// A unique change to an editor
#[derive(Clone, Debug)]
pub struct ChangeItem {
    /// Cursor indicating start of change
    pub start: Cursor,
    /// Cursor indicating end of change
    pub end: Cursor,
    /// Text to be inserted or deleted
    pub text: String,
    /// Byte offsets immediately after native line endings in the changed text.
    pub breaks: Vec<usize>,
    /// Insert if true, delete if false
    pub insert: bool,
}

impl ChangeItem {
    // Reverse change item (in place)
    pub fn reverse(&mut self) {
        self.insert = !self.insert;
    }
}

/// A set of change items grouped into one logical change
#[derive(Clone, Debug, Default)]
pub struct Change {
    /// Change items grouped into one change
    pub items: Vec<ChangeItem>,
}

impl Change {
    // Reverse change (in place)
    pub fn reverse(&mut self) {
        self.items.reverse();
        for item in &mut self.items {
            item.reverse();
        }
    }
}

/// Selection mode
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Selection {
    /// No selection
    None,
    /// Normal selection
    Normal(Cursor),
    /// Select by lines
    Line(Cursor),
    /// Select by words
    Word(Cursor),
    //TODO: Select block
}

/// Whether a word of `text` starts at `index`, and whether one ends there.
fn word_edges(text: &str, index: usize) -> (bool, bool) {
    text.unicode_word_indices()
        .take_while(|&(start, _)| start <= index)
        .fold((false, false), |(starts, ends), (start, word)| {
            (
                starts || start == index,
                ends || start + word.len() == index,
            )
        })
}

/// Where a word selection made at `index` of the line `text` starts.
///
/// The index stays where a word starts there and none ends. Otherwise this is
/// the start of the word it is in or after.
pub fn word_selection_start(text: &str, index: usize) -> usize {
    if word_edges(text, index) == (true, false) {
        return index;
    }
    text.unicode_word_indices()
        .rev()
        .map(|(i, _)| i)
        .find(|&i| i < index)
        .unwrap_or(0)
}

/// Where a word selection made at `index` of the line `text` ends: see
/// [`word_selection_start`].
pub fn word_selection_end(text: &str, index: usize) -> usize {
    if word_edges(text, index) == (false, true) {
        return index;
    }
    text.unicode_word_indices()
        .map(|(i, word)| i + word.len())
        .find(|&i| i > index)
        .unwrap_or(text.len())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WordRunKind {
    Space,
    Word,
    Punct,
}

fn classify_word_segment(segment: &str) -> WordRunKind {
    if segment.chars().all(char::is_whitespace) {
        WordRunKind::Space
    } else if segment.chars().any(char::is_alphanumeric) {
        WordRunKind::Word
    } else {
        WordRunKind::Punct
    }
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn line_slice_around(text: &str, index: usize) -> (usize, usize) {
    let bytes = text.as_bytes();
    let mut start = index;
    while start > 0 && !matches!(bytes[start - 1], b'\n' | b'\r') {
        start -= 1;
    }
    let mut end = index;
    while end < bytes.len() && !matches!(bytes[end], b'\n' | b'\r') {
        end += 1;
    }
    (start, end)
}

fn word_runs(line: &str) -> Vec<(usize, usize, WordRunKind)> {
    let mut runs: Vec<(usize, usize, WordRunKind)> = Vec::new();
    for (start, segment) in line.split_word_bound_indices() {
        let end = start + segment.len();
        let kind = classify_word_segment(segment);
        if matches!(kind, WordRunKind::Space | WordRunKind::Punct) {
            if let Some((_, last_end, last_kind)) = runs.last_mut() {
                if *last_kind == kind {
                    *last_end = end;
                    continue;
                }
            }
        }
        runs.push((start, end, kind));
    }
    runs
}

/// Where a word step backward from byte `index` in `text` lands.
///
/// Within a line, this skips any horizontal whitespace immediately before
/// `index`, then crosses one UAX #29 word or one contiguous run of
/// punctuation/symbols. When `text` holds multiple lines, a step never
/// crosses a line break except when `index` is immediately after one, in
/// which case it steps over that single break.
#[must_use]
pub fn previous_word_boundary(text: &str, index: usize) -> usize {
    let index = floor_char_boundary(text, index);
    if index == 0 {
        return 0;
    }
    let bytes = text.as_bytes();
    if bytes[index - 1] == b'\n' {
        return if index >= 2 && bytes[index - 2] == b'\r' {
            index - 2
        } else {
            index - 1
        };
    }
    if bytes[index - 1] == b'\r' {
        return index - 1;
    }
    let (line_start, line_end) = line_slice_around(text, index);
    let rel = index - line_start;
    let runs = word_runs(&text[line_start..line_end]);
    let mut iter = runs.into_iter().filter(|(start, _, _)| *start < rel).rev();
    let Some((start, _, kind)) = iter.next() else {
        return line_start;
    };
    if kind != WordRunKind::Space {
        return line_start + start;
    }
    match iter.next() {
        Some((prev_start, _, _)) => line_start + prev_start,
        None => line_start,
    }
}

/// Where a word step forward from byte `index` in `text` lands.
///
/// Mirror of [`previous_word_boundary`].
#[must_use]
pub fn next_word_boundary(text: &str, index: usize) -> usize {
    let index = floor_char_boundary(text, index);
    if index >= text.len() {
        return text.len();
    }
    let bytes = text.as_bytes();
    if bytes[index] == b'\r' {
        return if index + 1 < bytes.len() && bytes[index + 1] == b'\n' {
            index + 2
        } else {
            index + 1
        };
    }
    if bytes[index] == b'\n' {
        return index + 1;
    }
    let (line_start, line_end) = line_slice_around(text, index);
    let rel = index - line_start;
    let runs = word_runs(&text[line_start..line_end]);
    let mut iter = runs.into_iter().filter(|(_, end, _)| *end > rel);
    let Some((_, end, kind)) = iter.next() else {
        return line_end;
    };
    if kind != WordRunKind::Space {
        return line_start + end;
    }
    match iter.next() {
        Some((_, next_end, _)) => line_start + next_end,
        None => line_end,
    }
}

#[cfg(test)]
mod word_boundary_tests {
    use super::{next_word_boundary, previous_word_boundary};

    #[test]
    fn word_boundaries_handle_punctuation_spaces_multiline_and_rtl() {
        // Trailing and internal spaces: skip horizontal whitespace then cross one run.
        assert_eq!(previous_word_boundary("hello   ", 8), 0);
        assert_eq!(previous_word_boundary("hello   world", 8), 0);
        assert_eq!(previous_word_boundary("hello   world", 13), 8);
        assert_eq!(previous_word_boundary("   ", 3), 0);
        assert_eq!(next_word_boundary("   hello", 0), 8);
        assert_eq!(next_word_boundary("hello   world", 5), 13);
        assert_eq!(next_word_boundary("hello   ", 5), 8);

        // Punctuation stops separately from words, and contiguous punctuation groups together.
        assert_eq!(previous_word_boundary("hello, world!", 13), 12);
        assert_eq!(previous_word_boundary("hello, world!", 12), 7);
        assert_eq!(previous_word_boundary("hello, world!", 7), 5);
        assert_eq!(previous_word_boundary("hello, world!", 5), 0);
        assert_eq!(previous_word_boundary("foo -> ", 7), 4);
        assert_eq!(previous_word_boundary("foo...", 6), 3);
        assert_eq!(previous_word_boundary("foo(bar)", 8), 7);
        assert_eq!(previous_word_boundary("foo(bar)", 7), 4);
        assert_eq!(previous_word_boundary("foo(bar)", 4), 3);
        assert_eq!(next_word_boundary("foo(bar)", 0), 3);
        assert_eq!(next_word_boundary("foo(bar)", 3), 4);
        assert_eq!(next_word_boundary("foo(bar)", 4), 7);
        assert_eq!(next_word_boundary("foo(bar)", 7), 8);
        assert_eq!(next_word_boundary("foo -> bar", 3), 6);
        assert_eq!(next_word_boundary("...foo", 0), 3);

        // Whole-line UAX #29 words stay intact from mid-word carets.
        assert_eq!(previous_word_boundary("can't", 4), 0);
        assert_eq!(next_word_boundary("can't", 2), 5);

        // Multiline strings stop at line breaks instead of crossing into another line.
        assert_eq!(previous_word_boundary("hello\n   world", 9), 6);
        assert_eq!(previous_word_boundary("hello\n   world", 6), 5);
        assert_eq!(previous_word_boundary("hello\r\nworld", 7), 5);
        assert_eq!(next_word_boundary("hello   \nworld", 5), 8);
        assert_eq!(next_word_boundary("hello   \nworld", 8), 9);
        assert_eq!(next_word_boundary("hello\r\nworld", 5), 7);

        // Edges and RTL text.
        assert_eq!(previous_word_boundary("hello", 0), 0);
        assert_eq!(next_word_boundary("hello", 5), 5);
        let rtl = "אחת שתים שלוש";
        let second = rtl.find("שתים").expect("second Hebrew word");
        let third = rtl.find("שלוש").expect("third Hebrew word");
        assert_eq!(previous_word_boundary(rtl, rtl.len()), third);
        assert_eq!(previous_word_boundary(rtl, third), second);
        assert_eq!(next_word_boundary(rtl, 0), "אחת".len());
    }
}

/// A trait to allow easy replacements of [`Editor`], like `SyntaxEditor`
pub trait Edit<'buffer> {
    /// Mutably borrows `self` together with an [`FontSystem`] for more convenient methods
    fn borrow_with<'font_system>(
        &'font_system mut self,
        font_system: &'font_system mut FontSystem,
    ) -> BorrowedWithFontSystem<'font_system, Self>
    where
        Self: Sized,
    {
        BorrowedWithFontSystem {
            inner: self,
            font_system,
        }
    }

    /// Get the internal [`BufferRef`]
    fn buffer_ref(&self) -> &BufferRef<'buffer>;

    /// Get the internal [`BufferRef`]
    fn buffer_ref_mut(&mut self) -> &mut BufferRef<'buffer>;

    /// Get the internal [`Buffer`]
    fn with_buffer<F: FnOnce(&Buffer) -> T, T>(&self, f: F) -> T {
        match self.buffer_ref() {
            BufferRef::Owned(buffer) => f(buffer),
            BufferRef::Borrowed(buffer) => f(buffer),
            BufferRef::Arc(buffer) => f(buffer),
        }
    }

    /// Get the internal [`Buffer`], mutably
    fn with_buffer_mut<F: FnOnce(&mut Buffer) -> T, T>(&mut self, f: F) -> T {
        match self.buffer_ref_mut() {
            BufferRef::Owned(buffer) => f(buffer),
            BufferRef::Borrowed(buffer) => f(buffer),
            BufferRef::Arc(buffer) => f(Arc::make_mut(buffer)),
        }
    }

    /// Get the [`Buffer`] redraw flag
    fn redraw(&self) -> bool {
        self.with_buffer(super::buffer::Buffer::redraw)
    }

    /// Set the [`Buffer`] redraw flag
    fn set_redraw(&mut self, redraw: bool) {
        self.with_buffer_mut(|buffer| buffer.set_redraw(redraw));
    }

    /// Get the current cursor
    fn cursor(&self) -> Cursor;

    /// Set the current cursor
    fn set_cursor(&mut self, cursor: Cursor);

    /// Get the current selection position
    fn selection(&self) -> Selection;

    /// Set the current selection position
    fn set_selection(&mut self, selection: Selection);

    /// Get the bounds of the current selection
    //TODO: will not work with Block select
    fn selection_bounds(&self) -> Option<(Cursor, Cursor)> {
        self.with_buffer(|buffer| {
            let cursor = self.cursor();
            match self.selection() {
                Selection::None => None,
                Selection::Normal(select) => match select.line.cmp(&cursor.line) {
                    cmp::Ordering::Greater => Some((cursor, select)),
                    cmp::Ordering::Less => Some((select, cursor)),
                    cmp::Ordering::Equal => {
                        /* select.line == cursor.line */
                        if select.index < cursor.index {
                            Some((select, cursor))
                        } else {
                            /* select.index >= cursor.index */
                            Some((cursor, select))
                        }
                    }
                },
                Selection::Line(select) => {
                    let start_line = cmp::min(select.line, cursor.line);
                    let end_line = cmp::max(select.line, cursor.line);
                    let end_index = buffer.lines[end_line].text().len();
                    Some((Cursor::new(start_line, 0), Cursor::new(end_line, end_index)))
                }
                Selection::Word(select) => {
                    let (mut start, mut end) = match select.line.cmp(&cursor.line) {
                        cmp::Ordering::Greater => (cursor, select),
                        cmp::Ordering::Less => (select, cursor),
                        cmp::Ordering::Equal => {
                            /* select.line == cursor.line */
                            if select.index < cursor.index {
                                (select, cursor)
                            } else {
                                /* select.index >= cursor.index */
                                (cursor, select)
                            }
                        }
                    };

                    start.index =
                        word_selection_start(buffer.lines[start.line].text(), start.index);
                    end.index = word_selection_end(buffer.lines[end.line].text(), end.index);

                    Some((start, end))
                }
            }
        })
    }

    /// Get the current automatic indentation setting
    fn auto_indent(&self) -> bool;

    /// Enable or disable automatic indentation
    fn set_auto_indent(&mut self, auto_indent: bool);

    /// Get the current tab width
    fn tab_width(&self) -> u16;

    /// Set the current tab width. A `tab_width` of 0 is not allowed, and will be ignored
    fn set_tab_width(&mut self, tab_width: u16);

    /// Shape lines until scroll, after adjusting scroll if the cursor moved
    fn shape_as_needed(&mut self, font_system: &mut FontSystem, prune: bool);

    /// Delete text starting at start Cursor and ending at end Cursor
    fn delete_range(&mut self, start: Cursor, end: Cursor);

    /// Insert text at specified cursor with specified `attrs_list`
    fn insert_at(&mut self, cursor: Cursor, data: &str, attrs_list: Option<AttrsList>) -> Cursor;

    /// Copy selection
    fn copy_selection(&self) -> Option<String>;

    /// Delete selection, adjusting cursor and returning true if there was a selection
    // Also used by backspace, delete, insert, and enter when there is a selection
    fn delete_selection(&mut self) -> bool;

    /// Insert a string at the current cursor or replacing the current selection with the given
    /// attributes, or with the previous character's attributes if None is given.
    fn insert_string(&mut self, data: &str, attrs_list: Option<AttrsList>) {
        self.delete_selection();
        let new_cursor = self.insert_at(self.cursor(), data, attrs_list);
        self.set_cursor(new_cursor);
    }

    /// Apply a change
    fn apply_change(&mut self, change: &Change) -> bool;

    /// Start collecting change
    fn start_change(&mut self);

    /// Get completed change
    fn finish_change(&mut self) -> Option<Change>;

    /// Perform an [Action] on the editor
    fn action(&mut self, font_system: &mut FontSystem, action: Action);

    /// Get X and Y position of the top left corner of the cursor
    fn cursor_position(&self) -> Option<(i32, i32)>;
}

impl<'buffer, E: Edit<'buffer>> BorrowedWithFontSystem<'_, E> {
    /// Get the internal [`Buffer`], mutably
    pub fn with_buffer_mut<F: FnOnce(&mut BorrowedWithFontSystem<Buffer>) -> T, T>(
        &mut self,
        f: F,
    ) -> T {
        self.inner.with_buffer_mut(|buffer| {
            let mut borrowed = BorrowedWithFontSystem {
                inner: buffer,
                font_system: self.font_system,
            };
            f(&mut borrowed)
        })
    }

    /// Set the current tab width. A `tab_width` of 0 is not allowed, and will be ignored
    pub fn set_tab_width(&mut self, tab_width: u16) {
        self.inner.set_tab_width(tab_width);
    }

    /// Shape lines until scroll, after adjusting scroll if the cursor moved
    pub fn shape_as_needed(&mut self, prune: bool) {
        self.inner.shape_as_needed(self.font_system, prune);
    }

    /// Perform an [Action] on the editor
    pub fn action(&mut self, action: Action) {
        self.inner.action(self.font_system, action);
    }
}
