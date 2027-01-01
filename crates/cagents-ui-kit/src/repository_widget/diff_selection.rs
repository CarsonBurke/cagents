//! What is selected in the comparison on screen.
//!
//! The selection names rows of the model, so scrolling, folding and unfolding
//! leave it alone, and it is held with the texts it was made in: one made in
//! another comparison never shows in this one.
use super::diff_menu::{Entry, copy_entries, text_menu, text_without_removed};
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
    /// What the person did here that the comparison is still to show.
    own_change: Option<OwnChange>,
    /// The lines it was done to, unless it may be any of them.
    own_lines: Option<LinesRef>,
    /// The text left the screen with the keyboard in it.
    adrift: Option<Adrift>,
}

impl DiffTextState {
    /// Whether what the person did was to any of these `rows` of `model`.
    fn own_lines_in(&self, model: &DiffModel, mode: DiffMode, rows: &Range<usize>) -> bool {
        (self.own_lines.as_ref())
            .filter(|own| own.mode == mode && own.texts.are_of(model))
            .is_none_or(|own| own.rows.start < rows.end && rows.start < own.rows.end)
    }
}

/// Something the person did to the comparison on screen.
enum OwnChange {
    Revert,
    /// A stage or unstage, with the index's text from before it. The index has
    /// another once it went through, and the same one if it failed.
    Index(Arc<str>),
}

/// The text of the index in `model`, a comparison by `basis`.
fn index_text<'a>(model: &'a DiffModel, basis: &DiffBasis) -> Option<&'a Arc<str>> {
    match basis {
        DiffBasis::IndexToWorktree => Some(&model.before),
        DiffBasis::HeadToIndex => Some(&model.after),
        _ => None,
    }
}

/// The keyboard, from when the text that had it leaves the screen until it
/// has another place.
#[derive(Clone, Copy)]
struct Adrift {
    /// The pane went on to another file.
    stepped: bool,
    /// The newest file list there was, which may be older than what emptied
    /// the comparison.
    list: u64,
}

/// Where the keyboard goes once the text that had it has left the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKeyboard {
    /// Back into the pane's text, which is drawn again.
    Text,
    /// On from the file, which has no more to read in this comparison.
    Finished,
    /// To the pane, which shows something else.
    Pane,
}

/// The two texts of a comparison, as its identity: another comparison, or the
/// same one read again, has others. The same texts have other rows when their
/// whitespace is ignored.
#[derive(Debug, Clone)]
pub(super) struct Texts {
    sides: [Weak<str>; 2],
    ignores_whitespace: bool,
}

impl Texts {
    pub(super) fn of(model: &DiffModel) -> Self {
        Self {
            sides: [Arc::downgrade(&model.before), Arc::downgrade(&model.after)],
            ignores_whitespace: model.ignored_whitespace.is_some(),
        }
    }

    pub(super) fn are_of(&self, model: &DiffModel) -> bool {
        let [before, after] = &self.sides;
        self.ignores_whitespace == model.ignored_whitespace.is_some()
            && std::ptr::addr_eq(before.as_ptr(), Arc::as_ptr(&model.before))
            && std::ptr::addr_eq(after.as_ptr(), Arc::as_ptr(&model.after))
    }
}

/// The lines selected in one comparison, for an action to carry: it names
/// nothing in any other, however alike.
#[derive(Debug, Clone)]
pub struct LinesRef {
    texts: Texts,
    mode: DiffMode,
    rows: Range<usize>,
}

impl LinesRef {
    /// The lines in `model`, if that is the comparison they were selected in.
    pub(super) fn of<'a>(&self, model: &'a DiffModel) -> Option<Lines<'a>> {
        self.texts
            .are_of(model)
            .then(|| Lines::new(model, self.mode, self.rows.clone()))
    }
}

struct Held {
    texts: Texts,
    mode: DiffMode,
    selection: Selection,
    /// The comparison was read again with other lines between the ends of the
    /// selection than the reader selected.
    altered: bool,
}

