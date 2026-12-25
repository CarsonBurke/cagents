//! What helps typing a branch: the ones there are, and a name Git takes.

use super::*;

/// How many branches are offered at once.
const OFFERED: usize = 4;
/// The Branch field mostly takes new names, so one letter offers nothing yet.
const ENOUGH: usize = 2;

/// `pasted` without what no branch name can have, so that a title makes one:
/// `Fix login: the form` is `Fix-login-the-form`. A link stays as it is.
///
/// Only for text that filled the empty field at once. Changing it while
/// someone types would move letters away from the cursor.
pub(super) fn pasted_name(pasted: &str) -> String {
    let pasted = pasted.trim();
    if pasted.contains("://") {
        return pasted.to_owned();
    }
    let mut name = String::with_capacity(pasted.len());
    for character in pasted.chars() {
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
    /// Finds the branches the field edited last could mean as it reads now.
    pub(super) fn suggest(&mut self) {
        self.suggested = None;
        let (Some(refs), Some(field)) = (&self.refs, self.edited) else {
            return;
        };
        let names = match field {
            WorktreeField::Branch
                if self.draft.recreates.is_none()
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
        if self.busy() {
            return Task::none();
        }
        let asked = if field == WorktreeField::Branch {
            self.edit_branch(name)
        } else {
            self.edit(field, name);
            Task::none()
        };
        self.settle_suggestions();
        Task::batch([asked, field.focus()])
    }

    /// Offers nothing until a field is typed in again.
    pub(super) fn settle_suggestions(&mut self) {
        self.edited = None;
        self.suggested = None;
    }

    /// The field branches are offered under and those branches, unless it
    /// names a Linear issue.
    pub(super) fn offered(&self) -> Option<(WorktreeField, &[String])> {
        self.suggested
            .as_ref()
            .filter(|_| self.checkout_notice.is_none())
            .filter(|(field, _)| {
                *field != WorktreeField::Branch || !self.draft.awaits_or_has_issue()
            })
            .map(|(field, names)| (*field, names.as_slice()))
    }

    /// The branches (and tags, for the Base field) offered under `field`.
    pub(super) fn suggestions(
        &self,
        field: WorktreeField,
        editable: bool,
    ) -> Option<Element<'_, Message>> {
        let (_, names) = self.offered().filter(|(of, _)| *of == field)?;
        let is_tag = |name: &str| {
            field == WorktreeField::Base && self.refs.as_ref().is_some_and(|refs| refs.is_tag(name))
        };
        let has_tags = names.iter().any(|name| is_tag(name));
        let all_tags = has_tags && names.iter().all(|name| is_tag(name));
        let heading = if all_tags {
            "Tags"
        } else if has_tags {
            "Existing branches & tags"
        } else {
            "Existing branches"
        };
        let rows = names.iter().enumerate().map(|(index, name)| {
            let mut row = crate::ui_controls::list_row(Some(Icon::Branch), name.as_str())
                .id(widget::Id::from(format!(
                    "dialog.worktree.suggestion.{index}"
                )))
                .dense()
                .on_press_maybe(editable.then(|| Message::PickWorktreeBranch(field, name.clone())));
            if is_tag(name) {
                row = row.trailing(design::caption("tag"));
            }
            row.into()
        });
        Some(
            widget::column::with_capacity(names.len() + 1)
                .push(design::caption(heading))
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
        for (pasted, name) in [
            ("Fix login: the form?\n", "Fix-login-the-form"),
            ("  feature/new  thing", "feature/new-thing"),
            ("fix/ login", "fix/login"),
            ("feature/one", "feature/one"),
            (" ENG-123 ", "ENG-123"),
            (" https://linear.app/a", "https://linear.app/a"),
        ] {
            let mut dialog = WorktreeDialog::new(
                ProjectId::new(),
                PathBuf::from("/repository"),
                WorktreeDraft::default(),
            );
            dialog.edit(WorktreeField::Branch, pasted.into());
            assert_eq!(dialog.draft.branch, name, "{pasted:?}");
            // What is typed after it stays as typed.
            let typed = format!("{name}: ");
            dialog.edit(WorktreeField::Branch, typed.clone());
            assert_eq!(dialog.draft.branch, typed);
        }
    }

    /// A dialog for a repository whose branches the dialog has read.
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
        // Reading the branches again offers nothing nobody typed for.
        dialog.suggest();
        assert_eq!(dialog.suggested, None);
        assert_eq!(dialog.draft.base, "release/1.2");

        // A new name, and one letter, offer nothing.
        for text in ["r", "feature/new"] {
            dialog.edit(WorktreeField::Branch, text.into());
            assert_eq!(dialog.suggested, None, "{text}");
        }
    }

    #[test]
    fn a_tag_is_suggested_for_base_and_picks_cleanly() {
        use crate::repository::test_fixture::git::{git, service};

        let (root, mut dialog) = dialog();
        git(root.path(), &["tag", "v1.2.0"]);
        dialog.refs = Some(Box::new(
            service()
                .worktree_refs(root.path(), &CancellationToken::new())
                .unwrap(),
        ));

        dialog.edit(WorktreeField::Branch, "v1".into());
        assert_eq!(dialog.suggested, None, "tags are not offered as checkouts");

        dialog.edit(WorktreeField::Base, "v1".into());
        assert_eq!(
            dialog.suggested,
            Some((WorktreeField::Base, vec!["v1.2.0".into()]))
        );
        assert!(dialog.suggestions(WorktreeField::Base, true).is_some());
        drop(dialog.pick_branch(WorktreeField::Base, "v1.2.0".into()));
        assert_eq!(dialog.draft.base, "v1.2.0");
        assert_eq!(dialog.suggested, None);

        dialog.edit(WorktreeField::Branch, "hotfix".into());
        assert_eq!(
            dialog.outcome().map(|outcome| outcome.start),
            Some(crate::repository::WorktreeStart::NewBranch {
                base: "tag v1.2.0".into(),
            })
        );
    }
}
