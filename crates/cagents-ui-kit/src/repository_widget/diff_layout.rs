//! Diff coordinates independent of mounted widgets. Uniform files allocate no
//! table; annotations materialize cumulative row offsets once per measurement.
//!
//! Long runs of unchanged rows are folded behind a single row. Folding maps
//! the model's rows to *display* rows, which are what [`RowOffsets`] measures
//! and what the view mounts; anchors that outlive a layout are kept in model
//! rows so that expanding a fold, or rebuilding the model, cannot move them.

use std::{ops::Range, sync::Arc};

use super::FoldExpansion;
use crate::diff_view::{DiffMode, DiffModel};

#[derive(Debug, Clone, PartialEq)]
pub(super) struct RowOffsets {
    rows: usize,
    line_height: f32,
    leading: f32,
    annotations: std::collections::BTreeMap<usize, f32>,
    /// The lines a wrapped row takes beyond its first.
    wrapped: std::collections::BTreeMap<usize, u16>,
    offsets: Vec<f64>,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Anchor {
    Leading(f64),
    Row { row: usize, fraction: f64 },
}

#[cfg(test)]
impl Anchor {
    fn row(self) -> usize {
        match self {
            Self::Row { row, .. } => row,
            Self::Leading(_) => 0,
        }
    }
}

impl RowOffsets {
    pub fn uniform(rows: usize, line_height: f32) -> Self {
        assert!(line_height.is_finite() && line_height > 0.0);
        Self {
            rows,
            line_height,
            leading: 0.0,
            annotations: Default::default(),
            wrapped: Default::default(),
            offsets: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.rows
    }

    pub fn annotations(&self) -> &std::collections::BTreeMap<usize, f32> {
        &self.annotations
    }

    pub fn offset(&self, row: usize) -> f32 {
        self.position(row) as f32
    }

    fn position(&self, row: usize) -> f64 {
        if self.offsets.is_empty() {
            f64::from(self.leading) + row as f64 * f64::from(self.line_height)
        } else if row <= self.rows {
            self.offsets[row]
        } else {
            self.offsets[self.rows] + (row - self.rows) as f64 * f64::from(self.line_height)
        }
    }

    pub fn height(&self, row: usize) -> f32 {
        if self.offsets.is_empty() || row >= self.rows {
            return self.line_height;
        }
        (self.position(row + 1) - self.position(row)) as f32
    }

    /// How many lines the code of display row `row` takes.
    pub fn lines(&self, row: usize) -> u16 {
        self.wrapped
            .get(&row)
            .map_or(1, |extra| extra.saturating_add(1))
    }

    /// The height of row `row`'s code, without the annotation under it.
    pub fn code_height(&self, row: usize) -> f32 {
        self.line_height * f32::from(self.lines(row))
    }

    pub fn total_height(&self) -> f32 {
        self.offset(self.rows)
    }

    pub fn leading_height(&self) -> f32 {
        self.leading
    }

    fn row_at(&self, offset: f64) -> usize {
        if self.offsets.is_empty() {
            ((offset - f64::from(self.leading)).max(0.0) / f64::from(self.line_height)).floor()
                as usize
        } else if offset >= self.position(self.rows) {
            self.rows.saturating_add(
                ((offset - self.position(self.rows)) / f64::from(self.line_height)).floor()
                    as usize,
            )
        } else {
            self.offsets
                .partition_point(|position| *position <= offset)
                .saturating_sub(1)
        }
    }

    pub fn anchor(&self, offset: f32) -> Anchor {
        let offset = if offset.is_finite() {
            f64::from(offset.max(0.0))
        } else {
            0.0
        };
        if self.leading > 0.0 && offset < f64::from(self.leading) {
            return Anchor::Leading(offset / f64::from(self.leading));
        }
        let row = self.row_at(offset);
        Anchor::Row {
            row,
            fraction: (offset - self.position(row)) / f64::from(self.height(row)),
        }
    }

    pub fn restore(&self, anchor: Anchor) -> f32 {
        match anchor {
            Anchor::Leading(fraction) => (fraction * f64::from(self.leading)) as f32,
            Anchor::Row { row, fraction } => {
                (self.position(row) + fraction * f64::from(self.height(row))) as f32
            }
        }
    }

    pub fn visible(&self, offset: f32, height: f32, overscan: usize) -> std::ops::Range<usize> {
        let offset = if offset.is_finite() {
            f64::from(offset.max(0.0))
        } else {
            0.0
        };
        let first = self.row_at(offset);
        let last = self.row_at(offset + f64::from(height.max(0.0)));
        first.saturating_sub(overscan).min(self.rows)
            ..last
                .saturating_add(1)
                .saturating_add(overscan)
                .min(self.rows)
    }

    /// Replaces all measured annotation blocks, indexed by the code row they
    /// follow. Invalid measurements cannot poison scroll geometry. Duplicate
    /// rows use the last measurement; callers aggregate multiple threads there.
    pub fn annotate(&mut self, leading: f32, measurements: &[(usize, f32)]) -> bool {
        // A measurement is a physical widget extent. Refuse impossible values
        // rather than overflowing the f32 coordinates consumed by iced.
        let valid = |height: f32| height.is_finite() && (0.0..=1_000_000.0).contains(&height);
        let leading = if valid(leading) { leading } else { 0.0 };
        let mut extra = std::collections::BTreeMap::new();
        for &(row, height) in measurements {
            if row < self.rows && valid(height) {
                extra.insert(row, height);
            }
        }
        extra.retain(|_, height| *height > 0.0);
        if self.leading == leading && self.annotations == extra {
            return false;
        }
        self.leading = leading;
        self.annotations = extra;
        self.place();
        true
    }

    /// Replaces the lines rows take beyond their first.
    fn wrap(&mut self, wrapped: std::collections::BTreeMap<usize, u16>) {
        self.wrapped = wrapped;
        self.place();
    }

    fn place(&mut self) {
        self.offsets.clear();
        if self.annotations.is_empty() && self.wrapped.is_empty() {
            return;
        }
        self.offsets.reserve(self.rows + 1);
        let line_height = f64::from(self.line_height);
        let mut sum = f64::from(self.leading);
        self.offsets.push(sum);
        let mut annotations = self.annotations.iter().peekable();
        let mut wrapped = self.wrapped.iter().peekable();
        for row in 0..self.rows {
            sum += line_height;
            if let Some((_, extra)) = wrapped.next_if(|(index, _)| **index == row) {
                sum += line_height * f64::from(*extra);
            }
            if let Some((_, extra)) = annotations.next_if(|(index, _)| **index == row) {
                sum += f64::from(*extra);
            }
            self.offsets.push(sum);
        }
    }
}

/// What a comparison's wrapping was measured for. Text drawn for another key
/// can break elsewhere.
#[derive(Debug, Clone)]
pub(super) struct WrapKey {
    pub model: Arc<DiffModel>,
    pub mode: DiffMode,
    pub width: f32,
    pub size: f32,
    pub font: cosmic::iced::Font,
    pub dark: bool,
}

impl PartialEq for WrapKey {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.model, &other.model)
            && self.mode == other.mode
            && self.width == other.width
            && self.size == other.size
            && self.font == other.font
            && self.dark == other.dark
    }
}

