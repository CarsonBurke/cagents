//! Owned completed-terminal history. No emulator, PTY, encoder or worker survives.
use std::sync::Arc;

use ghostty_vt::{
    Terminal,
    screen::CellWide,
    terminal::{Point, PointCoordinate, ScrollViewport},
};

use super::{search, visual::VisualResources};
use crate::terminal::{
    CellSnapshot, CellStyle, HyperlinkSpan, RenderSnapshot, Rgb, RowSnapshot, SearchMatch,
};

#[derive(Clone, Copy)]
struct Cell {
    byte: u32,
    column: u16,
    width: u16,
}

#[derive(Clone)]
struct Style {
    start: u16,
    end: u16,
    foreground: Rgb,
    background: Rgb,
    style: CellStyle,
    themed: bool,
}

#[derive(Clone)]
struct Row {
    text: String,
    cells: Vec<Cell>,
    styles: Vec<Style>,
    links: Vec<HyperlinkSpan>,
    wrapped: bool,
    logical_columns: u16,
}

impl Row {
    fn capture(
        terminal: &Terminal<'static>,
        row: &RowSnapshot,
        y: usize,
        columns: u16,
    ) -> Result<Self, String> {
        let point = |x: u16| terminal.grid_ref(Point::Viewport(PointCoordinate { x, y: y as u32 }));
        let mut result = Self {
            text: String::new(),
            cells: Vec::new(),
            styles: Vec::new(),
            links: row.hyperlinks.clone(),
            wrapped: row.wrapped,
            logical_columns: columns,
        };
        for (index, cell) in row.cells.iter().enumerate().take(usize::from(columns)) {
            let column = index as u16;
            let themed = if cell.foreground == cell.background {
                point(column)
                    .and_then(|point| point.style())
                    .map(|style| super::visual::themed_text(&style))
                    .map_err(|e| e.to_string())?
            } else {
                false
            };
            if let Some(style) = result.styles.last_mut().filter(|style| {
                style.foreground == cell.foreground
                    && style.background == cell.background
                    && style.style == cell.style
                    && style.themed == themed
            }) {
                style.end = column + 1;
            } else {
                result.styles.push(Style {
                    start: column,
                    end: column + 1,
                    foreground: cell.foreground,
                    background: cell.background,
                    style: cell.style,
                    themed,
                });
            }
            if cell.text.is_empty() {
                continue;
            }
            let width = if cell.text.is_narrow_ascii() {
                1
            } else {
                match point(column)
                    .and_then(|point| point.cell())
                    .and_then(|cell| cell.wide())
                    .map_err(|e| e.to_string())?
                {
                    CellWide::Wide => 2,
                    CellWide::Narrow => 1,
                    CellWide::SpacerHead | CellWide::SpacerTail => continue,
                }
            };
            result.cells.push(Cell {
                byte: result.text.len() as u32,
                column,
                width,
            });
            result.text.push_str(cell.text.as_str());
        }
        if columns > 0
            && row.wrapped
            && point(columns - 1)
                .and_then(|point| point.cell())
                .and_then(|cell| cell.wide())
                .map_err(|e| e.to_string())?
                == CellWide::SpacerHead
        {
            result.logical_columns -= 1;
        }
        Ok(result)
    }

    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.text.capacity()
            + self.cells.capacity() * std::mem::size_of::<Cell>()
            + self.styles.capacity() * std::mem::size_of::<Style>()
            + self.links.capacity() * std::mem::size_of::<HyperlinkSpan>()
            + self
                .links
                .iter()
                .map(|link| link.uri.capacity())
                .sum::<usize>()
    }

    fn cell_text(&self, index: usize) -> &str {
        let start = self.cells[index].byte as usize;
        let end = self
            .cells
            .get(index + 1)
            .map_or(self.text.len(), |cell| cell.byte as usize);
        &self.text[start..end]
    }

    fn view(&self, columns: u16, ink: &mut crate::terminal::LegibleInk) -> Arc<RowSnapshot> {
        let mut cells = vec![CellSnapshot::default(); usize::from(columns)];
        for (index, cell) in self.cells.iter().enumerate() {
            cells[usize::from(cell.column)].text = self.cell_text(index).into();
        }
        for style in &self.styles {
            for cell in &mut cells[usize::from(style.start)..usize::from(style.end)] {
                let (foreground, faint) = ink.ink(
                    cell.text.as_str(),
                    style.foreground,
                    style.background,
                    style.themed,
                    style.style.faint,
                );
                cell.foreground = foreground;
                cell.background = style.background;
                cell.style = CellStyle {
                    faint,
                    ..style.style
                };
            }
        }
        Arc::new(RowSnapshot {
            cells,
            wrapped: self.wrapped,
            hyperlinks: self.links.clone(),
        })
    }

    fn append_search(&self, matcher: &mut search::Matcher, row: u64) {
        let mut column = 0;
        for (index, cell) in self.cells.iter().enumerate() {
            while column < cell.column {
                matcher.append(' ', row, column, column + 1);
                column += 1;
            }
            for character in self.cell_text(index).chars() {
                matcher.append(character, row, cell.column, cell.column + cell.width);
            }
            column = cell.column + cell.width;
        }
        while column < self.logical_columns {
            matcher.append(' ', row, column, column + 1);
            column += 1;
        }
    }

    fn copy(&self, start: u16, end: u16, output: &mut String) {
        let mut column = start;
        for (index, cell) in self
            .cells
            .iter()
            .enumerate()
            .filter(|(_, cell)| cell.column < end && cell.column + cell.width > start)
        {
            while column < cell.column {
                output.push(' ');
                column += 1;
            }
            output.push_str(self.cell_text(index));
            column = cell.column + cell.width;
        }
        while column < end.min(self.logical_columns) {
            output.push(' ');
            column += 1;
        }
    }
}

