//! Confirming the deletion of the worktrees selected in Candidates, which can
//! be every finished one a project has. Each is reviewed as if it were deleted
//! alone. Those with work that is nowhere else are left out and say why, so
//! one of them doesn't keep the rest from going, nor does one whose review
//! doesn't come.
use super::*;
use crate::{candidates_ui::Clearable, model::WorktreeId, ui_controls::button};
use candidates_selection_ui::{Action, Dialog, Listed, close_focus_id, focus_id, worktrees};
use group_question::Fate;

#[derive(Debug)]
pub(super) struct Deletion {
    members: Vec<Member>,
    /// The reviews still running, which stop with the question.
    reviews: Vec<iced::task::Handle>,
    /// Whether the person goes on without the reviews still due.
    settled: bool,
    /// Whether the last Confirm was of a list that no longer held.
    changed: bool,
}

#[derive(Debug)]
struct Member {
    title: String,
    /// Its project and branch.
    detail: String,
    /// `None` where this window doesn't list it.
    worktree: Option<Listed>,
}

impl Deletion {
    fn listed(&self) -> impl Iterator<Item = &Listed> {
        self.members
            .iter()
            .filter_map(|member| member.worktree.as_ref())
    }

    /// The worktrees that go, or may, by `fates`.
    fn going(&self, fates: &[Fate]) -> Vec<(WorktreeId, &Path)> {
        self.members
            .iter()
            .zip(fates)
            .filter(|(_, fate)| fate.may_go())
            .filter_map(|(member, _)| member.worktree.as_ref())
            .map(|(_, worktree, path)| (*worktree, path.as_path()))
            .collect()
    }
}