/// Where a layout's lines wrap: the width the code is drawn at, and the model
/// rows that take more than one line there, with how many more.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Wrapped {
    pub width: f32,
    pub rows: Vec<(usize, u16)>,
    /// `None` for rows carried over from an earlier comparison, until they
    /// are measured themselves.
    pub key: Option<WrapKey>,
}

pub(super) use crate::diff_view::{FOLD_CONTEXT, FOLD_MIN_HIDDEN};
/// How many rows one directional expansion reveals.
pub(super) const FOLD_STEP: usize = 20;

/// What the reader has revealed of each unchanged run, from its top and from
/// its bottom. Run `i` names the same lines in both layouts, so one record
/// serves inline and split alike and survives switching between them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct FoldReveals(Vec<[usize; 2]>);

impl FoldReveals {
    pub fn expand(&mut self, fold: usize, expansion: FoldExpansion) {
        if self.0.len() <= fold {
            self.0.resize(fold + 1, [0; 2]);
        }
        let revealed = &mut self.0[fold];
        match expansion {
            FoldExpansion::Down => revealed[0] = revealed[0].saturating_add(FOLD_STEP),
            FoldExpansion::Up => revealed[1] = revealed[1].saturating_add(FOLD_STEP),
            FoldExpansion::All => *revealed = [usize::MAX; 2],
        }
    }

    /// Reveals `rows` more of fold `fold` from its top, or from its bottom.
    fn reveal(&mut self, fold: usize, from_top: bool, rows: usize) {
        if self.0.len() <= fold {
            self.0.resize(fold + 1, [0; 2]);
        }
        let revealed = &mut self.0[fold][usize::from(!from_top)];
        *revealed = revealed.saturating_add(rows);
    }

    fn get(&self, fold: usize) -> [usize; 2] {
        self.0.get(fold).copied().unwrap_or_default()
    }

