//! Find in the comparison on screen.
//!
//! The search runs over the unified rows, so a line both sides share counts
//! once and either layout gives the same number. Matches are byte ranges of a
//! row's text as the file has it, which is where the drawn text begins too.
use super::diff_selection::{NEW, OLD, Texts, UNIFIED, source};
use super::*;
use crate::editor_search::{FindOptions, find_in_lines};
use crate::text_selection::Marks;
use crate::text_selection::document::{At, Document as _, Selection, Side};
use std::sync::OnceLock;

/// The text read and searched at once, on the update thread. More than this,
/// or an expression, is left to a worker.
const IMMEDIATE_BYTES: usize = 64 * 1024;

/// A comparison's lines, and where the split layout draws each.
#[derive(Debug, Default)]
struct Corpus {
    text: String,
    /// The old and new row of each unified row in the split layout.
    places: Vec<[Option<usize>; 2]>,
}

impl Corpus {
    fn new(model: &DiffModel) -> Self {
        let mut rows = [
            vec![None; model.line_counts[0] + 1],
            vec![None; model.line_counts[1] + 1],
        ];
        for (index, row) in model.split_rows.iter().enumerate() {
            for (rows, line) in rows.iter_mut().zip([row.old_line, row.new_line]) {
                if let Some(slot) = line.and_then(|line| rows.get_mut(line as usize)) {
                    *slot = Some(index);
                }
            }
        }
        let mut corpus = Self {
            text: String::with_capacity(model.before.len().max(model.after.len())),
            places: Vec::with_capacity(model.inline_rows.len()),
        };
        for (index, row) in model.inline_rows.iter().enumerate() {
            if index > 0 {
                corpus.text.push('\n');
            }
            corpus.text.push_str(source(model, &row.text));
            let place =
                |side: usize, line: Option<u32>| *rows[side].get(usize::try_from(line?).ok()?)?;
            // Only the new text was searched where the two differ.
            let old = place(0, row.old_line)
                .filter(|row| !model.hides_whitespace_in(&model.split_rows[*row]));
            corpus.places.push([old, place(1, row.new_line)]);
        }
        corpus
    }

    fn search(
        &self,
        query: &str,
        options: FindOptions,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<DiffMatches>, String> {
        let Some(found) = find_in_lines(self.text.split('\n'), query, options, cancelled)? else {
            return Ok(None);
        };
        let mut matches = DiffMatches::default();
        for (start, end) in &found {
            if matches.rows.last().is_none_or(|row| row.row != start.line) {
                let index = matches.rows.len();
                let [old, new] = self.places.get(start.line).copied().unwrap_or_default();
                for (side, row) in [(OLD, old), (NEW, new)] {
                    if let Some(row) = row {
                        matches.split.insert((side, row), index);
                    }
                }
                matches.rows.push(MatchedRow {
                    row: start.line,
                    split: if new.is_some() {
                        new.map(|row| (NEW, row))
                    } else {
                        old.map(|row| (OLD, row))
                    },
                    first: matches.total,
                    ranges: Vec::new(),
                });
            }
            let row = matches.rows.last_mut().expect("a row was just added");
            row.ranges.push(start.column..end.column);
            matches.total += 1;
        }
        Ok(Some(matches))
    }
}

/// A unified row's matches.
#[derive(Debug)]
struct MatchedRow {
    row: usize,
    /// Where the split layout shows it, on the new side when it is on both.
    split: Option<(Side, usize)>,
    /// The number of its first match among all of them.
    first: usize,
    ranges: Vec<Range<usize>>,
}

/// What one search of a comparison found.
#[derive(Debug, Default)]
pub struct DiffMatches {
    /// In the order the unified layout draws them.
    rows: Vec<MatchedRow>,
    /// Which of `rows` a row of the split layout shows.
    split: HashMap<(Side, usize), usize>,
    total: usize,
}

impl DiffMatches {
    /// The matched row with match `occurrence`, and its range there.
    fn get(&self, occurrence: usize) -> Option<(&MatchedRow, Range<usize>)> {
        let index = self
            .rows
            .partition_point(|row| row.first <= occurrence)
            .checked_sub(1)?;
        let row = &self.rows[index];
        Some((row, row.ranges.get(occurrence - row.first)?.clone()))
    }

