//! A provider's patch as a reviewer reads it.
//!
//! The rows are the lines the patch carries, tinted by what happened to them,
//! numbered where the patch says where in the file they are, with the words
//! that changed picked out and their syntax coloured. A long unchanged run
//! folds to one row, and a long patch shows its first rows until the reader
//! asks for the rest.
//!
//! [`PatchModel`] is built once per patch, where the caller prepares its
//! other text away from the update thread. Drawing it only walks its rows;
//! which folds are open and whether the whole patch is shown belong to the
//! caller, in a [`ViewState`].

use crate::chat;
use crate::design::{self, space};
use crate::diff_view::{self, DiffPalette, DiffRowKind, DiffSyntax};
use crate::repository_widget::DiffTextCommand;
use crate::repository_widget::diff_menu::{copy_entries, text_menu, text_without_removed};
use crate::repository_widget::diff_quote::{self, Edit};
use crate::text_selection::document::{self, Column, Document, Selection, Side};
use cosmic::Element;
use cosmic::iced::keyboard::{Key, key::Named};
use cosmic::iced::{self, Alignment, Length};
use cosmic::widget;
use std::cell::Cell;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

/// The rows a patch shows before the reader asks for more. A folded run is
/// one row.
pub const SHOWN_ROWS: usize = 14;
/// The lines a patch shows for each time the reader asks for more. Every
/// drawn line is a widget the window lays out and routes each event
/// through, so a patch of thousands of lines grows by this much at a time
/// rather than all at once.
pub const MORE_LINES: usize = 200;
/// Below this width a patch keeps one line-number gutter and wraps its lines
/// under their own text instead of scrolling sideways.
pub(crate) const NARROW_WIDTH: f32 = 480.0;
const CODE_SIZE: f32 = design::TEXT_BODY;
/// The editor's 1.5 line spacing at [`CODE_SIZE`], on whole pixels.
const LINE_HEIGHT: f32 = 20.0;
const MARKER_WIDTH: f32 = 16.0;
const CODE_PADDING: f32 = space::XS;
/// Fold and gap rows carry a control or a caption, not a line of code.
const SEPARATOR_HEIGHT: f32 = 24.0;

/// One line the patch carries.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Line {
    pub(crate) kind: DiffRowKind,
    pub(crate) old_line: Option<u32>,
    pub(crate) new_line: Option<u32>,
    /// The line's text in the patch: after its marker, without its ending.
    pub(crate) text: Range<usize>,
    /// The words that changed, as byte ranges of the line's text.
    pub(crate) changed: Vec<Range<usize>>,
    /// The line's position in the side it is highlighted on, from 1: the
    /// old side for a deletion, the new side for the rest.
    side_line: u32,
    /// Its widest drawn extent over both palettes, at
    /// [`diff_view::DIFF_FONT_SIZE`].
    width: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Row {
    Line(Line),
    /// Unchanged lines between two hunks that the patch does not carry, so
    /// they can be counted but not shown. The count is absent where the
    /// hunks are not numbered as file positions.
    Gap {
        hidden: Option<u32>,
    },
}

/// Where a patch changes its file, for a heading such as "3 changes, lines
/// 3–17".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Location {
    /// Runs of changed lines.
    pub(crate) changes: usize,
    pub(crate) first: u32,
    pub(crate) last: u32,
}

#[derive(Debug, Clone, PartialEq)]
struct Rows {
    rows: Vec<Row>,
    /// Row ranges a fold hides, in order and apart.
    folds: Vec<Range<usize>>,
    lines: usize,
    additions: u32,
    deletions: u32,
    /// Whether its last hunk has every line it declares.
    complete: bool,
    location: Option<Location>,
    /// The widest line number either gutter shows.
    widest_number: u32,
    syntax: DiffSyntax,
}

/// One patch, parsed for drawing. Immutable once built.
#[derive(Debug, Clone, PartialEq)]
pub struct PatchModel {
    text: Arc<str>,
    path: PathBuf,
    /// What the patch does to the file, as far as the caller knows.
    kind: chat::ChangeKind,
    /// Its text ends partway through, perhaps within a line.
    cut: bool,
    /// Why no patch can be copied from it, if the caller knows a reason.
    unpatchable: Option<&'static str>,
    origin: chat::LineOrigin,
    theme: Option<crate::settings::SyntaxTheme>,
    /// `None` when the text is not a patch this can read: no hunk, or an
    /// excerpt of one that starts partway through. It is shown as the text
    /// it is.
    rows: Option<Rows>,
}

