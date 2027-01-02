//! Confirming what is asked of the work selected in Candidates.
//!
//! Dismissing candidates is one question for the whole group, naming every
//! candidate, and, when the person also deletes their worktrees, everything a
//! worktree's own deletion would say first. The worktrees then go through the
//! same checked deletion as a worktree deleted from the sidebar. Deleting
//! worktrees alone is [`super::candidates_deletion`].
use super::*;
use crate::candidates::{Candidate, CandidateId};
use crate::model::WorktreeId;
use group_question::Fate;

#[derive(Debug, Default)]
pub(super) struct State {
    pub(super) dialog: Option<Dialog>,
    /// The worktrees a confirmed dismissal deletes, by candidate: exactly
    /// those its dialog named, taken once the daemon has dismissed their
    /// candidates, with what the person confirmed of each.
    pub(super) confirmed: HashMap<CandidateId, (Listed, worktree_deletion::Consent)>,
    /// The worktrees a confirmed dismissal keeps, and why, by the candidate
    /// dismissed: what its dialog said keeps it, or that the person left
    /// although it wouldn't be deleted then.
    kept: HashMap<CandidateId, (WorktreeId, String)>,
}

impl State {
    /// Whether a confirmed dismissal still has worktrees to delete once the
    /// daemon has answered it.
    pub(super) fn deletions_wait(&self) -> bool {
        !self.confirmed.is_empty()
    }

    /// Keeps those, as the person was told when `leaving`. They stay, also when
    /// the window does after all, or another dismissal is confirmed meanwhile.
    pub(super) fn give_up_deletions(&mut self, leaving: LeavingBy) {
        // An update waits for them, and says nothing of them.
        let Some(reason) = project_ui::given_up_reason(leaving.mark()) else {
            return;
        };
        for (id, ((_, worktree, _), _)) in self.confirmed.drain() {
            self.kept.insert(id, (worktree, reason.to_owned()));
        }
    }

    /// Forgets what was confirmed of `answered`: the daemon has dismissed
    /// them, and their worktrees' deletions have begun, or it refused to, and
    /// their worktrees stay.
    pub(super) fn settle(&mut self, answered: &[CandidateId]) {
        for id in answered {
            self.confirmed.remove(id);
            self.kept.remove(id);
        }
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    /// Also delete the worktrees, or not.
    DeleteWorktrees(bool),
    /// Ask again what deleting the worktrees would lose.
    CheckAgain,
    /// Go on without the worktrees still being checked.
    StopChecking,
    /// Go ahead, deleting these, the worktrees the question listed as going.
    /// It takes them from the list as it was drawn, so that what cleared or
    /// came up since can't add one or drop one unsaid.
    Confirm(Vec<WorktreeId>),
    Dismiss,
}

/// A worktree as this window lists it.
pub(super) type Listed = (ProjectId, WorktreeId, PathBuf);

/// The question open about what is selected.
#[derive(Debug)]
pub(super) enum Dialog {
    Dismissal(Dismissal),
    Deletion(candidates_deletion::Deletion),
}

#[derive(Debug)]
pub(super) struct Dismissal {
    members: Vec<Member>,
    delete_worktrees: bool,
    /// Whether the daemon was asked what deleting them would lose.
    checked: bool,
    /// Whether the last Confirm was of a list that no longer held.
    changed: bool,
    /// Ends the checks of its worktrees with the dialog.
    _checks: Vec<iced::task::Handle>,
}

#[derive(Debug)]
struct Member {
    id: CandidateId,
    title: String,
    /// The project and branch, which tell sibling attempts apart.
    detail: String,
    /// The worktree this window lists for it, which can be deleted with it
    /// unless its project can't be read.
    worktree: Option<Listed>,
}

impl Dismissal {
    /// The distinct worktrees the dismissal can delete: candidates sharing
    /// a checkout count it once.
    fn worktrees(&self) -> impl Iterator<Item = (ProjectId, WorktreeId, &Path)> {
        let mut seen = HashSet::new();
        self.members
            .iter()
            .filter_map(|member| member.worktree.as_ref())
            .filter(move |(_, worktree, _)| seen.insert(*worktree))
            .map(|(project, worktree, path)| (*project, *worktree, path.as_path()))
    }