    fn on(&self, side: Side, row: usize) -> Option<&MatchedRow> {
        let index = if side == UNIFIED {
            self.rows
                .binary_search_by_key(&row, |matched| matched.row)
                .ok()?
        } else {
            *self.split.get(&(side, row))?
        };
        self.rows.get(index)
    }

    /// The match that begins at `at`, a place in the unified rows.
    fn at(&self, at: At) -> Option<usize> {
        let row = self.on(UNIFIED, at.row)?;
        let index = row
            .ranges
            .binary_search_by_key(&at.byte, |range| range.start)
            .ok()?;
        Some(row.first + index)
    }

    /// The number of matches before unified row `row`.
    fn before_row(&self, row: usize) -> usize {
        let index = self.rows.partition_point(|matched| matched.row < row);
        self.rows.get(index).map_or(self.total, |row| row.first)
    }

    /// The first match at or after `at`, a place in the unified rows, or the
    /// first of all when none follows.
    fn from(&self, at: At) -> usize {
        let next = self.on(UNIFIED, at.row).map_or_else(
            || self.before_row(at.row),
            |row| row.first + row.ranges.partition_point(|range| range.start < at.byte),
        );
        if next < self.total { next } else { 0 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Query {
    text: String,
    options: FindOptions,
}

struct Job {
    ticket: uuid::Uuid,
    query: Query,
    cancellation: CancellationToken,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

#[derive(Default)]
pub(super) struct DiffFind {
    /// The comparison searched, whose lines its first search reads.
    corpus: Option<(Texts, Arc<OnceLock<Corpus>>)>,
    /// The query `matches` answers, or `error` does.
    query: Option<Query>,
    /// The comparison changed since `query` was answered.
    stale: bool,
    matches: Arc<DiffMatches>,
    error: Option<String>,
    current: usize,
    active: Option<Job>,
    /// Where a new search starts, as a place in the unified rows.
    origin: Option<At>,
    /// The match to bring into view is one that a step just moved to.
    stepped: bool,
    /// The search came along from another file, whose current match the
    /// reader hasn't been taken to: the next step goes there, not past it.
    arrived: bool,
}

/// A search going along to the next file.
pub(super) struct CarriedFind {
    query: String,
    input_focused: bool,
}

impl DiffFind {
    pub(super) fn total(&self) -> usize {
        self.matches.total
    }

    pub(super) fn current(&self) -> usize {
        self.current
    }

    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(super) fn searching(&self) -> bool {
        self.active.is_some()
    }

    fn step(&mut self, forward: bool) {
        let total = self.total();
        if total == 0 {
            return;
        }
        let arrived = std::mem::take(&mut self.arrived);
        self.current = if forward && arrived {
            self.current
        } else if forward {
            (self.current + 1) % total
        } else {
            self.current.checked_sub(1).unwrap_or(total - 1)
        };
        self.stepped = true;
    }
}

impl RepositoryRuntime {
    /// Whether the comparison's text is on screen, which Find then searches.
    pub(super) fn diff_text_visible(&self) -> bool {
        self.source_surface == SourceSurface::Diff
            && self.basis_resolution.is_none()
            && self.current_disk_comparison().is_none()
            && self.working_diff_failure().is_none()
            && self.diff_model().is_some_and(|model| {
                !model.is_empty()
                    || (model.hidden_whitespace() > 0 && self.shows_unchanged_lines(model))
            })
    }

    /// Whether the lines of `model`, the comparison on screen, which shows no
    /// change, are there rather than a page saying so. A review has discussions
    /// on them, and keeps them where it has shown them for one. An empty file
    /// has none to show.
    pub(super) fn shows_unchanged_lines(&self, model: &DiffModel) -> bool {
        model.line_counts != [0; 2]
            && self.reviewed_file().is_some_and(|(number, path)| {
                model.hidden_whitespace() == 0
                    || self.discussed_files.contains(path)
                    || self
                        .kept_lines
                        .as_ref()
                        .is_some_and(|(kept, file)| *kept == number && file == path)
            })
    }

    /// The pull request and file on screen, in a review.
    fn reviewed_file(&self) -> Option<(u64, &Path)> {
        let (DiffBasis::PullRequest { number, .. } | DiffBasis::PullRequestSince { number, .. }) =
            &self.diff_basis
        else {
            return None;
        };
        Some((*number, self.selected_path()?))
    }

    /// Takes the files the review now has discussions in. Lines on screen for
    /// one that has just ended stay until the reader leaves them.
    pub(crate) fn set_discussed_files(&mut self, files: DiscussedFiles) {
        let shown = self.diff_model().is_some_and(|model| {
            model.is_empty() && model.hidden_whitespace() > 0 && self.shows_unchanged_lines(model)
        });
        self.kept_lines = self
            .reviewed_file()
            .filter(|_| shown)
            .map(|(number, path)| (number, path.to_owned()));
        self.discussed_files = files;
    }

    /// Keeps the gutter Shift-click anchor aligned with the review's open line
    /// composer so a posted, cancelled, or refused comment cannot later be
    /// extended by Shift-click.
    pub(crate) fn sync_review_line_anchor(
        &mut self,
        card: CardId,
        composer: Option<&crate::pull_request_review::discussion::Anchor>,
    ) {
        let Some(composer) = composer else {
            self.review_line_anchor = None;
            return;
        };
        let Some(selected) = self
            .selected_path()
            .filter(|path| *path == Path::new(&composer.path))
        else {
            self.review_line_anchor = None;
            return;
        };
        let identity = self.current_identity(card, selected.to_path_buf());
        let basis = self.diff_basis.clone();
        if let Some(current) = &self.review_line_anchor
            && current.identity == identity
            && current.basis == basis
            && current.active == *composer
        {
            return;
        }
        self.review_line_anchor = Some(ReviewLineAnchor {
            identity,
            basis,
            origin: composer.clone(),
            active: composer.clone(),
        });
    }

    /// Whether a committed comparison is still being read. An open Find bar
    /// stays over it, so that the keyboard stays in its field.
    pub(super) fn committed_diff_loading(&self) -> bool {
        self.source_surface == SourceSurface::Diff
            && self.committed_selection.is_some()
            && matches!(self.displayed_diff_state(), Some(DiffState::Loading { .. }))
    }

    pub(super) fn find_carried_to_next_diff(&self) -> Option<CarriedFind> {
        (self.find_open && self.source_surface == SourceSurface::Diff).then(|| CarriedFind {
            query: self.find_query.clone(),
            input_focused: self.find_input_focused,
        })
    }

    /// Goes on with a search in the comparison about to open, which opens
    /// where it would have without one.
    pub(super) fn carry_diff_find(&mut self, find: CarriedFind) {
        self.find_open = true;
        self.find_input_focused = find.input_focused;
        self.last_editor_input = EditorInput::Find;
        self.diff_find.query = Some(Query {
            text: find.query.clone(),
            options: self.find_options,
        });
        self.diff_find.arrived = true;
        self.find_query = find.query;
    }

    /// Starts Find in the comparison at the selection, or at the top of the
    /// screen when the selection isn't on it.
    pub(super) fn open_diff_find(&mut self) {
        if let Some(text) = self.selected_text_in_diff()
            && !text.trim().is_empty()
            && !text.contains('\n')
        {
            self.find_query = text;
        }
        self.diff_find.origin = self.diff_find_origin();
    }

    fn selected_text_in_diff(&self) -> Option<String> {
        crate::text_selection::document::Document::selected_text(self)
    }

    /// The unified row that shows what `row` of `side` does.
    fn unified_row(&self, side: Side, row: usize) -> Option<usize> {
        if side == UNIFIED {
            return Some(row);
        }
        let model = self.diff_model()?;
        let row = model.split_rows.get(row)?;
        let line = |old: Option<u32>, new: Option<u32>| if side == OLD { old } else { new };
        let wanted = line(row.old_line, row.new_line)?;
        model
            .inline_rows
            .iter()
            .position(|row| line(row.old_line, row.new_line) == Some(wanted))
    }

    /// The place in the unified rows of `at`, a place on `side`. The old text
    /// of a line whose whitespace change is hidden isn't the one shown there,
    /// so only its row is known.
    fn unified_place(&self, side: Side, at: At) -> Option<At> {
        let row = self.unified_row(side, at.row)?;
        let model = self.diff_model()?;
        let differs = side == OLD
            && model
                .split_rows
                .get(at.row)
                .is_some_and(|row| model.hides_whitespace_in(row));
        Some(At {
            row,
            byte: if differs { 0 } else { at.byte },
        })
    }

    /// Where a search starts: at the selection when it is on screen, or else
    /// at the top of the screen.
    fn diff_find_origin(&self) -> Option<At> {
        let shown = self.live_diff_viewport();
        if let Some(selection) = self.selection() {
            let (start, _) = selection.ends();
            let (top, height) = self.extent(start.row);
            if top + height > shown.offset && top < shown.offset + shown.height {
                return self.unified_place(selection.side, start);
            }
        }
        let diff_layout::Anchor::Row { row, .. } = self.current_diff_viewport().row? else {
            return None;
        };
        let row = match self.diff_mode {
            DiffMode::Inline => row,
            DiffMode::Split => self
                .unified_row(NEW, row)
                .or_else(|| self.unified_row(OLD, row))?,
        };
        Some(At { row, byte: 0 })
    }

    /// The match to be on once a comparison that replaced another was searched
    /// for the same text: the one that is still selected, or else the first
    /// from what is on screen. The old number can be any line of the new one.
    fn match_kept(&self) -> usize {
        let matches = &self.diff_find.matches;
        self.selection()
            .and_then(|selection| {
                let (start, _) = selection.ends();
                matches.at(self.unified_place(selection.side, start)?)
            })
            .or_else(|| Some(matches.from(self.diff_find_origin()?)))
            .unwrap_or(0)
    }

    pub(super) fn step_diff_find(&mut self, forward: bool) {
        self.diff_find.step(forward);
    }

    /// Searches the comparison while Find is open over it, and brings the
    /// match a new search or a step lands on into view. A comparison rebuilt
    /// under the same query is searched again and keeps the reader's place.
    pub(super) fn sync_diff_find(&mut self, card: CardId) -> Task<RepositoryAction> {
        if !self.find_open || !self.diff_text_visible() {
            self.diff_find.active = None;
            return Task::none();
        }
        let Some(model) = self.shared_diff_model().map(Arc::clone) else {
            return Task::none();
        };
        let query = Query {
            text: self.find_query.clone(),
            options: self.find_options,
        };
        let rebuilt = self
            .diff_find
            .corpus
            .as_ref()
            .is_none_or(|(texts, _)| !texts.are_of(&model));
        if rebuilt {
            let find = &mut self.diff_find;
            find.corpus = Some((Texts::of(&model), Arc::default()));
            // Another comparison has other rows, so the next search starts at
            // what is on screen.
            find.origin = None;
            find.active = None;
            find.stale = true;
            // The rows it names are gone.
            find.matches = Arc::default();
        } else if !self.diff_find.stale && self.diff_find.query.as_ref() == Some(&query) {
            self.diff_find.active = None;
            if std::mem::take(&mut self.diff_find.stepped) {
                return self.show_diff_match();
            }
            return Task::none();
        }
        let find = &mut self.diff_find;
        find.stepped = false;
        if find.active.as_ref().is_some_and(|job| job.query == query) {
            return Task::none();
        }
        let corpus = &find
            .corpus
            .as_ref()
            .expect("the comparison was just read")
            .1;
        if query.text.is_empty() {
            find.active = None;
            return self.take_diff_matches(query, Ok(Arc::default()));
        }
        if !query.options.regex && model.before.len() + model.after.len() <= IMMEDIATE_BYTES {
            let result = corpus.get_or_init(|| Corpus::new(&model)).search(
                &query.text,
                query.options,
                || false,
            );
            find.active = None;
            return self
                .take_diff_matches(query, result.map(Option::unwrap_or_default).map(Arc::new));
        }
        let corpus = Arc::clone(corpus);
        let ticket = uuid::Uuid::new_v4();
        let cancellation = CancellationToken::new();
        find.active = Some(Job {
            ticket,
            query: query.clone(),
            cancellation: cancellation.clone(),
        });
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                corpus.get_or_init(|| Corpus::new(&model)).search(
                    &query.text,
                    query.options,
                    || cancellation.is_cancelled(),
                )
            })
            .await
            .map_err(|error| format!("Find worker failed: {error}"))
            .and_then(std::convert::identity)
            .map(|matches| matches.map(Arc::new));
            RepositoryAction::DiffFindLoaded {
                card,
                ticket,
                result,
            }
        })
    }

