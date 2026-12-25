//! Confirming the deletion of the worktrees selected in Candidates, which can
//! be every finished one a project has. Each is reviewed as if it were deleted
//! alone. Those with work that is nowhere else are left out and say why, so
//! one of them doesn't keep the rest from going.
use super::*;
use crate::{
    candidates_ui::Clearable,
    model::WorktreeId,
    ui_controls::{button, culled_column},
};
use candidates_selection_ui::{Action, Dialog, Listed, close_focus_id, focus_id, worktrees};

#[derive(Debug)]
pub(super) struct Deletion {
    members: Vec<Member>,
    /// The reviews still running, which stop with the question.
    _reviews: Option<iced::task::Handle>,
}

#[derive(Debug)]
struct Member {
    title: String,
    /// Its project and branch.
    detail: String,
    /// `None` where this window doesn't list it.
    worktree: Option<Listed>,
}

/// What confirming does with a worktree.
#[derive(Debug, PartialEq, Eq)]
enum Fate {
    Checking,
    Goes,
    /// Why it stays.
    Stays(String),
}

/// A line of the question's list.
enum Line {
    /// A worktree that goes, or may, by position among the members.
    Goes(usize),
    /// Over those that stay.
    Staying,
    Stays(usize, String),
}

impl Deletion {
    fn listed(&self) -> impl Iterator<Item = &Listed> {
        self.members
            .iter()
            .filter_map(|member| member.worktree.as_ref())
    }
}

impl Cagents {
    /// Asks once before deleting the worktrees of the branches selected.
    pub(super) fn ask_candidates_deletion(&mut self, asked: Vec<Clearable>) -> Task<Message> {
        let listed: HashMap<&Path, (ProjectId, WorktreeId)> = self
            .sidebar_model
            .projects
            .iter()
            .flat_map(|project| {
                (project.worktrees.iter())
                    .map(|worktree| (worktree.path.as_path(), (project.id, worktree.id)))
            })
            .collect();
        let members = asked
            .into_iter()
            .map(|asked| Member {
                title: asked.title,
                detail: asked.detail,
                worktree: listed
                    .get(asked.worktree.as_path())
                    .copied()
                    .map(|(project, worktree)| (project, worktree, asked.worktree)),
            })
            .collect();
        let mut deletion = Deletion {
            members,
            _reviews: None,
        };
        let reviews = self.review_candidates_deletion(&mut deletion);
        self.candidates_selection_ui.dialog = Some(Dialog::Deletion(deletion));
        Task::batch([self.focus_candidates_dismissal(), reviews])
    }

    fn review_candidates_deletion(&mut self, deletion: &mut Deletion) -> Task<Message> {
        let worktrees: Vec<_> = deletion
            .listed()
            .map(|(project, worktree, _)| (*project, *worktree))
            .collect();
        let (reviews, handle) = self.check_worktree_deletions(worktrees).abortable();
        deletion._reviews = Some(handle.abort_on_drop());
        reviews
    }

    fn deletion_fate(&self, member: &Member) -> Fate {
        let Some((project, worktree, path)) = &member.worktree else {
            return Fate::Stays("This window doesn't list it.".to_owned());
        };
        if let Some(blocker) = self.selected_worktree_deletion_blocker(*project, *worktree) {
            return Fate::Stays(blocker);
        }
        if self.unsaved_editors_in(&[path.as_path()]).next().is_some() {
            return Fate::Stays("A file open in an editor has unsaved changes.".to_owned());
        }
        match self.project_ui.deletion_checks.answer(*worktree) {
            None => Fate::Checking,
            Some(answer) => worktree_deletion::left_out(answer).map_or(Fate::Goes, Fate::Stays),
        }
    }

    /// Where the question takes the keyboard: Delete, or Cancel where that
    /// would delete nothing, or lose something the person may not know of.
    pub(super) fn candidates_deletion_focus(&self, deletion: &Deletion) -> widget::Id {
        let going: Vec<(WorktreeId, &Path)> = deletion
            .members
            .iter()
            .filter(|member| !matches!(self.deletion_fate(member), Fate::Stays(_)))
            .filter_map(|member| member.worktree.as_ref())
            .map(|(_, worktree, path)| (*worktree, path.as_path()))
            .collect();
        dialog_ui::Question::DeleteSelectedWorktrees.initial_focus_if(
            !going.is_empty() && self.worktree_deletion_expected(&going),
            close_focus_id(),
            focus_id(),
        )
    }