    /// The worktrees that go, or may, by `fates`.
    fn going(&self, fates: &HashMap<WorktreeId, Fate>) -> Vec<(WorktreeId, &Path)> {
        self.worktrees()
            .filter(|(_, worktree, _)| fates.get(worktree).is_some_and(Fate::may_go))
            .map(|(_, worktree, path)| (worktree, path))
            .collect()
    }
}

pub(super) fn focus_id() -> widget::Id {
    widget::Id::new("dialog.dismiss-candidates.confirm")
}

pub(super) fn close_focus_id() -> widget::Id {
    widget::Id::new("dialog.dismiss-candidates.close")
}

fn candidates(count: usize) -> String {
    match count {
        1 => "1 candidate".to_owned(),
        count => format!("{count} candidates"),
    }
}

pub(super) fn worktrees(count: usize) -> String {
    match count {
        1 => "1 worktree".to_owned(),
        count => format!("{count} worktrees"),
    }
}

impl Cagents {
    /// Asks once before dismissing `targets`, the open candidates selected.
    pub(super) fn ask_candidates_dismissal(&mut self, targets: Vec<Candidate>) -> Task<Message> {
        if targets.is_empty() {
            return Task::none();
        }
        let facts = self.candidates_ui.facts();
        let members = targets
            .into_iter()
            .map(|candidate| {
                let worktree = (!candidate.worktree_gone)
                    .then(|| self.listed_worktree(&candidate.worktree))
                    .flatten()
                    .filter(|(project, _)| self.unreadable_deletion_blocker(*project).is_none())
                    .map(|(project, worktree)| (project, worktree, candidate.worktree.clone()));
                Member {
                    id: candidate.id,
                    detail: format!(
                        "{} · {}",
                        facts.project_name(&candidate.project),
                        crate::candidates_ui::branches(&candidate)
                    ),
                    title: candidate.title,
                    worktree,
                }
            })
            .collect();
        let dialog = Dismissal {
            members,
            delete_worktrees: false,
            checked: false,
            changed: false,
            _checks: Vec::new(),
        };
        self.candidates_selection_ui.dialog = Some(Dialog::Dismissal(dialog));
        self.focus_candidates_dismissal()
    }

    /// The sidebar's project and worktree for a checkout, when this window
    /// lists it.
    fn listed_worktree(&self, path: &Path) -> Option<(ProjectId, WorktreeId)> {
        self.first_worktree_at(path)
            .map(|(project, worktree)| (project.id, worktree.id))
    }

    /// What becomes of each of the dialog's worktrees. One that stays doesn't
    /// hold the others, nor its candidate's dismissal. What keeps one can clear
    /// or come up in the background, as an editor saves, so it is read live, as
    /// Confirm does.
    fn dismissal_fates(&self, dialog: &Dismissal) -> HashMap<WorktreeId, Fate> {
        if !dialog.delete_worktrees {
            return HashMap::new();
        }
        let fate = |project, worktree| match self.group_deletion_blocker(project, worktree) {
            Some(blocker) => Fate::Stays(blocker),
            None if self.worktree_deletion_consent(worktree).is_none() => Fate::Checking,
            None => Fate::Goes,
        };
        dialog
            .worktrees()
            .map(|(project, worktree, _)| (worktree, fate(project, worktree)))
            .collect()
    }

    /// Where the open dismissal question takes the keyboard: its action, or
    /// Cancel where the list changed under the last answer or as a review kept
    /// a worktree, or one to delete would lose something or close a terminal.
    pub(super) fn candidates_dismissal_focus(&self) -> Option<widget::Id> {
        let dialog = match self.candidates_selection_ui.dialog.as_ref()? {
            Dialog::Dismissal(dialog) => dialog,
            Dialog::Deletion(deletion) => return Some(self.candidates_deletion_focus(deletion)),
        };
        let going = dialog.going(&self.dismissal_fates(dialog));
        let refused = dialog.delete_worktrees
            && self.worktree_deletion_refused(dialog.worktrees().map(|(_, id, _)| id));
        let ready = !dialog.changed && !refused && self.group_deletion_expected(&going);
        Some(dialog_ui::Question::DismissCandidates.initial_focus_if(
            ready,
            close_focus_id(),
            focus_id(),
        ))
    }

