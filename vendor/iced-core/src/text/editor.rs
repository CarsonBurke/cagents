//! Edit text.
use crate::text::highlighter::{self, Highlighter};
use crate::text::{LineHeight, Wrapping};
use crate::{Pixels, Point, Rectangle, Size};

use std::borrow::Cow;
use std::sync::Arc;

/// A component that can be used by widgets to edit multi-line text.
pub trait Editor: Sized + Default {
    /// The font of the [`Editor`].
    type Font: Copy + PartialEq + Default;

    /// Creates a new [`Editor`] laid out with the given text.
    fn with_text(text: &str) -> Self;

    /// Returns true if the [`Editor`] has no contents.
    fn is_empty(&self) -> bool;

    /// Returns the current [`Cursor`] of the [`Editor`].
    fn cursor(&self) -> Cursor;

    /// Returns the span the current selection covers, as a [`Cursor`] whose
    /// `selection` is the end the reader is not moving, or the caret alone
    /// when nothing is selected.
    ///
    /// A word or line selection's [`Editor::cursor`] reports the points the
    /// reader clicked and dragged to, not the words or lines it covers; this
    /// reports the text an edit replaces. The default suits an editor whose
    /// selections are always plain ranges.
    fn selection_span(&self) -> Cursor {
        self.cursor()
    }

    /// Returns the current [`Selection`] of the [`Editor`].
    fn selection(&self) -> Selection;

    /// Returns the current selected text of the [`Editor`].
    fn copy(&self) -> Option<String>;

    /// Returns the text of the given line in the [`Editor`], if it exists.
    fn line(&self, index: usize) -> Option<Line<'_>>;

    /// Returns the amount of lines in the [`Editor`].
    fn line_count(&self) -> usize;

    /// Performs an [`Action`] on the [`Editor`].
    fn perform(&mut self, action: Action);

    /// Performs an edit and returns the native text operations in order.
    /// An editor without change tracking returns `None` after the edit.
    fn perform_edit(&mut self, edit: Edit) -> Option<Vec<EditChange>> {
        self.perform(Action::Edit(edit));
        None
    }

    /// Moves the cursor to the given position.
    fn move_to(&mut self, cursor: Cursor);

    /// Returns the current boundaries of the [`Editor`].
    fn bounds(&self) -> Size;

    /// Returns the minimum boundaries to fit the current contents of
    /// the [`Editor`].
    fn min_bounds(&self) -> Size;

    /// Updates the [`Editor`] with some new attributes.
    fn update(
        &mut self,
        new_bounds: Size,
        new_font: Self::Font,
        new_size: Pixels,
        new_line_height: LineHeight,
        new_wrapping: Wrapping,
        new_highlighter: &mut impl Highlighter,
    );

    /// Runs a text [`Highlighter`] in the [`Editor`].
    fn highlight<H: Highlighter>(
        &mut self,
        font: Self::Font,
        highlighter: &mut H,
        format_highlight: impl Fn(&H::Highlight) -> highlighter::Format<Self::Font>,
    );

    /// cagents: also lays out and draws the text within `above` of the top
    /// of the [`Editor`]'s bounds and `below` their bottom, so that scrolled
    /// text can continue into a margin around them, where it can also be
    /// clicked. Scrolling and the cursor still keep to the bounds.
    fn set_overscan(&mut self, _above: f32, _below: f32) {}

    /// cagents: how far the text continues past the top and the bottom of
    /// the [`Editor`]'s bounds, up to one line height at each end: what is
    /// scrolled out of view above them and what is left below them, whether
    /// or not an overscan draws any of it.
    fn overflow(&self) -> (f32, f32) {
        (0.0, 0.0)
    }

    /// cagents: the line the caret is on, relative to the [`Editor`]'s
    /// bounds, while nothing is selected and that line is drawn.
    fn caret(&self) -> Option<Rectangle> {
        None
    }

    /// cagents: lays every occurrence of each of `tokens`' texts out as one
    /// atomic box of its width in EM, like an inline replaced element, so a
    /// caller can draw something else over it with [`Self::inline_boxes`].
    /// The text stays the text: it is still selected, copied and edited as
    /// written, and its glyphs are drawn transparent. Applies to an editor
    /// without a [`Highlighter`], whose spans would replace the boxes.
    fn set_inline_boxes(&mut self, _tokens: &InlineTokens) {}

    /// cagents: the boxes [`Self::set_inline_boxes`] laid out on the lines
    /// drawn, as each one's line, its byte range in that line, and where
    /// it is relative to the [`Editor`]'s bounds.
    fn inline_boxes(&self) -> Vec<InlineBox> {
        Vec::new()
    }
}

/// cagents: texts an [`Editor`] lays out as atomic boxes, each with its
/// width in EM; see [`Editor::set_inline_boxes`].
pub type InlineTokens = std::sync::Arc<[(String, f32)]>;