/// A patch's file metadata, which sits before its first hunk.
fn is_header(line: &str) -> bool {
    [
        "diff --git ",
        "index ",
        "--- ",
        "+++ ",
        "old mode ",
        "new mode ",
        "new file mode ",
        "deleted file mode ",
        "similarity index ",
        "dissimilarity index ",
        "rename from ",
        "rename to ",
        "copy from ",
        "copy to ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

/// A hunk's `@@ -start,count +start,count @@` ranges. A range without a
/// count is one line long.
fn hunk_header(line: &str) -> Option<[(u32, u32); 2]> {
    let ranges = line.strip_prefix("@@ -")?;
    let (old, rest) = ranges.split_once(" +")?;
    let (new, _) = rest.split_once(" @@")?;
    let range = |text: &str| -> Option<(u32, u32)> {
        let (start, count) = text.split_once(',').unwrap_or((text, "1"));
        let range: (u32, u32) = (start.parse().ok()?, count.parse().ok()?);
        // Every number the range gives its lines, and the one after, fits.
        range.0.checked_add(range.1)?.checked_add(1)?;
        Some(range)
    };
    Some([range(old)?, range(new)?])
}

/// The first line a hunk's range covers and the line after its last. A range
/// of no lines is numbered by the line before it, as `diff` has it.
fn covered((start, count): (u32, u32)) -> Range<u32> {
    let first = if count == 0 {
        start.saturating_add(1)
    } else {
        start
    };
    first..first.saturating_add(count)
}

struct Parser<'a> {
    text: &'a str,
    origin: chat::LineOrigin,
    rows: Vec<Row>,
    folds: Vec<Range<usize>>,
    /// The old and new sides as far as the patch shows them, to highlight.
    sides: [String; 2],
    side_lines: [u32; 2],
    additions: u32,
    deletions: u32,
    changes: usize,
    changed_lines: Option<Range<u32>>,
    pairing_budget: usize,
    intraline_budget: usize,
    uncancelled: crate::repository::CancellationToken,
}

impl<'a> Parser<'a> {
    /// Folds the hunk's long unchanged runs and marks the words its changes
    /// replaced. `start` is its first row.
    fn close(&mut self, start: usize) {
        let end = self.rows.len();
        let mut run = start;
        while run < end {
            let context =
                |row: &Row| matches!(row, Row::Line(line) if line.kind == DiffRowKind::Context);
            let length = self.rows[run..end]
                .iter()
                .take_while(|row| context(row))
                .count();
            if length > 0 {
                // A run at either end of the hunk has no change on that side
                // to keep context for.
                let keep = |edge: bool| if edge { 0 } else { diff_view::FOLD_CONTEXT };
                let first = run + keep(run == start);
                let last = (run + length).saturating_sub(keep(run + length == end));
                if last.saturating_sub(first) >= diff_view::FOLD_MIN_HIDDEN {
                    self.folds.push(first..last);
                }
                run += length;
                continue;
            }
            let changed = self.rows[run..end]
                .iter()
                .take_while(|row| !context(row))
                .count();
            self.emphasise(run..run + changed);
            self.changes += 1;
            run += changed;
        }
    }

    /// Pairs a change's removed lines with the added lines that replaced
    /// them, as the repository diff does, and marks the words that differ.
    fn emphasise(&mut self, block: Range<usize>) {
        let source = self.text;
        // Each side's rows, with their text.
        let (mut removed, mut added) = (Vec::new(), Vec::new());
        for index in block {
            if let Row::Line(line) = &self.rows[index] {
                let side = match line.kind {
                    DiffRowKind::Deletion => &mut removed,
                    _ => &mut added,
                };
                side.push((index, &source[line.text.clone()]));
            }
        }
        let text = |side: &[(usize, &'a str)]| -> Vec<&'a str> {
            side.iter().map(|&(_, text)| text).collect()
        };
        let (before, after) = diff_view::replacement_changes(
            &text(&removed),
            &text(&added),
            &mut self.pairing_budget,
            &mut self.intraline_budget,
            &self.uncancelled,
        )
        .unwrap_or_else(|_| unreachable!("a fresh token is never cancelled"));
        let changes = removed
            .iter()
            .zip(before)
            .chain(added.iter().zip(after))
            .map(|(&(index, _), changed)| (index, changed));
        for (index, changed) in changes {
            if let Row::Line(line) = &mut self.rows[index] {
                line.changed = changed;
            }
        }
    }

    fn push(&mut self, kind: DiffRowKind, text: Range<usize>, numbers: &mut [u32; 2]) {
        let source = self.text;
        let line = &source[text.clone()];
        let side = usize::from(kind != DiffRowKind::Deletion);
        let mut push_side = |side: usize| {
            self.sides[side].push_str(line);
            self.sides[side].push('\n');
            self.side_lines[side] += 1;
        };
        let (old_line, new_line) = match kind {
            DiffRowKind::Deletion => {
                push_side(0);
                self.deletions += 1;
                (Some(numbers[0]), None)
            }
            DiffRowKind::Addition => {
                push_side(1);
                self.additions += 1;
                (None, Some(numbers[1]))
            }
            _ => {
                push_side(0);
                push_side(1);
                (Some(numbers[0]), Some(numbers[1]))
            }
        };
        if kind != DiffRowKind::Context {
            let at = new_line.or(old_line).unwrap_or_default();
            self.changed_lines = Some(match self.changed_lines.take() {
                Some(lines) => lines.start.min(at)..lines.end.max(at + 1),
                None => at..at + 1,
            });
        }
        if old_line.is_some() {
            numbers[0] += 1;
        }
        if new_line.is_some() {
            numbers[1] += 1;
        }
        self.rows.push(Row::Line(Line {
            kind,
            old_line,
            new_line,
            text,
            changed: Vec::new(),
            side_line: self.side_lines[side],
            width: 0.0,
        }));
    }

    /// The patch's rows and the two sides it shows, or `None` where it is
    /// not a patch this can read.
    fn parse(mut self) -> Option<(Rows, [String; 2])> {
        let text = self.text;
        // What the open hunk has still to show of each side; `None` before
        // the first hunk.
        let mut remaining: Option<[u32; 2]> = None;
        let mut numbers = [0u32; 2];
        let mut hunk_start = 0;
        let mut previous: Option<Range<u32>> = None;
        let mut offset = 0;
        for raw in text.split_inclusive('\n') {
            let start = offset;
            offset += raw.len();
            let line = raw.strip_suffix('\n').unwrap_or(raw);
            let line = line.strip_suffix('\r').unwrap_or(line);
            if remaining.is_none_or(|remaining| remaining == [0, 0]) {
                if let Some([old, new]) = hunk_header(line) {
                    if remaining.is_some() {
                        self.close(hunk_start);
                    }
                    let covers = covered(old);
                    if let Some(previous) = previous {
                        let hidden = (self.origin == chat::LineOrigin::File
                            && covers.start >= previous.end)
                            .then(|| covers.start - previous.end);
                        if hidden != Some(0) {
                            self.rows.push(Row::Gap { hidden });
                        }
                    }
                    previous = Some(covers.clone());
                    numbers = [covers.start, covered(new).start];
                    remaining = Some([old.1, new.1]);
                    hunk_start = self.rows.len();
                    continue;
                }
                // A file's header, the next file's, and what else a tool says
                // between hunks, such as that the line before has no newline,
                // are not lines of the file. A changed or unchanged line
                // outside a hunk is a patch read from partway through, or one
                // whose ranges do not hold its lines.
                if is_header(line) || !matches!(line.as_bytes().first(), Some(b' ' | b'+' | b'-')) {
                    continue;
                }
                return None;
            }
            let counts = remaining.as_mut().expect("inside a hunk");
            // An empty line is an unchanged empty line whose space a tool
            // trimmed.
            let (kind, body) = match line.as_bytes().first() {
                None => (DiffRowKind::Context, 0),
                Some(b' ') => (DiffRowKind::Context, 1),
                Some(b'-') => (DiffRowKind::Deletion, 1),
                Some(b'+') => (DiffRowKind::Addition, 1),
                Some(b'\\') => continue,
                Some(_) => return None,
            };
            let [old, new] = counts;
            if kind != DiffRowKind::Addition {
                *old = old.checked_sub(1)?;
            }
            if kind != DiffRowKind::Deletion {
                *new = new.checked_sub(1)?;
            }
            self.push(kind, start + body..start + line.len(), &mut numbers);
        }
        // A patch cut short ends partway through its last hunk; what it has
        // is still numbered correctly, but its totals are not the edit's.
        let complete = remaining? == [0, 0];
        self.close(hunk_start);
        let lines = self
            .rows
            .iter()
            .filter(|row| matches!(row, Row::Line(_)))
            .count();
        let widest_number = self
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Line(line) => line.old_line.max(line.new_line),
                Row::Gap { .. } => None,
            })
            .max()
            .unwrap_or(0);
        let rows = Rows {
            rows: self.rows,
            folds: self.folds,
            lines,
            additions: self.additions,
            deletions: self.deletions,
            complete,
            location: (self.origin == chat::LineOrigin::File)
                .then(|| {
                    self.changed_lines.map(|lines| Location {
                        changes: self.changes,
                        first: lines.start,
                        last: lines.end - 1,
                    })
                })
                .flatten(),
            widest_number,
            syntax: DiffSyntax::default(),
        };
        Some((rows, self.sides))
    }
}

impl PatchModel {
    /// Reads `text` as a unified diff of `path`.
    ///
    /// `theme` colours its syntax, read from `path`'s name as the repository
    /// diff reads it; without one the lines are drawn in the text colour, as
    /// a caller chooses for a patch too long to highlight.
    pub fn new(
        text: Arc<str>,
        path: &Path,
        origin: chat::LineOrigin,
        theme: Option<crate::settings::SyntaxTheme>,
    ) -> Self {
        let rows = Self::rows_of(&text, path, origin, theme);
        Self {
            text,
            path: path.to_owned(),
            kind: chat::ChangeKind::Updated,
            cut: false,
            unpatchable: None,
            origin,
            theme,
            rows,
        }
    }

    /// The same patch, known to do `kind` to its file.
    #[must_use]
    pub fn of_kind(mut self, kind: chat::ChangeKind) -> Self {
        self.kind = kind;
        self
    }

    /// The same patch, whose text is only the beginning when `cut`.
    #[must_use]
    pub fn cut(mut self, cut: bool) -> Self {
        self.cut = cut;
        self
    }

    /// The same patch, whose lines make no patch to copy because of `reason`.
    #[must_use]
    pub fn unpatchable(mut self, reason: Option<&'static str>) -> Self {
        self.unpatchable = reason;
        self
    }

    /// The reason [`Self::unpatchable`] was given.
    #[must_use]
    pub const fn why_unpatchable(&self) -> Option<&'static str> {
        self.unpatchable
    }

    fn rows_of(
        text: &str,
        path: &Path,
        origin: chat::LineOrigin,
        theme: Option<crate::settings::SyntaxTheme>,
    ) -> Option<Rows> {
        let uncancelled = crate::repository::CancellationToken::new();
        let parser = Parser {
            text,
            origin,
            rows: Vec::new(),
            folds: Vec::new(),
            sides: Default::default(),
            side_lines: [0; 2],
            additions: 0,
            deletions: 0,
            changes: 0,
            changed_lines: None,
            // The repository diff's budgets for one comparison.
            pairing_budget: 1_000_000,
            intraline_budget: 4_000_000,
            uncancelled: uncancelled.clone(),
        };
        let (mut rows, sides) = parser.parse()?;
        if let Some(theme) = theme {
            rows.syntax =
                diff_view::highlight_comparison(&sides[0], &sides[1], path, theme, &uncancelled)
                    .unwrap_or_else(|_| unreachable!("a fresh token is never cancelled"));
        }
        let mut measurer = diff_view::LineMeasurer::default();
        let palettes = if theme.is_some() { 2 } else { 1 };
        for row in &mut rows.rows {
            let Row::Line(line) = row else { continue };
            let old = line.kind == DiffRowKind::Deletion;
            line.width = (0..palettes)
                .map(|palette| {
                    let syntax = rows.syntax.line(old, Some(line.side_line), palette == 1);
                    measurer.width(&text[line.text.clone()], syntax, iced::Font::MONOSPACE)
                })
                .fold(0.0, f32::max);
        }
        Some(rows)
    }

    #[cfg(test)]
    pub(crate) fn text(&self) -> &Arc<str> {
        &self.text
    }

    /// Whether the text is shown as it is, not as rows.
    pub fn is_raw(&self) -> bool {
        self.rows.is_none()
    }

    /// How many lines the patch carries, changed and unchanged.
    pub fn lines(&self) -> usize {
        self.rows.as_ref().map_or(0, |rows| rows.lines)
    }

    /// Whether the view still leaves lines out until the reader asks for
    /// more. Folded runs of unchanged lines don't count: they are labelled
    /// where they are.
    pub fn capped(&self, state: &ViewState) -> bool {
        self.rows
            .as_ref()
            .is_some_and(|rows| self.shown(rows, state).2)
    }

    /// The lines the patch adds and removes, if it has all of them.
    pub fn counts(&self) -> Option<(u32, u32)> {
        self.rows
            .as_ref()
            .filter(|rows| rows.complete)
            .map(|rows| (rows.additions, rows.deletions))
    }

    /// Where it changes the file. Only a patch numbered by file position
    /// can say.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the transcript's edit step (#3452) shows them")
    )]
    pub(crate) fn location(&self) -> Option<Location> {
        self.rows.as_ref().and_then(|rows| rows.location)
    }

    pub(crate) fn rows(&self) -> &[Row] {
        self.rows.as_ref().map_or(&[], |rows| &rows.rows)
    }
}

/// Which of a patch's folds are open and how far past its first rows it is
/// shown. A view keeps one per patch it shows, and starts it again for a
/// different patch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewState {
    unfolded: Vec<usize>,
    /// How many times the reader asked for more: each shows up to
    /// [`MORE_LINES`] lines in all, and the first opens every fold.
    more: usize,
    /// What is selected, which the drawn text changes without a message.
    selection: Cell<Option<Selection>>,
    keyboard: Cell<bool>,
}

/// What a reader asked of a drawn patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Show the unchanged lines a fold hides, by the fold's index.
    Unfold(usize),
    /// Show more of the patch: past its first [`SHOWN_ROWS`] rows, up to
    /// another [`MORE_LINES`] lines, with every fold open.
    ShowMore,
    /// Do this with the selected lines, as chosen in the menu.
    Text(DiffTextCommand),
    /// Clear the selection, as Escape does.
    Unselect,
}

impl ViewState {
    pub fn apply(&mut self, event: Event) {
        match event {
            Event::Unfold(fold) => {
                if !self.unfolded.contains(&fold) {
                    self.unfolded.push(fold);
                }
            }
            Event::ShowMore => self.more += 1,
            // The lines are the patch's: see [`PatchModel::update`].
            Event::Text(_) => {}
            Event::Unselect => {
                let caret = |held: Selection| Selection::caret(held.side, held.head);
                self.selection.set(self.selection.get().map(caret));
            }
        }
    }