pub(super) struct History {
    rows: Arc<[Row]>,
    base: RenderSnapshot,
    minimum_contrast: crate::terminal::TerminalMinimumContrast,
    /// Exclusive end of the last row with content or intentional styling.
    /// Kept separately from retained rows: blank screen padding stays scrollable.
    meaningful_end: usize,
    /// Following output never pulls old scrollback into an intentionally
    /// cleared active screen. Independent of the user's captured scroll anchor.
    active_start: u64,
    pub(super) omitted: u64,
}

pub(super) struct Source {
    rows: Arc<[Row]>,
    columns: u16,
    pruned: u64,
}

#[cfg(test)]
thread_local! {
    static CAPTURE_BUDGET: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(super) fn with_capture_budget<T>(budget: usize, action: impl FnOnce() -> T) -> T {
    struct Reset(Option<usize>);
    impl Drop for Reset {
        fn drop(&mut self) {
            CAPTURE_BUDGET.set(self.0);
        }
    }
    let _reset = Reset(CAPTURE_BUDGET.replace(Some(budget)));
    action()
}

impl History {
    /// Captures the current active screen before carry switches to primary.
    /// The budget accounts for owned capacities, including indices and styles.
    pub(super) fn capture(
        terminal: &mut Terminal<'static>,
        pruned: u64,
        budget: usize,
        minimum_contrast: crate::terminal::TerminalMinimumContrast,
    ) -> Result<Self, String> {
        #[cfg(test)]
        let budget = CAPTURE_BUDGET.get().unwrap_or(budget);
        let scroll = terminal.scrollbar().map_err(|e| e.to_string())?;
        let height = scroll.len.max(1);
        let mut visual = VisualResources::new().map_err(|e| e.to_string())?;
        let mut rows = Vec::new();
        let mut metadata = None;
        let mut used = std::mem::size_of::<Self>() + 4 * std::mem::size_of::<usize>();
        let mut end = scroll.total;
        let result = (|| {
            'pages: while end > 0 {
                let start = end.saturating_sub(height);
                terminal.scroll_viewport(ScrollViewport::Row(start as usize));
                let view = visual
                    .capture(
                        terminal,
                        0,
                        true,
                        None,
                        crate::terminal::TerminalMinimumContrast::Off,
                    )
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "The completed terminal view is unavailable".to_owned())?;
                metadata.get_or_insert_with(|| (*view).clone());
                for index in (0..view.lines.len()).rev() {
                    let absolute = view.scroll.offset + index as u64;
                    if absolute >= end || absolute < start {
                        continue;
                    }
                    let row = Row::capture(terminal, &view.lines[index], index, view.columns)?;
                    let bytes = row.bytes();
                    if used.saturating_add(bytes) > budget {
                        break 'pages;
                    }
                    used += bytes;
                    rows.push(row);
                }
                if start == 0 {
                    break;
                }
                end = start;
            }
            if rows.is_empty() {
                return Err(
                    "The completed terminal grid exceeds the retained-history limit (8 MiB)".into(),
                );
            }
            rows.reverse();
            let omitted = scroll.total.saturating_sub(rows.len() as u64);
            let mut base = metadata
                .ok_or_else(|| "The completed terminal metadata is unavailable".to_owned())?;
            base.lines = Arc::from([]);
            base.cursor = None;
            base.activity = None;
            base.scroll.total = rows.len() as u64;
            base.scroll.pruned = pruned.saturating_add(omitted);
            base.scroll.len = u64::from(base.rows).min(base.scroll.total);
            base.scroll.offset = scroll
                .offset
                .saturating_sub(omitted)
                .min(base.scroll.max_offset());
            base.scroll.mouse_tracking = false;
            base.scroll.bracketed_paste = false;
            let active_start = scroll
                .total
                .saturating_sub(scroll.len)
                .saturating_sub(omitted);
            let meaningful_end = rows
                .iter()
                .rposition(|row| {
                    !row.text.is_empty()
                        || row.wrapped
                        || !row.links.is_empty()
                        || row.styles.iter().any(|style| {
                            style.foreground != base.foreground
                                || style.background != base.background
                                || style.style != CellStyle::default()
                        })
                })
                .map_or(0, |index| index + 1);
            Ok(Self {
                rows: rows.into(),
                base,
                minimum_contrast,
                meaningful_end,
                active_start,
                omitted,
            })
        })();
        terminal.scroll_viewport(ScrollViewport::Row(scroll.offset as usize));
        result
    }

    pub(super) fn snapshot(&self, generation: u64) -> Arc<RenderSnapshot> {
        let mut snapshot = self.base.clone();
        snapshot.generation = generation;
        snapshot.detached = false;
        let first = self.base.scroll.offset as usize;
        let end = (first + usize::from(self.base.rows)).min(self.rows.len());
        let mut ink = crate::terminal::LegibleInk::new(self.minimum_contrast);
        snapshot.lines = self.rows[first..end]
            .iter()
            .map(|row| row.view(self.base.columns, &mut ink))
            .collect::<Vec<_>>()
            .into();
        Arc::new(snapshot)
    }

    pub(super) fn snapshot_at(
        &self,
        offset: Option<u64>,
        rows: Option<u16>,
        generation: u64,
    ) -> Arc<RenderSnapshot> {
        let mut snapshot = self.base.clone();
        snapshot.generation = generation;
        snapshot.detached = false;
        snapshot.rows = rows.unwrap_or(self.base.rows).clamp(1, 500);
        snapshot.scroll.len = u64::from(snapshot.rows).min(snapshot.scroll.total);
        snapshot.scroll.offset = offset
            // Following output aligns the last meaningful row rather than
            // the unused bottom of the frozen screen. Explicit offsets retain
            // their absolute top-row anchor, including intentional blank rows.
            .unwrap_or(
                (self
                    .meaningful_end
                    .saturating_sub(snapshot.scroll.len as usize) as u64)
                    .max(self.active_start),
            )
            .min(snapshot.scroll.max_offset());
        let first = snapshot.scroll.offset as usize;
        let end = (first + snapshot.rows as usize).min(self.rows.len());
        let mut ink = crate::terminal::LegibleInk::new(self.minimum_contrast);
        snapshot.lines = self.rows[first..end]
            .iter()
            .map(|row| row.view(snapshot.columns, &mut ink))
            .collect::<Vec<_>>()
            .into();
        Arc::new(snapshot)
    }

    pub(super) fn scroll(&mut self, command: &super::ScrollCommand) {
        let offset = self.base.scroll.offset;
        self.base.scroll.offset = match command {
            super::ScrollCommand::Top => 0,
            super::ScrollCommand::Bottom => self.base.scroll.max_offset(),
            super::ScrollCommand::Row(row) => *row as u64,
            super::ScrollCommand::Delta(delta) if *delta < 0 => {
                offset.saturating_sub(delta.unsigned_abs() as u64)
            }
            super::ScrollCommand::Delta(delta) => offset.saturating_add(*delta as u64),
        }
        .min(self.base.scroll.max_offset());
    }

    pub(super) fn resize(&mut self, size: crate::terminal::TerminalSize) {
        self.base.rows = size.rows.max(1);
        self.base.scroll.len = u64::from(self.base.rows).min(self.base.scroll.total);
        self.base.scroll.offset = self.base.scroll.offset.min(self.base.scroll.max_offset());
    }

    pub(super) fn clear(&mut self) {
        let first = self.rows.len().saturating_sub(usize::from(self.base.rows));
        self.rows = self.rows[first..].to_vec().into();
        self.meaningful_end = self.meaningful_end.saturating_sub(first);
        self.active_start = self.active_start.saturating_sub(first as u64);
        self.base.scroll.total = self.rows.len() as u64;
        self.base.scroll.pruned += first as u64;
        self.base.scroll.len = self.base.scroll.total;
        self.base.scroll.offset = 0;
    }

    pub(super) fn set_theme(
        &mut self,
        theme: crate::terminal::TerminalTheme,
        minimum_contrast: crate::terminal::TerminalMinimumContrast,
    ) -> bool {
        let palette = theme.palette();
        let color = |value: crate::terminal::ThemeColor| {
            let (red, green, blue) = value.rgb();
            Rgb { red, green, blue }
        };
        let foreground = color(palette.foreground);
        let background = color(palette.background);
        let theme_changed =
            foreground != self.base.foreground || background != self.base.background;
        let contrast_changed = minimum_contrast != self.minimum_contrast;
        if !theme_changed && !contrast_changed {
            return false;
        }
        if theme_changed {
            for row in Arc::make_mut(&mut self.rows) {
                for style in &mut row.styles {
                    if style.foreground == self.base.foreground {
                        style.foreground = foreground;
                    }
                    if style.background == self.base.background {
                        style.background = background;
                    }
                }
            }
            self.base.foreground = foreground;
            self.base.background = background;
        }
        self.minimum_contrast = minimum_contrast;
        true
    }

    pub(super) fn source(&self) -> Source {
        Source {
            rows: self.rows.clone(),
            columns: self.base.columns,
            pruned: self.base.scroll.pruned,
        }
    }
}

