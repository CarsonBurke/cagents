//! The work the person picked to act on together, apart from the row the
//! keyboard is on.
//!
//! It outlives every filter: someone can pick a few rows, look for others
//! and pick those too. What is picked says how many of it aren't listed, and
//! an action leaves those alone. Only work that leaves the list for good,
//! such as a branch that landed, leaves the selection by itself.

use std::collections::HashSet;

use crate::work_ui::CardRef;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    cards: HashSet<CardRef>,
    /// Where a range starts: the row last toggled, or last opened.
    anchor: Option<CardRef>,
    /// The rows being swept, by a drag down their marks or by the keyboard.
    sweep: Option<Sweep>,
}

/// Every row from one to another taken together, while which one it reaches
/// is still changing. A drag from one row's mark to others' does to each
/// what pressing the first did to that one; the keyboard only adds.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sweep {
    from: CardRef,
    adds: bool,
    /// What was selected before it, for the rows it leaves again.
    before: HashSet<CardRef>,
}

impl Selection {
    pub fn is_empty(&self) -> bool {
        self.cards.is_empty()
    }

    pub fn len(&self) -> usize {
        self.cards.len()
    }

    pub fn contains(&self, card: &CardRef) -> bool {
        self.cards.contains(card)
    }

    pub fn clear(&mut self) {
        self.cards.clear();
    }

    /// Where a later range starts, without selecting anything: a plain click
    /// or Enter opening a row.
    pub fn anchor_at(&mut self, card: &CardRef) {
        self.anchor = Some(card.clone());
    }

    /// Selects one row again, leaving a later range to start where it would.
    pub fn restore(&mut self, card: CardRef) {
        self.cards.insert(card);
    }

    pub fn remove(&mut self, card: &CardRef) {
        self.cards.remove(card);
    }

    /// Adds or removes one row, which anchors a later range.
    pub fn toggle(&mut self, card: &CardRef) {
        if !self.cards.remove(card) {
            self.cards.insert(card.clone());
        }
        self.anchor = Some(card.clone());
    }

    /// A press on this row's mark begins a drag, and is about to toggle it.
    pub fn begin_sweep(&mut self, card: &CardRef) {
        self.sweep = Some(Sweep {
            from: card.clone(),
            adds: !self.contains(card),
            before: self.cards.clone(),
        });
    }

    /// The keyboard selects from this row on, until something else is done.
    pub fn begin_range(&mut self, card: &CardRef) {
        self.sweep = Some(Sweep {
            from: card.clone(),
            adds: true,
            before: self.cards.clone(),
        });
    }

    /// The row being swept from.
    pub fn sweeping_from(&self) -> Option<&CardRef> {
        self.sweep.as_ref().map(|sweep| &sweep.from)
    }

    /// The rows swept are now those from the one it began on to `card`, in
    /// the order `shown` lists them. Returns whether there is a sweep and
    /// both rows are listed.
    pub fn sweep_to(&mut self, card: &CardRef, shown: &[CardRef]) -> bool {
        let Some(sweep) = &self.sweep else {
            return false;
        };
        let place = |card: &CardRef| shown.iter().position(|row| row == card);
        let (Some(from), Some(to)) = (place(&sweep.from), place(card)) else {
            return false;
        };
        self.cards.clone_from(&sweep.before);
        for passed in &shown[from.min(to)..=from.max(to)] {
            if sweep.adds {
                self.cards.insert(passed.clone());
            } else {
                self.cards.remove(passed);
            }
        }
        true
    }

    pub fn end_sweep(&mut self) {
        self.sweep = None;
    }

    /// Adds every row from the anchor to `card`, in the order `shown` lists
    /// them. Without an anchor shown, that is `card` alone.
    pub fn extend_to(&mut self, card: &CardRef, shown: &[CardRef]) {
        let Some(end) = shown.iter().position(|row| row == card) else {
            return;
        };
        // An anchor the filters hid can't start a range; this row does, for
        // this range and the next.
        let start = match self
            .anchor
            .as_ref()
            .and_then(|anchor| shown.iter().position(|row| row == anchor))
        {
            Some(start) => start,
            None => {
                self.anchor = Some(card.clone());
                end
            }
        };
        self.cards
            .extend(shown[start.min(end)..=start.max(end)].iter().cloned());
    }