    fn folded(&self, fold: usize) -> bool {
        self.more == 0 && !self.unfolded.contains(&fold)
    }
}

/// Where the files of a chat are, which what is copied names them from.
#[derive(Debug, Clone, Default)]
pub struct Place {
    /// The chat's folder. A line reference and a quote name a file from it.
    pub folder: PathBuf,
    /// The worktree that holds the folder. A patch names its file from here,
    /// as Git reads it, wherever in the worktree the patch is applied.
    pub worktree: Option<PathBuf>,
}

/// What the drawn patch fits into.
#[derive(Debug, Clone)]
pub struct Options {
    /// The width the patch is drawn in, which decides whether it keeps two
    /// gutters and scrolls sideways or keeps one and wraps.
    pub width: f32,
    /// Wrap long lines at any width, for a patch whose every character has to
    /// be in sight.
    pub wrap: bool,
    /// The syntax theme the view is drawn in. A model coloured in another
    /// is drawn in the text colour until it is built again.
    pub theme: crate::settings::SyntaxTheme,
    /// What the two sides are, which decides the colours their lines take.
    pub sides: Sides,
    /// Whether the menu offers to ask an agent about the selected lines. The
    /// caller answers that [`Event::Text`] with [`PatchModel::quote`].
    pub asks: bool,
    pub place: Place,
}

/// What a patch's two sides are.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Sides {
    /// A file before and after a change: its removed lines are drawn in the
    /// tone of a failure and its added lines in that of a success.
    #[default]
    Change,
    /// Two versions of a file, neither of them wrong, such as a conflict's:
    /// each side's lines are drawn in a hue that names it without judging it.
    Versions,
}

/// A drawn patch as text to select: its lines, by row, with what is selected
/// kept in the view's state. A copy takes the code alone, and the lines of a
/// fold inside the selection with it.
struct PatchText<'a> {
    model: &'a PatchModel,
    state: &'a ViewState,
    /// How many rows are drawn or folded; the rest wait to be asked for.
    rows: usize,
}

impl Document for PatchText<'_> {
    fn rows(&self) -> usize {
        self.rows
    }

    fn line(&self, _side: Side, row: usize) -> Option<&str> {
        match self.model.rows.as_ref()?.rows.get(row)? {
            Row::Line(line) => self.model.text.get(line.text.clone()),
            Row::Gap { .. } => None,
        }
    }

    fn neighbour(&self, row: usize, forward: bool) -> Option<usize> {
        if forward {
            Some(row + 1).filter(|row| *row < self.rows())
        } else {
            row.checked_sub(1)
        }
    }

    fn extent(&self, row: usize) -> (f32, f32) {
        (row as f32 * LINE_HEIGHT, LINE_HEIGHT)
    }

    fn selection(&self) -> Option<Selection> {
        self.state.selection.get()
    }

    fn select(&self, selection: Option<Selection>) {
        self.state.selection.set(selection);
    }

    fn has_keyboard(&self) -> bool {
        self.state.keyboard.get()
    }

    fn set_keyboard(&self, held: bool) {
        self.state.keyboard.set(held);
    }

    /// The patch is drawn whole inside a view that scrolls, so a caret could
    /// be moved out of sight.
    fn has_caret(&self) -> bool {
        false
    }

    fn row_id(&self, _side: Side, row: usize) -> widget::Id {
        widget::Id::new(format!("{}.{row}", self.name()))
    }
}

impl PatchText<'_> {
    fn name(&self) -> String {
        format!("patch.{:p}", Arc::as_ptr(&self.model.text))
    }

    fn text_without_removed(&self) -> Option<String> {
        let rows = &self.model.rows.as_ref()?.rows;
        text_without_removed(
            self,
            |row| matches!(rows.get(row), Some(Row::Line(line)) if line.kind == DiffRowKind::Deletion),
        )
    }
}

const NOTHING: &str = "Nothing is selected";
/// Why lines whose place in the file isn't known have no patch or reference.
const UNPLACED: &str = "The agent didn’t say where in the file these lines are";
/// Why a file outside every worktree, or in one not listed, has no patch.
const NO_WORKTREE: &str = "This file isn’t in a worktree Cagents knows";
/// Why a file the chat changed elsewhere has none.
const OUTSIDE: &str = "This file is outside the chat’s worktree";
const CUT: &str = "The change is cut off at the selected lines";
/// Why a change reported without the lines around it has no patch.
const LOOSE: &str = "The agent didn’t say which lines are around this change";
/// Why the whole text of a file that existed has no patch: Git refuses one
/// that adds lines to nothing where there is a file.
const REWRITTEN: &str = "The agent didn’t say what the file held before";