    pub(super) fn finish_diff_find(
        &mut self,
        ticket: uuid::Uuid,
        result: Result<Option<Arc<DiffMatches>>, String>,
    ) -> Task<RepositoryAction> {
        if self
            .diff_find
            .active
            .as_ref()
            .is_none_or(|job| job.ticket != ticket)
        {
            return Task::none();
        }
        let job = self
            .diff_find
            .active
            .take()
            .expect("the search was running");
        match result {
            Ok(Some(matches)) => self.take_diff_matches(job.query.clone(), Ok(matches)),
            Ok(None) => Task::none(),
            Err(error) => self.take_diff_matches(job.query.clone(), Err(error)),
        }
    }

    fn take_diff_matches(
        &mut self,
        query: Query,
        result: Result<Arc<DiffMatches>, String>,
    ) -> Task<RepositoryAction> {
        let same_query = self.diff_find.query.as_ref() == Some(&query);
        if !same_query && self.diff_find.origin.is_none() {
            self.diff_find.origin = self.diff_find_origin();
        }
        let find = &mut self.diff_find;
        find.arrived &= same_query;
        find.query = Some(query);
        find.stale = false;
        (find.matches, find.error) = match result {
            Ok(matches) => (matches, None),
            Err(error) => (Arc::default(), Some(error)),
        };
        if same_query {
            self.diff_find.current = self.match_kept();
            return Task::none();
        }
        find.current = find.origin.map_or(0, |origin| find.matches.from(origin));
        self.show_diff_match()
    }