    pub(super) fn focus_candidates_dismissal(&self) -> Task<Message> {
        self.candidates_dismissal_focus()
            .map_or_else(Task::none, |focus| {
                iced::widget::operation::focus(focus).map(cosmic::Action::App)
            })
    }

    fn check_dismissal(&mut self, dialog: &mut Dismissal) -> Task<Message> {
        let worktrees = dialog
            .worktrees()
            .map(|(project, worktree, _)| (project, worktree))
            .collect::<Vec<_>>();
        let dismissing = dialog
            .members
            .iter()
            .map(|member| member.id)
            .collect::<Vec<_>>();
        let (check, checks) = self
            .check_worktree_deletions(worktrees, &worktree_deletion::Cause::Dismissal(dismissing));
        dialog._checks = checks;
        check
    }

    /// Confirms the open question as it reads now.
    #[cfg(test)]
    pub(super) fn confirm_candidates_selection(&mut self) -> Task<Message> {
        let going = match &self.candidates_selection_ui.dialog {
            Some(Dialog::Dismissal(dialog)) => dialog.going(&self.dismissal_fates(dialog)),
            Some(Dialog::Deletion(deletion)) => self.going_candidates_worktrees(deletion),
            None => Vec::new(),
        };
        let going = going.into_iter().map(|(worktree, _)| worktree).collect();
        self.update_candidates_selection(Action::Confirm(going))
    }

    pub(super) fn update_candidates_selection(&mut self, action: Action) -> Task<Message> {
        let mut dialog = match self.candidates_selection_ui.dialog.take() {
            Some(Dialog::Dismissal(dialog)) => dialog,
            Some(Dialog::Deletion(deletion)) => {
                return self.update_candidates_deletion(deletion, action);
            }
            None => return Task::none(),
        };
        dialog.changed = false;
        match action {
            Action::Dismiss => self.focus_after_dialog(),
            Action::DeleteWorktrees(delete) => {
                dialog.delete_worktrees = delete;
                let check = if delete && !dialog.checked {
                    dialog.checked = true;
                    self.check_dismissal(&mut dialog)
                } else {
                    Task::none()
                };
                self.candidates_selection_ui.dialog = Some(Dialog::Dismissal(dialog));
                check
            }
            // Only a deletion of worktrees alone leaves some out.
            Action::StopChecking => {
                self.candidates_selection_ui.dialog = Some(Dialog::Dismissal(dialog));
                Task::none()
            }
            Action::CheckAgain => {
                let focus = iced::widget::operation::focus(close_focus_id());
                let check = self.check_dismissal(&mut dialog);
                self.candidates_selection_ui.dialog = Some(Dialog::Dismissal(dialog));
                Task::batch([focus.map(cosmic::Action::App), check])
            }
            Action::Confirm(listed) => {
                let fates = self.dismissal_fates(&dialog);
                let going = dialog.going(&fates);
                let same = going.iter().map(|(id, _)| id).eq(&listed);
                if !same || fates.values().any(|fate| *fate == Fate::Checking) {
                    dialog.changed = !same;
                    self.candidates_selection_ui.dialog = Some(Dialog::Dismissal(dialog));
                    return self.focus_candidates_dismissal();
                }
                // What the dialog showed is what goes: a worktree that turns
                // up for a candidate later is not deleted with it. Each
                // confirmation speaks only for its own candidates, so a batch
                // still running keeps what its dialog confirmed.
                let delete_worktrees = !listed.is_empty();
                for member in &dialog.members {
                    let worktree = member.worktree.as_ref();
                    let kept = worktree
                        .filter(|_| delete_worktrees)
                        .and_then(|(_, id, _)| match fates.get(id)? {
                            Fate::Stays(why) => Some((*id, why.clone())),
                            Fate::Checking | Fate::Goes => None,
                        });
                    let all = &mut self.candidates_selection_ui.kept;
                    match kept {
                        Some(kept) => all.insert(member.id, kept),
                        None => all.remove(&member.id),
                    };
                    let confirmed =
                        worktree
                            .filter(|(_, id, _)| listed.contains(id))
                            .and_then(|worktree| {
                                let consent = self.worktree_deletion_consent(worktree.1)?;
                                Some((worktree.clone(), consent))
                            });
                    let all = &mut self.candidates_selection_ui.confirmed;
                    match confirmed {
                        Some(confirmed) => all.insert(member.id, confirmed),
                        None => all.remove(&member.id),
                    };
                }
                let ids = dialog.members.iter().map(|member| member.id).collect();
                let dismissal =
                    self.update_candidates_ui(crate::candidates_ui::Action::DismissConfirmed {
                        ids,
                        delete_worktrees,
                    });
                Task::batch([self.focus_after_dialog(), dismissal])
            }
        }
    }

