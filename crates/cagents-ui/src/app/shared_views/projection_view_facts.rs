//! Two frequently read facts about each canonical view. Store bytes in view
//! order so a settled workspace does not hash every historical path on an
//! agent edge. The facts still answer from their live owner if it changes
//! while the views are being projected.

use std::path::{Path, PathBuf};

use crate::workspace_model::views::Scope;

use super::{CardWorktrees, settlement::ScopeSet};

#[derive(Clone, Copy, Default)]
struct Facts {
    initialized: Option<bool>,
    occupied: Option<bool>,
}

#[derive(Default)]
pub(super) struct ProjectionViewFacts {
    views_revision: u64,
    initialized_revision: u64,
    occupied_paths: Vec<PathBuf>,
    occupancy_revision: Option<usize>,
    views: Vec<Facts>,
}

impl ProjectionViewFacts {
    /// A changed canonical row revision first projects live. Remember it so
    /// the next complete pass at this same revision can use the facts.
    pub(super) fn observe_revision(&mut self, revision: u64) -> bool {
        if self.views_revision == revision {
            return true;
        }
        self.views_revision = revision;
        self.views.clear();
        false
    }

    pub(super) fn begin(
        &mut self,
        views: usize,
        initialized: &ScopeSet,
        worktrees: &CardWorktrees,
    ) {
        debug_assert!(worktrees.occupancy_revision.is_some());
        let initialized_revision = initialized.revision();
        let same_paths = self.occupied_paths.len() == worktrees.cards.len()
            && self.occupied_paths.iter().all(|path| worktrees.holds(path));
        if !same_paths {
            self.occupied_paths.clear();
            self.occupied_paths.extend(worktrees.cards.keys().cloned());
        }
        if self.initialized_revision != initialized_revision || !same_paths {
            self.initialized_revision = initialized_revision;
            self.views.clear();
        }
        self.views.resize(views, Facts::default());
        self.occupancy_revision = worktrees.occupancy_revision;
    }

    #[cfg(test)]
    pub(super) fn row_count(&self) -> usize {
        self.views.len()
    }

    pub(super) fn initialized(&mut self, index: usize, scope: &Scope, set: &ScopeSet) -> bool {
        if self.initialized_revision == set.revision()
            && let Some(facts) = self.views.get_mut(index)
        {
            return *facts.initialized.get_or_insert_with(|| set.contains(scope));
        }
        set.contains(scope)
    }

