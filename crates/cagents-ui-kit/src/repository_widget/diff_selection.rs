//! What is selected in the comparison on screen.
//!
//! The selection names rows of the model, so scrolling, folding and unfolding
//! leave it alone, and it is held with the texts it was made in: one made in
//! another comparison never shows in this one.
use super::diff_quote::Lines;
use super::*;
use crate::diff_view::{DiffLineText, InlineDiffRow, SplitDiffRow};
use crate::text_selection::document::{At, Column, Document, Selection, Side};
use std::sync::Weak;

/// The only text of a unified row, and the two of a split one.
pub(super) const UNIFIED: Side = 0;
pub(super) const OLD: Side = 1;
pub(super) const NEW: Side = 2;

#[derive(Default)]
pub(super) struct DiffTextState {
    held: Option<Held>,
    keyboard: bool,
    /// The caret was put somewhere the reader asked to see.
    reveal: bool,
}

/// The two texts of a comparison, as its identity: another comparison, or the
/// same one read again, has others.
pub(super) struct Texts([Weak<str>; 2]);

impl Texts {
    pub(super) fn of(model: &DiffModel) -> Self {
        Self([Arc::downgrade(&model.before), Arc::downgrade(&model.after)])
    }

    pub(super) fn are_of(&self, model: &DiffModel) -> bool {
        let [before, after] = &self.0;
        std::ptr::addr_eq(before.as_ptr(), Arc::as_ptr(&model.before))
            && std::ptr::addr_eq(after.as_ptr(), Arc::as_ptr(&model.after))
    }
}

struct Held {
    texts: Texts,
    mode: DiffMode,
    selection: Selection,
}

impl Held {
    fn new(model: &DiffModel, mode: DiffMode, selection: Selection) -> Self {
        Self {
            texts: Texts::of(model),
            mode,
            selection,
        }
    }

    fn is_of(&self, model: &DiffModel, mode: DiffMode) -> bool {
        self.mode == mode && self.texts.are_of(model)
    }
}

/// A row's text as the file has it, without the mark that a line ending which
/// changed is drawn with.
pub(super) fn source<'a>(model: &'a DiffModel, text: &'a DiffLineText) -> &'a str {
    let drawn = model.line_text(text);
    match text {
        DiffLineText::Owned(_) => crate::diff_view::LINE_ENDING_MARKS
            .iter()
            .find_map(|mark| drawn.strip_suffix(mark)?.strip_suffix(' '))
            .unwrap_or(drawn),
        DiffLineText::Before(..) | DiffLineText::After(..) => drawn,
    }
}

fn line(model: &DiffModel, side: Side, row: usize) -> Option<&str> {
    let text = match side {
        UNIFIED => &model.inline_rows.get(row)?.text,
        OLD => model.split_rows.get(row)?.old_text.as_ref()?,
        _ => model.split_rows.get(row)?.new_text.as_ref()?,
    };
    Some(source(model, text))
}

/// Where the lines of `selection`, made in `from`, are in `to`, a later
/// comparison of the same file. A line keeps its place when it is among those
/// that begin or end both texts alike; when either end's own line is not, the
/// selection has nothing to stand on and is dropped.
fn carried(
    from: &DiffModel,
    to: &DiffModel,
    mode: DiffMode,
    selection: Selection,
) -> Option<Selection> {
    let (before, after) = (from.row_count(mode), to.row_count(mode));
    let same = |old: usize, new: usize| match mode {
        DiffMode::Inline => {
            let (old, new) = (&from.inline_rows[old], &to.inline_rows[new]);
            old.kind == new.kind && source(from, &old.text) == source(to, &new.text)
        }
        DiffMode::Split => line(from, selection.side, old) == line(to, selection.side, new),
    };
    let shared = before.min(after);
    let head = (0..shared).take_while(|row| same(*row, *row)).count();
    let tail = (0..shared - head)
        .take_while(|back| same(before - 1 - back, after - 1 - back))
        .count();
    let moved = |at: At| {
        if at.row < head {
            Some(at)
        } else if at.row >= before - tail && at.row < before {
            Some(At {
                row: at.row + after - before,
                ..at
            })
        } else {
            None
        }
    };
    Some(Selection {
        anchor: moved(selection.anchor)?,
        head: moved(selection.head)?,
        ..selection
    })
}