    /// Selects the current match and scrolls to it, opening just enough of a
    /// fold that hides it.
    fn show_diff_match(&mut self) -> Task<RepositoryAction> {
        let find = &mut self.diff_find;
        let Some((matched, range)) = find.matches.get(find.current) else {
            return Task::none();
        };
        find.origin = Some(At {
            row: matched.row,
            byte: range.start,
        });
        let place = match self.diff_mode {
            DiffMode::Inline => Some((UNIFIED, matched.row)),
            DiffMode::Split => matched.split,
        };
        let Some((side, row)) = place else {
            return Task::none();
        };
        self.select(Some(Selection {
            side,
            anchor: At {
                row,
                byte: range.start,
            },
            head: At {
                row,
                byte: range.end,
            },
        }));
        self.reveal_diff_caret();
        self.show_diff_row(row)
    }

    fn reviewed_line_row(&self, side: crate::github::ReviewDiffSide, line: u64) -> Option<usize> {
        use crate::github::ReviewDiffSide::{Left, Right};
        let mode = self.diff_mode;
        self.diff_model().and_then(|model| {
            (0..model.row_count(mode)).find(|row| {
                let (old, new) = diff_row_lines(model, mode, *row);
                let number = match side {
                    Left => old,
                    Right => new,
                };
                number.map(u64::from) == Some(line)
            })
        })
    }

