//! Selecting in a document whose rows are drawn a screenful at a time.
//!
//! [`scope`](super::scope) selects what is mounted. A long document mounts
//! only the rows on screen, so its selection names rows of the [`Document`]
//! and the text of those that aren't drawn comes from there. The selection
//! lives in the document, which every [`rich`](super::rich) row reads as it is
//! drawn: a drag changes it and asks for a redraw, and no view is rebuilt.

use super::*;
use cosmic::iced::keyboard::key::Named;
use cosmic::iced::window;
use iced::advanced::widget::operation::{self, Focusable, Scrollable};
use std::rc::Rc;

/// Which of a row's texts. A document in two columns has two, and a selection
/// stays in the one it began in.
pub type Side = u8;

/// A place in the document: a byte of `row`'s text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct At {
    pub row: usize,
    pub byte: usize,
}

/// A selection, from where it began to where the caret is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub side: Side,
    pub anchor: At,
    pub head: At,
}

impl Selection {
    #[must_use]
    pub const fn caret(side: Side, at: At) -> Self {
        Self {
            side,
            anchor: at,
            head: at,
        }
    }

    /// The two ends, first one first.
    #[must_use]
    pub fn ends(&self) -> (At, At) {
        (self.anchor.min(self.head), self.anchor.max(self.head))
    }

    /// The rows it takes as whole lines. One whose first character isn't
    /// reached is left out.
    #[must_use]
    pub fn rows(&self) -> Range<usize> {
        let (start, end) = self.ends();
        let past = usize::from(end.byte > 0 || end.row == start.row);
        start.row..end.row + past
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

/// What a row draws of the selection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowMark {
    pub selected: Range<usize>,
    /// Whether the selection goes on past the row's end, which is drawn after
    /// its text so that a selected empty line shows.
    pub line_end: bool,
    pub caret: Option<usize>,
}

/// The rows a [`document`] selects in.
pub trait Document {
    fn rows(&self) -> usize;
    /// The text a copy takes of `row`, or `None` where `side` has no line.
    fn line(&self, side: Side, row: usize) -> Option<&str>;
    /// The next row drawn after or before `row`, past any that are folded.
    fn neighbour(&self, row: usize, forward: bool) -> Option<usize>;
    /// Where `row` is drawn from the top of the content, and its height.
    fn extent(&self, row: usize) -> (f32, f32);
    fn selection(&self) -> Option<Selection>;
    fn select(&self, selection: Option<Selection>);
    /// Whether the document has the keyboard, and so shows its caret.
    fn has_keyboard(&self) -> bool;
    fn set_keyboard(&self, held: bool);
    /// Whether the caret was moved from outside to a place the reader asked
    /// to see, answered once.
    fn take_reveal(&self) -> bool {
        false
    }
    /// How much of the end of `row`'s line lies under controls drawn over it.
    fn covered(&self, _side: Side, _row: usize) -> f32 {
        0.0
    }
    /// Whether the text has a caret that the keys move. Without one it is no
    /// Tab stop: the pointer selects, and the keys only copy.
    fn has_caret(&self) -> bool {
        true
    }

    /// The name of a drawn row's node to a screen reader.
    fn row_id(&self, side: Side, row: usize) -> Id;

    fn mark(&self, side: Side, row: usize) -> RowMark {
        let Some(selection) = self.selection().filter(|selection| selection.side == side) else {
            return RowMark::default();
        };
        let (start, end) = selection.ends();
        let caret = (selection.head.row == row && self.has_caret() && self.has_keyboard())
            .then_some(selection.head.byte);
        if row < start.row || row > end.row {
            return RowMark {
                caret,
                ..RowMark::default()
            };
        }
        let length = self.line(side, row).map_or(0, str::len);
        let from = if row == start.row { start.byte } else { 0 };
        let to = if row == end.row { end.byte } else { length };
        RowMark {
            selected: from.min(length)..to.min(length),
            line_end: row < end.row,
            caret: caret.map(|byte| byte.min(length)),
        }
    }

    /// Whether every row of `rows` is inside the selection, as a fold over
    /// them shows.
    fn covers(&self, rows: &Range<usize>) -> bool {
        self.selection().is_some_and(|selection| {
            let (start, end) = selection.ends();
            let last = At {
                row: rows.end.saturating_sub(1),
                byte: self
                    .line(selection.side, rows.end.saturating_sub(1))
                    .map_or(0, str::len),
            };
            start
                <= At {
                    row: rows.start,
                    byte: 0,
                }
                && end >= last
                && start != end
        })
    }

    /// The selected text, its lines joined by a line feed.
    fn selected_text(&self) -> Option<String> {
        selected_text_where(self, |_| true)
    }
}

/// The selected text of the rows `keep` keeps, its lines joined by a line
/// feed.
pub fn selected_text_where<D: Document + ?Sized>(
    document: &D,
    keep: impl Fn(usize) -> bool,
) -> Option<String> {
    let selection = document
        .selection()
        .filter(|selection| !selection.is_empty())?;
    let (start, end) = selection.ends();
    let mut text = String::new();
    let mut first = true;
    for row in start.row..=end.row.min(document.rows().saturating_sub(1)) {
        let Some(line) = document.line(selection.side, row).filter(|_| keep(row)) else {
            continue;
        };
        if !std::mem::take(&mut first) {
            text.push('\n');
        }
        let from = if row == start.row { start.byte } else { 0 };
        let to = if row == end.row { end.byte } else { line.len() };
        text.push_str(
            line.get(from.min(line.len())..to.min(line.len()))
                .unwrap_or(""),
        );
    }
    (!text.is_empty()).then_some(text)
}

impl<D: Document + ?Sized> Document for &D {
    fn rows(&self) -> usize {
        (**self).rows()
    }

    fn line(&self, side: Side, row: usize) -> Option<&str> {
        (**self).line(side, row)
    }

    fn neighbour(&self, row: usize, forward: bool) -> Option<usize> {
        (**self).neighbour(row, forward)
    }