/// `selection` in the other layout of the same comparison, or `None` for one
/// with lines of both sides, which no column of the split layout holds.
fn relaid(model: &DiffModel, from: DiffMode, selection: Selection) -> Option<Selection> {
    let (start, end) = selection.ends();
    match from {
        DiffMode::Inline => {
            let rows = model.inline_rows.get(start.row..=end.row)?;
            let has = |kind| rows.iter().any(|row: &InlineDiffRow| row.kind == kind);
            let side = match (has(DiffRowKind::Deletion), has(DiffRowKind::Addition)) {
                (true, true) => return None,
                (true, false) => OLD,
                (false, _) => NEW,
            };
            let place = |at: At| {
                let row = &model.inline_rows[at.row];
                let number = |old: Option<u32>, new: Option<u32>| {
                    if side == OLD { old } else { new }
                };
                let wanted = number(row.old_line, row.new_line)?;
                model
                    .split_rows
                    .iter()
                    .position(|row: &SplitDiffRow| {
                        number(row.old_line, row.new_line) == Some(wanted)
                    })
                    .map(|row| At { row, ..at })
            };
            Some(Selection {
                side,
                anchor: place(selection.anchor)?,
                head: place(selection.head)?,
            })
        }
        DiffMode::Split => {
            let old = selection.side == OLD;
            let place = |at: At| {
                let row = model.split_rows.get(at.row)?;
                let wanted = if old { row.old_line } else { row.new_line }?;
                model
                    .inline_rows
                    .iter()
                    .position(|row| (if old { row.old_line } else { row.new_line }) == Some(wanted))
                    .map(|row| At { row, ..at })
            };
            let moved = Selection {
                side: UNIFIED,
                anchor: place(selection.anchor)?,
                head: place(selection.head)?,
            };
            let (start, end) = moved.ends();
            let other = if old {
                DiffRowKind::Addition
            } else {
                DiffRowKind::Deletion
            };
            (!model.inline_rows[start.row..=end.row]
                .iter()
                .any(|row| row.kind == other))
            .then_some(moved)
        }
    }
}

impl RepositoryRuntime {
    /// Moves the selection to the rows of `model`, which replaces the
    /// comparison on screen.
    pub(super) fn carry_diff_selection(&self, previous: &DiffModel, model: &DiffModel) {
        let mut state = self.diff_text.borrow_mut();
        let Some(held) = &state.held else {
            return;
        };
        let mode = held.mode;
        if !held.is_of(previous, mode) || held.is_of(model, mode) {
            return;
        }
        state.held = carried(previous, model, mode, held.selection)
            .map(|selection| Held::new(model, mode, selection));
    }

    /// Moves the selection to layout `mode` of the comparison on screen.
    pub(super) fn relay_diff_selection(&self, mode: DiffMode) {
        let Some(model) = self.diff_model() else {
            return;
        };
        let selection = self
            .selection()
            .and_then(|selection| relaid(model, self.diff_mode, selection));
        self.diff_text.borrow_mut().held =
            selection.map(|selection| Held::new(model, mode, selection));
    }

    /// The whole lines the selection takes, and the side it is on. A line
    /// whose first character isn't reached is left out.
    fn selected_diff_lines(&self) -> Option<(Lines<'_>, Side)> {
        let model = self.diff_model()?;
        let selection = self.selection()?;
        let (start, end) = selection.ends();
        let past = usize::from(end.byte > 0 || end.row == start.row);
        Some((
            Lines::new(model, self.diff_mode, start.row..end.row + past),
            selection.side,
        ))
    }

    fn diff_patch(&self) -> Option<String> {
        let (lines, _) = self.selected_diff_lines()?;
        let path = self.diff_pathspec()?;
        let old = self.comparison_old_path();
        lines.patch(old.as_deref().unwrap_or(&path), &path)
    }

    fn diff_reference(&self) -> Option<String> {
        let (lines, side) = self.selected_diff_lines()?;
        let path = self.diff_pathspec()?;
        let old = self.comparison_old_path();
        lines.reference(old.as_deref().unwrap_or(&path), &path, side == OLD)
    }

    /// The selected rows, when some are removed lines and some aren't.
    fn rows_with_and_without_removed(&self) -> Option<(&DiffModel, &[InlineDiffRow], At, At)> {
        let model = self.diff_model()?;
        let selection = self
            .selection()
            .filter(|selection| selection.side == UNIFIED)?;
        let (start, end) = selection.ends();
        let rows = model.inline_rows.get(start.row..=end.row)?;
        let has = |removed: bool| {
            rows.iter()
                .any(|row| (row.kind == DiffRowKind::Deletion) == removed)
        };
        (has(true) && has(false)).then_some((model, rows, start, end))
    }