/// The lines selected in a patch, whole, as the menu's commands take them.
impl PatchModel {
    /// Follows `event` in `state`, the view of this patch. What is copied
    /// names the file from `place`, where that holds it.
    pub fn update<M: Send + 'static>(
        &self,
        state: &mut ViewState,
        event: Event,
        place: &Place,
    ) -> cosmic::app::Task<M> {
        let Event::Text(command) = event else {
            state.apply(event);
            return iced::Task::none();
        };
        if command == DiffTextCommand::SelectAll {
            let text = self.document(state);
            text.select(document::everything(&text, 0));
            return iced::widget::operation::focus(widget::Id::new(text.name()))
                .map(cosmic::Action::App);
        }
        self.copied(state, command, place)
            .map_or_else(iced::Task::none, |text| {
                super::text_copy::write_shared_literal(text.into())
            })
    }

    /// What `command` copies.
    fn copied(&self, state: &ViewState, command: DiffTextCommand, place: &Place) -> Option<String> {
        match command {
            DiffTextCommand::Copy => {
                let text = self.document(state);
                // A right-click on a line without text still copies the line.
                text.selected_text().or_else(|| {
                    let selection = text.selection()?;
                    text.line(selection.side, selection.head.row)
                        .map(str::to_owned)
                })
            }
            DiffTextCommand::CopyWithoutRemoved => self.document(state).text_without_removed(),
            DiffTextCommand::CopyPatch => self.patch(state, place),
            DiffTextCommand::CopyReference => self.reference(state, &place.folder),
            DiffTextCommand::StageLines
            | DiffTextCommand::RevertLines
            | DiffTextCommand::OpenInEditor
            | DiffTextCommand::AskAgent
            | DiffTextCommand::Comment
            | DiffTextCommand::StageChange
            | DiffTextCommand::RevertChange
            | DiffTextCommand::SelectAll
            | DiffTextCommand::Find => None,
        }
    }

    /// The selected lines as the beginning of a message about them, which
    /// come from [`chat::quotation::REPORTED`]. Lines of an excerpt are only
    /// said to be in the file.
    pub fn quote(&self, state: &ViewState, folder: &Path) -> Option<String> {
        self.selected(state).next()?;
        let reference = self
            .reference(state, folder)
            .unwrap_or_else(|| self.names(folder)[1].display().to_string());
        let comparison = chat::quotation::REPORTED;
        // A line stands for those the patch leaves out, but at either end.
        let rows = self.selected_rows(state);
        let is_gap = |row: &Row| matches!(row, Row::Gap { .. });
        let from = rows.iter().position(|row| !is_gap(row))?;
        let to = rows.iter().rposition(|row| !is_gap(row))?;
        let lines = rows[from..=to].iter().map(|row| match row {
            Row::Line(line) => (line.kind, &self.text[line.text.clone()]),
            Row::Gap { .. } => (DiffRowKind::Context, "…"),
        });
        Some(diff_quote::quote(&reference, comparison, &self.path, lines))
    }

    /// The patch as text to select, as far as `state` shows it.
    fn document<'a>(&'a self, state: &'a ViewState) -> PatchText<'a> {
        let rows = self
            .rows
            .as_ref()
            .map_or(0, |rows| rows.end_of(&self.shown(rows, state).0));
        PatchText {
            model: self,
            state,
            rows,
        }
    }

    fn selected_rows(&self, state: &ViewState) -> &[Row] {
        self.rows
            .as_ref()
            .zip(state.selection.get())
            .and_then(|(rows, held)| {
                let selected = held.rows();
                rows.rows
                    .get(selected.start..selected.end.min(rows.rows.len()))
            })
            .unwrap_or_default()
    }

    fn selected<'a>(&'a self, state: &ViewState) -> impl Iterator<Item = &'a Line> + Clone {
        self.selected_rows(state)
            .iter()
            .filter_map(|row| match row {
                Row::Line(line) => Some(line),
                Row::Gap { .. } => None,
            })
    }

    /// The file before the change and after it, as what is copied names them.
    fn names<'a>(&'a self, folder: &Path) -> [&'a Path; 2] {
        let old = match &self.kind {
            chat::ChangeKind::Renamed { from } => Path::new(from),
            _ => self.path.as_path(),
        };
        [old, self.path.as_path()].map(|path| path.strip_prefix(folder).unwrap_or(path))
    }

    /// Where the selected lines are. Excerpts can't say.
    fn reference(&self, state: &ViewState, folder: &Path) -> Option<String> {
        if self.origin != chat::LineOrigin::File {
            return None;
        }
        let [old, new] = self.names(folder);
        let numbers = self.selected(state).map(|line| {
            let changed = line.kind != DiffRowKind::Context;
            (line.old_line, line.new_line, changed)
        });
        diff_quote::reference(numbers, old, new, false)
    }

    /// The file as a patch names it: from the root of the worktree. A rename
    /// is a change of its own, which no selected line asks for, so a renamed
    /// file has the name it had.
    fn patched_file(&self, place: &Place) -> Result<PathBuf, &'static str> {
        let worktree = place.worktree.as_deref().ok_or(NO_WORKTREE)?;
        let [old, new] = self.names(Path::new(""));
        let creates = self.kind == chat::ChangeKind::Added;
        let path = place.folder.join(if creates { new } else { old });
        path.strip_prefix(worktree)
            .ok()
            .map(|path| path.components().collect::<PathBuf>())
            .filter(|path| {
                path.components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
            })
            .ok_or(OUTSIDE)
    }

    /// The last row, when its line may not be whole.
    fn cut_row(&self) -> Option<usize> {
        let rows = self.rows.as_ref()?;
        (self.cut || !rows.complete)
            .then(|| rows.rows.len().checked_sub(1))
            .flatten()
    }

    /// Whether the `selected` rows take in the row `cut`, or change lines with
    /// none kept between them and it. Git takes a hunk that ends in a change
    /// for the end of the file, and could make the change there. A file it
    /// makes has nowhere else to put them.
    fn meets(&self, selected: &Range<usize>, cut: usize) -> bool {
        if selected.contains(&cut) || self.kind == chat::ChangeKind::Added {
            return selected.contains(&cut);
        }
        self.rows()[..cut]
            .iter()
            .enumerate()
            .rev()
            .map_while(|(at, row)| match row {
                Row::Line(line) => Some((selected.contains(&at), line.kind)),
                Row::Gap { .. } => None,
            })
            // An added line that isn't selected isn't in the patch.
            .find(|(selected, kind)| *selected || *kind != DiffRowKind::Addition)
            .is_some_and(|(selected, kind)| selected && kind != DiffRowKind::Context)
    }

    /// Whether some hunk was reported without the lines around it, and has no
    /// line kept after the last of the `selected` changes. Git makes such a
    /// change at the end of the file, wherever the hunk's numbers put it. A
    /// hunk that begins with kept lines ends with some too, unless the file
    /// ends there.
    fn loose(&self, selected: &Range<usize>) -> bool {
        let mut index = 0;
        self.rows()
            .split(|row| matches!(row, Row::Gap { .. }))
            .any(|run| {
                let start = index;
                index += run.len() + 1;
                let Some(Row::Line(first)) = run.first() else {
                    return false;
                };
                first.kind != DiffRowKind::Context
                    && first.old_line.or(first.new_line) > Some(1)
                    && run
                        .iter()
                        .enumerate()
                        .rev()
                        .filter_map(|(at, row)| match row {
                            Row::Line(line) => Some((selected.contains(&(start + at)), line.kind)),
                            Row::Gap { .. } => None,
                        })
                        // An added line that isn't selected isn't in the patch.
                        .find(|(selected, kind)| *selected || *kind != DiffRowKind::Addition)
                        .is_some_and(|(selected, kind)| selected && kind != DiffRowKind::Context)
            })
    }

    /// Whether it adds a file's lines to nothing, though the file was there.
    fn rewrites(&self) -> bool {
        self.kind != chat::ChangeKind::Added
            && self
                .text
                .lines()
                .filter_map(hunk_header)
                .any(|[old, _]| old == (0, 0))
    }

    /// Why the selected lines make no patch, if they don't.
    fn patch_refusal(&self, state: &ViewState, place: &Place) -> Option<&'static str> {
        let Some(selected) = state.selection.get().map(|held| held.rows()) else {
            return Some(NOTHING);
        };
        let refusal = (self.origin != chat::LineOrigin::File)
            .then_some(UNPLACED)
            .or(self.unpatchable)
            .or_else(|| self.rewrites().then_some(REWRITTEN))
            .or_else(|| self.patched_file(place).err());
        if refusal.is_some() {
            return refusal;
        }
        if self.cut_row().is_some_and(|cut| self.meets(&selected, cut)) {
            return Some(CUT);
        }
        if self.kind != chat::ChangeKind::Added && self.loose(&selected) {
            return Some(LOOSE);
        }
        self.selected(state)
            .all(|line| line.kind == DiffRowKind::Context)
            .then_some("No changed line is selected")
    }

    /// A patch that makes only the selected changes to the version before
    /// this one, with as much around them as this one has.
    fn patch(&self, state: &ViewState, place: &Place) -> Option<String> {
        if self.patch_refusal(state, place).is_some() {
            return None;
        }
        let name = self.patched_file(place).ok()?;
        let rows = self.rows.as_ref()?;
        let selected = state.selection.get()?.rows();
        let cut = self.cut_row();

        // So that every line has an ending, but where the patch says that the
        // file's last one has none.
        let text = format!("{}\n", self.text);
        let whole = |line: &Line| {
            let start = line.text.start;
            let end = text[start..]
                .find('\n')
                .map_or(text.len(), |end| start + end);
            if text[end..].starts_with("\n\\") {
                &text[start..end]
            } else {
                &text[start..=end]
            }
        };
        let mut runs = Vec::new();
        // How many more lines the new version has than the old one so far.
        let mut shift = 0i64;
        let mut index = 0;
        for run in rows.rows.split(|row| matches!(row, Row::Gap { .. })) {
            let lines: Vec<(bool, &Line)> = run
                .iter()
                .enumerate()
                .map(|(at, row)| (index + at, row))
                .filter(|(at, _)| Some(*at) != cut)
                .filter_map(|(at, row)| match row {
                    Row::Line(line) => Some((selected.contains(&at), line)),
                    Row::Gap { .. } => None,
                })
                .collect();
            index += run.len() + 1;
            // A run that only adds lines names no old one.
            let first = lines
                .iter()
                .find_map(|(_, line)| line.old_line.map(i64::from))
                .or_else(|| Some(i64::from(lines.first()?.1.new_line?) - shift));
            let mut edits = Vec::with_capacity(lines.len());
            // One change removes lines, then adds those that replace them.
            for change in lines.chunk_by(|(_, line), (_, next)| {
                line.kind == next.kind
                    || (line.kind, next.kind) == (DiffRowKind::Deletion, DiffRowKind::Addition)
            }) {
                let (added, old): (Vec<_>, Vec<_>) = change
                    .iter()
                    .copied()
                    .partition(|(_, line)| line.kind == DiffRowKind::Addition);
                shift += added.len() as i64;
                shift -= old
                    .iter()
                    .filter(|(_, line)| line.kind == DiffRowKind::Deletion)
                    .count() as i64;
                edits.extend(diff_quote::replaced(
                    old.into_iter().map(|(selected, line)| {
                        let removed = selected && line.kind == DiffRowKind::Deletion;
                        (whole(line), removed)
                    }),
                    added
                        .into_iter()
                        .filter(|(selected, _)| *selected)
                        .map(|(_, line)| whole(line)),
                ));
            }
            let lead = first.map_or(0, |first| usize::try_from(first - 1).unwrap_or(0));
            runs.push((lead, edits));
        }

        let creates = self.kind == chat::ChangeKind::Added;
        let deletes = self.kind == chat::ChangeKind::Deleted
            && cut.is_none()
            && matches!(&runs[..], [(0, edits)]
                if edits.iter().all(|edit| matches!(edit, Edit::Remove(_))));
        let mode = self
            .text
            .lines()
            .take_while(|line| !line.starts_with("@@"))
            .find_map(|line| {
                line.strip_prefix("new file mode ")
                    .or_else(|| line.strip_prefix("deleted file mode "))
            })
            .unwrap_or("100644");
        Some(diff_quote::patch(&name, mode, creates, deletes, runs))
    }

    /// The menu, for the lines selected as it opens.
    fn menu<M: Clone + 'static>(
        &self,
        state: &ViewState,
        options: &Options,
        on_event: &dyn Fn(Event) -> M,
    ) -> Vec<widget::menu::Tree<M>> {
        let nothing = self.selected(state).next().is_none().then_some(NOTHING);
        let unplaced = nothing.or((self.origin != chat::LineOrigin::File).then_some(UNPLACED));
        // Of two versions neither has removed lines.
        let removes = options.sides == Sides::Change;
        let mut groups = vec![copy_entries(
            removes && self.document(state).text_without_removed().is_some(),
            nothing,
            nothing.or_else(|| self.patch_refusal(state, &options.place)),
            unplaced,
        )];
        if options.asks {
            groups.push(vec![(
                "Ask about these lines".into(),
                DiffTextCommand::AskAgent,
                nothing,
            )]);
        }
        groups.push(vec![(
            "Select all".into(),
            DiffTextCommand::SelectAll,
            None,
        )]);
        // Nothing here is staged or reverted.
        text_menu(groups, false, &|command| on_event(Event::Text(command)))
    }
}

impl Rows {
    /// Past the last row that `shown` draws or folds.
    fn end_of(&self, shown: &[Shown]) -> usize {
        shown
            .iter()
            .rev()
            .find_map(|shown| match *shown {
                Shown::Line(index) => Some(index + 1),
                Shown::Fold { fold, .. } => Some(self.folds[fold].end),
                Shown::Gap(_) => None,
            })
            .unwrap_or(0)
    }
}

/// A row as the view shows it: a line, or a fold or gap in its place.
enum Shown {
    Line(usize),
    Fold { fold: usize, hidden: usize },
    Gap(Option<u32>),
}

/// Which gutters a view keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gutters {
    /// Excerpt numbers say nothing about where the lines are.
    None,
    /// The new line's number, or the old one for a removed line.
    One,
    Both,
}

impl Gutters {
    fn of(origin: chat::LineOrigin, narrow: bool) -> Self {
        match (origin, narrow) {
            (chat::LineOrigin::Excerpt, _) => Self::None,
            (chat::LineOrigin::File, true) => Self::One,
            (chat::LineOrigin::File, false) => Self::Both,
        }
    }
}