    fn extent(&self, row: usize) -> (f32, f32) {
        (**self).extent(row)
    }

    fn selection(&self) -> Option<Selection> {
        (**self).selection()
    }

    fn select(&self, selection: Option<Selection>) {
        (**self).select(selection);
    }

    fn has_keyboard(&self) -> bool {
        (**self).has_keyboard()
    }

    fn set_keyboard(&self, held: bool) {
        (**self).set_keyboard(held);
    }

    fn take_reveal(&self) -> bool {
        (**self).take_reveal()
    }

    fn covered(&self, side: Side, row: usize) -> f32 {
        (**self).covered(side, row)
    }

    fn has_caret(&self) -> bool {
        (**self).has_caret()
    }

    fn row_id(&self, side: Side, row: usize) -> Id {
        (**self).row_id(side, row)
    }
}

/// The nearest row to `row` on the way `forward` that has text on `side`,
/// `row` itself included.
fn settled<D: Document + ?Sized>(
    document: &D,
    side: Side,
    mut row: usize,
    forward: bool,
) -> Option<usize> {
    loop {
        if document.line(side, row).is_some() {
            return Some(row);
        }
        row = document.neighbour(row, forward)?;
    }
}

fn next_line<D: Document + ?Sized>(
    document: &D,
    side: Side,
    row: usize,
    forward: bool,
) -> Option<usize> {
    settled(document, side, document.neighbour(row, forward)?, forward)
}

/// Every line of `side`.
pub fn everything<D: Document + ?Sized>(document: &D, side: Side) -> Option<Selection> {
    let last = document.rows().checked_sub(1)?;
    let first = (0..=last).find(|row| document.line(side, *row).is_some())?;
    let last = (first..=last)
        .rev()
        .find(|row| document.line(side, *row).is_some())?;
    Some(Selection {
        side,
        anchor: At {
            row: first,
            byte: 0,
        },
        head: At {
            row: last,
            byte: document.line(side, last)?.len(),
        },
    })
}

/// Where a key moves the caret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Motion {
    Left,
    Right,
    WordLeft,
    WordRight,
    Up,
    Down,
    LineStart,
    LineEnd,
    PageUp,
    PageDown,
    First,
    Last,
}

impl Motion {
    fn from_key(key: &keyboard::Key, modifiers: keyboard::Modifiers) -> Option<Self> {
        Self::from_key_on(key, modifiers, cfg!(target_os = "macos"))
    }

    fn from_key_on(
        key: &keyboard::Key,
        modifiers: keyboard::Modifiers,
        macos: bool,
    ) -> Option<Self> {
        let keyboard::Key::Named(key) = key else {
            return None;
        };
        if macos && (modifiers.alt() || modifiers.logo()) {
            // Option moves by words and Cmd to the ends, as in other Mac text.
            return match (modifiers.alt(), modifiers.logo(), key) {
                _ if modifiers.control() => None,
                (true, false, Named::ArrowLeft) => Some(Self::WordLeft),
                (true, false, Named::ArrowRight) => Some(Self::WordRight),
                (false, true, Named::ArrowLeft) => Some(Self::LineStart),
                (false, true, Named::ArrowRight) => Some(Self::LineEnd),
                (false, true, Named::ArrowUp | Named::Home) => Some(Self::First),
                (false, true, Named::ArrowDown | Named::End) => Some(Self::Last),
                _ => None,
            };
        }
        if modifiers.alt() || modifiers.logo() || (macos && modifiers.control()) {
            return None;
        }
        let word = modifiers.control();
        Some(match key {
            Named::ArrowLeft if word => Self::WordLeft,
            Named::ArrowRight if word => Self::WordRight,
            Named::ArrowLeft => Self::Left,
            Named::ArrowRight => Self::Right,
            Named::Home if word => Self::First,
            Named::End if word => Self::Last,
            Named::Home => Self::LineStart,
            Named::End => Self::LineEnd,
            // With Ctrl these belong to whatever holds the document.
            _ if word => return None,
            Named::ArrowUp => Self::Up,
            Named::ArrowDown => Self::Down,
            Named::PageUp => Self::PageUp,
            Named::PageDown => Self::PageDown,
            _ => return None,
        })
    }

    const fn vertical(self) -> bool {
        matches!(self, Self::Up | Self::Down | Self::PageUp | Self::PageDown)
    }

    const fn forward(self) -> bool {
        matches!(
            self,
            Self::Right
                | Self::WordRight
                | Self::Down
                | Self::LineEnd
                | Self::PageDown
                | Self::Last
        )
    }

    /// Where it takes a caret at `from`. `column` is how many characters into
    /// a line a run of moves up and down began, and `page` how many rows the
    /// screen holds.
    fn apply<D: Document + ?Sized>(
        self,
        document: &D,
        side: Side,
        from: At,
        column: usize,
        page: usize,
    ) -> At {
        let line = document.line(side, from.row).unwrap_or("");
        let byte = floor_boundary(line, from.byte);
        let at = |byte| At {
            row: from.row,
            byte,
        };
        match self {
            Self::LineStart => at(0),
            Self::LineEnd => at(line.len()),
            Self::Left | Self::WordLeft if byte == 0 => next_line(document, side, from.row, false)
                .map_or(at(0), |row| At {
                    row,
                    byte: document.line(side, row).map_or(0, str::len),
                }),
            Self::Right | Self::WordRight if byte == line.len() => {
                next_line(document, side, from.row, true)
                    .map_or(at(byte), |row| At { row, byte: 0 })
            }
            Self::Left => at(line[..byte]
                .grapheme_indices(true)
                .next_back()
                .map_or(0, |(start, _)| start)),
            Self::Right => at(line[byte..]
                .graphemes(true)
                .next()
                .map_or(line.len(), |grapheme| byte + grapheme.len())),
            Self::WordLeft => at(line
                .unicode_word_indices()
                .map(|(start, _)| start)
                .take_while(|start| *start < byte)
                .last()
                .unwrap_or(0)),
            Self::WordRight => at(line
                .unicode_word_indices()
                .map(|(start, word)| start + word.len())
                .find(|end| *end > byte)
                .unwrap_or(line.len())),
            Self::Up | Self::Down | Self::PageUp | Self::PageDown => {
                let forward = self.forward();
                let steps = if matches!(self, Self::Up | Self::Down) {
                    1
                } else {
                    page.max(1)
                };
                let mut row = from.row;
                for _ in 0..steps {
                    match next_line(document, side, row, forward) {
                        Some(next) => row = next,
                        None => break,
                    }
                }
                if row == from.row {
                    // Already on the first or last line.
                    return at(if forward { line.len() } else { 0 });
                }
                At {
                    row,
                    byte: column_byte(document.line(side, row).unwrap_or(""), column),
                }
            }
            Self::First | Self::Last => everything(document, side).map_or(from, |all| {
                if self == Self::First {
                    all.anchor
                } else {
                    all.head
                }
            }),
        }
    }
}