/// cagents: one box an [`Editor`] laid out for an inline token.
#[derive(Debug, Clone, PartialEq)]
pub struct InlineBox {
    /// The line it is on.
    pub line: usize,
    /// Its byte range in that line.
    pub range: std::ops::Range<usize>,
    /// Where it is drawn, relative to the editor's bounds.
    pub bounds: Rectangle,
}

/// An interaction with an [`Editor`].
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Apply a [`Motion`].
    Move(Motion),
    /// Select text with a given [`Motion`].
    Select(Motion),
    /// Select the word at the current cursor.
    SelectWord,
    /// Select the line at the current cursor.
    SelectLine,
    /// Select the entire buffer.
    SelectAll,
    /// Clear the selection
    ClearSelection,
    /// Perform an [`Edit`].
    Edit(Edit),
    /// Click the [`Editor`] at the given [`Point`].
    Click(Point),
    /// Drag the mouse on the [`Editor`] to the given [`Point`].
    Drag(Point),
    /// Scroll the [`Editor`] a certain amount of lines.
    Scroll {
        /// The amount of lines to scroll.
        lines: i32,
    },
}

impl Action {
    /// Returns whether the [`Action`] is an editing action.
    pub fn is_edit(&self) -> bool {
        matches!(self, Self::Edit(_))
    }
}

/// An action that edits text.
#[derive(Debug, Clone, PartialEq)]
pub enum Edit {
    /// Insert the given character.
    Insert(char),
    /// Paste the given text.
    Paste(Arc<String>),
    /// Break the current line.
    Enter,
    /// Indent the current line.
    Indent,
    /// Unindent the current line.
    Unindent,
    /// Delete the previous character.
    Backspace,
    /// Delete the next character.
    Delete,
}

/// A cursor movement.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Motion {
    /// Move left.
    Left,
    /// Move right.
    Right,
    /// Move up.
    Up,
    /// Move down.
    Down,
    /// Move to the left boundary of a word.
    WordLeft,
    /// Move to the right boundary of a word.
    WordRight,
    /// Move backward by one word in logical text order (even on RTL lines).
    PreviousWord,
    /// Move forward by one word in logical text order (even on RTL lines).
    NextWord,
    /// Move to the start of the line.
    Home,
    /// Move to the end of the line.
    End,
    /// Move to the start of the previous window.
    PageUp,
    /// Move to the start of the next window.
    PageDown,
    /// Move to the start of the text.
    DocumentStart,
    /// Move to the end of the text.
    DocumentEnd,
}

impl Motion {
    /// Widens the [`Motion`], if possible.
    pub fn widen(self) -> Self {
        match self {
            Self::Left => Self::WordLeft,
            Self::Right => Self::WordRight,
            Self::Home => Self::DocumentStart,
            Self::End => Self::DocumentEnd,
            _ => self,
        }
    }

    /// Returns the [`Direction`] of the [`Motion`].
    pub fn direction(&self) -> Direction {
        match self {
            Self::Left
            | Self::Up
            | Self::WordLeft
            | Self::PreviousWord
            | Self::Home
            | Self::PageUp
            | Self::DocumentStart => Direction::Left,
            Self::Right
            | Self::Down
            | Self::WordRight
            | Self::NextWord
            | Self::End
            | Self::PageDown
            | Self::DocumentEnd => Direction::Right,
        }
    }
}

/// A direction in some text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// <-
    Left,
    /// ->
    Right,
}

/// The cursor of an [`Editor`].
#[derive(Debug, Clone)]
pub enum Selection {
    /// Cursor without a selection
    Caret(Point),

    /// Cursor selecting a range of text
    Range(Vec<Rectangle>),
}

/// The range of an [`Editor`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cursor {
    /// The cursor position.
    pub position: Position,

    /// The selection position, if any.
    pub selection: Option<Position>,
}

/// A cursor position in an [`Editor`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Position {
    /// The line of text.
    pub line: usize,
    /// The column in the line.
    pub column: usize,
}

/// One insertion or deletion as applied by the editor.
#[derive(Debug)]
pub struct EditChange {
    /// Where the operation started, in native line and byte coordinates.
    pub start: Position,
    /// The text inserted or removed.
    pub text: String,
    /// Byte offsets immediately after native line endings in the text.
    pub breaks: Vec<usize>,
    /// Whether the text was inserted.
    pub insert: bool,
}

/// A line of an [`Editor`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Line<'a> {
    /// The raw text of the [`Line`].
    pub text: Cow<'a, str>,
    /// The line ending of the [`Line`].
    pub ending: LineEnding,
}

/// The line ending of a [`Line`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LineEnding {
    /// Use `\n` for line ending (POSIX-style)
    #[default]
    Lf,
    /// Use `\r\n` for line ending (Windows-style)
    CrLf,
    /// Use `\r` for line ending (many legacy systems)
    Cr,
    /// Use `\n\r` for line ending (some legacy systems)
    LfCr,
    /// No line ending
    None,
}

impl LineEnding {
    /// Gets the string representation of the [`LineEnding`].
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
            Self::Cr => "\r",
            Self::LfCr => "\n\r",
            Self::None => "",
        }
    }
}
