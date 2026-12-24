//! What helps typing a branch: the ones there are, and a name Git takes.

use super::*;

/// How many branches are offered at once.
const OFFERED: usize = 5;
/// The Branch field mostly takes new names, so one letter offers nothing yet.
const ENOUGH: usize = 2;

/// `typed` without what no branch name can have, so that a pasted title makes
/// one: `Fix login: the form` is `Fix-login-the-form`. A link stays as it is.
pub(super) fn branch_text(typed: String) -> String {
    if typed.contains("://") {
        return typed;
    }
    let mut name = String::with_capacity(typed.len());
    for character in typed.trim_start().chars() {
        if character.is_whitespace() {
            if !name.ends_with(['-', '/']) {
                name.push('-');
            }
        } else if !character.is_control()
            && !matches!(character, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        {
            name.push(character);
        }
    }
    name
}

impl WorktreeDialog {
    /// Finds the branches `field` could mean as it reads now.
    pub(super) fn suggest(&mut self, field: WorktreeField) {
        self.suggested = None;
        let Some(refs) = &self.refs else {
            return;
        };
        let names = match field {
            WorktreeField::Branch
                if self.draft.recreates.is_none()
                    && self.draft.issue.is_none()
                    && self.draft.branch.trim().chars().count() >= ENOUGH =>
            {
                refs.checkouts_like(&self.draft.branch, OFFERED)
            }
            WorktreeField::Base => refs.bases_like(&self.draft.base, OFFERED),
            _ => return,
        };
        self.suggested = (!names.is_empty()).then_some((field, names));
    }

    /// Puts an offered branch into `field` and leaves the cursor there.
    pub(in crate::app) fn pick_branch(
        &mut self,
        field: WorktreeField,
        name: String,
    ) -> Task<Message> {
        if self.resolving.is_some() {
            return Task::none();
        }
        let asked = if field == WorktreeField::Branch {
            self.edit_branch(name)
        } else {
            self.edit(field, name);
            Task::none()
        };
        self.suggested = None;
        Task::batch([asked, field.focus()])
    }

    /// The branches offered under `field`.
    pub(super) fn suggestions(
        &self,
        field: WorktreeField,
        editable: bool,
    ) -> Option<Element<'_, Message>> {
        let (_, names) = self
            .suggested
            .as_ref()
            .filter(|(of, _)| *of == field && self.checkout_notice.is_none())?;
        let rows = names.iter().enumerate().map(|(index, name)| {
            crate::ui_controls::list_row(Some(Icon::Branch), name.as_str())
                .id(widget::Id::from(format!(
                    "dialog.worktree.suggestion.{index}"
                )))
                .on_press_maybe(editable.then(|| Message::PickWorktreeBranch(field, name.clone())))
                .into()
        });
        Some(
            widget::column::with_capacity(names.len() + 1)
                .push(design::caption("Existing branches"))
                .extend(rows)
                .into(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pasted_title_becomes_a_branch_name() {
        for (typed, name) in [
            ("Fix login: the form?", "Fix-login-the-form"),
            ("  feature/new  thing", "feature/new-thing"),
            ("fix/ login", "fix/login"),
            ("feature/one", "feature/one"),
            ("https://linear.app/a b", "https://linear.app/a b"),
        ] {
            assert_eq!(branch_text(typed.into()), name, "{typed:?}");
        }
    }

    /// A clone of a repository whose branches the dialog has read.
    fn dialog() -> (tempfile::TempDir, WorktreeDialog) {
        use crate::repository::test_fixture::git::{git, service};
        let root = tempfile::tempdir().unwrap();
        git(root.path(), &["init", "-q", "-b", "main"]);
        git(
            root.path(),
            &["commit", "-q", "--allow-empty", "-m", "Start"],
        );
        git(root.path(), &["branch", "release/1.2"]);
        let mut dialog = WorktreeDialog::new(
            ProjectId::new(),
            root.path().to_owned(),
            WorktreeDraft::default(),
        );
        dialog.refs = Some(Box::new(
            service()
                .worktree_refs(root.path(), &CancellationToken::new())
                .unwrap(),
        ));
        (root, dialog)
    }

    #[test]
    fn an_offered_branch_fills_its_field_and_is_offered_no_more() {
        let (_root, mut dialog) = dialog();
        for field in [WorktreeField::Branch, WorktreeField::Base] {
            dialog.edit(field, "rel".into());
            assert_eq!(dialog.suggested, Some((field, vec!["release/1.2".into()])));
            assert!(dialog.suggestions(field, true).is_some());
            drop(dialog.pick_branch(field, "release/1.2".into()));
            assert_eq!(dialog.suggested, None);
        }
        assert_eq!(dialog.draft.branch, "release/1.2");
        assert_eq!(dialog.draft.base, "release/1.2");

        // A new name, and one letter, offer nothing.
        for text in ["r", "feature/new"] {
            dialog.edit(WorktreeField::Branch, text.into());
            assert_eq!(dialog.suggested, None, "{text}");
        }
    }
}