fn floor_boundary(line: &str, byte: usize) -> usize {
    let mut byte = byte.min(line.len());
    while !line.is_char_boundary(byte) {
        byte -= 1;
    }
    byte
}

fn column_of(line: &str, byte: usize) -> usize {
    line[..floor_boundary(line, byte)].graphemes(true).count()
}

fn column_byte(line: &str, column: usize) -> usize {
    line.grapheme_indices(true)
        .nth(column)
        .map_or(line.len(), |(byte, _)| byte)
}

/// The byte `column` characters into the drawn line `line` of `text`. Past the
/// last character of a line that wraps is where the next one begins, so there
/// it is that character.
fn byte_in_line(text: &str, line: &Range<usize>, column: usize) -> usize {
    let start = floor_boundary(text, line.start);
    let end = floor_boundary(text, line.end).max(start);
    let shown = &text[start..end];
    let byte = column_byte(shown, column);
    start
        + if byte == shown.len() && end < text.len() {
            shown
                .grapheme_indices(true)
                .next_back()
                .map_or(0, |(last, _)| last)
        } else {
            byte
        }
}

/// One column of text: where its lines begin and end across the body.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Column {
    pub side: Side,
    pub left: f32,
    pub right: f32,
}

/// `content`, a scrollable over `document`'s mounted [`rich`](super::rich)
/// rows, as text to select, with a caret and the keyboard.
///
/// A drag past the top or bottom scrolls. It takes one Tab stop as `id`, and
/// `label` names it to a screen reader.
pub fn document<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    document: Rc<dyn Document + 'a>,
    id: Id,
    label: String,
    columns: Vec<Column>,
) -> Element<'a, Message> {
    document_with_keys(content, document, id, label, columns, |_| None)
}

/// [`document`], where a key pressed alone may do something to the selection:
/// `on_key` says what.
pub fn document_with_keys<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    document: Rc<dyn Document + 'a>,
    id: Id,
    label: String,
    columns: Vec<Column>,
    on_key: impl Fn(&keyboard::Key) -> Option<Message> + 'a,
) -> Element<'a, Message> {
    Element::new(Body {
        content: content.into(),
        document,
        id,
        label,
        columns,
        on_key: Box::new(on_key),
    })
}

struct Body<'a, Message> {
    content: Element<'a, Message>,
    document: Rc<dyn Document + 'a>,
    id: Id,
    label: String,
    columns: Vec<Column>,
    on_key: Box<dyn Fn(&keyboard::Key) -> Option<Message> + 'a>,
}

/// Why the caret is still to be brought into view. A row that isn't mounted
/// takes a frame to scroll to before its width is known.
const REVEAL_FRAMES: u8 = 4;
const SCROLL_FRAME: std::time::Duration = std::time::Duration::from_millis(16);

/// The room kept beside a place scrolled to sideways.
const REVEAL_MARGIN: f32 = 24.0;

/// How far a column `width` wide scrolls sideways to show `from` to `to` of a
/// line: no further than they need, so that a line keeps its beginning
/// whenever they fit beside it.
fn offset_showing(from: f32, to: f32, width: f32) -> f32 {
    (to + REVEAL_MARGIN - width)
        .min(from - REVEAL_MARGIN)
        .max(0.0)
}

/// How far down to scroll for a row `height` tall at `top` to show in the
/// `room` from `shown`: not at all while it does, or while one that is taller
/// than the room fills some of it.
fn row_scroll(top: f32, height: f32, shown: f32, room: f32) -> f32 {
    let bottom = shown + room - crate::design::SCROLLBAR_GUTTER;
    if height > bottom - shown && top < bottom && top + height > shown {
        0.0
    } else if top < shown || height > bottom - shown {
        top - shown
    } else {
        (top + height - bottom).max(0.0)
    }
}

/// How many rows a page of `height` moves from a line `from` down the content,
/// in `row`: as far as leaves one line of what was on screen, by how tall each
/// row on the way is.
fn page_rows<D: Document + ?Sized>(
    document: &D,
    side: Side,
    row: usize,
    from: f32,
    height: f32,
    forward: bool,
) -> usize {
    let (_, mut line) = document.extent(row);
    let (mut row, mut rows) = (row, 0);
    while let Some(next) = next_line(document, side, row, forward) {
        let (top, tall) = document.extent(next);
        line = line.min(tall);
        if (top - from).abs() > height - line {
            break;
        }
        row = next;
        rows += 1;
    }
    rows
}

/// What Escape does in a document while some of it is selected.
pub const CLEARS_SELECTION: &str = "clear the selection";

/// Handed to an operation by a document that has the keyboard, under its
/// identity, while some of it is selected.
pub(crate) struct FocusedSelection;

struct BodyState {
    identity: u64,
    focused: bool,
    dragging: bool,
    unit: Unit,
    /// The word or line the press selected, which a drag keeps whole: its
    /// bytes in the row the selection is anchored in. The document can move
    /// that row while the pointer is down.
    initial: Option<Range<usize>>,
    click: Option<mouse::Click>,
    modifiers: keyboard::Modifiers,
    pointer: Option<Point>,
    edge: EdgeScroll,
    /// The column a run of moves up and down keeps to.
    column: Option<usize>,
    reveal: u8,
    /// All of the selection is to be shown, and as much of the line before it
    /// as fits, rather than the caret alone.
    reveal_whole: bool,
    /// A key is opening the menu, so the right press that comes next is not
    /// the pointer's.
    menu_by_key: bool,
    /// Whether Tab stops here, as it does where there is a caret.
    tab_stop: bool,
}

