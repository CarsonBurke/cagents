//! How many rows a terminal's history has dropped.
//!
//! Ghostty numbers rows from the oldest it keeps, and drops the oldest a page
//! at a time to stay within its limit without saying how many went. A pin on a
//! row tells: it follows its text, so how far its number fell is how many rows
//! left before it.

use ghostty_vt::{
    Terminal,
    screen::Screen,
    terminal::{Point, PointCoordinate, TrackedGridRef},
};

#[derive(Default)]
pub(super) struct PrunedRows {
    count: u64,
    seen: Option<Seen>,
}

struct Seen {
    columns: u16,
    total: u64,
    row: u64,
    pin: Option<TrackedGridRef>,
}

impl PrunedRows {
    /// The count when it was last taken.
    pub(super) fn last(&self) -> u64 {
        self.count
    }

    /// Counts the rows dropped so far. Where the grid was rewrapped or cleared,
    /// or dropped every row it had, no earlier number names a row it still has,
    /// so the count passes them all.
    pub(super) fn measure(
        &mut self,
        terminal: &Terminal<'static>,
    ) -> Result<u64, ghostty_vt::Error> {
        // The alternate screen keeps no history; the primary one waits as it was.
        if terminal.active_screen()? == Screen::Alternate {
            return Ok(self.count);
        }
        let columns = terminal.cols()?;
        let total = terminal.total_rows()? as u64;
        // The newest row of the history is the last to be dropped and, unlike
        // one on the screen, never moves for another reason.
        let newest = total
            .saturating_sub(u64::from(terminal.rows()?))
            .saturating_sub(1);
        if let Some(seen) = &mut self.seen {
            let now = match &seen.pin {
                Some(pin) if seen.columns == columns => pin.screen_row()?.map(u64::from),
                _ => None,
            };
            self.count += now.map_or(seen.total, |now| seen.row.saturating_sub(now));
            if now == Some(newest) {
                seen.row = newest;
                seen.total = total;
                return Ok(self.count);
            }
        }
        self.seen = Some(Seen {
            columns,
            total,
            row: newest,
            pin: u32::try_from(newest).ok().and_then(|y| {
                terminal
                    .track_grid_ref(Point::Screen(PointCoordinate { x: 0, y }))
                    .ok()
            }),
        });
        Ok(self.count)
    }
}

#[cfg(test)]
mod tests {
    use super::super::search;
    use super::*;
    use ghostty_vt::TerminalOptions;

    fn terminal() -> Terminal<'static> {
        Terminal::new(TerminalOptions {
            cols: 20,
            rows: 4,
            // Small enough that a few thousand rows drop some.
            max_scrollback: 64 * 1024,
        })
        .unwrap()
    }

    fn write(terminal: &mut Terminal<'static>, lines: std::ops::Range<usize>) {
        for line in lines {
            terminal.vt_write(format!("line {line}.\r\n").as_bytes());
        }
    }

    /// The lasting row that holds `line`.
    fn find(terminal: &Terminal<'static>, line: usize, pruned: u64) -> Option<u64> {
        let (matches, _) = search::search(terminal, &format!("line {line}."), true, || false)
            .unwrap()
            .unwrap();
        matches.first().map(|found| found.after(pruned).start_row)
    }

    #[test]
    fn a_row_keeps_its_number_while_older_rows_are_dropped() {
        let mut terminal = terminal();
        let mut rows = PrunedRows::default();
        assert_eq!(rows.measure(&terminal).unwrap(), 0);
        let mut last = 0;
        let mut dropped = false;
        for batch in 0..400 {
            write(&mut terminal, batch * 50..batch * 50 + 50);
            let pruned = rows.measure(&terminal).unwrap();
            assert!(pruned >= last);
            dropped |= pruned > last;
            last = pruned;
            // Each line is one row, so its number is its lasting row.
            let line = batch * 50 + 40;
            assert_eq!(find(&terminal, line, pruned), Some(line as u64));
        }
        assert!(dropped, "the history never reached its limit");
    }

    #[test]
    fn output_that_drops_every_row_reuses_no_number() {
        let mut terminal = terminal();
        let mut rows = PrunedRows::default();
        write(&mut terminal, 0..50);
        rows.measure(&terminal).unwrap();
        let before = terminal.total_rows().unwrap() as u64;
        write(&mut terminal, 50..50_000);
        assert!(rows.measure(&terminal).unwrap() >= before);
    }

    #[test]
    fn clearing_or_rewrapping_the_history_reuses_no_number() {
        for change in [
            (|terminal: &mut Terminal<'static>| terminal.vt_write(b"\x1b[3J"))
                as fn(&mut Terminal<'static>),
            |terminal| terminal.resize(10, 4, 8, 16).unwrap(),
        ] {
            let mut terminal = terminal();
            let mut rows = PrunedRows::default();
            write(&mut terminal, 0..50);
            assert_eq!(rows.measure(&terminal).unwrap(), 0);
            let before = terminal.total_rows().unwrap() as u64;
            change(&mut terminal);
            assert!(rows.measure(&terminal).unwrap() >= before);
        }
    }

    #[test]
    fn the_alternate_screen_leaves_the_count_alone() {
        let mut terminal = terminal();
        let mut rows = PrunedRows::default();
        write(&mut terminal, 0..50);
        rows.measure(&terminal).unwrap();
        terminal.vt_write(b"\x1b[?1049h");
        write(&mut terminal, 0..5);
        assert_eq!(rows.measure(&terminal).unwrap(), 0);
        terminal.vt_write(b"\x1b[?1049l");
        assert_eq!(rows.measure(&terminal).unwrap(), 0);
        assert_eq!(find(&terminal, 20, 0), Some(20));
    }
}