impl Source {
    pub(super) fn search(
        &self,
        query: &str,
        case_sensitive: bool,
        cancelled: impl Fn() -> bool,
    ) -> Option<(Vec<SearchMatch>, bool)> {
        if query.is_empty() {
            return Some((Vec::new(), false));
        }
        let mut matcher = search::Matcher::new(query, case_sensitive);
        for (index, row) in self.rows.iter().enumerate() {
            if index % 128 == 0 && cancelled() {
                return None;
            }
            row.append_search(&mut matcher, self.pruned + index as u64);
            if !matcher.finish_row(row.wrapped && index + 1 < self.rows.len()) {
                break;
            }
        }
        Some(matcher.results())
    }

    pub(super) fn copy(&self, range: SearchMatch) -> Result<String, String> {
        let range = range
            .among_kept(self.pruned)
            .ok_or_else(search::unavailable)?;
        if range.start_row > range.end_row
            || range.end_row >= self.rows.len() as u64
            || range.start_column >= self.columns
            || range.end_column == 0
            || range.end_column > self.columns
            || (range.start_row == range.end_row && range.start_column >= range.end_column)
        {
            return Err(search::unavailable());
        }
        let mut text = String::new();
        let mut line = String::new();
        for index in range.start_row..=range.end_row {
            let row = &self.rows[index as usize];
            let start = if index == range.start_row {
                range.start_column
            } else {
                0
            };
            let end = if index == range.end_row {
                range.end_column
            } else {
                self.columns
            };
            line.clear();
            row.copy(start, end, &mut line);
            let line = if row.wrapped && index < range.end_row {
                line.as_str()
            } else {
                line.trim_end_matches(' ')
            };
            let newline = index < range.end_row && !row.wrapped;
            if text
                .len()
                .saturating_add(line.len())
                .saturating_add(usize::from(newline))
                > crate::terminal::ipc::MAX_FRAME_BYTES - 4096
            {
                return Err("The selection exceeds the clipboard transfer limit (8 MiB). Select a smaller range.".into());
            }
            text.push_str(line);
            if newline {
                text.push('\n');
            }
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghostty_vt::TerminalOptions;

    #[test]
    #[ignore]
    fn benchmark_archived_search() {
        use std::time::Instant;
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 128,
            rows: 24,
            max_scrollback: 8 * 1024 * 1024,
        })
        .unwrap();
        for _ in 0..30_000 {
            terminal.vt_write(
                b"Build STEP completed successfully. Build STEP completed successfully.\r\n",
            );
        }
        let history = History::capture(
            &mut terminal,
            0,
            super::super::holder::MAX_SCREEN,
            crate::terminal::TerminalMinimumContrast::default(),
        )
        .unwrap();
        let source = history.source();
        println!("archived rows={}", source.rows.len());
        assert!(source.rows.len() > 5_000);
        for query in ["missing needle", "STEP"] {
            let mut samples = Vec::new();
            for _ in 0..5 {
                let started = Instant::now();
                let (matches, truncated) = source.search(query, false, || false).unwrap();
                let count = matches.len();
                std::hint::black_box((matches, truncated));
                samples.push(started.elapsed().as_micros());
                assert_eq!(
                    (count, truncated),
                    if query == "STEP" {
                        (10_000, true)
                    } else {
                        (0, false)
                    }
                );
            }
            samples.sort_unstable();
            println!(
                "archived {query:?}: median_us={} samples_us={samples:?}",
                samples[2]
            );
        }
    }