impl Default for BodyState {
    fn default() -> Self {
        Self {
            identity: keyboard_owner::identity(),
            focused: false,
            dragging: false,
            unit: Unit::default(),
            initial: None,
            click: None,
            modifiers: keyboard::Modifiers::empty(),
            pointer: None,
            edge: EdgeScroll::default(),
            column: None,
            reveal: 0,
            reveal_whole: false,
            menu_by_key: false,
            tab_stop: true,
        }
    }
}

impl Focusable for BodyState {
    fn is_focused(&self) -> bool {
        self.focused
    }

    fn is_focus_stop(&self) -> bool {
        self.tab_stop
    }

    fn focus(&mut self) {
        self.focused = true;
        keyboard_owner::claim(self.identity);
    }

    fn unfocus(&mut self) {
        self.focused = false;
        self.dragging = false;
    }
}

struct Place {
    side: Side,
    row: usize,
    byte: usize,
    /// Whether the point is level with that row.
    level: bool,
}

/// Finds the row of `side` level with a point, else the nearest one below it,
/// else the last.
struct FindRow {
    frame: Frame,
    point: Point,
    side: Side,
    level: Option<Place>,
    below: Option<Place>,
    /// The last row whose text ends above the point, and where it starts.
    last: Option<(Place, f32)>,
}

impl Operation for FindRow {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let saved = self.frame.enter();
        operate(self);
        self.frame.offset = saved;
    }

    fn container(&mut self, _id: Option<&Id>, _bounds: Rectangle) {
        self.frame.entering = Vector::ZERO;
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        _content_bounds: Rectangle,
        translation: Vector,
        _state: &mut dyn Scrollable,
    ) {
        self.frame.entering = translation;
    }

    fn custom(&mut self, _id: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        let Some(text) = state.downcast_mut::<Selectable>() else {
            return;
        };
        let Some((side, row)) = text.row.filter(|(side, _)| *side == self.side) else {
            return;
        };
        let bounds = self.frame.bounds(bounds);
        let place = |byte, level| Place {
            side,
            row,
            byte,
            level,
        };
        if self.point.y >= bounds.y && self.point.y < bounds.y + bounds.height {
            let byte = text.hit(self.point - (bounds.position() - Point::ORIGIN));
            self.level = Some(place(byte, true));
        } else if self.point.y < bounds.y {
            if self.below.is_none() {
                self.below = Some(place(0, false));
            }
        } else {
            self.last = Some((place(text.plain.len(), false), bounds.y));
        }
    }
}

/// Where a byte of a mounted row is drawn across the body.
struct FindCaret {
    frame: Frame,
    side: Side,
    at: At,
    /// The caret there, and all of the row's text.
    found: Option<(Rectangle, Rectangle)>,
}

/// One line of a row as it is drawn. A row that wraps has several.
struct DrawnLine {
    /// The caret in it.
    caret: Rectangle,
    /// All of the row's text.
    text: Rectangle,
    /// The bytes of the row it shows.
    bytes: Range<usize>,
}

impl Operation for FindCaret {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let saved = self.frame.enter();
        operate(self);
        self.frame.offset = saved;
    }

    fn container(&mut self, _id: Option<&Id>, _bounds: Rectangle) {
        self.frame.entering = Vector::ZERO;
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        _content_bounds: Rectangle,
        translation: Vector,
        _state: &mut dyn Scrollable,
    ) {
        self.frame.entering = translation;
    }

    fn custom(&mut self, _id: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(text) = state.downcast_mut::<Selectable>()
            && text.row == Some((self.side, self.at.row))
        {
            let bounds = self.frame.bounds(bounds);
            let caret = caret_bounds(&text.paragraph, &text.plain, self.at.byte, bounds.height);
            self.found = Some((caret + (bounds.position() - Point::ORIGIN), bounds));
        }
    }
}

/// Scrolls the document's own scrollable, the first one met.
struct ScrollBody<F> {
    /// How far to go, given the part of the content on screen.
    by: F,
    visited: bool,
    changed: bool,
}

impl<F: FnMut(Rectangle) -> Vector + Send> Operation for ScrollBody<F> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        if !self.visited {
            operate(self);
        }
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        translation: Vector,
        state: &mut dyn Scrollable,
    ) {
        if std::mem::replace(&mut self.visited, true) {
            return;
        }
        let shown = Rectangle::new(Point::ORIGIN + translation, bounds.size());
        let by = (self.by)(shown);
        let to = |from: f32, by: f32, content: f32, view: f32| {
            (from + by).clamp(0.0, (content - view).max(0.0)) - from
        };
        let by = Vector::new(
            to(translation.x, by.x, content.width, bounds.width),
            to(translation.y, by.y, content.height, bounds.height),
        );
        if by.x.abs() > 0.01 || by.y.abs() > 0.01 {
            self.changed = true;
            state.scroll_by(
                operation::scrollable::AbsoluteOffset { x: by.x, y: by.y },
                bounds,
                content,
            );
        }
    }
}

/// How fast a drag past `viewport`'s top or bottom scrolls, for each frame.
#[must_use]
pub fn edge_delta(pointer: Point, viewport: Rectangle) -> f32 {
    if pointer.y < viewport.y {
        -((viewport.y - pointer.y) * 0.3).clamp(2.0, 30.0)
    } else if pointer.y > viewport.y + viewport.height {
        ((pointer.y - viewport.y - viewport.height) * 0.3).clamp(2.0, 30.0)
    } else {
        0.0
    }
}

/// Paces a drag past an edge, which goes as fast at any frame rate.
#[derive(Default)]
pub(super) struct EdgeScroll {
    next: Option<std::time::Instant>,
}