    /// These reveals of `from` for the same lines of `to`, a later comparison
    /// of the same file. An edit splits, joins and shortens the unchanged
    /// runs, so lines are followed by their number in the side both compare:
    /// the base of a working diff, or the file itself once it is committed.
    /// Without such a side, only runs of the same lengths are the same runs;
    /// otherwise the reveals would open the wrong lines, and this is `None`.
    fn follow(&self, from: &DiffModel, to: &DiffModel) -> Option<Self> {
        let runs = |model: &DiffModel| model.unchanged_runs(DiffMode::Inline).to_vec();
        let (from_runs, to_runs) = (runs(from), runs(to));
        let old_side = from.before == to.before;
        if !old_side && from.after != to.after {
            let same = from_runs
                .iter()
                .map(ExactSizeIterator::len)
                .eq(to_runs.iter().map(ExactSizeIterator::len));
            return same.then(|| self.clone());
        }
        // The source lines of a run's rows, which are consecutive.
        let lines = |model: &DiffModel, run: &Range<usize>| {
            let row = model.inline_rows.get(run.start)?;
            let first = if old_side { row.old_line } else { row.new_line }? as usize;
            Some(first..first + run.len())
        };
        let shown = self.shown(from.row_count(DiffMode::Inline), &from_runs);
        let shown: Vec<Range<usize>> = shown
            .into_iter()
            .filter_map(|(fold, rows)| {
                let first = lines(from, &from_runs[fold])?.start;
                let start = first + rows.start - from_runs[fold].start;
                Some(start..start + rows.len())
            })
            .collect();
        let mut reveals = Self::default();
        let rows = to.row_count(DiffMode::Inline);
        // Both lists are in file order, so one pass goes over them together.
        let mut passed = 0;
        for (fold, run) in to_runs.iter().enumerate() {
            // Shown beside a change without being revealed.
            let above = if run.start == 0 { 0 } else { FOLD_CONTEXT };
            let below = if run.end >= rows { 0 } else { FOLD_CONTEXT };
            let Some(run) = lines(to, run) else {
                continue;
            };
            passed += shown[passed..]
                .iter()
                .take_while(|shown| shown.end <= run.start)
                .count();
            for shown in shown[passed..]
                .iter()
                .take_while(|shown| shown.start < run.end)
            {
                let (start, end) = (shown.start.max(run.start), shown.end.min(run.end));
                let (before, after) = (start - run.start, run.end - end);
                if before == 0 && after == 0 {
                    reveals.expand(fold, FoldExpansion::All);
                } else if before.min(after) > end - start {
                    // Undoing a change can leave them deep inside a run, which
                    // opens only from its ends: too much would open with them.
                } else if before <= after {
                    reveals.widen(fold, true, (end - run.start).saturating_sub(above));
                } else {
                    reveals.widen(fold, false, (run.end - start).saturating_sub(below));
                }
            }
        }
        Some(reveals)
    }

    /// The rows these reveals show of each run they open, by fold.
    fn shown(&self, rows: usize, runs: &[Range<usize>]) -> Vec<(usize, Range<usize>)> {
        let folded = FoldedRows::new(rows, runs, self);
        let mut shown = Vec::new();
        for (fold, run) in runs.iter().enumerate() {
            let [top, bottom] = self.get(fold);
            if top == 0 && bottom == 0 {
                continue;
            }
            let Ok(hidden) = folded
                .hidden
                .binary_search_by_key(&fold, |hidden| hidden.fold)
            else {
                shown.push((fold, run.clone()));
                continue;
            };
            let hidden = &folded.hidden[hidden];
            if top > 0 {
                shown.push((fold, run.start..hidden.rows.start));
            }
            if bottom > 0 {
                shown.push((fold, hidden.rows.end..run.end));
            }
        }
        shown
    }

    /// Reveals at least `rows` rows of fold `fold` from its top, or from its
    /// bottom.
    fn widen(&mut self, fold: usize, from_top: bool, rows: usize) {
        let revealed = self.get(fold)[usize::from(!from_top)];
        self.reveal(fold, from_top, rows.saturating_sub(revealed));
    }
}

/// One display row: a model row, or the fold standing in for hidden rows of
/// unchanged run `fold`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DisplayRow {
    Code(usize),
    Fold { fold: usize, rows: Range<usize> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Hidden {
    fold: usize,
    rows: Range<usize>,
    /// The display row the fold occupies.
    display: usize,
}

/// The model-to-display row mapping of one layout. It stores one entry per
/// collapsed fold, never one per row, so a 100k-row file costs a few bytes
/// per fold and every lookup is a binary search.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct FoldedRows {
    rows: usize,
    len: usize,
    hidden: Vec<Hidden>,
}

impl FoldedRows {
    /// Folds every run of unchanged rows that leaves at least
    /// [`FOLD_MIN_HIDDEN`] rows once [`FOLD_CONTEXT`] rows are kept beside
    /// each neighbouring change and the reader's reveals are shown. A run at
    /// either end of the file has no change on that side to keep context for.
    pub fn new(rows: usize, runs: &[Range<usize>], reveals: &FoldReveals) -> Self {
        let mut hidden = Vec::new();
        let mut removed = 0;
        for (fold, run) in runs.iter().enumerate() {
            let [top, bottom] = reveals.get(fold);
            let context = |edge: bool| if edge { 0 } else { FOLD_CONTEXT };
            let start = run
                .start
                .saturating_add(context(run.start == 0))
                .saturating_add(top);
            let end = run
                .end
                .min(rows)
                .saturating_sub(context(run.end >= rows))
                .saturating_sub(bottom);
            if end.saturating_sub(start) < FOLD_MIN_HIDDEN {
                continue;
            }
            hidden.push(Hidden {
                fold,
                rows: start..end,
                display: start - removed,
            });
            removed += end - start - 1;
        }
        Self {
            rows,
            len: rows - removed,
            hidden,
        }
    }