    /// Deletes the worktrees the confirmation named for the candidates just
    /// dismissed, each once and through the checked deletion the sidebar
    /// uses, then says how the dismissal went: `text`, what the daemon
    /// `refused`, and any worktree kept, as when another open candidate uses
    /// it or the window no longer lists it as it did.
    pub(super) fn delete_dismissed_worktrees(
        &mut self,
        dismissed: Vec<CandidateId>,
        mut text: String,
        refused: Option<String>,
        details: Option<String>,
        warning: bool,
    ) -> Task<Message> {
        let mut seen = HashSet::new();
        let mut kept: Vec<String> = dismissed
            .iter()
            .filter_map(|id| self.candidates_selection_ui.kept.remove(id))
            .filter(|(worktree, _)| seen.insert(*worktree))
            .map(|(_, reason)| reason)
            .collect();
        let confirmed = &mut self.candidates_selection_ui.confirmed;
        let targets: Vec<(Listed, worktree_deletion::Consent)> = dismissed
            .iter()
            .filter_map(|id| confirmed.remove(id))
            .filter(|((_, worktree, _), _)| seen.insert(*worktree))
            .collect();
        let before = self.active_workspace.clone();
        let mut tasks = Vec::new();
        for ((project, worktree, path), consent) in targets {
            // Only the checkout the person saw goes: the window must still
            // list it, under the same project and identity, at that path.
            let blocker = if self.listed_worktree(&path) == Some((project, worktree)) {
                self.selected_worktree_deletion_blocker(project, worktree)
            } else {
                Some("The worktree changed after you confirmed.".to_owned())
            };
            match blocker {
                Some(blocker) => kept.push(blocker),
                None => tasks.push(self.delete_selected_worktree(
                    project,
                    worktree,
                    consent,
                    worktree_deletion::Cause::Dismissal(Vec::new()),
                )),
            }
        }
        // The dismissal's summary leads, with any worktree kept after it.
        if !tasks.is_empty() {
            text.push_str(", deleting their worktrees");
        }
        if let Some(refused) = refused {
            text = format!("{text}. {refused}");
        }
        let notice = match kept.first() {
            None if warning => TransientNotice::warning(Raised::Asked, text),
            None => TransientNotice::success(Raised::Asked, text),
            Some(first) => TransientNotice::warning(
                Raised::Asked,
                format!("{text}. Kept {}. {first}", worktrees(kept.len())),
            ),
        };
        self.status = Some(match details {
            Some(details) => notice.with_details(details),
            None => notice,
        });
        tasks.push(self.return_to_candidates(before));
        Task::batch(tasks)
    }

    /// Brings the list back where the window landed. Deleting the worktree it
    /// was in, `before`, moves it to its project, and the list the person was
    /// going through goes with the worktree's tabs. They didn't ask to leave.
    pub(super) fn return_to_candidates(&mut self, before: Option<PathBuf>) -> Task<Message> {
        if before.is_some() && self.active_workspace != before {
            self.open_candidates(None)
        } else {
            Task::none()
        }
    }

