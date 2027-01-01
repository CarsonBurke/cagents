//! Explicit multi-row selection, separate from the active workspace.
//!
//! Navigation and selection are different things: opening a row makes it the
//! active workspace and only moves the range anchor, while the selection holds
//! rows the user picked on purpose with Ctrl or Shift. The selection is
//! therefore empty almost all of the time. Shared context-menu actions and
//! keyboard deletion target the group only when the user explicitly selects it.

use std::collections::BTreeSet;

use crate::model::{CardId, ChannelId, ProjectId, WorktreeId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Row {
    Project(ProjectId),
    Worktree(ProjectId, WorktreeId),
    Channel(ChannelId),
    /// One conversation or terminal the Attention list names on its own,
    /// because the worktree holding it has no row there. It is a way to
    /// reach the pane, not a navigation entity: nothing deletes, reorders or
    /// groups it, so it never joins an explicit selection.
    Card(CardId),
    /// A bot under the project it works in. As a pane's, its row is a way to
    /// reach it.
    Bot(uuid::Uuid),
}

impl Row {
    /// Whether the row can join an explicit multi-selection.
    pub fn selectable(self) -> bool {
        !matches!(self, Row::Card(_) | Row::Bot(_))
    }

    /// Projects leave cagents and stay on disk, so they are removed; the other
    /// kinds are deleted.
    pub fn deletion_verb(self) -> &'static str {
        match self {
            Row::Project(_) | Row::Bot(_) => "Remove",
            Row::Worktree(..) | Row::Channel(_) => "Delete",
            Row::Card(_) => "Close",
        }
    }

    pub fn noun(self, count: usize) -> &'static str {
        match (self, count == 1) {
            (Row::Project(_), true) => "project",
            (Row::Project(_), false) => "projects",
            (Row::Worktree(..), true) => "worktree",
            (Row::Worktree(..), false) => "worktrees",
            (Row::Channel(_), true) => "channel",
            (Row::Channel(_), false) => "channels",
            (Row::Card(_), true) => "pane",
            (Row::Card(_), false) => "panes",
            (Row::Bot(_), true) => "bot",
            (Row::Bot(_), false) => "bots",
        }
    }

    /// The command deleting `count` rows of this kind, as buttons name it:
    /// "Remove 2 projects", "Delete 1 worktree".
    pub fn deletion_label(self, count: usize) -> String {
        format!("{} {count} {}", self.deletion_verb(), self.noun(count))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    /// A plain click: clears any explicit selection and anchors a later
    /// Shift-click range at this row, without selecting it.
    Navigate,
    /// Ctrl-click: adds or removes one row.
    Toggle,
    /// Shift-click: selects from the anchor to this row, keeping the existing
    /// selection when Ctrl is also held.
    Range { extend: bool },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Selection {
    rows: BTreeSet<Row>,
    anchor: Option<Row>,
}

impl Selection {
    pub(super) fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
    pub(super) fn group_size(&self, row: Row) -> Option<usize> {
        if !self.contains(row) {
            return Some(1);
        }
        self.rows
            .iter()
            .all(|other| std::mem::discriminant(other) == std::mem::discriminant(&row))
            .then_some(self.rows.len())
    }
    /// How many selected rows are worktrees `picked` picks.
    pub(super) fn worktrees_where(&self, picked: impl Fn(ProjectId, WorktreeId) -> bool) -> usize {
        self.rows
            .iter()
            .filter(|row| {
                matches!(row, Row::Worktree(project, worktree) if picked(*project, *worktree))
            })
            .count()
    }
    pub(super) fn contains(&self, row: Row) -> bool {
        self.rows.contains(&row)
    }

    pub(super) fn clear(&mut self) {
        self.rows.clear();
        self.anchor = None;
    }

    pub(super) fn has_hidden(&self, visible: &[Row]) -> bool {
        if self.rows.is_empty() && self.anchor.is_none() {
            return false;
        }
        let visible = visible.iter().copied().collect::<BTreeSet<_>>();
        self.rows.iter().any(|row| !visible.contains(row))
            || self.anchor.is_some_and(|row| !visible.contains(&row))
    }

    pub(super) fn retain_visible(&mut self, visible: &[Row]) {
        let visible = visible.iter().copied().collect::<BTreeSet<_>>();
        self.rows.retain(|row| visible.contains(row));
        self.anchor = self.anchor.filter(|row| visible.contains(row));
    }

    pub(super) fn ordered(&self, visible: &[Row]) -> Vec<Row> {
        visible
            .iter()
            .copied()
            .filter(|row| self.contains(*row))
            .collect()
    }

    /// Applies one selection gesture. `visible` is the drawn row order; a
    /// plain click reads none of it, so a caller may pass an empty slice for
    /// [`Intent::Navigate`] rather than derive it.
    pub(super) fn select(&mut self, row: Row, intent: Intent, visible: &[Row]) {
        let extend = match intent {
            Intent::Navigate => {
                // A stale anchor is harmless: a later range resolves it
                // against the rows visible then, or starts at its own row.
                self.clear();
                self.anchor = Some(row);
                return;
            }
            Intent::Toggle => None,
            Intent::Range { extend } => Some(extend),
        };
        if !row.selectable() {
            return;
        }
        self.retain_visible(visible);
        let Some(end) = visible.iter().position(|candidate| *candidate == row) else {
            return;
        };
        match extend {
            None => {
                if !self.rows.remove(&row) {
                    self.rows.insert(row);
                }
                self.anchor = Some(row);
            }
            Some(extend) => {
                let start = self
                    .anchor
                    .and_then(|anchor| visible.iter().position(|row| *row == anchor))
                    .unwrap_or(end);
                if !extend {
                    self.rows.clear();
                }
                self.rows.extend(
                    visible[start.min(end)..=start.max(end)]
                        .iter()
                        .copied()
                        .filter(|row| row.selectable()),
                );
                self.anchor.get_or_insert(row);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_anchors_ranges_without_selecting_and_toggles_are_explicit() {
        let rows = (0..4)
            .map(|_| Row::Channel(ChannelId::new()))
            .collect::<Vec<_>>();
        let mut selection = Selection::default();
        selection.select(rows[1], Intent::Navigate, &[]);
        assert!(selection.is_empty(), "opening a row selects nothing");
        selection.select(rows[3], Intent::Range { extend: false }, &rows);
        assert_eq!(
            selection.ordered(&rows),
            rows[1..],
            "Shift-click ranges from the row last opened"
        );
        selection.select(rows[0], Intent::Toggle, &rows);
        assert_eq!(selection.ordered(&rows), rows);
        selection.select(rows[1], Intent::Toggle, &rows);
        assert_eq!(selection.ordered(&rows), vec![rows[0], rows[2], rows[3]]);
        selection.select(rows[2], Intent::Navigate, &[]);
        assert!(
            selection.is_empty(),
            "a plain click ends the multi-selection"
        );
        selection.select(rows[0], Intent::Toggle, &rows);
        assert_eq!(
            selection.ordered(&rows),
            vec![rows[0]],
            "Ctrl-click adds only the clicked row, never the active one"
        );
    }

    /// A conversation row is a way to a pane, not something a group action
    /// can delete, so neither a Ctrl-click nor a range spanning it selects it.
    #[test]
    fn card_rows_never_join_an_explicit_selection() {
        let first = Row::Channel(ChannelId::new());
        let card = Row::Card(CardId::new());
        let last = Row::Channel(ChannelId::new());
        let rows = [first, card, last];
        let mut selection = Selection::default();
        selection.select(card, Intent::Toggle, &rows);
        assert!(selection.is_empty());
        selection.select(card, Intent::Range { extend: false }, &rows);
        assert!(selection.is_empty());
        selection.select(first, Intent::Navigate, &[]);
        selection.select(last, Intent::Range { extend: false }, &rows);
        assert_eq!(selection.ordered(&rows), vec![first, last]);
    }

    #[test]
    fn removed_or_hidden_rows_cannot_be_targets_or_range_anchors() {
        let first = Row::Project(ProjectId::new());
        let second = Row::Project(ProjectId::new());
        let mut selection = Selection::default();
        selection.select(first, Intent::Toggle, &[first, second]);
        selection.select(second, Intent::Range { extend: true }, &[second]);
        assert_eq!(selection.ordered(&[first, second]), vec![second]);
        assert_eq!(selection.anchor, Some(second));
    }
}
