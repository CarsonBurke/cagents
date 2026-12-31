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

#[derive(Debug, Default)]
pub(super) struct State {
    pub(super) dialog: Option<Dialog>,
    /// The worktrees a confirmed dismissal deletes, by candidate: exactly
    /// those its dialog named, taken once the daemon has dismissed their
    /// candidates, with what the person confirmed of each.
    pub(super) confirmed: HashMap<CandidateId, (Listed, worktree_deletion::Consent)>,
    /// The worktrees a confirmed dismissal keeps, and why, by the candidate
    /// dismissed: another candidate in one stays open, or the person left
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
    Confirm,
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

    /// The dialog's worktrees, without those another open candidate keeps.
    /// Such a one stays while the rest go, as dismissing its own candidate
    /// can't free it.
    fn going<'a>(
        &'a self,
        dialog: &'a Dismissal,
    ) -> impl Iterator<Item = (ProjectId, WorktreeId, &'a Path)> {
        dialog
            .worktrees()
            .filter(move |(_, worktree, _)| self.worktree_kept(*worktree).is_none())
    }

    /// Where the open dismissal question takes the keyboard: its action, or
    /// Cancel while a worktree to delete can't go, or would lose something or
    /// close a terminal.
    pub(super) fn candidates_dismissal_focus(&self) -> Option<widget::Id> {
        let dialog = match self.candidates_selection_ui.dialog.as_ref()? {
            Dialog::Dismissal(dialog) => dialog,
            Dialog::Deletion(deletion) => return Some(self.candidates_deletion_focus(deletion)),
        };
        let ready = !dialog.delete_worktrees
            || self.dismissal_blockers(dialog).is_empty()
                && self.group_deletion_expected(
                    &self
                        .going(dialog)
                        .map(|(_, worktree, path)| (worktree, path))
                        .collect::<Vec<_>>(),
                );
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

    /// Why each worktree to delete can't go yet, as the sidebar says it.
    fn dismissal_blockers(&self, dialog: &Dismissal) -> HashMap<WorktreeId, String> {
        if !dialog.delete_worktrees {
            return HashMap::new();
        }
        self.going(dialog)
            .filter_map(|(project, worktree, _)| {
                self.group_deletion_blocker(project, worktree)
                    .map(|blocker| (worktree, blocker))
            })
            .collect()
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

    /// Whether a worktree's review is still due or refused, so there is
    /// nothing to confirm.
    fn dismissal_waits(&self, dialog: &Dismissal) -> bool {
        dialog.delete_worktrees
            && self
                .going(dialog)
                .any(|(_, worktree, _)| self.worktree_deletion_consent(worktree).is_none())
    }

    pub(super) fn update_candidates_selection(&mut self, action: Action) -> Task<Message> {
        let mut dialog = match self.candidates_selection_ui.dialog.take() {
            Some(Dialog::Dismissal(dialog)) => dialog,
            Some(Dialog::Deletion(deletion)) => {
                return self.update_candidates_deletion(deletion, action);
            }
            None => return Task::none(),
        };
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
            Action::Confirm => {
                // Any blocker holds the whole group, so the confirmation
                // never carries out a subset the person did not choose.
                if self.dismissal_waits(&dialog) || !self.dismissal_blockers(&dialog).is_empty() {
                    self.candidates_selection_ui.dialog = Some(Dialog::Dismissal(dialog));
                    return self.focus_candidates_dismissal();
                }
                // What the dialog showed is what goes: a worktree that turns
                // up for a candidate later is not deleted with it. Each
                // confirmation speaks only for its own candidates, so a batch
                // still running keeps what its dialog confirmed.
                let delete_worktrees =
                    dialog.delete_worktrees && self.going(&dialog).next().is_some();
                for member in &dialog.members {
                    let kept = member
                        .worktree
                        .as_ref()
                        .filter(|_| delete_worktrees)
                        .and_then(|(_, worktree, _)| {
                            let reason = self.worktree_kept(*worktree)?;
                            Some((*worktree, reason.to_owned()))
                        });
                    let all = &mut self.candidates_selection_ui.kept;
                    match kept {
                        Some(kept) => all.insert(member.id, kept),
                        None => all.remove(&member.id),
                    };
                    let confirmed = member
                        .worktree
                        .clone()
                        .filter(|_| dialog.delete_worktrees)
                        .and_then(|worktree| {
                            let consent = self.worktree_deletion_consent(worktree.1)?;
                            Some((worktree, consent))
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
        let going_worktrees: Vec<(WorktreeId, &Path)> = if dialog.delete_worktrees {
            self.going(dialog)
                .map(|(_, worktree, path)| (worktree, path))
                .collect()
        } else {
            Vec::new()
        };
        let going = going_worktrees.len();
        let checking = dialog.delete_worktrees
            && self
                .worktree_deletion_checking(going_worktrees.iter().map(|(worktree, _)| *worktree));
        // Blockers clear in the background, as a deletion finishes or an
        // editor saves, so they are read live; Confirm reads them again.
        let blockers = self.dismissal_blockers(dialog);
        let closing = self.closing_terminals(&going_worktrees);
        let loses = |worktree: &WorktreeId| {
            self.project_ui.deletion_loses(*worktree) || closing.contains(worktree)
        };
        // Keep order steady while checks arrive; once every review is in, sort
        // blocked and warning-bearing rows first so they are in view without
        // scrolling, matching `candidates_deletion`.
        let mut order: Vec<usize> = (0..dialog.members.len()).collect();
        if dialog.delete_worktrees && !checking {
            order.sort_by_key(|&index| {
                let Some((_, worktree, _)) = &dialog.members[index].worktree else {
                    return 2u8;
                };
                if blockers.contains_key(worktree) {
                    0
                } else if self.worktree_kept(*worktree).is_some() {
                    2
                } else if loses(worktree) {
                    0
                } else {
                    1
                }
            });
        }
        let members = widget::column::with_children(
            order
                .into_iter()
                .map(|index| {
                    let member = &dialog.members[index];
                    // Its worktree matters once it is to go too.
                    let worktree = member
                        .worktree
                        .as_ref()
                        .filter(|_| dialog.delete_worktrees)
                        .map(|(_, worktree, path)| (*worktree, path.as_path()));
                    let blocker =
                        worktree.and_then(|(worktree, _)| blockers.get(&worktree).cloned());
                    let stays = worktree
                        .filter(|_| blocker.is_none())
                        .and_then(|(worktree, _)| self.worktree_kept(worktree));
                    match stays {
                        Some(reason) => project_ui::staying_member_view(
                            &member.title,
                            &member.detail,
                            format!("Its worktree stays. {reason}"),
                        ),
                        None => {
                            self.group_member_view(&member.title, &member.detail, blocker, worktree)
                        }
                    }
                })
                .collect::<Vec<_>>(),
        )
        .spacing(space::S);
        let mut rows: Vec<Element<'_, Message>> =
            vec![design::title(format!("Dismiss {}?", candidates(count))).into()];
        if !blockers.is_empty() {
            rows.push(super::notice_body(if blockers.len() == 1 {
                "One of these worktrees can't be deleted yet. Resolve it, or dismiss without deleting worktrees.".to_owned()
            } else {
                format!(
                    "{} of these worktrees can't be deleted yet. Resolve them, or dismiss without deleting worktrees.",
                    blockers.len()
                )
            }));
        }
        rows.push(dialog_ui::scrolled_region(members, 240.0));
        let refused = dialog.delete_worktrees
            && self.worktree_deletion_refused(dialog.worktrees().map(|(_, worktree, _)| worktree));
        if refused {
            rows.push(project_ui::check_again_control(
                Message::CandidatesSelection(Action::CheckAgain),
            ));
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
            // What a deletion would lose says nothing while it cannot run.
            if going > 0 && blockers.is_empty() {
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
                .on_press_maybe(
                    (blockers.is_empty() && !self.dismissal_waits(dialog))
                        .then_some(Message::CandidatesSelection(Action::Confirm)),
                )
                .focus_stop(blockers.is_empty() && checking),
        );
        Some(dialog_ui::confirmation_surface(
            dialog_ui::Question::DismissCandidates,
            widget::column::with_children(rows).spacing(space::M),
            actions,
            500.0,
        ))
    }
}