impl EdgeScroll {
    /// How far a drag at `pointer` scrolls in the frame at `now`, while it is
    /// past `viewport`'s top or bottom: nothing until the next step is due.
    pub(super) fn step(
        &mut self,
        now: std::time::Instant,
        pointer: Option<Point>,
        viewport: Rectangle,
    ) -> Option<f32> {
        let delta = pointer.map_or(0.0, |pointer| edge_delta(pointer, viewport));
        if delta == 0.0 {
            self.next = None;
            return None;
        }
        if self.next.is_some_and(|next| now < next) {
            return Some(0.0);
        }
        let late = self.next.map_or(std::time::Duration::ZERO, |next| {
            now.saturating_duration_since(next)
        });
        self.next = Some(now + SCROLL_FRAME);
        let frames = (late + SCROLL_FRAME).as_secs_f32().min(0.05) / SCROLL_FRAME.as_secs_f32();
        Some(delta * frames)
    }
}

/// Scrolls the first scrollable in `content` as `by` says, given the part of
/// what it holds that is on screen. Returns whether that moved it.
pub(super) fn scroll<Message>(
    content: &mut Element<'_, Message>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
    by: impl FnMut(Rectangle) -> Vector + Send,
) -> bool {
    let mut scroll = ScrollBody {
        by,
        visited: false,
        changed: false,
    };
    content
        .as_widget_mut()
        .operate(tree, layout, renderer, &mut scroll);
    scroll.changed
}

