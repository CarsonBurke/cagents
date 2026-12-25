//! The open dialog, as the window's next process opens it again.

use super::*;

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(in crate::app) struct KeptWorktreeDialog {
    project: Option<ProjectId>,
    repository: PathBuf,
    /// The folder whose setup it shows, which the next process only knows once
    /// it has read the project.
    setup_source: Option<PathBuf>,
    prefix: String,
    branch: String,
    base: String,
    destination: String,
    recreates: Option<String>,
    options_shown: bool,
    skips_setup: bool,
    /// The failed creation it was reopened from.
    replaces: Option<OperationId>,
}

impl Cagents {
    /// The open dialog, for the window's next process. While Git resolves what
    /// it asks for nothing is created yet, so it comes back to be edited. One
    /// for a pull request's branch isn't kept: that checkout began before the
    /// dialog, and ends with this process.
    pub(in crate::app) fn kept_worktree_dialog(&self) -> Option<KeptWorktreeDialog> {
        let dialog = self.dialogs.worktree.as_ref()?;
        let draft = &dialog.draft;
        if draft.pr_checkout.is_some() || dialog.checkout_notice.is_some() {
            return None;
        }
        // JSON names no other path.
        dialog.repository.to_str()?;
        Some(KeptWorktreeDialog {
            project: Some(dialog.project_id),
            repository: dialog.repository.clone(),
            setup_source: (dialog.setup_source.clone()).filter(|path| path.to_str().is_some()),
            prefix: dialog.branch_prefix.clone(),
            branch: draft.branch.clone(),
            base: draft.base.clone(),
            destination: draft.destination.clone(),
            recreates: draft.recreates.clone(),
            options_shown: dialog.advanced,
            skips_setup: match &dialog.setup {
                WorktreeSetupView::Ready { skip, .. } => *skip,
                _ => dialog.skips_setup || dialog.draft.skip_setup,
            },
            replaces: dialog.replaces,
        })
    }

    pub(in crate::app) fn hash_kept_worktree_dialog(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        let Some(dialog) = self.dialogs.worktree.as_ref() else {
            false.hash(state);
            return;
        };
        let draft = &dialog.draft;
        if draft.pr_checkout.is_some() || dialog.checkout_notice.is_some() {
            false.hash(state);
            return;
        }
        let Some(repository) = dialog.repository.to_str() else {
            false.hash(state);
            return;
        };
        true.hash(state);
        dialog.project_id.hash(state);
        repository.hash(state);
        dialog
            .setup_source
            .as_ref()
            .and_then(|path| path.to_str())
            .hash(state);
        dialog.branch_prefix.hash(state);
        draft.branch.hash(state);
        draft.base.hash(state);
        draft.destination.hash(state);
        draft.recreates.hash(state);
        dialog.advanced.hash(state);
        (dialog.skips_setup || matches!(dialog.setup, WorktreeSetupView::Ready { skip: true, .. }))
            .hash(state);
        dialog.replaces.hash(state);
    }

    pub(in crate::app) fn reopen_worktree_dialog(
        &mut self,
        kept: KeptWorktreeDialog,
    ) -> Task<Message> {
        let Some(project) = kept.project else {
            return Task::none();
        };
        if self.workspace_inputs_blocked() || self.refuse_project_elsewhere(project) {
            return Task::none();
        }
        let draft = WorktreeDraft {
            branch: kept.branch,
            base: kept.base,
            destination: kept.destination,
            recreates: kept.recreates,
            ..WorktreeDraft::default()
        };
        let dialog = WorktreeDialog {
            advanced: kept.options_shown,
            setup_source: kept.setup_source,
            skips_setup: kept.skips_setup,
            replaces: kept.replaces,
            ..WorktreeDialog::new(project, kept.repository, draft).with_branch_prefix(kept.prefix)
        };
        self.show_worktree_dialog(dialog, None)
    }
}