impl Cagents {
    /// Asks once before deleting the worktrees of the branches selected.
    pub(super) fn ask_candidates_deletion(&mut self, asked: Vec<Clearable>) -> Task<Message> {
        // The first project that lists it, as everywhere else in the window.
        let mut listed: HashMap<&Path, (ProjectId, WorktreeId)> = HashMap::new();
        for project in self.sidebar_model.projects.iter() {
            for worktree in &project.worktrees {
                listed
                    .entry(worktree.path.as_path())
                    .or_insert((project.id, worktree.id));
            }
        }
        // Two rows can be of one checkout, which goes once.
        let mut seen = HashSet::new();
        let members = asked
            .into_iter()
            .filter(|asked| seen.insert(asked.worktree.clone()))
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
            reviews: Vec::new(),
            settled: false,
            changed: false,
        };
        let all: Vec<_> = deletion
            .listed()
            .map(|(project, worktree, _)| (*project, *worktree))
            .collect();
        let reviews = self.review_candidates_deletion(&mut deletion, all);
        self.candidates_selection_ui.dialog = Some(Dialog::Deletion(deletion));
        Task::batch([self.focus_candidates_dismissal(), reviews])
    }

    /// Asks what deleting `worktrees` would lose, until the question closes.
    /// An open candidate keeps its worktree, for nobody weighs each of many.
    fn review_candidates_deletion(
        &mut self,
        deletion: &mut Deletion,
        worktrees: Vec<(ProjectId, WorktreeId)>,
    ) -> Task<Message> {
        let (reviews, handles) = self
            .check_worktree_deletions(worktrees, &worktree_deletion::Cause::Dismissal(Vec::new()));
        deletion.reviews = handles;
        reviews
    }

    /// Whether another look could let this worktree go: its review said that
    /// it stays, or never came.
    fn may_go_yet(&self, worktree: WorktreeId) -> bool {
        (self.project_ui.deletion_answer(worktree))
            .is_none_or(|answer| worktree_deletion::keeps_from_many(answer).is_some())
    }

    fn deletion_fates(&self, deletion: &Deletion) -> Vec<Fate> {
        let survey = self.survey_worktree_deletions();
        let fate = |member: &Member| {
            let Some((_, worktree, path)) = &member.worktree else {
                return Fate::Stays("This window doesn't list it.".to_owned());
            };
            if let Some(blocker) = self.surveyed_blocker(&survey, *worktree, path) {
                return Fate::Stays(blocker);
            }
            match self.project_ui.deletion_answer(*worktree) {
                None if deletion.settled => Fate::Stays("It wasn't checked.".to_owned()),
                None => Fate::Checking,
                Some(answer) => {
                    worktree_deletion::keeps_from_many(answer).map_or(Fate::Goes, Fate::Stays)
                }
            }
        };
        deletion.members.iter().map(fate).collect()
    }

    /// The worktrees the question lists as going now.
    #[cfg(test)]
    pub(super) fn going_candidates_worktrees<'a>(
        &self,
        deletion: &'a Deletion,
    ) -> Vec<(WorktreeId, &'a Path)> {
        deletion.going(&self.deletion_fates(deletion))
    }

    /// Where the question takes the keyboard: Delete, or Cancel where that
    /// would delete nothing, or lose or close something the person may not
    /// know of.
    pub(super) fn candidates_deletion_focus(&self, deletion: &Deletion) -> widget::Id {
        let fates = self.deletion_fates(deletion);
        let going = deletion.going(&fates);
        dialog_ui::Question::DeleteSelectedWorktrees.initial_focus_if(
            !deletion.changed && !going.is_empty() && self.group_deletion_expected(&going),
            close_focus_id(),
            focus_id(),
        )
    }

    pub(super) fn update_candidates_deletion(
        &mut self,
        mut deletion: Deletion,
        action: Action,
    ) -> Task<Message> {
        // The button pressed goes away until the answers are in.
        let to_cancel =
            || iced::widget::operation::focus(close_focus_id()).map(cosmic::Action::App);
        deletion.changed = false;
        let task = match action {
            Action::Dismiss => return self.focus_after_dialog(),
            // Only a dismissal asks that.
            Action::DeleteWorktrees(_) => Task::none(),
            Action::StopChecking => {
                deletion.settled = true;
                deletion.reviews = Vec::new();
                to_cancel()
            }
            Action::CheckAgain => {
                let due = (deletion.listed())
                    .filter(|(_, worktree, _)| self.may_go_yet(*worktree))
                    .map(|(project, worktree, _)| (*project, *worktree))
                    .collect::<Vec<_>>();
                deletion.settled = false;
                let reviews = self.review_candidates_deletion(&mut deletion, due);
                Task::batch([to_cancel(), reviews])
            }
            Action::Confirm(listed) => {
                let fates = self.deletion_fates(&deletion);
                let going = deletion.going(&fates);
                let same = going.iter().map(|(id, _)| id).eq(&listed);
                if same && !going.is_empty() && !fates.contains(&Fate::Checking) {
                    return self.delete_candidates_worktrees(deletion, &fates);
                }
                deletion.changed = !same;
                self.candidates_selection_ui.dialog = Some(Dialog::Deletion(deletion));
                return self.focus_candidates_dismissal();
            }
        };
        self.candidates_selection_ui.dialog = Some(Dialog::Deletion(deletion));
        task
    }

    fn delete_candidates_worktrees(&mut self, deletion: Deletion, fates: &[Fate]) -> Task<Message> {
        let going: Vec<_> = deletion
            .members
            .into_iter()
            .zip(fates)
            .filter(|(_, fate)| **fate == Fate::Goes)
            .filter_map(|(member, _)| {
                let worktree = member.worktree?;
                let consent = self.worktree_deletion_consent(worktree.1)?;
                Some((worktree, consent))
            })
            .collect();
        let focus = self.focus_after_dialog();
        let before = self.active_workspace.clone();
        let deleting = self.delete_worktrees_together(going);
        Task::batch([focus, deleting, self.return_to_candidates(before)])
    }

    pub(super) fn candidates_deletion_dialog<'a>(
        &'a self,
        deletion: &'a Deletion,
    ) -> Element<'a, Message> {
        let members = &deletion.members;
        // What keeps one can clear in the background, as an editor saves, so
        // it is read live; Confirm reads it again.
        let fates = self.deletion_fates(deletion);
        let going = deletion.going(&fates);
        let count = |sought: fn(&Fate) -> bool| fates.iter().filter(|fate| sought(fate)).count();
        let checking = count(|fate| *fate == Fate::Checking);
        let ready = count(|fate| *fate == Fate::Goes);
        let stays = members.len() - going.len();
        let title = match going.len() {
            _ if checking > 0 => "Delete worktrees?".to_owned(),
            0 => "None of these can be deleted".to_owned(),
            count => format!("Delete {}?", worktrees(count)),
        };
        let mut rows: Vec<Element<'a, Message>> = vec![design::title(title).into()];
        if !going.is_empty() {
            let several = checking > 0 || going.len() > 1;
            rows.push(super::notice_detail(worktree_deletion::branches_stay(
                several,
            )));
        }
        let closing = self.closing_terminals(&going);
        let loses = |worktree: &WorktreeId| {
            self.project_ui.deletion_loses(*worktree) || closing.contains(worktree)
        };
        let losing = going.iter().filter(|(going, _)| loses(going)).count();
        let lines = group_question::lines(fates, checking > 0, |member| {
            (members[member].worktree.as_ref()).is_some_and(|(_, worktree, _)| loses(worktree))
        });
        if deletion.changed && !going.is_empty() {
            rows.push(super::notice_body(group_question::CHANGED));
        }
        rows.push(group_question::list(
            lines,
            "Won't be deleted",
            280.0,
            move |member, stays| {
                let member = &members[member];
                let worktree = (member.worktree.as_ref())
                    .map(|(_, worktree, path)| (*worktree, path.as_path()));
                match stays {
                    Some(why) => project_ui::staying_member_view(
                        &member.title,
                        &member.detail,
                        why.to_owned(),
                    ),
                    None => self.group_member_view(&member.title, &member.detail, worktree),
                }
            },
        ));
        if checking > 0 {
            rows.push(super::notice_detail(format!(
                "Checking what would be lost: {} of {}",
                members.len() - checking,
                members.len()
            )));
            if ready > 0 {
                rows.push(
                    button::secondary("Leave out the rest")
                        .on_press(Message::CandidatesSelection(Action::StopChecking))
                        .into(),
                );
            }
        } else {
            let again = (deletion.listed())
                .any(|(_, worktree, _)| self.may_go_yet(*worktree))
                .then(|| {
                    project_ui::check_again_control(Message::CandidatesSelection(
                        Action::CheckAgain,
                    ))
                });
            rows.extend(group_question::staying_note(
                stays,
                going.len(),
                "deleted",
                again,
            ));
            if !going.is_empty() {
                rows.extend(self.listed_worktree_deletion_rows(&going, losing));
            }
        }
        let sure = checking == 0 && ready > 0;
        let confirm = if sure {
            format!("Delete {}", worktrees(ready))
        } else {
            "Delete worktrees".to_owned()
        };
        let actions = dialog_ui::confirmation_actions(
            button::secondary("Cancel")
                .id(close_focus_id())
                .on_press(Message::CandidatesSelection(Action::Dismiss)),
            button::destructive(confirm)
                .id(focus_id())
                .on_press_maybe(sure.then(|| {
                    let listed = going.iter().map(|(worktree, _)| *worktree).collect();
                    Message::CandidatesSelection(Action::Confirm(listed))
                }))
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