    /// Shows the line numbered `line` on `side` of the comparison, unfolding
    /// and scrolling to it where it isn't on screen. While the comparison is
    /// still loading (or showing an earlier revision's rows), holds the line
    /// until the new rows arrive.
    pub(crate) fn reveal_reviewed_line(
        &mut self,
        side: crate::github::ReviewDiffSide,
        line: u64,
    ) -> Task<RepositoryAction> {
        if !self.shows_diff() || self.selected.is_none() {
            return Task::none();
        }
        if self.shows_earlier_rows()
            || (self.diff_model().is_none()
                && !matches!(
                    self.diff_state(&self.diff_basis),
                    Some(DiffState::Ready(..))
                ))
        {
            self.pending_diff_source = None;
            self.pending_reviewed_line = Some((side, line));
            return Task::none();
        }
        self.pending_reviewed_line = None;
        self.reviewed_line_row(side, line)
            .map_or_else(Task::none, |row| self.show_diff_row(row))
    }

    /// Reveals the pending reviewed line once the current comparison's rows
    /// have loaded.
    pub(super) fn settle_pending_reviewed_line(&mut self) {
        if self.shows_earlier_rows()
            || !matches!(
                self.diff_state(&self.diff_basis),
                Some(DiffState::Ready(..))
            )
        {
            return;
        }
        let Some((side, line)) = self.pending_reviewed_line.take() else {
            return;
        };
        if let Some(row) = self.reviewed_line_row(side, line) {
            self.place_diff_row(row);
        }
    }

