//! Search matches, shared by the terminal worker, IPC and the UI. The type stays
//! here rather than with the worker's matcher because the wire-format registry
//! names it by this path.
use serde::{Deserialize, Serialize};

/// Cells of a terminal's history, from `start` up to but not including
/// `end_column` of `end_row`. Outside the worker, rows count from the first the
/// terminal ever had (see `ScrollSnapshot::pruned`), so a match or a selection
/// still names the same text once older rows are dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    pub start_row: u64,
    pub start_column: u16,
    pub end_row: u64,
    pub end_column: u16,
}

impl SearchMatch {
    /// This range of the rows still kept, named so that it lasts.
    pub fn after(self, pruned: u64) -> Self {
        Self {
            start_row: self.start_row.saturating_add(pruned),
            end_row: self.end_row.saturating_add(pruned),
            ..self
        }
    }

    /// What is left of this range among the rows still kept, counted from the
    /// oldest of them. `None` once every row it named has been dropped.
    pub fn among_kept(self, pruned: u64) -> Option<Self> {
        let end_row = self.end_row.checked_sub(pruned)?;
        Some(match self.start_row.checked_sub(pruned) {
            Some(start_row) => Self {
                start_row,
                end_row,
                ..self
            },
            None => Self {
                start_row: 0,
                start_column: 0,
                end_row,
                ..self
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_keeps_naming_its_text_until_its_rows_are_dropped() {
        let range = SearchMatch {
            start_row: 4,
            start_column: 7,
            end_row: 6,
            end_column: 2,
        };
        let lasting = range.after(100);
        assert_eq!((lasting.start_row, lasting.end_row), (104, 106));
        assert_eq!(lasting.among_kept(100), Some(range));
        assert_eq!(
            lasting.among_kept(105),
            Some(SearchMatch {
                start_row: 0,
                start_column: 0,
                end_row: 1,
                end_column: 2,
            })
        );
        assert_eq!(lasting.among_kept(107), None);
    }
}