impl<'a, Message: 'a> Body<'a, Message> {
    fn side_at(&self, x: f32) -> Option<Side> {
        self.columns
            .iter()
            .find(|column| x < column.right)
            .or(self.columns.last())
            .map(|column| column.side)
    }

    /// The text under `point`, on `side` when a selection already has one.
    fn locate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        point: Point,
        side: Option<Side>,
    ) -> Option<Place> {
        let side = side.or_else(|| self.side_at(point.x - layout.bounds().x))?;
        let mut find = FindRow {
            frame: Frame::default(),
            point,
            side,
            level: None,
            below: None,
            last: None,
        };
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut find);
        // Beside a line that wraps, the shorter side has room under its text.
        let last = find.last.map(|(mut place, top)| {
            place.level = point.y < top + self.document.extent(place.row).1;
            place
        });
        let mut place = match last {
            Some(place) if find.level.is_none() && place.level => place,
            last => find.level.or(find.below).or(last)?,
        };
        // A drawn line can end in a mark, such as [CRLF], that isn't its text.
        let length = self.document.line(side, place.row)?.len();
        place.byte = place.byte.min(length);
        Some(place)
    }

    /// Where `at` of `side` is drawn, when its row is mounted.
    fn drawn(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        side: Side,
        at: At,
    ) -> Option<Rectangle> {
        self.find_caret(tree, layout, renderer, side, at)
            .map(|(caret, _)| caret)
    }

    /// Where `at` of `side` is drawn, and all of its row's text.
    fn find_caret(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        side: Side,
        at: At,
    ) -> Option<(Rectangle, Rectangle)> {
        let mut find = FindCaret {
            frame: Frame::default(),
            side,
            at,
            found: None,
        };
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut find);
        find.found
    }

    /// The bytes of `row` drawn on its line level with `y`.
    fn bytes_level(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        (side, row): (Side, usize),
        text: Rectangle,
        y: f32,
    ) -> Option<Range<usize>> {
        // Inside the first character, and past the last of any line.
        let [left, right] = [text.x + 0.5, text.x + 1.0e6].map(|x| {
            self.locate(tree, layout, renderer, Point::new(x, y), Some(side))
                .filter(|place| place.row == row)
                .map(|place| place.byte)
        });
        let (left, right) = (left?, right?);
        Some(left.min(right)..left.max(right))
    }

    /// The drawn line `at` of `side` is on, when its row is mounted.
    fn drawn_line(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        side: Side,
        at: At,
    ) -> Option<DrawnLine> {
        let (caret, text) = self.find_caret(tree, layout, renderer, side, at)?;
        let bytes = self.bytes_level(
            tree,
            layout,
            renderer,
            (side, at.row),
            text,
            caret.center_y(),
        )?;
        Some(DrawnLine { caret, text, bytes })
    }

    /// Where a key takes a caret at `from` up or down the lines as they are
    /// drawn, so that a row which wraps is read line by line and page by page.
    /// `column` is how far into a line a run of such moves began; it comes
    /// back for the next.
    fn up_or_down(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        (side, from): (Side, At),
        motion: Motion,
        column: Option<usize>,
    ) -> (At, usize) {
        let document = Rc::clone(&self.document);
        let text = document.line(side, from.row).unwrap_or("");
        let here = self.drawn_line(tree, layout, renderer, side, from);
        let column = column.unwrap_or_else(|| {
            let start = here.as_ref().map_or(0, |line| line.bytes.start);
            column_of(text, from.byte).saturating_sub(column_of(text, start))
        });
        let forward = motion.forward();
        let paged = matches!(motion, Motion::PageUp | Motion::PageDown);
        let screen = layout.bounds().height;
        let (mut top, _) = document.extent(from.row);
        if let Some(line) = &here {
            let height = line.caret.height;
            let step = if paged {
                (screen - height).max(height)
            } else {
                height
            };
            let sign = if forward { 1.0 } else { -1.0 };
            let mut y = line.caret.center_y() + sign * step;
            // A line that holds only a mark, such as [CRLF], has nowhere for
            // the caret, which passes it by.
            while y >= line.text.y
                && y < line.text.y + line.text.height
                && let Some(bytes) =
                    self.bytes_level(tree, layout, renderer, (side, from.row), line.text, y)
            {
                let byte = byte_in_line(text, &bytes, column);
                let holds_text = !bytes.is_empty() || text.is_empty();
                if holds_text && (byte > from.byte) == forward && byte != from.byte {
                    return (At { byte, ..from }, column);
                }
                y += sign * height;
            }
            if line.text.height > height * 1.5 {
                top += line.caret.y - line.text.y;
            }
        }
        let page = if paged {
            page_rows(&*document, side, from.row, top, screen, forward)
        } else {
            0
        };
        let mut to = motion.apply(&*document, side, from, column, page);
        if to.row != from.row {
            // The nearest line of the row it comes to.
            let text = document.line(side, to.row).unwrap_or("");
            let near = At {
                row: to.row,
                byte: if forward { 0 } else { text.len() },
            };
            if let Some(mut line) = self.drawn_line(tree, layout, renderer, side, near) {
                let mut y = line.caret.center_y();
                while !forward && line.bytes.is_empty() && y - line.caret.height >= line.text.y {
                    y -= line.caret.height;
                    let level = (side, to.row);
                    match self.bytes_level(tree, layout, renderer, level, line.text, y) {
                        Some(bytes) => line.bytes = bytes,
                        None => break,
                    }
                }
                to.byte = byte_in_line(text, &line.bytes, column);
            } else if !forward
                && here.is_some_and(|line| document.extent(to.row).1 > line.caret.height * 1.5)
            {
                to = near;
            }
        }
        (to, column)
    }

    /// Where the caret is drawn, or the nearest place on screen to it.
    fn caret_on_screen(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
    ) -> Option<Point> {
        let selection = self.document.selection()?;
        let head = self.drawn(tree, layout, renderer, selection.side, selection.head);
        let shown = layout.bounds().shrink(1.0);
        head.map(|at| {
            Point::new(
                at.x.clamp(shown.x, shown.x + shown.width),
                at.center_y().clamp(shown.y, shown.y + shown.height),
            )
        })
    }

    /// The word, line or place of `unit` around `place`.
    fn around(&self, place: &Place, unit: Unit) -> (At, At) {
        let line = self.document.line(place.side, place.row).unwrap_or("");
        let range = unit.range(line, place.byte);
        let at = |byte| At {
            row: place.row,
            byte,
        };
        (at(range.start), at(range.end))
    }

    fn scroll(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        by: impl FnMut(Rectangle) -> Vector + Send,
    ) -> bool {
        scroll(
            &mut self.content,
            &mut tree.children[0],
            layout,
            renderer,
            by,
        )
    }

    /// Brings the caret into view: its row, then, once that is mounted, its
    /// place in the line. Returns whether it is there.
    fn reveal_caret(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) -> bool {
        let Some(selection) = self.document.selection() else {
            return true;
        };
        let (top, height) = self.document.extent(selection.head.row);
        let moved = self.scroll(tree, layout, renderer, |shown| {
            Vector::new(0.0, row_scroll(top, height, shown.y, shown.height))
        });
        let head = self.drawn(tree, layout, renderer, selection.side, selection.head);
        let column = self
            .columns
            .iter()
            .find(|column| column.side == selection.side)
            .copied();
        let (Some(line), Some(column)) = (head, column) else {
            return false;
        };
        // The line of a wrapped row the caret is on, which of a row taller
        // than the screen is all that has to show.
        let bounds = layout.bounds();
        let down = row_scroll(line.y - bounds.y, line.height, 0.0, bounds.height);
        if down != 0.0 {
            self.scroll(tree, layout, renderer, |_| Vector::new(0.0, down));
        }
        let x = line.x;
        let x = x - layout.bounds().x;
        if tree.state.downcast_ref::<BodyState>().reveal_whole {
            let (start, _) = selection.ends();
            let from = self
                .drawn(tree, layout, renderer, selection.side, start)
                .map_or(x, |at| at.x - layout.bounds().x);
            let covered = self.document.covered(selection.side, selection.head.row);
            self.scroll(tree, layout, renderer, |shown| {
                let offset = offset_showing(
                    from.min(x) - column.left + shown.x,
                    from.max(x) - column.left + shown.x,
                    column.right - column.left - covered,
                );
                Vector::new(offset - shown.x, 0.0)
            });
            return !moved;
        }
        let across = if x > column.right - REVEAL_MARGIN {
            x - column.right + REVEAL_MARGIN
        } else if x < column.left + 1.0 {
            x - column.left - REVEAL_MARGIN
        } else {
            0.0
        };
        if across != 0.0 {
            self.scroll(tree, layout, renderer, |_| Vector::new(across, 0.0));
        }
        !moved
    }

    /// The first line on screen, where the caret appears when the keyboard
    /// arrives without one.
    fn first_shown(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
    ) -> Option<Selection> {
        let bounds = layout.bounds();
        let side = self.columns.last()?.side;
        let place = self.locate(
            tree,
            layout,
            renderer,
            Point::new(bounds.x, bounds.y + 1.0),
            Some(side),
        )?;
        Some(Selection::caret(
            side,
            At {
                row: place.row,
                byte: 0,
            },
        ))
    }

    /// Extends the selection to `place`, by the unit it began with.
    fn extend(&self, state: &BodyState, place: &Place) {
        let Some(selection) = self.document.selection() else {
            return;
        };
        let (low, high) = self.around(place, state.unit);
        let initial = state.initial.as_ref().map(|bytes| {
            let at = |byte| At {
                row: selection.anchor.row,
                byte,
            };
            (at(bytes.start), at(bytes.end))
        });
        let (anchor, head) = match initial {
            Some((start, end)) if low < start => (end, low),
            Some((start, end)) => (start, high.max(end)),
            None => (selection.anchor, low),
        };
        self.document.select(Some(Selection {
            side: selection.side,
            anchor,
            head,
        }));
    }
}