/// The label of the control that shows more of a patch whose first `shown`
/// of `total` lines are drawn, after the reader asked for more `more` times.
fn more_label(shown: usize, total: usize, more: usize) -> String {
    let next = ((more + 1) * MORE_LINES).saturating_sub(shown);
    let left = total.saturating_sub(shown);
    if next >= left {
        format!("Show all {total} lines")
    } else {
        format!("Show {next} more lines")
    }
}

fn tinted<'a, M: 'a>(
    content: impl Into<Element<'a, M>>,
    background: iced::Color,
) -> widget::Container<'a, M, cosmic::Theme> {
    widget::container(content).class(cosmic::theme::Container::custom(move |_| {
        iced::widget::container::Style {
            background: Some(iced::Background::Color(background)),
            ..Default::default()
        }
    }))
}

impl PatchModel {
    /// The rows the view shows, folded and capped as `state` has them, how
    /// many of the patch's lines they show, and whether the cap left rows
    /// out.
    fn shown(&self, rows: &Rows, state: &ViewState) -> (Vec<Shown>, usize, bool) {
        let mut shown = Vec::new();
        let mut lines = 0;
        let mut folds = rows.folds.iter().enumerate().peekable();
        let mut index = 0;
        while index < rows.rows.len() {
            let full = if state.more == 0 {
                shown.len() == SHOWN_ROWS
            } else {
                lines == state.more * MORE_LINES && matches!(rows.rows[index], Row::Line(_))
            };
            if full {
                return (shown, lines, true);
            }
            while folds.next_if(|(_, fold)| fold.end <= index).is_some() {}
            if let Some(&(fold, range)) = folds.peek()
                && range.start == index
                && state.folded(fold)
            {
                shown.push(Shown::Fold {
                    fold,
                    hidden: range.len(),
                });
                index = range.end;
                continue;
            }
            shown.push(match &rows.rows[index] {
                Row::Line(_) => {
                    lines += 1;
                    Shown::Line(index)
                }
                Row::Gap { hidden } => Shown::Gap(*hidden),
            });
            index += 1;
        }
        (shown, lines, false)
    }