    /// Adds every one of `cards`, or takes them all out when each is
    /// already selected.
    pub fn toggle_all<'a>(&mut self, cards: impl Iterator<Item = &'a CardRef> + Clone) {
        if cards.clone().all(|card| self.contains(card)) {
            for card in cards {
                self.cards.remove(card);
            }
        } else {
            self.cards.extend(cards.cloned());
        }
    }

    /// Selects every row shown.
    pub fn all(&mut self, shown: &[CardRef]) {
        self.cards.extend(shown.iter().cloned());
    }

    /// Whether every row shown is selected.
    pub fn covers(&self, shown: &[CardRef]) -> bool {
        !shown.is_empty() && shown.iter().all(|card| self.contains(card))
    }

    /// Drops the work that is no longer there. Returns whether any went.
    pub fn retain(&mut self, there: &HashSet<&CardRef>) -> bool {
        let before = self.cards.len();
        self.cards.retain(|card| there.contains(card));
        self.sweep = self
            .sweep
            .take()
            .filter(|sweep| there.contains(&sweep.from))
            .map(|mut sweep| {
                sweep.before.retain(|card| there.contains(card));
                sweep
            });
        if self
            .anchor
            .as_ref()
            .is_some_and(|anchor| !there.contains(anchor))
        {
            self.anchor = None;
        }
        self.cards.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::ItemKey;

    fn rows(count: usize) -> Vec<CardRef> {
        (0..count)
            .map(|index| CardRef {
                project: "/atlas/.git".into(),
                key: ItemKey::Branch(format!("fix/{index}")),
            })
            .collect()
    }

    /// Which of `cards` are selected.
    fn selected(selection: &Selection, cards: &[CardRef]) -> Vec<CardRef> {
        cards
            .iter()
            .filter(|card| selection.contains(card))
            .cloned()
            .collect()
    }

    #[test]
    fn toggles_and_ranges_follow_the_anchor_in_list_order() {
        let shown = rows(7);
        let mut selection = Selection::default();
        selection.anchor_at(&shown[1]);
        assert!(selection.is_empty(), "opening a row selects nothing");
        selection.extend_to(&shown[3], &shown);
        assert_eq!(selected(&selection, &shown), shown[1..=3]);
        selection.toggle(&shown[6]);
        selection.extend_to(&shown[5], &shown);
        assert_eq!(
            selected(&selection, &shown),
            [&shown[1..=3], &shown[5..=6]].concat(),
            "a range only ever adds"
        );
        selection.toggle(&shown[2]);
        assert!(!selection.contains(&shown[2]));
        selection.extend_to(&shown[0], &shown);
        assert_eq!(
            selected(&selection, &shown),
            [&shown[0..=3], &shown[5..=6]].concat(),
            "a row taken out still starts the next range"
        );
    }

    #[test]
    fn a_hidden_anchor_gives_way_to_the_row_clicked() {
        let all = rows(6);
        let mut selection = Selection::default();
        selection.toggle(&all[0]);
        // The filters now hide the anchor's row.
        let shown = &all[1..];
        selection.extend_to(&shown[1], shown);
        assert_eq!(selected(&selection, shown), [shown[1].clone()]);
        selection.extend_to(&shown[3], shown);
        assert_eq!(
            selected(&selection, shown),
            shown[1..=3],
            "the next range starts where the last one did"
        );
        assert_eq!(
            selected(&selection, &all).len(),
            selection.len(),
            "what the filters hide stays selected"
        );
    }

    #[test]
    fn a_project_s_rows_are_selected_and_cleared_together() {
        let shown = rows(4);
        let mut selection = Selection::default();
        selection.toggle(&shown[1]);
        selection.toggle_all(shown[..3].iter());
        assert_eq!(selected(&selection, &shown), shown[..3]);
        selection.toggle(&shown[3]);
        selection.toggle_all(shown[..3].iter());
        assert_eq!(selected(&selection, &shown), shown[3..]);
    }

    #[test]
    fn keeps_only_what_is_still_there() {
        let shown = rows(4);
        let mut selection = Selection::default();
        selection.all(&shown);
        assert!(selection.covers(&shown));
        let still: HashSet<_> = shown[..2].iter().collect();
        assert!(selection.retain(&still));
        assert_eq!(selected(&selection, &shown), shown[..2]);
        assert!(!selection.retain(&still), "nothing more to drop");
    }

    #[test]
    fn a_drag_does_to_the_rows_it_passes_what_it_did_to_the_first_and_undoes_it_going_back() {
        let shown = rows(6);
        let mut selection = Selection::default();
        selection.toggle(&shown[3]);
        let drag = |selection: &mut Selection, from: usize| {
            selection.begin_sweep(&shown[from]);
            selection.toggle(&shown[from]);
        };
        let picked = |selection: &Selection| -> Vec<usize> {
            (0..shown.len())
                .filter(|row| selection.contains(&shown[*row]))
                .collect()
        };
        drag(&mut selection, 1);
        // A quick pointer skips rows on the way.
        assert!(selection.sweep_to(&shown[4], &shown));
        assert_eq!(picked(&selection), [1, 2, 3, 4]);
        assert!(selection.sweep_to(&shown[2], &shown));
        assert_eq!(picked(&selection), [1, 2, 3], "3 was selected before");
        assert!(selection.sweep_to(&shown[0], &shown));
        assert_eq!(picked(&selection), [0, 1, 3]);
        selection.end_sweep();
        assert!(!selection.sweep_to(&shown[5], &shown));

        // From a selected row it lets go of those it passes.
        drag(&mut selection, 3);
        assert!(selection.sweep_to(&shown[1], &shown));
        assert_eq!(picked(&selection), [0]);
        selection.end_sweep();

        // The keyboard only ever adds, and lets go of what it leaves again.
        selection.begin_range(&shown[0]);
        assert!(selection.sweep_to(&shown[2], &shown));
        assert!(selection.sweep_to(&shown[1], &shown));
        assert_eq!(picked(&selection), [0, 1]);
        let still: HashSet<_> = shown[1..].iter().collect();
        selection.retain(&still);
        assert_eq!(
            selection.sweeping_from(),
            None,
            "a sweep ends with the row it began on"
        );
    }
}