    /// The selected text without its removed lines, when it has both kinds.
    fn text_without_removed(&self) -> Option<String> {
        let (model, rows, start, end) = self.rows_with_and_without_removed()?;
        let kept: Vec<&str> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.kind != DiffRowKind::Deletion)
            .filter_map(|(index, row)| {
                let text = source(model, &row.text);
                let from = if index == 0 { start.byte } else { 0 };
                let to = if index + 1 == rows.len() {
                    end.byte
                } else {
                    text.len()
                };
                text.get(from.min(text.len())..to.min(text.len()))
            })
            .collect();
        Some(kept.join("\n"))
    }

    /// The line of the file to open the editor at, where the pane has one.
    fn editor_line(&self) -> Option<usize> {
        if !self.can_apply_markdown_mode(false) || self.current_disk_comparison().is_some() {
            return None;
        }
        let row = self.selection()?.ends().0.row;
        let line = self.diff_model()?.new_line_at_row(self.diff_mode, row)?;
        Some(self.editor_line_for_source(line) + 1)
    }

    pub(super) fn diff_text_command(
        &mut self,
        card: CardId,
        command: DiffTextCommand,
    ) -> Task<RepositoryAction> {
        let text = match command {
            // A right-click on a line without text still copies the line.
            DiffTextCommand::Copy => self.selected_text_or_line(),
            DiffTextCommand::CopyWithoutRemoved => self.text_without_removed(),
            DiffTextCommand::CopyPatch => self.diff_patch(),
            DiffTextCommand::CopyReference => self.diff_reference(),
            DiffTextCommand::OpenInEditor => {
                return self
                    .editor_line()
                    .and_then(|line| self.go_to_line(card, line, None))
                    .unwrap_or_else(Task::none);
            }
            DiffTextCommand::SelectAll => {
                let side = self.selection().map_or(
                    if self.diff_mode == DiffMode::Split {
                        NEW
                    } else {
                        UNIFIED
                    },
                    |selection| selection.side,
                );
                let all = crate::text_selection::document::everything(self, side);
                self.select(all);
                return iced::widget::operation::focus(diff_focus_id(card));
            }
            DiffTextCommand::Find => {
                // The right press that opened the menu took the whole line,
                // which nobody means to look for.
                if let Some(selection) = self.selection() {
                    let (start, end) = selection.ends();
                    let whole = self
                        .line(selection.side, end.row)
                        .is_some_and(|line| start.byte == 0 && end.byte >= line.len());
                    if whole {
                        self.select(Some(Selection::caret(selection.side, start)));
                    }
                }
                return self.open_find(card);
            }
        };
        text.map_or_else(Task::none, iced::clipboard::write)
    }

    fn selected_text_or_line(&self) -> Option<String> {
        Document::selected_text(self).or_else(|| {
            let selection = self.selection()?;
            self.line(selection.side, selection.head.row)
                .map(str::to_owned)
        })
    }

    /// The comparison's menu, for the lines selected as it opens.
    pub(super) fn diff_text_menu(&self, card: CardId) -> Vec<widget::menu::Tree<RepositoryAction>> {
        use widget::menu::{Item, KeyBind, key_bind::Modifier};
        let entry = |label, command, enabled| {
            let command = DiffTextMenuCommand(card, command);
            if enabled {
                Item::Button(label, None, command)
            } else {
                Item::ButtonDisabled(label, None, command)
            }
        };
        let lines = self.selected_diff_lines();
        let mut items = vec![entry("Copy", DiffTextCommand::Copy, lines.is_some())];
        if self.rows_with_and_without_removed().is_some() {
            items.push(entry(
                "Copy without removed lines",
                DiffTextCommand::CopyWithoutRemoved,
                true,
            ));
        }
        let changes = lines.is_some_and(|(lines, _)| lines.has_change());
        items.extend([
            // Unchanged lines make no patch.
            entry("Copy as patch", DiffTextCommand::CopyPatch, changes),
            entry(
                "Copy line reference",
                DiffTextCommand::CopyReference,
                self.selection().is_some(),
            ),
            Item::Divider,
            entry(
                "Open in editor",
                DiffTextCommand::OpenInEditor,
                self.editor_line().is_some(),
            ),
            Item::Divider,
            entry("Select all", DiffTextCommand::SelectAll, true),
            entry("Find", DiffTextCommand::Find, true),
        ]);
        let chord = |key: &str| KeyBind {
            modifiers: vec![Modifier::Ctrl],
            key: iced::keyboard::Key::Character(key.into()),
        };
        let keys = HashMap::from([
            (chord("c"), DiffTextMenuCommand(card, DiffTextCommand::Copy)),
            (
                chord("a"),
                DiffTextMenuCommand(card, DiffTextCommand::SelectAll),
            ),
            (chord("f"), DiffTextMenuCommand(card, DiffTextCommand::Find)),
        ]);
        widget::menu::items(&keys, items)
    }

    /// Puts the caret on the change the reader stepped to, for the keys that
    /// follow, when the diff's text has the keyboard.
    pub(super) fn bring_diff_caret(&self, row: usize) {
        if !self.has_keyboard() {
            return;
        }
        let side = match self.diff_mode {
            DiffMode::Inline => UNIFIED,
            DiffMode::Split if self.line(NEW, row).is_some() => NEW,
            DiffMode::Split => OLD,
        };
        self.select(Some(Selection::caret(side, At { row, byte: 0 })));
    }

    /// The keyboard target of the comparison's text while it is on screen.
    #[must_use]
    pub fn diff_focus_target(&self, card: CardId) -> Option<widget::Id> {
        self.diff_text_visible().then(|| diff_focus_id(card))
    }

    /// Brings the caret into view once the comparison is drawn again.
    pub(super) fn reveal_diff_caret(&self) {
        self.diff_text.borrow_mut().reveal = true;
    }
}

