//! The candidates the person picked to act on together, apart from the row
//! the keyboard is on.
//!
//! The cursor walks the list and opens pages; the selection is what a bulk
//! action applies to. It holds only rows the list shows, so an action never
//! reaches a candidate the filters hide, and it keeps its rows across every
//! read of the list for as long as they are shown.

use std::collections::HashSet;

use crate::candidates::CandidateId;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    ids: HashSet<CandidateId>,
    /// Where a range starts: the row last toggled, or last opened.
    anchor: Option<CandidateId>,
}

impl Selection {
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn contains(&self, id: CandidateId) -> bool {
        self.ids.contains(&id)
    }

    pub fn clear(&mut self) {
        self.ids.clear();
    }

    /// Where a later range starts, without selecting anything: a plain click
    /// or Enter opening a row.
    pub fn anchor_at(&mut self, id: CandidateId) {
        self.anchor = Some(id);
    }

    /// Adds or removes one row, which anchors a later range.
    pub fn toggle(&mut self, id: CandidateId) {
        if !self.ids.remove(&id) {
            self.ids.insert(id);
        }
        self.anchor = Some(id);
    }

    /// Selects from the anchor to `id` through `shown`, in the list's order,
    /// keeping the rows already selected when `extend`. Without an anchor
    /// shown, the range is `id` alone.
    pub fn range(&mut self, id: CandidateId, shown: &[CandidateId], extend: bool) {
        let Some(end) = shown.iter().position(|row| *row == id) else {
            return;
        };
        // An anchor the filters hid can't start a range; this row does,
        // for this range and the next.
        let start = match self
            .anchor
            .and_then(|anchor| shown.iter().position(|row| *row == anchor))
        {
            Some(start) => start,
            None => {
                self.anchor = Some(id);
                end
            }
        };
        if !extend {
            self.ids.clear();
        }
        self.ids
            .extend(shown[start.min(end)..=start.max(end)].iter().copied());
    }

    /// Selects every row shown.
    pub fn all(&mut self, shown: &[CandidateId]) {
        self.ids.extend(shown.iter().copied());
    }

    /// Whether every row shown is selected.
    pub fn covers(&self, shown: &[CandidateId]) -> bool {
        !shown.is_empty() && shown.iter().all(|id| self.ids.contains(id))
    }

    /// Drops what the list no longer shows. Returns whether anything went.
    pub fn retain(&mut self, shown: &HashSet<CandidateId>) -> bool {
        let before = self.ids.len();
        self.ids.retain(|id| shown.contains(id));
        if self.anchor.is_some_and(|anchor| !shown.contains(&anchor)) {
            self.anchor = None;
        }
        self.ids.len() != before
    }

    /// Adds one row, which anchors a later range.
    pub fn insert(&mut self, id: CandidateId) {
        self.ids.insert(id);
        self.anchor = Some(id);
    }

    pub fn remove(&mut self, id: CandidateId) {
        self.ids.remove(&id);
    }

    /// The selected rows in the order `shown` lists them.
    pub fn ordered(&self, shown: &[CandidateId]) -> Vec<CandidateId> {
        shown
            .iter()
            .copied()
            .filter(|id| self.ids.contains(id))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(count: usize) -> Vec<CandidateId> {
        (0..count).map(|_| CandidateId::new_v4()).collect()
    }

    #[test]
    fn toggles_and_ranges_follow_the_anchor_in_list_order() {
        let shown = rows(6);
        let mut selection = Selection::default();
        selection.anchor_at(shown[1]);
        assert!(selection.is_empty(), "opening a row selects nothing");
        selection.range(shown[3], &shown, false);
        assert_eq!(selection.ordered(&shown), shown[1..=3]);
        selection.toggle(shown[5]);
        selection.range(shown[4], &shown, true);
        assert_eq!(
            selection.ordered(&shown),
            shown[1..=5],
            "a range from the last toggle keeps the rows already selected"
        );
        selection.toggle(shown[2]);
        assert!(!selection.contains(shown[2]));
        selection.range(shown[0], &shown, false);
        assert_eq!(
            selection.ordered(&shown),
            shown[0..=2],
            "a plain range replaces the selection, from the anchor up"
        );
    }

    #[test]
    fn a_hidden_anchor_gives_way_to_the_row_clicked() {
        let all = rows(6);
        let mut selection = Selection::default();
        selection.toggle(all[0]);
        // The filters now hide the anchor's row.
        let shown = &all[1..];
        selection.range(shown[1], shown, false);
        assert_eq!(selection.ordered(shown), [shown[1]]);
        selection.range(shown[3], shown, true);
        assert_eq!(
            selection.ordered(shown),
            shown[1..=3],
            "the next range starts where the last one did"
        );
    }

    #[test]
    fn keeps_only_what_the_list_still_shows() {
        let shown = rows(4);
        let mut selection = Selection::default();
        selection.all(&shown);
        assert!(selection.covers(&shown));
        let still: HashSet<_> = shown[..2].iter().copied().collect();
        assert!(selection.retain(&still));
        assert_eq!(selection.ordered(&shown), shown[..2]);
        assert!(!selection.retain(&still), "nothing more to drop");
    }
}
