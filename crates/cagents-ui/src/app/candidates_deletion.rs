//! Confirming the deletion of the worktrees selected in Candidates, which can
//! be every finished one a project has. Each is reviewed as if it were deleted
//! alone. Those with work that is nowhere else are left out and say why, so
//! one of them doesn't keep the rest from going, nor does one whose review
//! doesn't come.
use super::*;
use crate::{
    candidates_ui::Clearable,
    model::WorktreeId,
    ui_controls::{button, culled_column, keep_in_place},
};
use candidates_selection_ui::{Action, Dialog, Listed, close_focus_id, focus_id, worktrees};

#[derive(Debug)]
pub(super) struct Deletion {
    members: Vec<Member>,
    /// The reviews still running, which stop with the question.
    reviews: Vec<iced::task::Handle>,
    /// Whether the person goes on without the reviews still due.
    settled: bool,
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

/// The parts of the question's list once every review is in, in order.
const PARTS: [&str; 3] = [
    "These take something with them",
    "These can go",
    "These stay",
];

/// A line of the question's list.
enum Line {
    /// The name of a part, by position among [`PARTS`].
    Heading(usize),
    /// A worktree that goes, or may, by position among the members.
    Goes(usize),
    Stays(usize, String),
}

impl Line {
    /// The same wherever the line is sorted to, so the list can hold it still.
    fn key(&self) -> u64 {
        match self {
            Self::Heading(part) => u64::MAX - *part as u64,
            Self::Goes(member) | Self::Stays(member, _) => *member as u64,
        }
    }
}

/// The question's list. The order the worktrees were listed in holds until
/// every review is in, so none moves while it is read. Then those that take
/// something with them come first, and those that stay last.
fn lines(fates: Vec<Fate>, checking: bool, loses: impl Fn(usize) -> bool) -> Vec<Line> {
    let mut lines = Vec::with_capacity(fates.len() + 3);
    if checking {
        lines.extend(fates.into_iter().enumerate().map(|(at, fate)| match fate {
            Fate::Stays(why) => Line::Stays(at, why),
            Fate::Checking | Fate::Goes => Line::Goes(at),
        }));
        return lines;
    }
    let (mut losing, mut going, mut staying) = (Vec::new(), Vec::new(), Vec::new());
    for (at, fate) in fates.into_iter().enumerate() {
        match fate {
            Fate::Stays(why) => staying.push(Line::Stays(at, why)),
            _ if loses(at) => losing.push(Line::Goes(at)),
            _ => going.push(Line::Goes(at)),
        }
    }
    let parts = [losing, going, staying];
    let alone = parts.iter().filter(|part| !part.is_empty()).count() == 1;
    for (part, members) in parts.into_iter().enumerate() {
        if !members.is_empty() && !alone {
            lines.push(Line::Heading(part));
        }
        lines.extend(members);
    }
    lines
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
            .filter(|(_, fate)| !matches!(fate, Fate::Stays(_)))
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
                None if deletion.settled => {
                    Fate::Stays("What would be lost wasn't checked.".to_owned())
                }
                None => Fate::Checking,
                Some(answer) => {
                    worktree_deletion::keeps_from_many(answer).map_or(Fate::Goes, Fate::Stays)
                }
            }
        };
        deletion.members.iter().map(fate).collect()
    }

    /// Where the question takes the keyboard: Delete, or Cancel where that
    /// would delete nothing, or lose or close something the person may not
    /// know of.
    pub(super) fn candidates_deletion_focus(&self, deletion: &Deletion) -> widget::Id {
        let fates = self.deletion_fates(deletion);
        let going = deletion.going(&fates);
        dialog_ui::Question::DeleteSelectedWorktrees.initial_focus_if(
            !going.is_empty() && self.group_deletion_expected(&going),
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
            Action::Confirm => {
                let fates = self.deletion_fates(&deletion);
                if !fates.contains(&Fate::Checking) && fates.contains(&Fate::Goes) {
                    return self.delete_candidates_worktrees(deletion, &fates);
                }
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
        let closing = self.closing_terminals(&going);
        let lines = lines(fates, checking > 0, |member| {
            (members[member].worktree.as_ref()).is_some_and(|(_, worktree, _)| {
                self.project_ui.deletion_loses(*worktree) || closing.contains(worktree)
            })
        });
        // There can be hundreds, so only those in view are built.
        let keys = lines.iter().map(Line::key).collect();
        let list = culled_column(keys, move |line| match &lines[line] {
            Line::Heading(part) => {
                widget::container(design::body(PARTS[*part]).font(cosmic::font::semibold()))
                    .padding(iced::Padding::ZERO.top(if line == 0 { 0.0 } else { space::S }))
                    .into()
            }
            Line::Goes(member) => {
                let member = &members[*member];
                let worktree = (member.worktree.as_ref())
                    .map(|(_, worktree, path)| (*worktree, path.as_path()));
                self.group_member_view(&member.title, &member.detail, None, worktree)
            }
            Line::Stays(member, why) => {
                let member = &members[*member];
                widget::column::with_children(vec![
                    self.group_member_view(&member.title, &member.detail, None, None),
                    design::caption(why.clone())
                        .class(cosmic::theme::Text::Custom(design::warning_text))
                        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                        .width(Length::Fill)
                        .into(),
                ])
                .into()
            }
        })
        .spacing(space::S);
        rows.push(keep_in_place(dialog_ui::scrolled_region(list, 280.0)));
        if checking > 0 {
            rows.push(super::notice_detail(format!(
                "Checking what would be lost: {} of {}",
                members.len() - checking,
                members.len()
            )));
            if ready > 0 {
                rows.push(
                    button::secondary("Go on without the rest")
                        .on_press(Message::CandidatesSelection(Action::StopChecking))
                        .into(),
                );
            }
        } else {
            if stays > 0 && !going.is_empty() {
                rows.push(super::notice_body(if stays == 1 {
                    "1 stays. The end of the list says why.".to_owned()
                } else {
                    format!("{stays} stay. The end of the list says why.")
                }));
            }
            if (deletion.listed()).any(|(_, worktree, _)| self.may_go_yet(*worktree)) {
                rows.push(project_ui::check_again_control(
                    Message::CandidatesSelection(Action::CheckAgain),
                ));
            }
            if !going.is_empty() {
                rows.extend(self.listed_worktree_deletion_rows(&going, going.len()));
                rows.push(super::notice_detail("Their branches stay."));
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
                .on_press_maybe(sure.then_some(Message::CandidatesSelection(Action::Confirm)))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// No row moves while reviews come in. Then those that lose something are
    /// read first.
    #[test]
    fn the_list_is_sorted_once_every_review_is_in() {
        let fates = |last| vec![Fate::Stays("It has work.".to_owned()), Fate::Goes, last];
        let order = |fates, checking| {
            lines(fates, checking, |member| member == 2)
                .into_iter()
                .map(|line| match line {
                    Line::Heading(part) => PARTS[part].to_owned(),
                    Line::Goes(member) | Line::Stays(member, _) => member.to_string(),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(order(fates(Fate::Checking), true), ["0", "1", "2"]);
        assert_eq!(
            order(fates(Fate::Goes), false),
            [
                "These take something with them",
                "2",
                "These can go",
                "1",
                "These stay",
                "0"
            ]
        );
        assert_eq!(order(vec![Fate::Goes], false), ["0"]);
    }

    /// Or a heading at the top of the view would jump as a worktree passes it.
    #[test]
    fn a_heading_keeps_its_key_when_a_worktree_leaves_its_part() {
        let keys = |second| {
            let fates = vec![Fate::Goes, second, Fate::Stays("It has work.".to_owned())];
            let lines = lines(fates, false, |_| false);
            lines.iter().map(Line::key).collect::<Vec<_>>()
        };
        let [go, stay] = [1, 2].map(|part| Line::Heading(part).key());
        let waits = Fate::Stays("It has unsaved edits.".to_owned());
        assert_eq!(keys(waits), [go, 0, stay, 1, 2]);
        assert_eq!(keys(Fate::Goes), [go, 0, 1, stay, 2]);
    }
}