    /// The layout of a model with nothing folded.
    pub fn unfolded(rows: usize) -> Self {
        Self {
            rows,
            len: rows,
            hidden: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// What display row `display` shows. Rows past the end extend the last
    /// row linearly, as [`RowOffsets`] extends its geometry.
    pub fn row(&self, display: usize) -> DisplayRow {
        let index = self
            .hidden
            .partition_point(|hidden| hidden.display <= display);
        let Some(hidden) = index.checked_sub(1).map(|index| &self.hidden[index]) else {
            return DisplayRow::Code(display);
        };
        if hidden.display == display {
            DisplayRow::Fold {
                fold: hidden.fold,
                rows: hidden.rows.clone(),
            }
        } else {
            DisplayRow::Code(hidden.rows.end + (display - hidden.display - 1))
        }
    }

    /// The display row showing model row `row`: the row itself, or the fold
    /// hiding it.
    pub fn display(&self, row: usize) -> usize {
        let index = self
            .hidden
            .partition_point(|hidden| hidden.rows.start <= row);
        let Some(hidden) = index.checked_sub(1).map(|index| &self.hidden[index]) else {
            return row;
        };
        if row < hidden.rows.end {
            hidden.display
        } else {
            hidden.display + 1 + (row - hidden.rows.end)
        }
    }

    /// The model row a display row stands for: a fold stands for the first
    /// row it hides.
    fn model(&self, display: usize) -> usize {
        match self.row(display) {
            DisplayRow::Code(row) => row,
            DisplayRow::Fold { rows, .. } => rows.start,
        }
    }

    /// Re-expresses a display anchor in model rows, which folding cannot move.
    pub fn to_model(&self, anchor: Anchor) -> Anchor {
        match anchor {
            Anchor::Row { row, fraction } => Anchor::Row {
                row: self.model(row),
                fraction,
            },
            leading => leading,
        }
    }

    /// The inverse of [`FoldedRows::to_model`]. A row that is now hidden
    /// resolves to the fold that hides it.
    pub fn to_display(&self, anchor: Anchor) -> Anchor {
        match anchor {
            Anchor::Row { row, fraction } => Anchor::Row {
                row: self.display(row),
                fraction,
            },
            leading => leading,
        }
    }
}

/// Everything a comparison needs to place its rows: what the reader has
/// unfolded, and for each layout the folded mapping and its geometry.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct DiffLayout {
    folding: bool,
    reveals: FoldReveals,
    folded: [FoldedRows; 2],
    offsets: [RowOffsets; 2],
    wrapped: [Option<Wrapped>; 2],
    row_height: f32,
}

fn layout_index(mode: DiffMode) -> usize {
    usize::from(mode == DiffMode::Split)
}

impl DiffLayout {
    /// `model` is `None` for a comparison without text rows. A comparison
    /// without changes is not folded: there is nothing to fold towards.
    pub fn new(model: Option<&DiffModel>, row_height: f32) -> Self {
        let reveals = FoldReveals::default();
        let folded =
            [DiffMode::Inline, DiffMode::Split].map(|mode| Self::fold(model, mode, &reveals));
        let offsets = folded
            .each_ref()
            .map(|folded| RowOffsets::uniform(folded.len(), row_height));
        Self {
            folding: true,
            reveals,
            folded,
            offsets,
            wrapped: [None, None],
            row_height,
        }
    }

    /// Where long lines wrap in `mode`, once that was measured.
    pub fn wrapped(&self, mode: DiffMode) -> Option<&Wrapped> {
        self.wrapped[layout_index(mode)].as_ref()
    }

    /// Lays `mode` out with `wrapped`, or one line to a row without it.
    pub fn set_wrapped(&mut self, mode: DiffMode, wrapped: Option<Wrapped>) {
        self.wrapped[layout_index(mode)] = wrapped;
        self.place_wrapped(layout_index(mode));
    }

    /// Keeps the wrapping of the lines `previous` also has, so a comparison
    /// read again doesn't unwrap until it is measured.
    pub fn carry_wrapping(&mut self, model: &DiffModel, previous: (&DiffModel, &DiffLayout)) {
        let (previous_model, previous) = previous;
        for mode in [DiffMode::Inline, DiffMode::Split] {
            let Some(wrapped) = previous.wrapped(mode) else {
                continue;
            };
            let lines: std::collections::HashMap<_, _> = wrapped
                .rows
                .iter()
                .map(|(row, extra)| (previous_model.row_texts(mode, *row), *extra))
                .collect();
            // Every row is asked about at each edit; most are too short to be
            // one that wraps.
            let longest =
                |texts: &[Option<&str>; 2]| texts.iter().flatten().map(|text| text.len()).max();
            let shortest = lines.keys().filter_map(longest).min();
            let rows = shortest.map_or_else(Vec::new, |shortest| {
                (0..model.row_count(mode))
                    .filter_map(|row| {
                        let texts = model.row_texts(mode, row);
                        let extra = (longest(&texts)? >= shortest).then(|| lines.get(&texts))??;
                        Some((row, *extra))
                    })
                    .collect()
            });
            self.set_wrapped(
                mode,
                Some(Wrapped {
                    width: wrapped.width,
                    rows,
                    key: None,
                }),
            );
        }
    }

    fn place_wrapped(&mut self, index: usize) {
        let folded = &self.folded[index];
        let rows = self.wrapped[index]
            .iter()
            .flat_map(|wrapped| &wrapped.rows)
            .filter_map(|(row, extra)| {
                let display = folded.display(*row);
                matches!(folded.row(display), DisplayRow::Code(_)).then_some((display, *extra))
            })
            .collect();
        self.offsets[index].wrap(rows);
    }