/// The columns of code in a diff `width` wide.
pub(super) fn columns(mode: DiffMode, width: f32, gutter: f32, code_viewport: f32) -> Vec<Column> {
    match mode {
        DiffMode::Inline => vec![Column {
            side: UNIFIED,
            left: width - code_viewport,
            right: width,
        }],
        DiffMode::Split => vec![
            Column {
                side: OLD,
                left: gutter,
                right: gutter + code_viewport,
            },
            Column {
                side: NEW,
                left: width - code_viewport,
                right: width,
            },
        ],
    }
}

impl Document for RepositoryRuntime {
    fn rows(&self) -> usize {
        self.diff_model()
            .map_or(0, |model| model.row_count(self.diff_mode))
    }

    fn line(&self, side: Side, row: usize) -> Option<&str> {
        line(self.diff_model()?, side, row)
    }

    fn row_id(&self, side: Side, row: usize) -> widget::Id {
        widget::Id::new(format!("{:?}.{side}.{row}", self.diff_scroll_id))
    }

    fn neighbour(&self, row: usize, forward: bool) -> Option<usize> {
        let folded = self.diff_layout()?.folded(self.diff_mode);
        let mut display = folded.display(row);
        loop {
            display = if forward {
                display + 1
            } else {
                display.checked_sub(1)?
            };
            if display >= folded.len() {
                return None;
            }
            if let DisplayRow::Code(row) = folded.row(display) {
                return Some(row);
            }
        }
    }

    fn extent(&self, row: usize) -> (f32, f32) {
        let height = self.diff_typography().line_height;
        self.diff_layout().map_or((0.0, height), |layout| {
            let display = layout.folded(self.diff_mode).display(row);
            (layout.rows(self.diff_mode).offset(display), height)
        })
    }

    fn selection(&self) -> Option<Selection> {
        let model = self.diff_model()?;
        self.diff_text
            .borrow()
            .held
            .as_ref()
            .filter(|held| held.is_of(model, self.diff_mode))
            .map(|held| held.selection)
    }

    fn select(&self, selection: Option<Selection>) {
        let model = self.diff_model();
        self.diff_text.borrow_mut().held = model
            .zip(selection)
            .map(|(model, selection)| Held::new(model, self.diff_mode, selection));
    }

    fn has_keyboard(&self) -> bool {
        self.diff_text.borrow().keyboard
    }

    fn set_keyboard(&self, held: bool) {
        self.diff_text.borrow_mut().keyboard = held;
    }

    fn take_reveal(&self) -> bool {
        std::mem::take(&mut self.diff_text.borrow_mut().reveal)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiffTextMenuCommand(CardId, DiffTextCommand);

impl widget::menu::Action for DiffTextMenuCommand {
    type Message = RepositoryAction;

    fn message(&self) -> RepositoryAction {
        RepositoryAction::DiffText {
            card: self.0,
            command: self.1,
        }
    }
}

/// A wash over a fold that stands for selected lines, which a copy includes.
pub(super) struct FoldWash<'a> {
    pub(super) document: &'a RepositoryRuntime,
    pub(super) rows: Range<usize>,
}

impl Widget<RepositoryAction, cosmic::Theme, cosmic::Renderer> for FoldWash<'_> {
    fn size(&self) -> iced::Size<Length> {
        iced::Size::new(Length::Fill, Length::Fill)
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::Node::new(limits.max())
    }

    fn draw(
        &self,
        _tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: iced::mouse::Cursor,
        _viewport: &iced::Rectangle,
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
pub(super) mod tests;