    pub(super) fn update_candidates_deletion(
        &mut self,
        mut deletion: Deletion,
        action: Action,
    ) -> Task<Message> {
        match action {
            Action::Dismiss => self.focus_after_dialog(),
            // Only a dismissal asks that.
            Action::DeleteWorktrees(_) => {
                self.candidates_selection_ui.dialog = Some(Dialog::Deletion(deletion));
                Task::none()
            }
            Action::CheckAgain => {
                let reviews = self.review_candidates_deletion(&mut deletion);
                self.candidates_selection_ui.dialog = Some(Dialog::Deletion(deletion));
                let focus = iced::widget::operation::focus(close_focus_id());
                Task::batch([focus.map(cosmic::Action::App), reviews])
            }
            Action::Confirm => {
                let fates: Vec<_> = deletion
                    .members
                    .iter()
                    .map(|member| self.deletion_fate(member))
                    .collect();
                if fates.contains(&Fate::Checking) || !fates.contains(&Fate::Goes) {
                    self.candidates_selection_ui.dialog = Some(Dialog::Deletion(deletion));
                    return self.focus_candidates_dismissal();
                }
                let going: Vec<_> = deletion
                    .members
                    .into_iter()
                    .zip(fates)
                    .filter(|(_, fate)| *fate == Fate::Goes)
                    .filter_map(|(member, _)| {
                        let worktree = member.worktree?;
                        let consent = self.worktree_deletion_consent(worktree.1)?;
                        Some((worktree, consent))
                    })
                    .collect();
                let count = going.len();
                let focus = self.focus_after_dialog();
                let (deleting, kept) = self.delete_confirmed_worktrees(going);
                self.status = Some(match kept.first() {
                    None => TransientNotice::success(
                        Raised::Asked,
                        format!("Deleting {}", worktrees(count)),
                    ),
                    Some(first) => TransientNotice::warning(
                        Raised::Asked,
                        format!("Kept {}. {first}", worktrees(kept.len())),
                    ),
                });
                Task::batch([focus, deleting])
            }
        }
    }

    pub(super) fn candidates_deletion_dialog<'a>(
        &'a self,
        deletion: &'a Deletion,
    ) -> Element<'a, Message> {
        let members = &deletion.members;
        let mut lines = Vec::with_capacity(members.len() + 1);
        let mut staying = Vec::new();
        let mut going = Vec::new();
        let mut checking = 0;
        // What keeps one can clear in the background, as an editor saves, so
        // it is read live; Confirm reads it again.
        for (index, member) in members.iter().enumerate() {
            let fate = self.deletion_fate(member);
            checking += usize::from(fate == Fate::Checking);
            match fate {
                Fate::Stays(why) => staying.push(Line::Stays(index, why)),
                Fate::Checking | Fate::Goes => {
                    going.extend(
                        (member.worktree.as_ref())
                            .map(|(_, worktree, path)| (*worktree, path.as_path())),
                    );
                    lines.push(Line::Goes(index));
                }
            }
        }
        let stays = staying.len();
        if stays > 0 && !lines.is_empty() {
            lines.push(Line::Staying);
        }
        lines.extend(staying);
        let title = match going.len() {
            _ if checking > 0 => "Delete worktrees?".to_owned(),
            0 => "None of these can be deleted".to_owned(),
            count => format!("Delete {}?", worktrees(count)),
        };
        let mut rows: Vec<Element<'a, Message>> = vec![design::title(title).into()];
        // There can be hundreds, so only those in view are built.
        let keys = lines
            .iter()
            .map(|line| match line {
                Line::Goes(index) | Line::Stays(index, _) => *index as u64,
                Line::Staying => u64::MAX,
            })
            .collect();
        let list = culled_column(keys, move |line| match &lines[line] {
            Line::Goes(index) => {
                let member = &members[*index];
                let worktree = member.worktree.as_ref().map(|(_, worktree, _)| *worktree);
                self.group_member_view(&member.title, &member.detail, None, worktree)
            }
            Line::Staying => {
                widget::container(design::body("These stay").font(cosmic::font::semibold()))
                    .padding(iced::Padding::ZERO.top(space::S))
                    .into()
            }
            Line::Stays(index, why) => {
                let member = &members[*index];
                self.group_member_view(&member.title, &member.detail, Some(why.clone()), None)
            }
        })
        .spacing(space::S);
        rows.push(dialog_ui::scrolled_region(list, 280.0));
        if checking > 0 {
            rows.push(super::notice_detail(format!(
                "Checking what would be lost: {} of {}",
                members.len() - checking,
                members.len()
            )));
        } else {
            if stays > 0 && !going.is_empty() {
                rows.push(super::notice_body(if stays == 1 {
                    "1 stays. The end of the list says why.".to_owned()
                } else {
                    format!("{stays} stay. The end of the list says why.")
                }));
            }
            if self.worktree_deletion_refused(deletion.listed().map(|(_, worktree, _)| *worktree)) {
                rows.push(project_ui::check_again_control(
                    Message::CandidatesSelection(Action::CheckAgain),
                ));
            }
            if !going.is_empty() {
                rows.extend(self.listed_worktree_deletion_rows(&going, going.len()));
                rows.push(super::notice_detail("Their branches stay."));
            }
        }
        let ready = checking == 0 && !going.is_empty();
        let confirm = if ready {
            format!("Delete {}", worktrees(going.len()))
        } else {
            "Delete worktrees".to_owned()
        };
        let actions = dialog_ui::confirmation_actions(
            button::secondary("Cancel")
                .id(close_focus_id())
                .on_press(Message::CandidatesSelection(Action::Dismiss)),
            button::destructive(confirm)
                .id(focus_id())
                .on_press_maybe(ready.then_some(Message::CandidatesSelection(Action::Confirm)))
                .focus_stop(checking > 0),
        );
        dialog_ui::confirmation_surface(
            dialog_ui::Question::DeleteSelectedWorktrees,
            widget::column::with_children(rows).spacing(space::M),
            actions,
            500.0,
        )
    }
}