impl Held {
    fn new(model: &DiffModel, mode: DiffMode, selection: Selection) -> Self {
        Self {
            texts: Texts::of(model),
            mode,
            selection,
            altered: false,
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

pub(super) fn line(model: &DiffModel, side: Side, row: usize) -> Option<&str> {
    let text = match side {
        UNIFIED => &model.inline_rows.get(row)?.text,
        OLD => model.split_rows.get(row)?.old_text.as_ref()?,
        _ => model.split_rows.get(row)?.new_text.as_ref()?,
    };
    Some(source(model, text))
}

/// Where the lines of `selection`, made in `from`, are in `to`, a later
/// comparison of the same file. A line keeps its place when it is among those
/// that begin or end both texts alike. Between edits above and below it, the
/// selected lines are followed by what they say; when they aren't there any
/// more, or can't be told from others, the selection is dropped.
fn carried(
    from: &DiffModel,
    to: &DiffModel,
    mode: DiffMode,
    selection: Selection,
) -> Option<Selection> {
    let (before, after) = (from.row_count(mode), to.row_count(mode));
    let same_line = |a: &DiffModel, row_a: usize, b: &DiffModel, row_b: usize| match mode {
        DiffMode::Inline => {
            let (row_a, row_b) = (&a.inline_rows[row_a], &b.inline_rows[row_b]);
            row_a.kind == row_b.kind && source(a, &row_a.text) == source(b, &row_b.text)
        }
        DiffMode::Split => line(a, selection.side, row_a) == line(b, selection.side, row_b),
    };
    let same = |old: usize, new: usize| same_line(from, old, to, new);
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
    if let (Some(anchor), Some(head)) = (moved(selection.anchor), moved(selection.head)) {
        return Some(Selection {
            anchor,
            head,
            ..selection
        });
    }
    let (start, end) = selection.ends();
    let (old, new) = (head..before - tail, head..after - tail);
    if !old.contains(&start.row) {
        return None;
    }
    // Of lines that say the same, it is the one with as many before it, as
    // long as none came or went.
    let earlier = (old.start..start.row)
        .filter(|row| same_line(from, *row, from, start.row))
        .count();
    let later = (start.row + 1..old.end)
        .filter(|row| same_line(from, *row, from, start.row))
        .count();
    let alike: Vec<usize> = new
        .filter(|row| same_line(from, start.row, to, *row))
        .collect();
    if alike.len() != earlier + 1 + later {
        return None;
    }
    let first = alike[earlier];
    let rows = end.row - start.row;
    if first + rows >= after || !(1..=rows).all(|row| same(start.row + row, first + row)) {
        return None;
    }
    let followed = |at: At| At {
        row: first + at.row - start.row,
        ..at
    };
    Some(Selection {
        anchor: followed(selection.anchor),
        head: followed(selection.head),
        ..selection
    })
}

/// A caret at the start of `row`, on its new side where it has one.
fn caret_on(model: &DiffModel, mode: DiffMode, row: usize) -> Selection {
    let side = match mode {
        DiffMode::Inline => UNIFIED,
        DiffMode::Split if line(model, NEW, row).is_some() => NEW,
        DiffMode::Split => OLD,
    };
    Selection::caret(side, At { row, byte: 0 })
}

/// The caret left of `selection` once its lines were staged, unstaged or
/// reverted: on the first of them that was a change.
fn unselected(model: &DiffModel, mode: DiffMode, selection: Selection) -> Selection {
    if selection.is_empty() {
        return selection;
    }
    selection
        .rows()
        .find(|row| Lines::new(model, mode, *row..row + 1).has_change())
        .map_or_else(
            || Selection::caret(selection.side, selection.head),
            |row| caret_on(model, mode, row),
        )
}

/// Whether `selection` has a line that was added or removed.
fn has_change(model: &DiffModel, mode: DiffMode, selection: Selection) -> bool {
    Lines::new(model, mode, selection.rows()).has_change()
}

/// Where the keyboard goes on from when the lines of `selection`, made in
/// `from`, are gone from `to`, or are no change there any more. Once the
/// person is `done` with them, having staged or reverted some lines or a whole
/// change, it is the first changed line from where the two begin to differ, or
/// else the last change. Otherwise it is the line nearest to them.
fn resumed(
    from: &DiffModel,
    to: &DiffModel,
    mode: DiffMode,
    selection: Selection,
    done: bool,
) -> Option<Selection> {
    let rows = to.row_count(mode);
    let row = if done {
        let alike = (0..rows.min(from.row_count(mode)))
            .take_while(|row| same_rows(from, *row..row + 1, to, *row..row + 1, mode))
            .count();
        (alike..rows)
            .find(|row| Lines::new(to, mode, *row..row + 1).has_change())
            .or_else(|| to.change_starts(mode).last().copied())?
    } else {
        corresponding_row((from, mode), selection.head.row, (to, mode)).min(rows.checked_sub(1)?)
    };
    Some(caret_on(to, mode, row))
}

/// Whether `old` rows of `from` show just what `new` rows of `to` do, on both
/// sides and in how their lines end.
fn same_rows(
    from: &DiffModel,
    old: Range<usize>,
    to: &DiffModel,
    new: Range<usize>,
    mode: DiffMode,
) -> bool {
    old.len() == new.len()
        && old.zip(new).all(|(old, new)| {
            let kind = match mode {
                DiffMode::Inline => from.inline_rows[old].kind == to.inline_rows[new].kind,
                DiffMode::Split => from.split_rows[old].kind == to.split_rows[new].kind,
            };
            kind && from.row_texts(mode, old) == to.row_texts(mode, new)
        })
}

/// `selection` in the other layout of the same comparison, or `None` for one
/// with lines of both sides, which no column of the split layout holds. An end
/// in the old text of a line whose whitespace change is hidden has no place in
/// the unified row, which shows the new text.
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
                    .filter(|row| {
                        side != OLD || !model.hides_whitespace_in(&model.split_rows[*row])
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
                if old && model.hides_whitespace_in(row) {
                    return None;
                }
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
    /// comparison on screen. While the keyboard is in the text its caret stays
    /// there, and goes on to the next change once the person staged or
    /// reverted its own. That leaves only a caret: a line that says the same
    /// may have taken the place of a selected one, and a second press must not
    /// take that too.
    pub(super) fn carry_diff_selection(&self, previous: &DiffModel, model: &DiffModel) {
        let mut state = self.diff_text.borrow_mut();
        let Some(held) = &state.held else {
            return;
        };
        let (mode, mut selection) = (held.mode, held.selection);
        if !held.is_of(previous, mode) || held.is_of(model, mode) {
            return;
        }
        let mut altered = held.altered;
        let own = match &state.own_change {
            None => false,
            Some(OwnChange::Revert) => true,
            Some(OwnChange::Index(earlier)) => {
                index_text(model, &self.diff_basis).is_some_and(|index| index != earlier)
            }
        };
        // What Git is still doing comes with a later comparison.
        if own || !(self.index_mutation_in_flight || self.mutation_refresh_pending) {
            state.own_change = None;
        }
        // Lines selected since are carried like any others.
        let own = own && state.own_lines_in(previous, mode, &selection.rows());
        if own {
            // A press beside another change leaves the view there.
            if state.keyboard
                && !selection.is_empty()
                && !crate::interaction::pointer_pressed_last()
            {
                state.reveal = true;
            }
            selection = unselected(previous, mode, selection);
            altered = false;
        }
        let done = own && has_change(previous, mode, selection);
        let kept = carried(previous, model, mode, selection)
            .filter(|kept| !(state.keyboard && done && !has_change(model, mode, *kept)));
        state.held = if let Some(kept) = kept {
            let altered =
                altered || !same_rows(previous, selection.rows(), model, kept.rows(), mode);
            Some(Held {
                altered,
                ..Held::new(model, mode, kept)
            })
        } else if state.keyboard {
            let next = resumed(previous, model, mode, selection, done);
            state.reveal |= done && next.is_some_and(|next| has_change(model, mode, next));
            next.map(|next| Held::new(model, mode, next))
        } else {
            None
        };
    }

    /// Awaits what the person has Git do to the index, which may fail. It may
    /// be to another file, so a revert still to be shown here stays awaited.
    pub(super) fn expect_index_change(&self) {
        let model = self.diff_model();
        let index = model.and_then(|model| index_text(model, &self.diff_basis));
        // A caret has a whole change staged.
        let selected = self.selection().filter(|selection| !selection.is_empty());
        let lines = selected.and_then(|_| self.lines_ref());
        let mut state = self.diff_text.borrow_mut();
        if !matches!(state.own_change, Some(OwnChange::Revert)) {
            state.own_change = index.cloned().map(OwnChange::Index);
            state.own_lines = lines;
        }
    }

    /// Awaits the comparison without what the person just reverted: `lines`, or
    /// a whole change.
    pub(super) fn expect_revert(&self, lines: Option<LinesRef>) {
        let mut state = self.diff_text.borrow_mut();
        state.own_change = Some(OwnChange::Revert);
        state.own_lines = lines;
    }

    /// Whether something the person did to the selected lines is done, and
    /// only the comparison that shows it is still to come.
    fn awaits_own_change(&self) -> bool {
        let state = self.diff_text.borrow();
        let done = match state.own_change {
            None => false,
            Some(OwnChange::Revert) => true,
            Some(OwnChange::Index(_)) => !self.index_mutation_in_flight,
        };
        // Without the list of files, none comes.
        done && !self.hunks_current()
            && !matches!(self.files, FileListState::Failed(_))
            && (self.diff_model().zip(self.selection())).is_some_and(|(model, selection)| {
                state.own_lines_in(model, self.diff_mode, &selection.rows())
            })
    }

    /// Moves the selection to layout `mode` of the comparison on screen.
    pub(super) fn relay_diff_selection(&self, mode: DiffMode) {
        let Some(model) = self.diff_model() else {
            return;
        };
        let selection = self
            .selection()
            .and_then(|selection| relaid(model, self.diff_mode, selection));
        let altered = self.selection_altered();
        self.diff_text.borrow_mut().held = selection.map(|selection| Held {
            altered,
            ..Held::new(model, mode, selection)
        });
    }

    fn selection_altered(&self) -> bool {
        let state = self.diff_text.borrow();
        state.held.as_ref().is_some_and(|held| held.altered)
    }

    /// Why the selected lines, which change something, can't be staged or
    /// reverted whatever the comparison offers.
    fn lines_withheld(&self) -> Option<&'static str> {
        self.selection_altered()
            .then_some("These lines changed since you selected them. Select them again")
    }

    /// The selected lines, for an action to carry.
    fn lines_ref(&self) -> Option<LinesRef> {
        Some(LinesRef {
            texts: Texts::of(self.diff_model()?),
            mode: self.diff_mode,
            rows: self.selection()?.rows(),
        })
    }

    /// The menu's entries that stage or unstage the selected lines, and revert
    /// them, where the comparison has such actions, and those for the whole
    /// change when the lines are part of one.
    fn change_entries(&self) -> Vec<Entry> {
        let offers = self.hunk_offers();
        let lines = self.selected_diff_lines().map(|(lines, _)| lines);
        let count = lines.as_ref().and_then(Lines::count);
        let change = lines.as_ref().and_then(Lines::change);
        let part = matches!(change, Some((_, false)));
        let what = match (&count, change) {
            (Some(count), None | Some((_, false))) => count.as_str(),
            _ => "this change",
        };
        // Lines and changes are refused alike, but for what only some lines
        // of a file can't do.
        let refused = |refusal: Option<&'static str>| {
            if lines.is_none() {
                Some("Nothing is selected")
            } else if count.is_none() {
                Some("No changed line is selected")
            } else {
                refusal.or_else(|| self.lines_withheld())
            }
        };
        let mut entries = Vec::new();
        let mut whole: Vec<Entry> = Vec::new();
        if let Some(stage) = offers.stage {
            let verb = if stage { "Stage" } else { "Unstage" };
            let refusal = refused(self.hunk_stage_refusal(stage));
            let own = || self.staged_lines(lines.as_ref()?, stage).err();
            entries.push((
                format!("{verb} {what}").into(),
                DiffTextCommand::StageLines,
                refusal.or_else(own),
            ));
            whole.push((
                format!("{verb} this change").into(),
                DiffTextCommand::StageChange,
                refusal,
            ));
        }
        if offers.revert {
            let refusal = refused(self.hunk_revert_refusal());
            let own = || self.reverted_lines(lines.as_ref()?).err();
            entries.push((
                format!("Revert {what}").into(),
                DiffTextCommand::RevertLines,
                refusal.or_else(own),
            ));
            whole.push((
                "Revert this change".into(),
                DiffTextCommand::RevertChange,
                refusal,
            ));
        }
        if part {
            entries.append(&mut whole);
        }
        entries
    }

    /// The change that has the selected lines, when only one has.
    fn selected_change(&self) -> Option<HunkRef> {
        let (lines, _) = self.selected_diff_lines()?;
        self.diff_model()?.hunk_ref(lines.change()?.0)
    }

    /// What a menu's `command`, or its key, asks for.
    fn text_action(&self, card: CardId, command: DiffTextCommand) -> RepositoryAction {
        let stage = self.hunk_offers().stage;
        let action = match command {
            DiffTextCommand::StageLines => self
                .lines_ref()
                .zip(stage)
                .map(|(lines, stage)| RepositoryAction::StageLines { card, lines, stage }),
            DiffTextCommand::RevertLines => self
                .lines_ref()
                .map(|lines| RepositoryAction::RevertLines { card, lines }),
            DiffTextCommand::StageChange => self
                .selected_change()
                .zip(stage)
                .map(|(hunk, stage)| RepositoryAction::StageHunk { card, hunk, stage }),
            DiffTextCommand::RevertChange => self
                .selected_change()
                .map(|hunk| RepositoryAction::RevertHunk { card, hunk }),
            _ => None,
        };
        action.unwrap_or(RepositoryAction::DiffText { card, command })
    }

    /// What Space and Delete do to the selected lines, as the menu says.
    pub(super) fn diff_text_key(
        &self,
        card: CardId,
        key: &keyboard::Key,
    ) -> Option<RepositoryAction> {
        let command = match key {
            keyboard::Key::Character(key) if key == " " => DiffTextCommand::StageLines,
            keyboard::Key::Named(keyboard::key::Named::Delete) => DiffTextCommand::RevertLines,
            _ => return None,
        };
        // A caret selects nothing.
        if self.selection()?.is_empty() {
            return None;
        }
        // A second press; its refusal would replace the word that the first
        // one worked.
        if self.awaits_own_change() {
            return None;
        }
        let entries = self.change_entries();
        let (_, _, refusal) = entries.iter().find(|(_, offered, _)| *offered == command)?;
        Some(match *refusal {
            Some(reason) => RepositoryAction::LinesRefused { card, reason },
            None => self.text_action(card, command),
        })
    }

    /// The whole lines the selection takes, and the side it is on.
    fn selected_diff_lines(&self) -> Option<(Lines<'_>, Side)> {
        let model = self.diff_model()?;
        let selection = self.selection()?;
        Some((
            Lines::new(model, self.diff_mode, selection.rows()),
            selection.side,
        ))
    }

    fn diff_patch(&self) -> Option<String> {
        if self.hunks_withheld() {
            return None;
        }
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

    /// The selected lines as the beginning of a message about them.
    fn diff_quote(&self) -> Option<String> {
        let (lines, side) = self.selected_diff_lines()?;
        let path = self.diff_pathspec()?;
        let old = self.comparison_old_path();
        let mut comparison = match &self.diff_basis {
            DiffBasis::IndexToWorktree => "the unstaged changes".to_owned(),
            DiffBasis::HeadToIndex => "the staged changes".to_owned(),
            DiffBasis::MergeBaseToHead { base_ref, .. } => {
                format!("this branch compared with {}", base_ref.short_name())
            }
            DiffBasis::CommitToParent { oid, .. } if self.shows_stash() => {
                format!("commit {} of a stash", oid.short())
            }
            DiffBasis::CommitToParent { oid, .. } => format!("commit {}", oid.short()),
            DiffBasis::PullRequest { number, .. } => format!("pull request #{number}"),
            DiffBasis::PullRequestSince { number, viewed, .. } => {
                format!("pull request #{number} since commit {}", viewed.short())
            }
        };
        if self
            .diff_model()
            .is_some_and(|model| model.hidden_whitespace() > 0)
        {
            comparison.push_str(" (whitespace changes are hidden)");
        }
        lines.quote(old.as_deref().unwrap_or(&path), &path, side, &comparison)
    }

    /// The selected text without its removed lines, when it has both kinds.
    fn text_without_removed(&self) -> Option<String> {
        let rows = &self.diff_model()?.inline_rows;
        self.selection()
            .filter(|selection| selection.side == UNIFIED)?;
        text_without_removed(self, |row| {
            rows.get(row)
                .is_some_and(|row| row.kind == DiffRowKind::Deletion)
        })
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

    /// Why "Open in editor" can't be used.
    fn editor_line_refusal(&self) -> &'static str {
        if self.reviews_pull_request() {
            "Check out the pull request to edit its files"
        } else if self.is_saving() {
            "The file is being saved"
        } else if self.diff_model().is_some_and(|model| model.absent[1]) {
            "The file was deleted"
        } else {
            "This version isn’t the one in the worktree"
        }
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
            // [`Self::text_action`] sends these as actions of their own.
            DiffTextCommand::StageLines
            | DiffTextCommand::RevertLines
            | DiffTextCommand::StageChange
            | DiffTextCommand::RevertChange => None,
            DiffTextCommand::OpenInEditor => {
                return self
                    .editor_line()
                    .and_then(|line| self.go_to_line(card, line, None))
                    .unwrap_or_else(Task::none);
            }
            DiffTextCommand::AskAgent => {
                return self.diff_quote().map_or_else(Task::none, |text| {
                    Task::done(RepositoryAction::AskAboutLines { card, text })
                });
            }
            // The menu begins the comment itself, with the review it is part of.
            DiffTextCommand::Comment => None,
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

    /// The selected lines as a review comment names them, all on one side:
    /// whichever side carries more of the selection, preferring the new side on
    /// a tie.
    fn commented_lines(&self) -> Option<(crate::github::ReviewDiffSide, u32, u32)> {
        use crate::github::ReviewDiffSide;
        let (model, selection) = (self.diff_model()?, self.selection()?);
        let span = |line: fn((Option<u32>, Option<u32>)) -> Option<u32>| {
            let mut count = 0usize;
            let mut first = None;
            let mut last = None;
            for row in selection.rows() {
                if let Some(number) = line(diff_row_lines(model, self.diff_mode, row)) {
                    count += 1;
                    first.get_or_insert(number);
                    last = Some(number);
                }
            }
            Some((count, first?, last?))
        };
        let old = (selection.side != NEW)
            .then(|| span(|(old, _)| old))
            .flatten();
        let new = (selection.side != OLD)
            .then(|| span(|(_, new)| new))
            .flatten();
        match (old, new) {
            (Some((old_count, old_first, old_last)), Some((new_count, new_first, new_last))) => {
                if old_count > new_count {
                    Some((ReviewDiffSide::Left, old_first, old_last))
                } else {
                    Some((ReviewDiffSide::Right, new_first, new_last))
                }
            }
            (Some((_, first, last)), None) => Some((ReviewDiffSide::Left, first, last)),
            (None, Some((_, first, last))) => Some((ReviewDiffSide::Right, first, last)),
            (None, None) => None,
        }
    }

    /// The comparison's menu, for the lines selected as it opens. `review` is
    /// the pull request it is part of, if any.
    pub(super) fn diff_text_menu<R: DiffReviewHost, M: Clone + 'static>(
        &self,
        card: CardId,
        review: Option<DiffReviewContext<'_, R>>,
        wrap: impl Fn(RepositoryAction) -> M,
    ) -> Vec<widget::menu::Tree<M>> {
        let lines = self.selected_diff_lines();
        let nothing = lines.is_none().then_some("Nothing is selected");
        let changes = lines.is_some_and(|(lines, _)| lines.has_change());
        let copies = copy_entries(
            self.text_without_removed().is_some(),
            nothing,
            nothing
                .or((!changes).then_some("No changed line is selected"))
                .or(self
                    .hunks_withheld()
                    .then_some("Show whitespace to copy these lines as a patch")),
            nothing,
        );
        let editor = nothing.or_else(|| {
            self.editor_line()
                .is_none()
                .then(|| self.editor_line_refusal())
        });
        let mut comment = None;
        let mut about_change = self.change_entries();
        if let Some(review) = review {
            let lines = self.commented_lines();
            comment =
                lines.and_then(|(side, first, last)| review.comment_action(side, first, last));
            let label = if lines.is_some_and(|(_, first, last)| first != last) {
                "Comment on selected lines"
            } else {
                "Comment on this line"
            };
            let refusal = match lines {
                Some((side, ..)) => review.comment_refusal(side),
                None => Some("Nothing is selected"),
            };
            about_change.push((label.into(), DiffTextCommand::Comment, refusal));
        }
        let mut groups = vec![
            about_change,
            copies,
            vec![
                (
                    "Ask about these lines".into(),
                    DiffTextCommand::AskAgent,
                    nothing,
                ),
                (
                    "Open in editor".into(),
                    DiffTextCommand::OpenInEditor,
                    editor,
                ),
            ],
            vec![
                ("Select all".into(), DiffTextCommand::SelectAll, None),
                ("Find".into(), DiffTextCommand::Find, None),
            ],
        ];
        groups.retain(|group| !group.is_empty());
        let selected = self
            .selection()
            .is_some_and(|selection| !selection.is_empty());
        text_menu(groups, selected, &|command| match (command, &comment) {
            (DiffTextCommand::Comment, Some(comment)) => wrap(comment.clone()),
            _ => wrap(self.text_action(card, command)),
        })
    }

    /// Puts the caret on the change the reader stepped to, for the keys that
    /// follow, when the diff's text has the keyboard.
    pub(super) fn bring_diff_caret(&self, row: usize) {
        if !self.has_keyboard() {
            return;
        }
        let caret = self
            .diff_model()
            .map(|model| caret_on(model, self.diff_mode, row));
        self.select(caret);
    }

    /// The keyboard target of the comparison's text while it is on screen.
    #[must_use]
    pub fn diff_focus_target(&self, card: CardId) -> Option<widget::Id> {
        self.diff_text_visible().then(|| diff_focus_id(card))
    }

    /// Notes that the pane goes on to another file, whose text gets the
    /// keyboard if this one's had it.
    pub(super) fn leave_diff_text(&self) {
        let mut state = self.diff_text.borrow_mut();
        if std::mem::take(&mut state.keyboard) || state.adrift.is_some() {
            state.adrift = Some(Adrift {
                stepped: true,
                list: self.file_list_generation,
            });
        }
    }

    /// Lets go of a text that isn't on screen to have the keyboard: the
    /// person is in another pane.
    pub fn release_diff_keyboard(&self) {
        let visible = self.diff_text_visible();
        let mut state = self.diff_text.borrow_mut();
        state.keyboard &= visible;
        state.adrift = None;
    }

    /// Where the keyboard goes once the text that had it has left the screen,
    /// said once. `None` while there is nothing to move, or while text may
    /// still come.
    pub fn settle_diff_keyboard(&self) -> Option<DiffKeyboard> {
        if self.diff_text_visible() {
            let adrift = self.diff_text.borrow_mut().adrift.take()?;
            if adrift.stepped && self.selection().is_none() {
                // On the change the file was opened at, as a step to it
                // within the file does.
                let caret = self.diff_model().and_then(|model| {
                    let row = *model.change_starts(self.diff_mode).get(self.diff_change)?;
                    Some(caret_on(model, self.diff_mode, row))
                });
                self.select(caret);
            }
            return Some(DiffKeyboard::Text);
        }
        let saves = self.is_saving() || self.auto_save_revision().is_some();
        let adrift = {
            let mut state = self.diff_text.borrow_mut();
            if std::mem::take(&mut state.keyboard) {
                state.adrift = Some(Adrift {
                    stepped: false,
                    list: self.file_list_generation,
                });
            }
            let adrift = state.adrift.as_mut()?;
            if saves {
                // Only a list read after the save has what it changed.
                adrift.list = self.file_list_generation;
            }
            *adrift
        };
        if self.awaits_diff_text(adrift, saves) {
            return None;
        }
        self.diff_text.borrow_mut().adrift = None;
        let finished = !adrift.stepped
            && !self.is_dirty()
            && self.source_surface == SourceSurface::Diff
            && self.basis_resolution.is_none()
            && self.current_disk_comparison().is_none()
            && self.working_diff_failure().is_none()
            // An error has its Retry in the pane.
            && !matches!(
                self.displayed_diff_state(),
                Some(DiffState::Ready(RenderedDiff::Error(_), _))
            )
            && self
                .diff_model()
                .is_none_or(|model| model.hidden_whitespace() == 0);
        Some(if finished {
            DiffKeyboard::Finished
        } else {
            DiffKeyboard::Pane
        })
    }

    /// Whether the pane, which shows no comparison's text, is yet to learn if
    /// it will. `saves` says that the buffer is being saved, or is about to be.
    fn awaits_diff_text(&self, adrift: Adrift, saves: bool) -> bool {
        if self.source_surface == SourceSurface::Editor {
            return matches!(self.document, DocumentState::Loading { predecessor: None });
        }
        if self.current_disk_comparison().is_some() || self.working_diff_failure().is_some() {
            return false;
        }
        if let Some(resolution) = &self.basis_resolution {
            return matches!(resolution, BasisResolution::Resolving(_));
        }
        let mutable = !self.diff_basis.is_immutable();
        let mutating = self.index_mutation_in_flight
            || (self.mutation_refresh_pending && !matches!(self.files, FileListState::Failed(_)));
        if (mutable && mutating) || (self.finds_change() && !self.search_failed()) {
            return true;
        }
        match self.displayed_diff_state() {
            None => saves,
            Some(DiffState::Loading { .. }) => true,
            // Git may not have said yet where the last change went. A file
            // that was only renamed, or made executable, stays listed.
            Some(DiffState::Ready(RenderedDiff::Text { model, .. }, _)) => {
                let read =
                    self.file_list_generation != adrift.list && !self.file_list_read_outstanding();
                mutable
                    && !adrift.stepped
                    && model.hidden_whitespace() == 0
                    && (saves || !(read || self.is_dirty()))
                    && self.descriptor.selected_file.is_none()
                    && self
                        .subject_file()
                        .is_some_and(|file| self.file_has_basis(&file, &self.diff_basis))
            }
            Some(DiffState::Ready(..)) => false,
        }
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
        crate::ui_controls::listbox::option_id(format!("{:?}.{side}.{row}", self.diff_scroll_id))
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
            let rows = layout.rows(self.diff_mode);
            (rows.offset(display), rows.code_height(display))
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
        let mut state = self.diff_text.borrow_mut();
        // Lines chosen in the comparison from before it are carried as those it
        // was done to would be.
        let same =
            (state.held.as_ref().zip(model)).is_some_and(|(held, model)| held.texts.are_of(model));
        if !same {
            state.own_change = None;
        }
        state.held = model
            .zip(selection)
            .map(|(model, selection)| Held::new(model, self.diff_mode, selection));
    }

    fn has_keyboard(&self) -> bool {
        self.diff_text.borrow().keyboard
    }

    fn set_keyboard(&self, held: bool) {
        self.diff_text.borrow_mut().keyboard = held;
    }

    fn covered(&self, side: Side, row: usize) -> f32 {
        let Some(model) = self.diff_model() else {
            return 0.0;
        };
        if side == OLD
            || model
                .change_starts(self.diff_mode)
                .binary_search(&row)
                .is_err()
        {
            return 0.0;
        }
        super::view::hunk_controls_width(self.hunk_offers())
    }

    fn take_reveal(&self) -> bool {
        std::mem::take(&mut self.diff_text.borrow_mut().reveal)
    }
}

#[cfg(test)]
pub(super) mod tests;