impl<'a, Message: 'a> Widget<Message, Theme, Renderer> for Body<'a, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<BodyState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(BodyState::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let state = tree.state.downcast_mut::<BodyState>();
        state.tab_stop = self.document.has_caret();
        operation.focusable(Some(&self.id), layout.bounds(), state);
        if tree.state.downcast_ref::<BodyState>().focused {
            if self
                .document
                .selection()
                .is_some_and(|selection| !selection.is_empty())
            {
                operation.custom(Some(&self.id), layout.bounds(), &mut FocusedSelection);
            }
            let mut menu = crate::interaction::MenuPlace::default();
            operation.custom(Some(&self.id), layout.bounds(), &mut menu);
            if menu.wanted {
                tree.state.downcast_mut::<BodyState>().menu_by_key = true;
                menu.at = self.caret_on_screen(tree, layout, renderer);
                operation.custom(Some(&self.id), layout.bounds(), &mut menu);
            }
        }
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let visible = layout.bounds().intersection(viewport).unwrap_or_default();
        // Scrolled before the content sees the frame, so that it mounts what
        // came into view.
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            let state = tree.state.downcast_mut::<BodyState>();
            let pointer = state.pointer.filter(|_| state.dragging);
            if let Some(by) = state.edge.step(*now, pointer, visible) {
                if by != 0.0 {
                    self.scroll(tree, layout, renderer, |_| Vector::new(0.0, by));
                    self.drag_to_pointer(tree, layout, renderer, visible);
                }
                shell.request_redraw();
            }
            let state = tree.state.downcast_mut::<BodyState>();
            if self.document.take_reveal() {
                state.reveal = REVEAL_FRAMES;
                state.reveal_whole = true;
            }
            if state.reveal > 0 {
                state.reveal -= 1;
                let left = state.reveal;
                if self.reveal_caret(tree, layout, renderer) {
                    tree.state.downcast_mut::<BodyState>().reveal = 0;
                } else if left > 0 {
                    shell.request_redraw();
                }
            }
        }
        // Buttons in the gutter, folds and comments take their presses first.
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        let before = self.document.selection();
        self.take_event(
            tree, event, layout, cursor, renderer, clipboard, shell, visible,
        );
        let state = tree.state.downcast_mut::<BodyState>();
        let held = state.focused && keyboard_owner::owns(state.identity);
        let arrived = held != self.document.has_keyboard();
        if arrived {
            self.document.set_keyboard(held);
            if held && self.document.has_caret() && self.document.selection().is_none() {
                let caret = self.first_shown(tree, layout, renderer);
                self.document.select(caret);
            }
        }
        if arrived || self.document.selection() != before {
            shell.request_redraw();
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        let inner = self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        );
        if inner == mouse::Interaction::None && tree.state.downcast_ref::<BodyState>().dragging {
            mouse::Interaction::Text
        } else {
            inner
        }
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        use iced_accessibility::accesskit::{Action, Node, Rect, Role};
        use iced_accessibility::{A11yId, A11yNode, A11yTree};

        let content = self
            .content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor);
        let bounds = layout.bounds() - layout.virtual_offset();
        let mut node = Node::new(Role::Document);
        node.set_label(self.label.as_str());
        node.set_read_only();
        node.add_action(Action::Focus);
        node.set_bounds(Rect::new(
            f64::from(bounds.x),
            f64::from(bounds.y),
            f64::from(bounds.x + bounds.width),
            f64::from(bounds.y + bounds.height),
        ));
        if let Some(selection) = self
            .document
            .selection()
            .filter(|_| self.document.has_keyboard())
        {
            // Whatever Escape does around the document waits for that.
            if !selection.is_empty() {
                node.set_description(format!("Escape: {CLEARS_SELECTION}"));
            }
            // The line the caret is on, while it is drawn: naming one that
            // isn't in the tree would leave the reader nowhere.
            let line = A11yId::from(self.document.row_id(selection.side, selection.head.row));
            if content.contains(&line) {
                node.set_active_descendant(line.into());
            }
        }
        A11yTree::node_with_child_tree(A11yNode::new(node, self.id.clone()), content)
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        dnd_rectangles: &mut iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            layout,
            renderer,
            dnd_rectangles,
        );
    }
}