    /// The patch drawn as rows, or `None` for text that is to be shown as
    /// it is.
    pub fn view<'a, M: Clone + 'static>(
        &'a self,
        state: &'a ViewState,
        options: Options,
        on_event: impl Fn(Event) -> M + 'a,
    ) -> Option<Element<'a, M>> {
        let rows = self.rows.as_ref()?;
        let theme = cosmic::theme::active();
        let palette = match options.sides {
            Sides::Change => DiffPalette::new(&theme),
            Sides::Versions => DiffPalette::versions(&theme),
        };
        let syntax = self.theme == Some(options.theme);
        let narrow = options.wrap || options.width < NARROW_WIDTH;
        let gutters = Gutters::of(self.origin, narrow);
        let digits = rows.widest_number.max(1).ilog10() as f32 + 1.0;
        let gutter = digits.max(2.0) * design::text_caption() * 2.0 / 3.0 + 2.0 * space::XS;
        let gutter_width = match gutters {
            Gutters::None => 0.0,
            Gutters::One => gutter,
            Gutters::Both => 2.0 * gutter,
        };
        let (shown, lines, capped) = self.shown(rows, state);
        let number = |line: Option<u32>| -> Element<'a, M> {
            widget::container(
                widget::text(line.map_or_else(String::new, |line| line.to_string()))
                    .size(design::text_caption())
                    .font(iced::Font::MONOSPACE)
                    .line_height(iced::widget::text::LineHeight::Absolute(iced::Pixels(
                        LINE_HEIGHT,
                    )))
                    .class(cosmic::theme::Text::Custom(diff_view::diff_gutter_text))
                    .align_x(Alignment::End)
                    .width(Length::Fill),
            )
            .padding([0.0, space::XS])
            .width(gutter)
            .into()
        };
        let numbers = |line: &Line| -> Vec<Element<'a, M>> {
            match gutters {
                Gutters::None => Vec::new(),
                Gutters::One => vec![number(line.new_line.or(line.old_line))],
                Gutters::Both => vec![number(line.old_line), number(line.new_line)],
            }
        };
        let marker = |kind: DiffRowKind| -> Element<'a, M> {
            widget::text(match kind {
                DiffRowKind::Addition => "+",
                DiffRowKind::Deletion => "−",
                _ => "",
            })
            .size(CODE_SIZE)
            .font(iced::Font::MONOSPACE)
            .line_height(iced::widget::text::LineHeight::Absolute(iced::Pixels(
                LINE_HEIGHT,
            )))
            .class(cosmic::theme::Text::Custom(diff_view::diff_gutter_text))
            .align_x(Alignment::Center)
            .width(MARKER_WIDTH)
            .into()
        };
        let patch = PatchText {
            model: self,
            state,
            rows: rows.end_of(&shown),
        };
        let name = widget::Id::new(patch.name());
        let patch: Rc<dyn Document + 'a> = Rc::new(patch);
        let line_code = |index: usize, line: &'a Line| -> Element<'a, M> {
            let spans = diff_view::styled_line_spans::<()>(
                &self.text[line.text.clone()],
                &line.changed,
                if syntax {
                    rows.syntax.line(
                        line.kind == DiffRowKind::Deletion,
                        Some(line.side_line),
                        palette.dark,
                    )
                } else {
                    &[]
                },
                line.kind,
                &palette,
                Some(iced::font::Family::Monospace),
            );
            crate::text_selection::rich(spans)
                .size(CODE_SIZE)
                .font(iced::Font::MONOSPACE)
                .line_height(iced::widget::text::LineHeight::Absolute(iced::Pixels(
                    LINE_HEIGHT,
                )))
                .wrapping(if narrow {
                    iced::widget::text::Wrapping::WordOrGlyph
                } else {
                    iced::widget::text::Wrapping::None
                })
                .row(Rc::clone(&patch), 0, index)
                .into()
        };
        let line_of = |index: usize| match &rows.rows[index] {
            Row::Line(line) => line,
            Row::Gap { .. } => unreachable!("a shown line is a line"),
        };
        let fold_label = |hidden: usize| {
            format!(
                "{hidden} unchanged {}",
                if hidden == 1 { "line" } else { "lines" }
            )
        };
        let gap_label = |hidden: Option<u32>| match hidden {
            Some(1) => "1 line not in this patch".to_owned(),
            Some(hidden) => format!("{hidden} lines not in this patch"),
            None => "Lines not in this patch".to_owned(),
        };
        let separator_background = diff_view::diff_fold_background(&theme);
        let fold_button = |fold: usize, hidden: usize| -> Element<'a, M> {
            let label = fold_label(hidden);
            widget::button::custom(
                widget::row::with_children(vec![
                    crate::ui_controls::passive_icon(
                        crate::ui_controls::Icon::ExpandAll,
                        design::COMPACT_ICON_SIZE,
                    ),
                    design::caption(label.clone()).into(),
                ])
                .spacing(space::XS)
                .align_y(Alignment::Center),
            )
            .name(format!("Show {label}"))
            .class(crate::ui_controls::button::quiet_class())
            .padding([0.0, space::XS])
            .height(SEPARATOR_HEIGHT)
            .on_press(on_event(Event::Unfold(fold)))
            .into()
        };
        let washed = |fold: usize, row: Element<'a, M>| -> Element<'a, M> {
            let hidden = rows.folds[fold].clone();
            iced::widget::stack([row, document::wash(Rc::clone(&patch), hidden)]).into()
        };
        let gap = |hidden: Option<u32>| -> Element<'a, M> {
            widget::container(design::caption(gap_label(hidden)))
                .padding([0.0, space::XS])
                .height(SEPARATOR_HEIGHT)
                .align_y(Alignment::Center)
                .into()
        };
        let body: Element<'a, M> = if narrow {
            let rows: Vec<Element<'a, M>> = shown
                .iter()
                .map(|shown| match *shown {
                    Shown::Line(index) => {
                        let line = line_of(index);
                        let mut cells = numbers(line);
                        cells.push(marker(line.kind));
                        cells.push(
                            widget::container(line_code(index, line))
                                .padding([0.0, CODE_PADDING])
                                .width(Length::Fill)
                                .into(),
                        );
                        tinted(
                            widget::row::with_children(cells).align_y(Alignment::Start),
                            palette.row_background(line.kind),
                        )
                        .width(Length::Fill)
                        .into()
                    }
                    Shown::Fold { fold, hidden } => washed(
                        fold,
                        tinted(fold_button(fold, hidden), separator_background)
                            .padding(iced::Padding::ZERO.left(gutter_width))
                            .width(Length::Fill)
                            .into(),
                    ),
                    Shown::Gap(hidden) => tinted(gap(hidden), separator_background)
                        .padding(iced::Padding::ZERO.left(gutter_width))
                        .width(Length::Fill)
                        .into(),
                })
                .collect();
            widget::column::with_children(rows)
                .width(Length::Fill)
                .into()
        } else {
            let scale = CODE_SIZE / diff_view::DIFF_FONT_SIZE;
            let widest = shown
                .iter()
                .filter_map(|shown| match *shown {
                    Shown::Line(index) => Some(line_of(index).width),
                    _ => None,
                })
                .fold(0.0, f32::max);
            let available = (options.width - gutter_width).max(0.0);
            let needed = (widest * scale + MARKER_WIDTH + 2.0 * CODE_PADDING).ceil();
            let code_width = needed.max(available);
            // The thumb of a line too long for the view gets its own rail
            // rather than covering the last row.
            let overflows = needed > available;
            let mut gutter_cells: Vec<Element<'a, M>> = Vec::new();
            let mut code_cells: Vec<Element<'a, M>> = Vec::new();
            for shown in &shown {
                match *shown {
                    Shown::Line(index) => {
                        let line = line_of(index);
                        let background = palette.row_background(line.kind);
                        if gutters != Gutters::None {
                            gutter_cells.push(
                                tinted(widget::row::with_children(numbers(line)), background)
                                    .height(LINE_HEIGHT)
                                    .into(),
                            );
                        }
                        code_cells.push(
                            tinted(
                                widget::row::with_children(vec![
                                    marker(line.kind),
                                    widget::container(line_code(index, line))
                                        .padding([0.0, CODE_PADDING])
                                        .into(),
                                ]),
                                background,
                            )
                            .width(code_width)
                            .height(LINE_HEIGHT)
                            .into(),
                        );
                    }
                    Shown::Fold { fold, hidden } => {
                        if gutters != Gutters::None {
                            // The fold's icon sits over the numbers it hides;
                            // the labelled control beside it is the one focus
                            // reaches.
                            gutter_cells.push(
                                widget::mouse_area(
                                    tinted(
                                        crate::ui_controls::passive_icon(
                                            crate::ui_controls::Icon::ExpandAll,
                                            design::COMPACT_ICON_SIZE,
                                        ),
                                        separator_background,
                                    )
                                    .center_x(gutter_width)
                                    .center_y(SEPARATOR_HEIGHT),
                                )
                                .on_press(on_event(Event::Unfold(fold)))
                                .interaction(iced::mouse::Interaction::Pointer)
                                .into(),
                            );
                        }
                        code_cells.push(washed(
                            fold,
                            tinted(
                                widget::button::custom(design::caption(fold_label(hidden)))
                                    .name(format!("Show {}", fold_label(hidden)))
                                    .class(crate::ui_controls::button::quiet_class())
                                    .padding([0.0, space::XS])
                                    .height(SEPARATOR_HEIGHT)
                                    .on_press(on_event(Event::Unfold(fold))),
                                separator_background,
                            )
                            .width(code_width)
                            .into(),
                        ));
                    }
                    Shown::Gap(hidden) => {
                        if gutters != Gutters::None {
                            gutter_cells.push(
                                tinted(
                                    widget::Space::new()
                                        .width(gutter_width)
                                        .height(SEPARATOR_HEIGHT),
                                    separator_background,
                                )
                                .into(),
                            );
                        }
                        code_cells.push(
                            tinted(gap(hidden), separator_background)
                                .width(code_width)
                                .into(),
                        );
                    }
                }
            }
            let code = widget::scrollable(widget::column::with_children(code_cells).padding(
                if overflows {
                    design::with_horizontal_rail(iced::Padding::ZERO)
                } else {
                    iced::Padding::ZERO
                },
            ))
            .direction(iced::widget::scrollable::Direction::Horizontal(
                design::scrollbar(),
            ))
            .width(Length::Fill);
            let mut columns: Vec<Element<'a, M>> = Vec::new();
            if gutters != Gutters::None {
                columns.push(
                    widget::column::with_children(gutter_cells)
                        .width(gutter_width)
                        .into(),
                );
            }
            columns.push(code.into());
            widget::row::with_children(columns)
                .align_y(Alignment::Start)
                .width(Length::Fill)
                .into()
        };
        let unselect = on_event(Event::Unselect);
        let selected = Rc::clone(&patch);
        let body = document::document_with_keys(
            body,
            Rc::clone(&patch),
            name,
            "Changes".to_owned(),
            vec![Column {
                side: 0,
                left: gutter_width,
                right: f32::INFINITY,
            }],
            // Told rather than done unseen: the same key pressed again may be
            // an answer around the patch.
            move |key| {
                let escape = matches!(key, Key::Named(Named::Escape));
                let selected = selected.selection().is_some_and(|held| !held.is_empty());
                (escape && selected).then(|| unselect.clone())
            },
        );
        let more = capped.then(|| {
            Element::from(
                widget::row::with_children(vec![
                    crate::ui_controls::button::quiet(more_label(lines, rows.lines, state.more))
                        .on_press(on_event(Event::ShowMore))
                        .into(),
                    widget::Space::new().width(Length::Fill).into(),
                    design::caption(format!("{lines} of {} lines shown", rows.lines)).into(),
                ])
                .align_y(Alignment::Center)
                .padding([space::XXS, space::XS]),
            )
        });
        let body = crate::interaction::context_menu_lazy(body, move || {
            self.menu(state, &options, &on_event)
        });
        let mut parts = vec![body];
        parts.extend(more);
        Some(
            widget::container(widget::column::with_children(parts))
                .width(Length::Fill)
                .into(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(text: &str, origin: chat::LineOrigin) -> PatchModel {
        PatchModel::new(text.into(), Path::new("src/lib.rs"), origin, None)
    }

    fn file(text: &str) -> PatchModel {
        model(text, chat::LineOrigin::File)
    }

    /// Each row as `kind old new text`, or a gap as `gap N`.
    fn outline(model: &PatchModel) -> Vec<String> {
        model
            .rows()
            .iter()
            .map(|row| match row {
                Row::Line(line) => format!(
                    "{} {} {} {}",
                    match line.kind {
                        DiffRowKind::Addition => "+",
                        DiffRowKind::Deletion => "-",
                        _ => " ",
                    },
                    line.old_line.map_or("_".into(), |line| line.to_string()),
                    line.new_line.map_or("_".into(), |line| line.to_string()),
                    &model.text()[line.text.clone()],
                ),
                Row::Gap { hidden } => {
                    format!(
                        "gap {}",
                        hidden.map_or("?".into(), |hidden| hidden.to_string())
                    )
                }
            })
            .collect()
    }

    fn context(lines: std::ops::RangeInclusive<u32>) -> String {
        lines.map(|line| format!(" line {line}\n")).collect()
    }

    #[test]
    fn file_headers_are_metadata_and_hunk_headers_become_numbers() {
        let patch = file(
            "diff --git a/src/lib.rs b/src/lib.rs\nindex 1234567..89abcde 100644\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -3,3 +3,3 @@ fn main() {\n keep\r\n-old\n+new\n tail\n",
        );
        assert_eq!(
            outline(&patch),
            ["  3 3 keep", "- 4 _ old", "+ _ 4 new", "  5 5 tail"]
        );
        assert_eq!(patch.counts(), Some((1, 1)));
        assert_eq!(
            patch.location(),
            Some(Location {
                changes: 1,
                first: 4,
                last: 4
            })
        );
    }

    #[test]
    fn hunks_are_separated_by_the_lines_between_them() {
        let patch = file(
            "@@ -1,2 +1,2 @@\n-a\n+b\n c\n@@ -3,1 +3,1 @@\n-d\n+e\n@@ -10,1 +10,2 @@\n f\n+g\n",
        );
        assert_eq!(
            outline(&patch),
            [
                "- 1 _ a",
                "+ _ 1 b",
                "  2 2 c",
                // Line 3 follows line 2 directly: nothing lies between.
                "- 3 _ d",
                "+ _ 3 e",
                "gap 6",
                "  10 10 f",
                "+ _ 11 g",
            ]
        );
        assert_eq!(
            patch.location(),
            Some(Location {
                changes: 3,
                first: 1,
                last: 11
            })
        );
        let excerpt = model(
            "@@ -1,1 +1,1 @@\n-a\n+b\n@@ -1,1 +1,1 @@\n-c\n+d\n",
            chat::LineOrigin::Excerpt,
        );
        assert_eq!(
            outline(&excerpt)[2],
            "gap ?",
            "an excerpt's hunks are unplaced"
        );
        assert_eq!(excerpt.location(), None);
    }

    #[test]
    fn an_empty_range_is_numbered_from_the_line_before_it() {
        let added = file("--- /dev/null\n+++ b/new.rs\n@@ -0,0 +1,2 @@\n+one\n+two\n");
        assert_eq!(outline(&added), ["+ _ 1 one", "+ _ 2 two"]);
        let deleted = file("@@ -1,2 +0,0 @@\n-one\n-two\n");
        assert_eq!(outline(&deleted), ["- 1 _ one", "- 2 _ two"]);
        assert_eq!(deleted.counts(), Some((0, 2)));
    }

    #[test]
    fn no_newline_markers_and_trimmed_blank_lines_are_not_rows() {
        let patch = file(
            "@@ -1,3 +1,3 @@\n a\n\n-b\n\\ No newline at end of file\n+c\n\\ No newline at end of file\n",
        );
        assert_eq!(outline(&patch), ["  1 1 a", "  2 2 ", "- 3 _ b", "+ _ 3 c"]);
    }

    #[test]
    fn long_unchanged_runs_fold_and_keep_context_beside_each_change() {
        let mut text = String::from("@@ -1,24 +1,24 @@\n-a\n+b\n");
        text += &context(2..=11);
        text += "-c\n+d\n";
        // Seven lines between changes keep three each side and hide one,
        // too few to be worth a row.
        text += &context(13..=19);
        text += "-e\n+f\n";
        text += &context(21..=24);
        // Rows: a and b, ten unchanged (2..12), c and d, seven (14..21), e
        // and f, and four that end the hunk (23..27), with no change after
        // them to keep context for but too few to fold.
        assert_eq!(file(&text).rows.unwrap().folds, [5..9]);
    }

    #[test]
    fn malformed_text_and_a_page_that_starts_inside_a_hunk_are_shown_as_text() {
        for text in [
            "opaque provider patch",
            "@@ gibberish\n+new\n",
            "@@ -0,0 +1,0 @@\n+unaccounted\n",
            "@@ -1 +1 @@\n-old\n+new\n+extra\n",
            "@@ -1,2 +1,2 @@\n x\nstray\n",
            // The second page of a long patch.
            " context\n+added\n@@ -9 +9 @@\n-a\n+b\n",
            // Numbers past the last a line can have.
            "@@ -4294967295,2 +1 @@\n x\n-y\n",
            "",
        ] {
            assert!(file(text).is_raw(), "{text:?}");
        }
    }

    /// The conversation's file list counts a patch's lines with the store's
    /// own reader; a patch the view reads must total the same.
    #[test]
    fn totals_agree_with_the_file_list_counts() {
        for (text, counts) in [
            (
                "@@ -1,2 +1,2 @@\n--- marker\n-old\n+++ marker\n+new\n",
                Some((2, 2)),
            ),
            ("@@ -0,0 +1,0 @@\n", Some((0, 0))),
            ("@@ -1 +1 @@\n-old\n", None),
            (
                "@@ -1 +1 @@\n-old\n+new\n\\ No newline at end of file\n--- a/b.rs\n+++ b/b.rs\n@@ -0,0 +1 @@\n+another\n",
                Some((2, 1)),
            ),
        ] {
            assert_eq!(file(text).counts(), counts, "{text:?}");
        }
        let truncated = file("@@ -1,3 +1,3 @@\n a\n-b\n");
        assert!(
            !truncated.is_raw(),
            "a cut-short page still shows its lines"
        );
        assert_eq!(outline(&truncated), ["  1 1 a", "- 2 _ b"]);
    }

    #[test]
    fn replaced_lines_mark_only_the_words_that_changed() {
        let patch =
            file("@@ -1,2 +1,2 @@\n-let total = count + 1;\n-unrelated\n+let total = count + 2;\n");
        let Row::Line(old) = &patch.rows()[0] else {
            panic!("a line")
        };
        let Row::Line(new) = &patch.rows()[2] else {
            panic!("a line")
        };
        let line = &patch.text()[old.text.clone()];
        assert_eq!(
            old.changed
                .iter()
                .map(|range| &line[range.clone()])
                .collect::<Vec<_>>(),
            ["1"]
        );
        let line = &patch.text()[new.text.clone()];
        assert_eq!(
            new.changed
                .iter()
                .map(|range| &line[range.clone()])
                .collect::<Vec<_>>(),
            ["2"]
        );
        let Row::Line(unpaired) = &patch.rows()[1] else {
            panic!("a line")
        };
        assert_eq!(unpaired.changed, [0.."unrelated".len()]);
    }

    #[test]
    fn excerpts_show_no_numbers_and_narrow_views_keep_one() {
        assert_eq!(Gutters::of(chat::LineOrigin::Excerpt, false), Gutters::None);
        assert_eq!(Gutters::of(chat::LineOrigin::Excerpt, true), Gutters::None);
        assert_eq!(Gutters::of(chat::LineOrigin::File, true), Gutters::One);
        assert_eq!(Gutters::of(chat::LineOrigin::File, false), Gutters::Both);
    }

    #[test]
    fn a_long_patch_shows_its_first_rows_until_asked_and_folds_open_in_place() {
        let mut text = String::from("@@ -1,40 +1,41 @@\n+first\n");
        text += &context(1..=40);
        let patch = file(&text);
        let rows = patch.rows.as_ref().unwrap();
        // The run ends the hunk, so only the side by the change keeps
        // context.
        assert_eq!(rows.folds, [4..41]);
        let mut state = ViewState::default();
        let (shown, lines, capped) = patch.shown(rows, &state);
        assert!(!capped, "a fold is one row, so these fit");
        assert!(matches!(
            shown[..],
            [
                Shown::Line(0),
                Shown::Line(1),
                Shown::Line(2),
                Shown::Line(3),
                Shown::Fold {
                    fold: 0,
                    hidden: 37
                }
            ]
        ));
        assert_eq!(lines, 4);
        state.apply(Event::Unfold(0));
        let (shown, lines, capped) = patch.shown(rows, &state);
        assert_eq!(shown.len(), SHOWN_ROWS);
        assert_eq!(lines, SHOWN_ROWS);
        assert!(capped);
        assert_eq!(more_label(lines, rows.lines, 0), "Show all 41 lines");
        state.apply(Event::ShowMore);
        let (_, lines, capped) = patch.shown(rows, &state);
        assert_eq!((lines, capped), (41, false));
        // Showing more opens the folds that were still closed.
        let mut state = ViewState::default();
        state.apply(Event::ShowMore);
        let (shown, lines, capped) = patch.shown(rows, &state);
        assert_eq!((shown.len(), lines, capped), (41, 41, false));
    }

    /// A copy takes the code of what is selected, with the lines of a fold in
    /// it and without any that the view has not shown yet.
    #[test]
    fn a_copy_includes_a_fold_and_nothing_past_what_is_shown() {
        let text = format!("@@ -1,21 +1,21 @@\n-old\n+new\n{}", context(2..=21));
        let patch = file(&text);
        let state = ViewState::default();
        let document = |rows| PatchText {
            model: &patch,
            state: &state,
            rows,
        };
        let all = document(patch.rows().len());
        all.select(document::everything(&all, 0));
        let copied = all.selected_text().unwrap();
        assert!(copied.starts_with("old\nnew\n"));
        assert_eq!(copied.lines().count(), 22);
        let fold = patch.rows.as_ref().unwrap().folds[0].clone();
        assert!(all.covers(&fold));

        let shown = document(2);
        shown.select(document::everything(&shown, 0));
        assert_eq!(shown.selected_text().as_deref(), Some("old\nnew"));
    }

    /// A view of `patch` with its rows `rows` selected whole.
    fn selecting(patch: &PatchModel, rows: Range<usize>) -> ViewState {
        let state = ViewState::default();
        let text = PatchText {
            model: patch,
            state: &state,
            rows: patch.rows().len(),
        };
        let last = rows.end - 1;
        text.select(Some(Selection {
            side: 0,
            anchor: document::At {
                row: rows.start,
                byte: 0,
            },
            head: document::At {
                row: last,
                byte: text.line(0, last).unwrap().len(),
            },
        }));
        state
    }

    /// A chat in a worktree's folder `sub`, or in the worktree itself.
    fn place(sub: &str) -> Place {
        Place {
            folder: Path::new("/work").join(sub),
            worktree: Some("/work".into()),
        }
    }

    fn copied(patch: &PatchModel, rows: Range<usize>, command: DiffTextCommand) -> Option<String> {
        patch.copied(&selecting(patch, rows), command, &place(""))
    }

    const TWO_HUNKS: &str = "@@ -3,3 +3,3 @@\n keep\r\n-old\n+new\n tail\n@@ -20,2 +20,3 @@\n twenty\n+more\n last\n\\ No newline at end of file\n";

    /// A copied patch makes only the selected changes, placed in the version
    /// before the edit, with every line as the file has it.
    #[test]
    fn a_copied_patch_has_the_selected_changes() {
        let patch = PatchModel::new(
            TWO_HUNKS.into(),
            Path::new("/work/src/lib.rs"),
            chat::LineOrigin::File,
            None,
        );
        let header = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n";
        let of = |rows| copied(&patch, rows, DiffTextCommand::CopyPatch);
        assert_eq!(of(0..8), Some(format!("{header}{TWO_HUNKS}")));
        // Without the removal the old line stays, and the new one follows it.
        assert_eq!(
            of(2..3),
            Some(format!(
                "{header}@@ -3,3 +3,4 @@\n keep\r\n old\n+new\n tail\n"
            ))
        );
        // What wasn't selected above doesn't move what was.
        assert_eq!(
            of(6..7),
            Some(format!(
                "{header}@@ -20,2 +20,3 @@\n twenty\n+more\n last\n\\ No newline at end of file\n"
            ))
        );
        assert_eq!(of(0..1), None, "nothing changed is selected");
    }

    /// Git would make a change that no kept line follows at the end of the
    /// file, whatever line its hunk names.
    #[test]
    fn a_change_reported_without_the_lines_around_it_has_no_patch() {
        let refusal = |text: &str, rows| {
            let patch = file(text);
            let state = selecting(&patch, rows);
            let refusal = patch.patch_refusal(&state, &place(""));
            assert_eq!(patch.patch(&state, &place("")).is_none(), refusal.is_some());
            refusal
        };
        let added = "@@ -2,0 +3,2 @@\n+a\n+b\n@@ -9,0 +12 @@\n+c\n";
        assert_eq!(refusal(added, 3..4), Some(LOOSE));
        assert_eq!(refusal(added, 0..1), Some(LOOSE));
        assert_eq!(refusal("@@ -7 +7 @@\n-old\n+new\n", 0..2), Some(LOOSE));
        // A removal that isn't selected is a line kept after the change.
        assert_eq!(refusal("@@ -7,2 +6,0 @@\n-a\n-b\n", 0..1), None);
        assert_eq!(refusal("@@ -7,2 +7,2 @@\n-old\n+new\n tail\n", 0..2), None);
        // The file ends here: the lines before the change are given.
        assert_eq!(refusal("@@ -6,2 +6,2 @@\n keep\n-old\n+new\n", 1..3), None);
        assert_eq!(refusal("@@ -1 +1 @@\n-old\n+new\n", 0..2), None);
    }

    #[test]
    fn a_copied_patch_says_when_the_file_comes_or_goes() {
        let new =
            file("new file mode 100755\n--- /dev/null\n+++ b/run\n@@ -0,0 +1,2 @@\n+one\n+two\n")
                .of_kind(chat::ChangeKind::Added);
        assert_eq!(
            copied(&new, 0..1, DiffTextCommand::CopyPatch).as_deref(),
            Some(
                "diff --git a/src/lib.rs b/src/lib.rs\nnew file mode 100755\n--- /dev/null\n+++ b/src/lib.rs\n@@ -0,0 +1,1 @@\n+one\n"
            )
        );
        let gone = file("@@ -1,2 +0,0 @@\n-one\n-two\n").of_kind(chat::ChangeKind::Deleted);
        let whole = copied(&gone, 0..2, DiffTextCommand::CopyPatch).unwrap();
        assert!(
            whole.contains(
                "\ndeleted file mode 100644\n--- a/src/lib.rs\n+++ /dev/null\n@@ -1,2 +0,0 @@\n"
            ),
            "{whole}"
        );
        let part = copied(&gone, 0..1, DiffTextCommand::CopyPatch).unwrap();
        assert!(
            part.ends_with("+++ b/src/lib.rs\n@@ -1,2 +1,1 @@\n-one\n two\n"),
            "{part}"
        );
    }

    /// Git reads a patch's names from the root of the worktree, and skips a
    /// file that isn't there without a word.
    #[test]
    fn a_copied_patch_names_the_file_from_the_worktree() {
        let named = |path: &str, place: &Place| {
            let patch = PatchModel::new(
                TWO_HUNKS.into(),
                Path::new(path),
                chat::LineOrigin::File,
                None,
            );
            let state = selecting(&patch, 1..3);
            assert_eq!(
                patch
                    .copied(&state, DiffTextCommand::CopyReference, place)
                    .as_deref(),
                Some(format!("{}:4", path.trim_start_matches("/work/sub/")).as_str())
            );
            match patch.patch_refusal(&state, place) {
                Some(refusal) => {
                    assert_eq!(patch.patch(&state, place), None);
                    refusal.to_owned()
                }
                None => {
                    let copied = patch.patch(&state, place).unwrap();
                    let (first, _) = copied.split_once('\n').unwrap();
                    first.trim_start_matches("diff --git ").to_owned()
                }
            }
        };
        assert_eq!(named("a.rs", &place("sub")), "a/sub/a.rs b/sub/a.rs");
        assert_eq!(
            named("/work/sub/a.rs", &place("sub")),
            "a/sub/a.rs b/sub/a.rs"
        );
        assert_eq!(named("/work/b.rs", &place("sub")), "a/b.rs b/b.rs");
        assert_eq!(named("/etc/b.rs", &place("sub")), OUTSIDE);
        assert_eq!(named("../../b.rs", &place("sub")), OUTSIDE);
        assert_eq!(named("a.rs", &Place::default()), NO_WORKTREE);
    }

    /// The last line of a patch that was cut may be half a line, and Git
    /// would put a change right before it at the end of the file.
    #[test]
    fn a_copied_patch_leaves_out_a_line_that_was_cut() {
        let short = "@@ -3,4 +3,5 @@\n keep\n-old\n+new\n tail\n+more\n en";
        for patch in [
            file(short).cut(true),
            // The hunk itself says that a line is missing.
            file(&short.replace("3,4", "3,5").replace("+3,5", "+3,6")),
        ] {
            let copied = copied(&patch, 1..3, DiffTextCommand::CopyPatch).unwrap();
            assert!(
                copied.ends_with("@@ -3,3 +3,3 @@\n keep\n-old\n+new\n tail\n"),
                "{copied}"
            );
            for refused in [1..5, 4..6] {
                let state = selecting(&patch, refused);
                assert_eq!(patch.patch_refusal(&state, &place("")), Some(CUT));
                assert_eq!(patch.patch(&state, &place("")), None);
            }
        }
    }

    /// The whole new text of a file that was there says nothing of what it
    /// replaced.
    #[test]
    fn a_rewritten_file_has_no_patch() {
        let text = "@@ -0,0 +1,2 @@\n+one\n+two\n";
        let refusal = |kind| {
            let patch = file(text).of_kind(kind);
            patch.patch_refusal(&selecting(&patch, 0..2), &place(""))
        };
        assert_eq!(refusal(chat::ChangeKind::Updated), Some(REWRITTEN));
        assert_eq!(refusal(chat::ChangeKind::Added), None);
    }

    #[test]
    fn copies_say_where_the_lines_are_and_leave_out_removed_ones() {
        let patch = file(TWO_HUNKS);
        let of = |rows, command| copied(&patch, rows, command);
        assert_eq!(
            of(1..4, DiffTextCommand::CopyReference).as_deref(),
            Some("src/lib.rs:4-5")
        );
        assert_eq!(
            of(1..2, DiffTextCommand::CopyReference).as_deref(),
            Some("src/lib.rs:4 (old)")
        );
        assert_eq!(
            of(0..4, DiffTextCommand::CopyWithoutRemoved).as_deref(),
            Some("keep\nnew\ntail")
        );
        assert_eq!(
            patch.quote(&selecting(&patch, 1..3), Path::new("/work")),
            Some(
                "About src/lib.rs:4, in a reported edit:\n\n```diff\n-old\n+new\n```\n\n"
                    .to_owned()
            )
        );
        // Lines the patch leaves out between two hunks are missed.
        assert_eq!(
            patch.quote(&selecting(&patch, 3..6), Path::new("/work")),
            Some(
                "About src/lib.rs:5-20, in a reported edit:\n\n```rs\ntail\n…\ntwenty\n```\n\n"
                    .to_owned()
            )
        );
        // An excerpt's numbers aren't the file's, so only its text is copied.
        let excerpt = model(TWO_HUNKS, chat::LineOrigin::Excerpt);
        for command in [DiffTextCommand::CopyPatch, DiffTextCommand::CopyReference] {
            assert_eq!(copied(&excerpt, 0..4, command), None);
        }
        assert_eq!(
            copied(&excerpt, 1..3, DiffTextCommand::Copy).as_deref(),
            Some("old\nnew")
        );
        let quote = excerpt
            .quote(&selecting(&excerpt, 1..3), Path::new("/work"))
            .unwrap();
        assert_eq!(
            quote,
            "About src/lib.rs, in a reported edit:\n\n```diff\n-old\n+new\n```\n\n"
        );
        let mut composer = crate::chat_ui::quotes::Composer::default();
        assert!(composer.quote(&quote));
        assert_eq!(composer.quotes()[0].place(), "an agent’s edit");
        assert_eq!(composer.quotes()[0].path(), "src/lib.rs");
    }

    /// A right click selects the line it is on for the menu, and one inside
    /// the selection keeps it.
    #[test]
    fn a_right_click_opens_the_menu_for_the_lines_under_it() {
        use cosmic::iced::mouse;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};

        let patch = file(TWO_HUNKS);
        let mut state = ViewState::default();
        let options = |sides, asks| Options {
            width: 600.0,
            wrap: false,
            theme: crate::settings::SyntaxTheme::default(),
            sides,
            asks,
            place: place(""),
        };
        let mut renderer = crate::tests::headless_renderer();
        let mut right_click = |state: &ViewState, row: f32| {
            let view = patch
                .view(state, options(Sides::Change, true), |event| event)
                .unwrap();
            let mut ui: UserInterface<'_, Event, cosmic::Theme, _> = UserInterface::build(
                view,
                iced::Size::new(600.0, 400.0),
                Cache::new(),
                &mut renderer,
            );
            let _ = ui.update(
                &[iced::Event::Mouse(mouse::Event::ButtonPressed(
                    mouse::Button::Right,
                ))],
                mouse::Cursor::Available(iced::Point::new(300.0, (row + 0.5) * LINE_HEIGHT)),
                &mut renderer,
                &mut iced::advanced::clipboard::Null,
                &mut Vec::new(),
            );
        };
        let rows = |state: &ViewState| state.selection.get().map(|held| held.rows());
        right_click(&state, 1.0);
        assert_eq!(rows(&state), Some(1..2));
        // Copy, as patch and reference; ask; select all, in three groups.
        let entries = |state: &ViewState, sides, asks| {
            patch
                .menu(state, &options(sides, asks), &|event| event)
                .len()
        };
        assert_eq!(entries(&state, Sides::Change, true), 7);
        // Nobody sees where a click left the selection, so the menu of the
        // row between the hunks isn't for that line.
        let caret = document::At { row: 1, byte: 1 };
        state.selection.set(Some(Selection {
            side: 0,
            anchor: caret,
            head: caret,
        }));
        right_click(&state, 4.0);
        assert_eq!(rows(&state), None);

        let _: cosmic::app::Task<()> = patch.update(
            &mut state,
            Event::Text(DiffTextCommand::SelectAll),
            &Place::default(),
        );
        assert_eq!(rows(&state), Some(0..8));
        right_click(&state, 1.0);
        assert_eq!(rows(&state), Some(0..8));
        // It has removed lines beside others now, and nobody to ask.
        assert_eq!(entries(&state, Sides::Change, false), 6);
        assert_eq!(entries(&state, Sides::Versions, false), 5);
    }

    #[test]
    fn a_huge_patch_grows_a_step_at_a_time_and_says_by_how_much() {
        let total = 2 * MORE_LINES + 50;
        let mut text = format!("@@ -0,0 +1,{total} @@\n");
        for line in 1..=total {
            text += &format!("+line {line}\n");
        }
        let patch = file(&text);
        let rows = patch.rows.as_ref().unwrap();
        let mut state = ViewState::default();
        let mut steps = Vec::new();
        loop {
            let (shown, lines, capped) = patch.shown(rows, &state);
            assert_eq!(shown.len(), lines, "an added file has only lines");
            if !capped {
                steps.push((lines, String::new()));
                break;
            }
            steps.push((lines, more_label(lines, rows.lines, state.more)));
            state.apply(Event::ShowMore);
        }
        assert_eq!(
            steps,
            [
                (
                    SHOWN_ROWS,
                    format!("Show {} more lines", MORE_LINES - SHOWN_ROWS)
                ),
                (MORE_LINES, format!("Show {MORE_LINES} more lines")),
                (2 * MORE_LINES, format!("Show all {total} lines")),
                (total, String::new()),
            ]
        );
    }
}