    /// Unfolds model `row` and scrolls it to the middle of the screen, unless
    /// it is already on screen.
    fn place_diff_row(&mut self, row: usize) {
        // Finding a line supersedes a position still waiting to be placed.
        self.pending_diff_anchor = None;
        self.pending_diff_source = None;
        self.pending_reviewed_line = None;
        let anchor = self.current_diff_viewport();
        self.reveal_diff_row(row);
        self.apply_diff_viewport(anchor);
        let shown = self.live_diff_viewport();
        let (top, height) = self.extent(row);
        let bottom = shown.offset + shown.height - crate::design::SCROLLBAR_GUTTER;
        // One taller than the screen is there once some of it is: the caret
        // then brings the line it is on.
        let fills = height > bottom - shown.offset && top < bottom && top + height > shown.offset;
        if !fills
            && (top < shown.offset || top + height > bottom)
            && let Some(layout) = self.diff_layout()
        {
            self.diff_viewport.offset = self.reachable_diff_offset(
                layout.rows(self.diff_mode),
                (top - ((shown.height - height) / 2.0).max(0.0)).max(0.0),
            );
        }
        self.capture_diff_viewport();
    }

    /// Scrolls model `row` to the middle of the screen, unless it is on it.
    fn show_diff_row(&mut self, row: usize) -> Task<RepositoryAction> {
        self.place_diff_row(row);
        self.restore_visible_scroll()
    }

    /// The matches row `row` of `side` paints while Find is open.
    pub(super) fn diff_marks(&self, side: Side, row: usize) -> Option<Marks<'_>> {
        let find = &self.diff_find;
        if !self.find_open || !self.diff_matches_are_shown() {
            return None;
        }
        let matched = find.matches.on(side, row)?;
        Some(Marks {
            ranges: &matched.ranges,
            first: matched.first,
            current: find
                .current
                .checked_sub(matched.first)
                .filter(|index| *index < matched.ranges.len()),
            target: &self.diff_scroll_id,
        })
    }

    /// How many matches are in `rows` of the model, which fold `fold` hides.
    pub(super) fn matches_in_fold(&self, fold: usize, rows: &Range<usize>) -> usize {
        let Some(model) = self
            .diff_model()
            .filter(|_| self.find_open && self.diff_matches_are_shown())
        else {
            return 0;
        };
        // Both layouts hold the same runs, of the same lengths.
        let (Some(unified), Some(shown)) = (
            model.unchanged_runs(DiffMode::Inline).get(fold),
            model.unchanged_runs(self.diff_mode).get(fold),
        ) else {
            return 0;
        };
        let place = |row: usize| row - shown.start + unified.start;
        let matches = &self.diff_find.matches;
        matches.before_row(place(rows.end)) - matches.before_row(place(rows.start))
    }

    /// Whether the matches are of the comparison on screen, not of one that
    /// was there before.
    fn diff_matches_are_shown(&self) -> bool {
        self.diff_find
            .corpus
            .as_ref()
            .zip(self.diff_model())
            .is_some_and(|((texts, _), model)| texts.are_of(model))
    }
}

#[cfg(test)]
mod tests;