impl<'a, Message: 'a> Body<'a, Message> {
    /// Extends the selection to the pointer, held inside what is shown.
    fn drag_to_pointer(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        visible: Rectangle,
    ) {
        let state = tree.state.downcast_ref::<BodyState>();
        let (Some(pointer), Some(selection)) = (state.pointer, self.document.selection()) else {
            return;
        };
        let pointer = Point::new(
            pointer.x,
            pointer
                .y
                .clamp(visible.y, visible.y + (visible.height - 0.01).max(0.0)),
        );
        if let Some(place) = self.locate(tree, layout, renderer, pointer, Some(selection.side)) {
            self.extend(tree.state.downcast_ref::<BodyState>(), &place);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn take_event(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        visible: Rectangle,
    ) {
        let state = tree.state.downcast_mut::<BodyState>();
        match event {
            Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                state.modifiers = *modifiers;
            }
            Event::Window(window::Event::Unfocused) => {
                // A release outside the window may never arrive.
                state.dragging = false;
                state.modifiers = keyboard::Modifiers::empty();
            }
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                let Some(point) = cursor.position().filter(|point| visible.contains(*point)) else {
                    state.focused = false;
                    return;
                };
                if shell.is_event_captured() {
                    return;
                }
                let click = mouse::Click::new(point, mouse::Button::Left, state.click.take());
                state.click = Some(click);
                let extended = self
                    .document
                    .selection()
                    .filter(|_| state.modifiers.shift());
                let side = extended.map(|selection| selection.side);
                let place = self
                    .locate(tree, layout, renderer, point, side)
                    .filter(|place| place.level);
                let state = tree.state.downcast_mut::<BodyState>();
                let Some(place) = place else {
                    return;
                };
                state.focus();
                state.dragging = true;
                state.pointer = Some(point);
                state.column = None;
                state.initial = None;
                state.unit = match click.kind() {
                    _ if extended.is_some() => Unit::Character,
                    mouse::click::Kind::Single => Unit::Character,
                    mouse::click::Kind::Double => Unit::Word,
                    mouse::click::Kind::Triple => Unit::Line,
                };
                if extended.is_some() {
                    self.extend(state, &place);
                } else {
                    let (anchor, head) = self.around(&place, state.unit);
                    state.initial =
                        (state.unit != Unit::Character).then_some(anchor.byte..head.byte);
                    self.document.select(Some(Selection {
                        side: place.side,
                        anchor,
                        head,
                    }));
                }
            }
            // The menu this opens is for the selection, or for the line it was
            // opened on when that isn't in it.
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)) => {
                let by_key = std::mem::take(&mut state.menu_by_key);
                // Without a caret, nobody sees where a click left it.
                let has_caret = self.document.has_caret();
                let unseen = |selection: &Selection| selection.is_empty() && !has_caret;
                let selection = self
                    .document
                    .selection()
                    .filter(|selection| by_key && !unseen(selection));
                let place = if let Some(selection) = selection {
                    // Opened by a key, it is for the selection or the caret's
                    // line, wherever the menu found room.
                    Some(Place {
                        side: selection.side,
                        row: selection.head.row,
                        byte: selection.head.byte,
                        level: true,
                    })
                } else {
                    cursor
                        .position()
                        .filter(|point| visible.contains(*point))
                        .and_then(|point| self.locate(tree, layout, renderer, point, None))
                        .filter(|place| place.level)
                };
                let Some(place) = place else {
                    if self.document.selection().as_ref().is_some_and(unseen) {
                        self.document.select(None);
                    }
                    return;
                };
                let at = At {
                    row: place.row,
                    byte: place.byte,
                };
                let inside = self.document.selection().is_some_and(|selection| {
                    let (start, end) = selection.ends();
                    selection.side == place.side && start != end && start <= at && at <= end
                });
                if !inside {
                    let (anchor, head) = self.around(&place, Unit::Line);
                    self.document.select(Some(Selection {
                        side: place.side,
                        anchor,
                        head,
                    }));
                    shell.request_redraw();
                }
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) if state.dragging => {
                state.pointer = cursor.land().position();
                self.drag_to_pointer(tree, layout, renderer, visible);
                let pointer = tree.state.downcast_ref::<BodyState>().pointer;
                if pointer.is_some_and(|pointer| edge_delta(pointer, visible) != 0.0) {
                    shell.request_redraw();
                }
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) if state.dragging => {
                state.dragging = false;
                if let Some(text) = self.document.selected_text() {
                    clipboard.write(clipboard::Kind::Primary, text);
                }
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                physical_key,
                modifiers,
                repeat,
                ..
            }) if state.focused
                && keyboard_owner::owns(state.identity)
                && !shell.is_event_captured() =>
            {
                if modifiers.is_empty()
                    && let Some(message) = (self.on_key)(key)
                {
                    // Held down, it would go on to what comes after.
                    if !repeat {
                        shell.publish(message);
                    }
                    shell.capture_event();
                } else if self.take_key(
                    tree,
                    layout,
                    renderer,
                    key,
                    *physical_key,
                    *modifiers,
                    clipboard,
                ) {
                    shell.capture_event();
                    shell.request_redraw();
                }
            }
            _ => {}
        }
    }

    /// Whether the key was the document's.
    #[allow(clippy::too_many_arguments)]
    fn take_key(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        key: &keyboard::Key,
        physical_key: keyboard::key::Physical,
        modifiers: keyboard::Modifiers,
        clipboard: &mut dyn Clipboard,
    ) -> bool {
        let Some(selection) = self.document.selection() else {
            return false;
        };
        let state = tree.state.downcast_mut::<BodyState>();
        if modifiers.command() && !modifiers.alt() && !modifiers.shift() {
            match crate::interaction::latin_key(key, physical_key) {
                Some('a') => {
                    self.document
                        .select(everything(&*self.document, selection.side));
                    state.column = None;
                    return true;
                }
                Some('c') => {
                    return self.document.selected_text().is_some_and(|text| {
                        clipboard.write(clipboard::Kind::Standard, text);
                        true
                    });
                }
                _ => {}
            }
        }
        if matches!(key, keyboard::Key::Named(Named::Escape)) {
            if selection.is_empty() {
                return false;
            }
            self.document
                .select(Some(Selection::caret(selection.side, selection.head)));
            return true;
        }
        let Some(motion) = Motion::from_key(key, modifiers).filter(|_| self.document.has_caret())
        else {
            return false;
        };
        let extending = modifiers.shift();
        let (start, end) = selection.ends();
        let head = if !extending
            && !selection.is_empty()
            && matches!(motion, Motion::Left | Motion::Right)
        {
            // An arrow leaves a selection at its near end.
            if motion.forward() { end } else { start }
        } else if motion.vertical() {
            let column = state.column;
            let (head, column) = self.up_or_down(
                tree,
                layout,
                renderer,
                (selection.side, selection.head),
                motion,
                column,
            );
            tree.state.downcast_mut::<BodyState>().column = Some(column);
            head
        } else {
            state.column = None;
            motion.apply(&*self.document, selection.side, selection.head, 0, 0)
        };
        let state = tree.state.downcast_mut::<BodyState>();
        state.reveal = REVEAL_FRAMES;
        state.reveal_whole = false;
        self.document.select(Some(Selection {
            side: selection.side,
            anchor: if extending { selection.anchor } else { head },
            head,
        }));
        true
    }
}

/// A wash over what stands for `rows` of `document`, such as a fold, while
/// they are all inside the selection and so in what a copy takes.
pub fn wash<'a, Message: 'a>(
    document: Rc<dyn Document + 'a>,
    rows: Range<usize>,
) -> Element<'a, Message> {
    Element::new(Wash { document, rows })
}

struct Wash<'a> {
    document: Rc<dyn Document + 'a>,
    rows: Range<usize>,
}

impl<Message> Widget<Message, Theme, Renderer> for Wash<'_> {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::Node::new(limits.max())
    }

    fn draw(
        &self,
        _tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        use iced::advanced::Renderer as _;
        if self.document.covers(&self.rows) {
            renderer.fill_quad(
                renderer::Quad {
                    bounds: layout.bounds(),
                    ..Default::default()
                },
                crate::design::selection_wash(theme),
            );
        }
    }
}

#[cfg(test)]
mod tests;