    fn fold(model: Option<&DiffModel>, mode: DiffMode, reveals: &FoldReveals) -> FoldedRows {
        match model {
            Some(model) if !model.is_empty() => {
                FoldedRows::new(model.row_count(mode), model.unchanged_runs(mode), reveals)
            }
            Some(model) => FoldedRows::unfolded(model.row_count(mode)),
            None => FoldedRows::unfolded(0),
        }
    }

    /// Carries `previous`'s reveals into this freshly built layout when the
    /// model was rebuilt in place, as a working diff is after an edit, so the
    /// lines the reader unfolded stay unfolded. A reload through
    /// `request_diff` passes through `DiffState::Loading` and starts folded
    /// again.
    pub fn carry_reveals(&mut self, model: &DiffModel, previous: (&DiffModel, &DiffLayout)) {
        let (previous_model, previous) = previous;
        if previous.reveals == FoldReveals::default() {
            return;
        }
        let Some(reveals) = previous.reveals.follow(previous_model, model) else {
            return;
        };
        self.reveals = reveals;
        for mode in [DiffMode::Inline, DiffMode::Split] {
            let folded = Self::fold(Some(model), mode, &self.reveals);
            self.offsets[layout_index(mode)] = RowOffsets::uniform(folded.len(), self.row_height);
            self.folded[layout_index(mode)] = folded;
            self.place_wrapped(layout_index(mode));
        }
    }

    /// The logical height of an unwrapped diff row.
    #[cfg(any(test, feature = "test-support"))]
    pub fn row_height(&self) -> f32 {
        self.row_height
    }

    /// Re-lays both layouts with rows of `height`, keeping measured
    /// annotation blocks until they are measured again at the new height.
    pub fn set_row_height(&mut self, height: f32) {
        if self.row_height == height {
            return;
        }
        self.row_height = height;
        for (offsets, folded) in self.offsets.iter_mut().zip(&self.folded) {
            let annotations: Vec<(usize, f32)> = offsets
                .annotations()
                .iter()
                .map(|(row, extra)| (*row, *extra))
                .collect();
            let leading = offsets.leading_height();
            *offsets = RowOffsets::uniform(folded.len(), height);
            offsets.annotate(leading, &annotations);
        }
        for index in 0..self.offsets.len() {
            self.place_wrapped(index);
        }
    }

    pub fn rows(&self, mode: DiffMode) -> &RowOffsets {
        &self.offsets[layout_index(mode)]
    }

    pub fn rows_mut(&mut self, mode: DiffMode) -> &mut RowOffsets {
        &mut self.offsets[layout_index(mode)]
    }

    pub fn folded(&self, mode: DiffMode) -> &FoldedRows {
        &self.folded[layout_index(mode)]
    }

    pub fn set_folding(&mut self, model: &DiffModel, enabled: bool) -> bool {
        if self.folding == enabled {
            return false;
        }
        self.folding = enabled;
        self.rebuild(model)
    }

    /// Reveals part of fold `fold` in both layouts. Measured annotations
    /// follow the model rows they belong to, so the rows around the fold keep
    /// their review threads' heights instead of waiting to be measured again.
    pub fn expand(&mut self, model: &DiffModel, fold: usize, expansion: FoldExpansion) -> bool {
        if fold >= model.unchanged_runs(DiffMode::Inline).len() {
            return false;
        }
        self.reveals.expand(fold, expansion);
        self.rebuild(model)
    }

    /// Shows model `row` where a fold hides it, opening the fold from its
    /// nearer end through [`FOLD_STEP`] rows past the row. The rest of the
    /// run stays folded, so the changes beyond it remain in view.
    pub fn reveal_row(&mut self, model: &DiffModel, mode: DiffMode, row: usize) -> bool {
        let folded = &self.folded[layout_index(mode)];
        let DisplayRow::Fold { fold, rows } = folded.row(folded.display(row)) else {
            return false;
        };
        let (above, below) = (row - rows.start, rows.end - row);
        if above <= below {
            self.reveals.reveal(fold, true, above + 1 + FOLD_STEP);
        } else {
            self.reveals.reveal(fold, false, below + FOLD_STEP);
        }
        self.rebuild(model)
    }