    fn terminal(text: &str) -> Terminal<'static> {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 12,
            rows: 3,
            max_scrollback: 100,
        })
        .unwrap();
        terminal.vt_write(text.as_bytes());
        terminal
    }

    #[test]
    fn completed_archive_matches_live_copy_search_styles_and_links() {
        let mut terminal = terminal(
            "old É\r\n\x1b[?2027h👩‍💻hit https://example.test\r\n\x1b[31mred\x1b[0m \x1b]8;;https://example.test\x1b\\link\x1b]8;;\x1b\\\r\nlast",
        );
        terminal.scroll_viewport(ScrollViewport::Top);
        let history = History::capture(
            &mut terminal,
            0,
            super::super::holder::MAX_SCREEN,
            crate::terminal::TerminalMinimumContrast::default(),
        )
        .unwrap();
        assert_eq!(history.base.scroll.offset, 0);
        assert_eq!(terminal.scrollbar().unwrap().offset, 0);
        let source = history.source();
        for query in ["é", "hit", "https://example.test", "👩‍💻", "last", ""] {
            assert_eq!(
                source.search(query, false, || false).unwrap(),
                search::search(&terminal, query, false, || false)
                    .unwrap()
                    .unwrap(),
                "{query}"
            );
        }
        let total = terminal.scrollbar().unwrap().total;
        let range = SearchMatch {
            start_row: 0,
            start_column: 0,
            end_row: total - 1,
            end_column: 12,
        };
        assert_eq!(
            source.copy(range).unwrap(),
            search::selected_text(&terminal, range).unwrap()
        );
        for row in 0..total {
            let range = SearchMatch {
                start_row: row,
                start_column: 0,
                end_row: row,
                end_column: 12,
            };
            assert_eq!(
                source.copy(range).unwrap(),
                search::selected_text(&terminal, range).unwrap(),
                "row {row}"
            );
        }
        assert!(history.rows.iter().any(|row| !row.links.is_empty()));
        assert!(history.rows.iter().any(|row| row.styles.len() > 1));
        let hit = source.search("hit", true, || false).unwrap().0[0];
        assert_eq!(hit.start_column, 2);
    }

    fn tall_history(text: &str) -> History {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 12,
            rows: 8,
            max_scrollback: 100,
        })
        .unwrap();
        terminal.vt_write(text.as_bytes());
        History::capture(
            &mut terminal,
            0,
            super::super::holder::MAX_SCREEN,
            crate::terminal::TerminalMinimumContrast::default(),
        )
        .unwrap()
    }

    fn line_text(row: &RowSnapshot) -> String {
        row.cells.iter().map(|cell| cell.text.as_str()).collect()
    }

    #[test]
    fn completed_tail_resize_keeps_short_output_and_explicit_blank_viewport() {
        let mut history = tall_history("first\r\nsecond\r\n");
        assert_eq!(
            history.rows.len(),
            8,
            "frozen screen padding remains retained"
        );
        assert_eq!(
            history.meaningful_end, 2,
            "Ghostty default padding is empty"
        );
        let smaller = history.snapshot_at(None, Some(2), 9);
        assert_eq!(smaller.scroll.offset, 0);
        assert_eq!(smaller.scroll.total, 8);
        assert_eq!(line_text(&smaller.lines[0]), "first");
        assert_eq!(line_text(&smaller.lines[1]), "second");
        let explicit = history.snapshot_at(Some(6), Some(2), 10);
        assert_eq!(
            explicit.scroll.offset, 6,
            "explicit offsets are absolute top rows"
        );
        assert!(explicit.lines.iter().all(|row| line_text(row).is_empty()));
        history.resize(crate::terminal::TerminalSize {
            columns: 12,
            rows: 2,
            cell_width_px: 8,
            cell_height_px: 16,
        });
        assert_eq!(
            history.base.scroll.offset, 0,
            "resize preserves the old top anchor"
        );
        history.clear();
        assert_eq!(history.rows.len(), 2);
        assert_eq!(
            history.meaningful_end, 0,
            "cleared prefix cannot leave a stale content end"
        );
        assert_eq!(history.snapshot_at(None, Some(1), 11).scroll.offset, 0);
    }

    #[test]
    fn completed_tail_does_not_resurrect_scrollback_after_explicit_screen_clear() {
        let mut text = (0..20)
            .map(|i| format!("old{i:02}\r\n"))
            .collect::<String>();
        text.push_str("\x1b[2J\x1b[H");
        let history = tall_history(&text);
        assert!(
            history.active_start > 0,
            "fixture must retain older scrollback"
        );
        assert!(history.meaningful_end as u64 <= history.active_start);
        let tail = history.snapshot_at(None, Some(2), 1);
        assert_eq!(tail.scroll.offset, history.active_start);
        assert!(tail.lines.iter().all(|row| line_text(row).is_empty()));
        let top = history.snapshot_at(Some(0), Some(2), 2);
        assert_eq!(
            line_text(&top.lines[0]),
            "old00",
            "older text remains available through explicit scrolling"
        );
    }

    #[test]
    fn completed_tail_keeps_full_screen_and_intentionally_styled_blank_rows() {
        let screen = tall_history("zero\r\none\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven");
        assert_eq!(screen.meaningful_end, 8);
        let tail = screen.snapshot_at(None, Some(2), 1);
        assert_eq!(tail.scroll.offset, 6);
        assert_eq!(line_text(&tail.lines[0]), "six");
        assert_eq!(line_text(&tail.lines[1]), "seven");
        let top = screen.snapshot_at(Some(0), Some(2), 2);
        assert_eq!(line_text(&top.lines[0]), "zero");
        let styled = tall_history("top\x1b[8;1H\x1b[41m\x1b[2K\x1b[0m");
        assert_eq!(styled.meaningful_end, 8);
        let tail = styled.snapshot_at(None, Some(2), 3);
        assert_eq!(tail.scroll.offset, 6);
        assert!(line_text(&tail.lines[1]).is_empty());
        assert!(
            tail.lines[1]
                .cells
                .iter()
                .any(|cell| cell.background != tail.background)
        );
        let spaces = tall_history("top\x1b[8;1H ");
        assert_eq!(
            spaces.meaningful_end, 8,
            "an explicitly written space remains content"
        );
        assert_eq!(
            line_text(&spaces.snapshot_at(None, Some(1), 4).lines[0]),
            " "
        );
    }

    #[test]
    fn completed_archive_budget_retains_newest_rows_and_rebases_old_viewport() {
        let mut terminal = terminal(
            &(0..70)
                .map(|i| format!("row{i:03}\r\n"))
                .collect::<String>(),
        );
        terminal.scroll_viewport(ScrollViewport::Row(2));
        let history = History::capture(
            &mut terminal,
            0,
            2000,
            crate::terminal::TerminalMinimumContrast::default(),
        )
        .unwrap();
        assert!(history.omitted > 0);
        assert_eq!(history.base.scroll.offset, 0);
        assert_eq!(terminal.scrollbar().unwrap().offset, 2);
        assert!(
            history.rows.iter().map(Row::bytes).sum::<usize>() + std::mem::size_of::<History>()
                <= 2000
        );
        assert_eq!(
            history
                .source()
                .search("row069", true, || false)
                .unwrap()
                .0
                .len(),
            1
        );
        assert!(
            history
                .source()
                .search("row000", true, || false)
                .unwrap()
                .0
                .is_empty()
        );
    }

    #[test]
    fn completed_archive_reapplies_minimum_contrast_and_remaps_dim_across_theme_switches() {
        use crate::terminal::{TerminalMinimumContrast, TerminalTheme, ThemeColor};

        let mut terminal = Terminal::new(ghostty_vt::TerminalOptions {
            cols: 24,
            rows: 4,
            max_scrollback: 1024,
        })
        .unwrap();
        let dark = TerminalTheme::Dark.palette();
        let (dr, dg, db) = dark.foreground.rgb();
        let (br, bg, bb) = dark.background.rgb();
        terminal
            .set_default_fg_color(Some(ghostty_vt::style::RgbColor {
                r: dr,
                g: dg,
                b: db,
            }))
            .unwrap();
        terminal
            .set_default_bg_color(Some(ghostty_vt::style::RgbColor {
                r: br,
                g: bg,
                b: bb,
            }))
            .unwrap();
        terminal.vt_write(
            b"\x1b[2mDIM\x1b[0m \x1b[38;2;46;52;64mLOW\x1b[0m \x1b[2m\xe2\x94\x80\x1b[0m",
        );

        let mut history = History::capture(
            &mut terminal,
            0,
            1024 * 1024,
            TerminalMinimumContrast::Standard,
        )
        .unwrap();

        // No-op update does not trigger a republish.
        assert!(!history.set_theme(TerminalTheme::Dark, TerminalMinimumContrast::Standard));

        // Toggling Off -> High on the retained archive without mutating stored rows.
        let rows_before = Arc::as_ptr(&history.rows);
        assert!(history.set_theme(TerminalTheme::Dark, TerminalMinimumContrast::Off));
        assert_eq!(Arc::as_ptr(&history.rows), rows_before);
        let off = history.snapshot(1);
        assert!(off.lines[0].cells[0].style.faint);
        assert_eq!(
            off.lines[0].cells[4].foreground,
            Rgb {
                red: 46,
                green: 52,
                blue: 64
            }
        );

        assert!(history.set_theme(TerminalTheme::Dark, TerminalMinimumContrast::High));
        assert_eq!(Arc::as_ptr(&history.rows), rows_before);
        let high = history.snapshot(2);
        let dim = &high.lines[0].cells[0];
        assert!(!dim.style.faint);
        assert!(ThemeColor::from(dim.foreground).contrast(ThemeColor::from(dim.background)) >= 4.5);
        let low = &high.lines[0].cells[4];
        assert!(ThemeColor::from(low.foreground).contrast(ThemeColor::from(low.background)) >= 4.5);
        let box_cell = &high.lines[0].cells[8];
        assert!(box_cell.style.faint);

        // Switching Dark -> Light remaps archived SGR 2 dim default-fg text cleanly.
        assert!(history.set_theme(TerminalTheme::Light, TerminalMinimumContrast::Standard));
        let light = history.snapshot(3);
        let light_dim = &light.lines[0].cells[0];
        assert!(!light_dim.style.faint);
        assert!(
            ThemeColor::from(light_dim.foreground).contrast(ThemeColor::from(light_dim.background))
                >= crate::terminal::MINIMUM_TEXT_CONTRAST
        );
    }
}