    pub(super) fn candidates_selection_dialog(&self) -> Option<Element<'_, Message>> {
        let dialog = match self.candidates_selection_ui.dialog.as_ref()? {
            Dialog::Dismissal(dialog) => dialog,
            Dialog::Deletion(deletion) => return Some(self.candidates_deletion_dialog(deletion)),
        };
        let count = dialog.members.len();
        let deletable = dialog.worktrees().count();
        let fates = self.dismissal_fates(dialog);
        let checking = fates.values().any(|fate| *fate == Fate::Checking);
        let going_worktrees = dialog.going(&fates);
        let going = going_worktrees.len();
        let stays = fates.len() - going;
        let closing = self.closing_terminals(&going_worktrees);
        let loses = |worktree: &WorktreeId| {
            self.project_ui.deletion_loses(*worktree) || closing.contains(worktree)
        };
        // Keep order steady while checks arrive; once every review is in, sort
        // those that lose something first, so they are in view without
        // scrolling.
        let mut order: Vec<usize> = (0..dialog.members.len()).collect();
        if dialog.delete_worktrees && !checking {
            order.sort_by_cached_key(|&index| {
                let worktree = dialog.members[index].worktree.as_ref().map(|(_, id, _)| id);
                match worktree.filter(|id| fates.get(id).is_some_and(Fate::may_go)) {
                    Some(id) => u8::from(!loses(id)),
                    None => 2,
                }
            });
        }
        let members = widget::column::with_children(order.into_iter().map(|index| {
            let member = &dialog.members[index];
            // Its worktree matters once it is to go too.
            let worktree = (member.worktree.as_ref())
                .filter(|_| dialog.delete_worktrees)
                .map(|(_, worktree, path)| (*worktree, path.as_path()));
            match worktree.and_then(|(worktree, _)| fates.get(&worktree)) {
                Some(Fate::Stays(why)) => project_ui::staying_member_view(
                    &member.title,
                    &member.detail,
                    format!("Its worktree stays. {why}"),
                ),
                _ => self.group_member_view(&member.title, &member.detail, worktree),
            }
        }))
        .spacing(space::S);
        let mut rows: Vec<Element<'_, Message>> =
            vec![design::title(format!("Dismiss {}?", candidates(count))).into()];
        if dialog.changed {
            rows.push(super::notice_body(group_question::CHANGED));
        }
        rows.push(dialog_ui::scrolled_region(members, 240.0));
        if dialog.delete_worktrees && !checking {
            let again = self
                .worktree_deletion_refused(dialog.worktrees().map(|(_, worktree, _)| worktree))
                .then(|| {
                    project_ui::check_again_control(Message::CandidatesSelection(
                        Action::CheckAgain,
                    ))
                });
            if stays > 0 {
                let said = super::notice_body(format!("{} won't be deleted.", worktrees(stays)));
                rows.push(
                    crate::ui_controls::labeled_controls(said, again)
                        .label_gap(space::S)
                        .into(),
                );
            }
        }
        rows.push(super::notice_detail(
            "Each closes and keeps its timeline. Its branch stays.",
        ));
        if deletable > 0 {
            let label = if deletable == count {
                format!(
                    "Also delete their {}",
                    if count == 1 {
                        "worktree".to_owned()
                    } else {
                        worktrees(count)
                    }
                )
            } else {
                format!(
                    "Also delete the {} that can be deleted",
                    worktrees(deletable)
                )
            };
            rows.push(
                crate::ui_controls::field::checkbox(dialog.delete_worktrees)
                    .label(label)
                    .on_toggle(|on| Message::CandidatesSelection(Action::DeleteWorktrees(on)))
                    .into(),
            );
            if going > 0 {
                let losing = going_worktrees
                    .iter()
                    .filter(|(worktree, _)| loses(worktree))
                    .count();
                rows.extend(self.listed_worktree_deletion_rows(&going_worktrees, losing));
            }
        }
        let confirm = match going {
            0 => format!("Dismiss {}", candidates(count)),
            going => format!("Dismiss and delete {}", worktrees(going)),
        };
        let actions = dialog_ui::confirmation_actions(
            crate::ui_controls::button::secondary("Cancel")
                .id(close_focus_id())
                .on_press(Message::CandidatesSelection(Action::Dismiss)),
            crate::ui_controls::button::destructive(confirm)
                .id(focus_id())
                .on_press_maybe((!checking).then(|| {
                    let listed = going_worktrees.iter().map(|(id, _)| *id).collect();
                    Message::CandidatesSelection(Action::Confirm(listed))
                }))
                .focus_stop(checking),
        );
        Some(dialog_ui::confirmation_surface(
            dialog_ui::Question::DismissCandidates,
            widget::column::with_children(rows).spacing(space::M),
            actions,
            500.0,
        ))
    }
}