    fn rebuild(&mut self, model: &DiffModel) -> bool {
        let mut changed = false;
        for mode in [DiffMode::Inline, DiffMode::Split] {
            let index = layout_index(mode);
            let folded = if self.folding {
                Self::fold(Some(model), mode, &self.reveals)
            } else {
                FoldedRows::unfolded(model.row_count(mode))
            };
            if folded == self.folded[index] {
                continue;
            }
            changed = true;
            let previous = &self.offsets[index];
            let annotations: Vec<(usize, f32)> = previous
                .annotations()
                .iter()
                .map(|(row, height)| (folded.display(self.folded[index].model(*row)), *height))
                .collect();
            let leading = previous.leading_height();
            let mut offsets = RowOffsets::uniform(folded.len(), self.row_height);
            offsets.annotate(leading, &annotations);
            self.folded[index] = folded;
            self.offsets[index] = offsets;
            self.place_wrapped(index);
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folding_preference_preserves_reveals_and_logical_annotation_rows() {
        let before = (0..100)
            .map(|row| format!("line {row}\n"))
            .collect::<String>();
        let after = before.replace("line 50\n", "changed\n");
        let model = crate::diff_view::build_diff(&before, &after);
        let mut layout = DiffLayout::new(Some(&model), 20.0);
        let initial_rows = layout.folded(DiffMode::Inline).len();
        assert!(initial_rows < model.row_count(DiffMode::Inline));
        let annotated = layout.folded(DiffMode::Inline).display(50);
        layout
            .rows_mut(DiffMode::Inline)
            .annotate(15.0, &[(annotated, 80.0)]);
        assert!(layout.set_folding(&model, false));
        assert_eq!(
            layout.folded(DiffMode::Inline).len(),
            model.row_count(DiffMode::Inline)
        );
        assert_eq!(
            layout.rows(DiffMode::Inline).annotations().get(&50),
            Some(&80.0)
        );
        assert_eq!(layout.rows(DiffMode::Inline).leading_height(), 15.0);
        assert!(layout.set_folding(&model, true));
        assert_eq!(layout.folded(DiffMode::Inline).len(), initial_rows);
        assert_eq!(
            layout.rows(DiffMode::Inline).annotations().get(&annotated),
            Some(&80.0)
        );
        assert!(layout.expand(&model, 0, FoldExpansion::All));
        let expanded_rows = layout.folded(DiffMode::Inline).len();
        layout.set_folding(&model, false);
        layout.set_folding(&model, true);
        assert_eq!(layout.folded(DiffMode::Inline).len(), expanded_rows);
    }

    /// What the reader unfolded, by the lines of the base, after `edit` of a
    /// comparison with changes at lines 50 and 150 of 200 in which `opened`
    /// was unfolded, and after the same edit once more.
    fn shown_after(
        opened: impl Fn(&DiffModel, &mut DiffLayout),
        edit: impl Fn(&str) -> String,
    ) -> Vec<u32> {
        let before: String = (1..=200).map(|line| format!("line {line}\n")).collect();
        let after = before
            .replace("line 50\n", "changed\n")
            .replace("line 150\n", "changed\n");
        let model = crate::diff_view::build_diff(&before, &after);
        let mut layout = DiffLayout::new(Some(&model), 20.0);
        opened(&model, &mut layout);
        let edited = crate::diff_view::build_diff(&before, &edit(&after));
        let shown = |layout: &DiffLayout| -> Vec<u32> {
            let folded = layout.folded(DiffMode::Inline);
            (0..folded.len())
                .filter_map(|display| match folded.row(display) {
                    DisplayRow::Code(row) => edited.inline_rows[row].old_line,
                    DisplayRow::Fold { .. } => None,
                })
                .collect()
        };
        let mut next = DiffLayout::new(Some(&edited), 20.0);
        next.carry_reveals(&edited, (&model, &layout));
        let mut again = DiffLayout::new(Some(&edited), 20.0);
        again.carry_reveals(&edited, (&edited, &next));
        assert_eq!(shown(&again), shown(&next));
        shown(&next)
    }

    #[test]
    fn unfolded_lines_stay_unfolded_when_the_file_is_edited() {
        let line_100 = |model: &DiffModel, layout: &mut DiffLayout| {
            // Row 100 is line 100: line 50 takes two rows.
            assert!(layout.reveal_row(model, DiffMode::Inline, 100));
        };
        // Above, in another run.
        let shown = shown_after(line_100, |after| format!("first\n{after}"));
        assert!(shown.contains(&100) && !shown.contains(&130), "{shown:?}");
        // Beside it, in the same run, which splits.
        let shown = shown_after(line_100, |after| after.replace("line 97\n", "new\n"));
        assert!(shown.contains(&100) && !shown.contains(&130), "{shown:?}");
        // The change above it is undone, which joins its run to the first.
        let undo = |after: &str| after.replacen("changed\n", "line 50\n", 1);
        let shown = shown_after(line_100, undo);
        assert!(shown.contains(&100) && !shown.contains(&40), "{shown:?}");
        // A few lines left far from both ends don't open all up to them.
        let shown = shown_after(
            |model, layout| assert!(layout.expand(model, 1, FoldExpansion::Down)),
            undo,
        );
        assert!(!shown.contains(&60) && !shown.contains(&100), "{shown:?}");
        // A run unfolded whole stays so, and the others stay folded.
        let shown = shown_after(
            |model, layout| assert!(layout.expand(model, 1, FoldExpansion::All)),
            |after| format!("first\n{after}"),
        );
        assert!((51..150).all(|line| shown.contains(&line)));
        assert!(!shown.contains(&20) && !shown.contains(&180));
    }

    #[test]
    fn unfolded_lines_are_followed_in_the_file_when_its_base_changes() {
        let file: String = (1..=200).map(|line| format!("line {line}\n")).collect();
        let base = file.replace("line 50\n", "").replace("line 150\n", "");
        let opened = crate::diff_view::build_diff(&base, &file);
        let mut layout = DiffLayout::new(Some(&opened), 20.0);
        assert!(layout.expand(&opened, 1, FoldExpansion::All));
        let open = |model: &DiffModel| {
            let mut next = DiffLayout::new(Some(model), 20.0);
            next.carry_reveals(model, (&opened, &layout));
            [20, 100, 180].map(|line| {
                let folded = next.folded(DiffMode::Inline);
                let row = model
                    .inline_rows
                    .iter()
                    .position(|row| row.new_line == Some(line))
                    .unwrap();
                folded.row(folded.display(row)) == DisplayRow::Code(row)
            })
        };
        // The addition at line 150 was committed.
        let committed = crate::diff_view::build_diff(&file.replace("line 50\n", ""), &file);
        assert_eq!(open(&committed), [false, true, false]);
        // Neither side is the same: nothing says which lines they were.
        let other = crate::diff_view::build_diff(
            &file.replace("line 10\n", ""),
            &file.replace("line 199\n", "other\n"),
        );
        assert_eq!(open(&other), [false; 3]);
    }

    /// Changes at rows 40..42 and 70 of a 100-row model.
    fn runs() -> Vec<Range<usize>> {
        vec![0..40, 42..70, 71..100]
    }

    fn fold(folded: &FoldedRows, display: usize) -> Option<Range<usize>> {
        match folded.row(display) {
            DisplayRow::Fold { rows, .. } => Some(rows),
            DisplayRow::Code(_) => None,
        }
    }

    #[test]
    fn folds_keep_context_beside_changes_and_none_past_the_file_edges() {
        let folded = FoldedRows::new(100, &runs(), &FoldReveals::default());
        // The leading run keeps only the context above the first change; the
        // trailing run only the context below the last.
        assert_eq!(fold(&folded, 0), Some(0..37));
        assert_eq!(folded.row(1), DisplayRow::Code(37));
        assert_eq!(folded.display(40), 4);
        assert_eq!(fold(&folded, folded.display(50)), Some(45..67));
        assert_eq!(fold(&folded, folded.display(99)), Some(74..100));
        assert_eq!(folded.len(), 100 - 36 - 21 - 25);
        assert_eq!(
            folded.row(folded.len() - 1),
            DisplayRow::Fold {
                fold: 2,
                rows: 74..100,
            }
        );

        // Three rows before the first change, six between two changes and
        // three after the last are all context; ten leave four to fold.
        let short = FoldedRows::new(20, &[0..3, 4..10, 17..20], &FoldReveals::default());
        assert_eq!(short.len(), 20);
        let long = FoldedRows::new(20, &[4..14], &FoldReveals::default());
        assert_eq!(long.len(), 17);
        assert_eq!(fold(&long, 7), Some(7..11));
    }

    #[test]
    fn display_and_model_rows_round_trip() {
        let mut reveals = FoldReveals::default();
        reveals.expand(1, FoldExpansion::Down);
        for reveals in [FoldReveals::default(), reveals] {
            let folded = FoldedRows::new(100, &runs(), &reveals);
            for display in 0..folded.len() {
                assert_eq!(folded.display(folded.model(display)), display);
            }
            for row in 0..100 {
                match folded.row(folded.display(row)) {
                    DisplayRow::Code(code) => assert_eq!(code, row),
                    DisplayRow::Fold { rows, .. } => assert!(rows.contains(&row)),
                }
            }
            // Past the end, both directions extend linearly.
            assert_eq!(folded.row(folded.len() + 2), DisplayRow::Code(102));
            assert_eq!(folded.display(102), folded.len() + 2);
        }
    }

    #[test]
    fn reveals_open_folds_from_either_side_and_close_them_when_little_remains() {
        let mut reveals = FoldReveals::default();
        reveals.expand(0, FoldExpansion::Up);
        let folded = FoldedRows::new(100, &runs(), &reveals);
        assert_eq!(fold(&folded, 0), Some(0..17));
        reveals.expand(1, FoldExpansion::Down);
        let folded = FoldedRows::new(100, &runs(), &reveals);
        // 45..67 less twenty from the top leaves two rows: not worth a fold.
        assert_eq!(folded.display(50) - folded.display(45), 5);
        assert!((45..67).all(|row| folded.row(folded.display(row)) == DisplayRow::Code(row)));
        reveals.expand(2, FoldExpansion::All);
        reveals.expand(0, FoldExpansion::All);
        assert_eq!(FoldedRows::new(100, &runs(), &reveals).len(), 100);
        // A reveal past the model's runs is inert.
        reveals.expand(9, FoldExpansion::All);
        assert_eq!(FoldedRows::new(100, &runs(), &reveals).len(), 100);
    }

    #[test]
    fn anchors_survive_folding_changes_in_model_rows() {
        let folded = FoldedRows::new(100, &runs(), &FoldReveals::default());
        let rows = RowOffsets::uniform(folded.len(), 30.0);
        // Halfway through model row 68, three rows below the second fold.
        let offset = rows.offset(folded.display(68)) + 15.0;
        let anchor = folded.to_model(rows.anchor(offset));
        assert!(matches!(anchor, Anchor::Row { row: 68, fraction } if fraction == 0.5));

        let mut reveals = FoldReveals::default();
        reveals.expand(1, FoldExpansion::Up);
        let unfolded = FoldedRows::new(100, &runs(), &reveals);
        let rows = RowOffsets::uniform(unfolded.len(), 30.0);
        let restored = rows.restore(unfolded.to_display(anchor));
        assert_eq!(restored, rows.offset(unfolded.display(68)) + 15.0);
        assert_eq!(
            unfolded.row(rows.anchor(restored).row()),
            DisplayRow::Code(68)
        );

        // A hidden row resolves to the fold hiding it, and a fold to its first
        // hidden row.
        let hidden = folded.to_display(Anchor::Row {
            row: 50,
            fraction: 0.0,
        });
        assert!(matches!(hidden, Anchor::Row { row, .. } if fold(&folded, row) == Some(45..67)));
        assert!(matches!(
            folded.to_model(hidden),
            Anchor::Row { row: 45, .. }
        ));
    }

    #[test]
    fn expanding_moves_measured_threads_with_their_rows() {
        let before: String = (1..=60).map(|line| format!("line {line}\n")).collect();
        let after = before.replace("line 30\n", "changed\n");
        let model = crate::diff_view::build_diff(&before, &after);
        let mut layout = DiffLayout::new(Some(&model), 30.0);
        let inline = layout.folded(DiffMode::Inline).clone();
        // The deleted row, which is never folded.
        let deleted = inline.display(29);
        layout
            .rows_mut(DiffMode::Inline)
            .annotate(12.0, &[(deleted, 90.0)]);
        assert!(layout.expand(&model, 0, FoldExpansion::All));
        let rows = layout.rows(DiffMode::Inline);
        let display = layout.folded(DiffMode::Inline).display(29);
        assert_eq!(display, 29);
        assert_eq!(
            rows.annotations().iter().collect::<Vec<_>>(),
            [(&29, &90.0)]
        );
        assert_eq!(rows.leading_height(), 12.0);
        // Both layouts share the reveal, and a no-op reveal reports itself.
        assert_eq!(layout.folded(DiffMode::Split).row(0), DisplayRow::Code(0));
        assert!(!layout.expand(&model, 0, FoldExpansion::All));
        assert!(!layout.expand(&model, 7, FoldExpansion::All));

        let identical = crate::diff_view::build_diff(&before, &before);
        let layout = DiffLayout::new(Some(&identical), 30.0);
        assert_eq!(
            layout.folded(DiffMode::Inline).len(),
            60,
            "nothing to fold towards"
        );
    }

    #[test]
    fn variable_rows_project_viewport_with_complete_spacer_geometry() {
        let mut rows = RowOffsets::uniform(10, 30.0);
        rows.annotate(0.0, &[(1, 150.0), (5, 60.0)]);
        assert_eq!(rows.visible(200.0, 80.0, 0), 1..5);
        assert_eq!(rows.visible(200.0, 80.0, 1), 0..6);
        assert_eq!(rows.offset(2), 210.0);
        assert_eq!(rows.total_height(), 510.0);
        let visible = rows.visible(270.0, 150.0, 1);
        let mounted: f32 = visible.clone().map(|row| rows.height(row)).sum();
        assert_eq!(
            rows.offset(visible.start) + mounted + rows.total_height() - rows.offset(visible.end),
            rows.total_height()
        );
    }

    #[test]
    fn height_changes_preserve_row_and_fraction_even_inside_annotation() {
        let mut rows = RowOffsets::uniform(10, 30.0);
        rows.annotate(0.0, &[(2, 90.0)]);
        let anchor = rows.anchor(120.0); // Halfway through row 2.
        rows.annotate(0.0, &[(0, 60.0), (2, 210.0)]);
        assert_eq!(rows.restore(anchor), 240.0);
        rows.annotate(0.0, &[]);
        assert_eq!(rows.restore(anchor), 75.0);
        assert_eq!(rows.restore(rows.anchor(900.0)), 900.0);
    }

    #[test]
    fn invalid_measurements_and_empty_diffs_keep_finite_coordinates() {
        let mut rows = RowOffsets::uniform(0, 30.0);
        assert!(!rows.annotate(0.0, &[(0, 50.0)]));
        assert_eq!(rows.visible(0.0, 900.0, 6), 0..0);
        let mut rows = RowOffsets::uniform(3, 30.0);
        assert!(!rows.annotate(0.0, &[(0, f32::NAN), (1, -3.0), (2, f32::INFINITY)]));
        assert_eq!(rows.restore(rows.anchor(f32::NAN)), 0.0);
        assert_eq!(rows.visible(f32::INFINITY, 30.0, 0), 0..2);
    }

    #[test]
    fn leading_threads_preserve_code_and_header_anchors_separately() {
        let mut rows = RowOffsets::uniform(10, 30.0);
        let code = rows.anchor(75.0);
        rows.annotate(120.0, &[]);
        assert_eq!(rows.restore(code), 195.0);
        let header = rows.anchor(60.0);
        rows.annotate(240.0, &[(0, 90.0)]);
        assert_eq!(rows.restore(code), 405.0);
        assert_eq!(rows.restore(header), 120.0);
        rows.annotate(0.0, &[]);
        assert_eq!(rows.restore(header), 0.0);
    }
}