    pub(super) fn occupied(
        &mut self,
        index: usize,
        path: &Path,
        worktrees: &CardWorktrees,
    ) -> bool {
        if self.occupancy_revision == worktrees.occupancy_revision
            && let Some(facts) = self.views.get_mut(index)
        {
            return *facts.occupied.get_or_insert_with(|| worktrees.holds(path));
        }
        worktrees.holds(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::workspace_model_sync::WindowModel;
    use crate::model::CardId;
    use crate::workspace_model::{WorkspaceModel, views::View};

    fn scope(path: &str) -> Scope {
        Scope::Worktree {
            repository: "/repo/.git".into(),
            path: path.into(),
        }
    }

    #[test]
    fn repeated_edges_keep_two_facts_per_view_without_saving_view_paths() {
        let first = scope("/worktrees/first");
        let second = scope("/worktrees/second");
        let mut initialized = ScopeSet::default();
        initialized.insert(first.clone());
        let mut facts = ProjectionViewFacts::default();
        let mut worktrees = CardWorktrees::new(true);
        let occupied = Path::new("/worktrees/first");
        worktrees.insert(CardId::new(), occupied);

        facts.begin(2, &initialized, &worktrees);
        assert!(facts.initialized(0, &first, &initialized));
        assert!(!facts.initialized(1, &second, &initialized));
        assert!(facts.occupied(0, occupied, &worktrees));
        assert!(!facts.occupied(1, Path::new("/worktrees/second"), &worktrees));

        // Which card occupies a root is immaterial. Reading the strip when
        // it is occupied still uses the current members and channel filing.
        let replacement = CardId::new();
        let mut current = CardWorktrees::new(true);
        current.insert(replacement, occupied);
        facts.begin(2, &initialized, &current);

        assert_eq!(facts.occupied_paths, [occupied.to_owned()]);
        assert_eq!(facts.views[0].initialized, Some(true));
        assert_eq!(facts.views[1].initialized, Some(false));
        assert_eq!(facts.views[0].occupied, Some(true));
        assert_eq!(facts.views[1].occupied, Some(false));
        assert_eq!(
            current.cards_in(occupied).collect::<Vec<_>>(),
            [replacement]
        );
    }

    #[test]
    fn a_seed_and_a_worktree_relocation_override_warm_rows_during_the_pass() {
        let first = scope("/worktrees/first");
        let second = scope("/worktrees/second");
        let first_path = Path::new("/worktrees/first");
        let second_path = Path::new("/worktrees/second");
        let pane = CardId::new();
        let mut initialized = ScopeSet::default();
        let mut worktrees = CardWorktrees::new(true);
        worktrees.insert(pane, first_path);
        let mut facts = ProjectionViewFacts::default();
        facts.begin(2, &initialized, &worktrees);
        assert!(!facts.initialized(1, &second, &initialized));
        assert!(facts.occupied(0, first_path, &worktrees));
        assert!(!facts.occupied(1, second_path, &worktrees));

        // Reprojecting an unchanged pane must not invalidate other rows.
        let before = worktrees.occupancy_revision;
        worktrees.insert(pane, first_path);
        assert_eq!(worktrees.occupancy_revision, before);

        // An earlier projected scope moves the only owner of a path.
        // The number of paths is unchanged, but later scopes see the move.
        initialized.insert(second.clone());
        worktrees.insert(pane, second_path);
        assert!(facts.initialized(1, &second, &initialized));
        assert!(!facts.occupied(0, first_path, &worktrees));
        assert!(facts.occupied(1, second_path, &worktrees));
        assert_eq!(facts.views[1].initialized, Some(false));
        assert_eq!(facts.views[1].occupied, Some(false));

        facts.begin(2, &initialized, &worktrees);
        assert_eq!(facts.occupied_paths, [second_path.to_owned()]);
        assert!(facts.views[1].occupied.is_none());
        assert!(!facts.initialized(0, &first, &initialized));
        assert!(facts.initialized(1, &second, &initialized));
    }

    #[test]
    fn a_replaced_view_order_and_an_appended_local_scope_read_current_facts() {
        let first = scope("/worktrees/first");
        let second = scope("/worktrees/second");
        let mut model = WindowModel::from(WorkspaceModel {
            views: vec![View::empty(first.clone())],
            ..WorkspaceModel::default()
        });
        let mut initialized = ScopeSet::default();
        initialized.insert(first.clone());
        let worktrees = CardWorktrees::new(true);
        let mut facts = ProjectionViewFacts::default();
        assert!(!facts.observe_revision(model.views_revision()));
        assert!(facts.observe_revision(model.views_revision()));
        facts.begin(model.views.len(), &initialized, &worktrees);
        assert!(facts.initialized(0, &first, &initialized));

        // The stable outer watermark alone cannot identify canonical rows.
        let sequence = model.sequence;
        model.views[0] = View::empty(second.clone());
        assert_eq!(model.sequence, sequence);
        assert!(!facts.observe_revision(model.views_revision()));
        assert_eq!(facts.row_count(), 0);
        assert!(facts.observe_revision(model.views_revision()));
        facts.begin(model.views.len(), &initialized, &worktrees);
        assert!(!facts.initialized(0, &second, &initialized));

        // The optimistic overlay can append a destination not in the model.
        assert!(facts.initialized(1, &first, &initialized));
        assert!(!facts.occupied(1, Path::new("/worktrees/first"), &worktrees));
    }
}
