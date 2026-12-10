//! Confirming the dismissal of the candidates selected in the list: one
//! question for the whole group, naming every candidate, and, when the
//! person also deletes their worktrees, everything a worktree's own
//! deletion would say first. The worktrees then go through the same checked
//! deletion as a worktree deleted from the sidebar.
use super::*;
use crate::candidates::{Candidate, CandidateId};
use crate::model::WorktreeId;

#[derive(Debug, Default)]
pub(super) struct State {
    pub(super) dialog: Option<Dialog>,
}

#[derive(Debug, Clone)]
pub enum Action {
    /// Also delete the worktrees, or not.
    DeleteWorktrees(bool),
    Confirm,
    Dismiss,
}

#[derive(Debug)]
pub(super) struct Dialog {
    members: Vec<Member>,
    delete_worktrees: bool,
}

#[derive(Debug)]
struct Member {
    id: CandidateId,
    title: String,
    /// The project and branch, which tell sibling attempts apart.
    detail: String,
    /// The worktree this window lists for it, which can be deleted with it.
    worktree: Option<(ProjectId, WorktreeId, PathBuf)>,
}

impl Dialog {
    pub(super) fn focus_target(&self) -> widget::Id {
        dialog_ui::Question::DismissCandidates.initial_focus(close_focus_id(), focus_id())
    }

    fn worktrees(&self) -> impl Iterator<Item = (ProjectId, WorktreeId, &Path)> {
        self.members
            .iter()
            .filter_map(|member| member.worktree.as_ref())
            .map(|(project, worktree, path)| (*project, *worktree, path.as_path()))
    }
}

pub(super) fn focus_id() -> widget::Id {
    widget::Id::new("dialog.dismiss-candidates.confirm")
}

fn close_focus_id() -> widget::Id {
    widget::Id::new("dialog.dismiss-candidates.close")
}

fn candidates(count: usize) -> String {
    match count {
        1 => "1 candidate".to_owned(),
        count => format!("{count} candidates"),
    }
}

fn worktrees(count: usize) -> String {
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
        let dialog = Dialog {
            members,
            delete_worktrees: false,
        };
        let focus = dialog.focus_target();
        self.candidates_selection_ui.dialog = Some(dialog);
        iced::widget::operation::focus(focus).map(cosmic::Action::App)
    }

    /// The sidebar's project and worktree for a checkout, when this window
    /// lists it.
    fn listed_worktree(&self, path: &Path) -> Option<(ProjectId, WorktreeId)> {
        self.sidebar_model.projects.iter().find_map(|project| {
            project
                .worktrees
                .iter()
                .find(|worktree| worktree.path == path)
                .map(|worktree| (project.id, worktree.id))
        })
    }

    /// Why each worktree to delete can't go yet, as the sidebar says it.
    fn dismissal_blockers(&self, dialog: &Dialog) -> HashMap<WorktreeId, String> {
        if !dialog.delete_worktrees {
            return HashMap::new();
        }
        dialog
            .worktrees()
            .filter_map(|(project, worktree, _)| {
                self.selected_worktree_deletion_blocker(project, worktree)
                    .map(|blocker| (worktree, blocker))
            })
            .collect()
    }

    pub(super) fn update_candidates_selection(&mut self, action: Action) -> Task<Message> {
        let Some(mut dialog) = self.candidates_selection_ui.dialog.take() else {
            return Task::none();
        };
        match action {
            Action::Dismiss => Task::none(),
            Action::DeleteWorktrees(delete) => {
                dialog.delete_worktrees = delete;
                self.candidates_selection_ui.dialog = Some(dialog);
                Task::none()
            }
            Action::Confirm => {
                // Any blocker holds the whole group, so the confirmation
                // never carries out a subset the person did not choose.
                if !self.dismissal_blockers(&dialog).is_empty() {
                    let focus = dialog.focus_target();
                    self.candidates_selection_ui.dialog = Some(dialog);
                    return iced::widget::operation::focus(focus).map(cosmic::Action::App);
                }
                let ids = dialog.members.iter().map(|member| member.id).collect();
                self.update_candidates_ui(crate::candidates_ui::Action::DismissConfirmed {
                    ids,
                    delete_worktrees: dialog.delete_worktrees,
                })
            }
        }
    }

    /// Deletes the worktrees of candidates just dismissed, each through the
    /// checked deletion the sidebar uses. One that can no longer go says why
    /// and stays.
    pub(super) fn delete_dismissed_worktrees(&mut self, paths: Vec<PathBuf>) -> Task<Message> {
        // Deleting the worktree the window is in moves the window to its
        // project, and the list the person was triaging from goes with the
        // worktree's tabs. They asked to dismiss, not to leave, so the list
        // comes back where the window lands.
        let before = self.active_workspace.clone();
        let leaving = before
            .as_deref()
            .is_some_and(|active| paths.iter().any(|path| active.starts_with(path)));
        let mut tasks = Vec::new();
        let mut kept = 0;
        for path in paths {
            match self.listed_worktree(&path) {
                Some((project, worktree)) => {
                    tasks.push(self.delete_selected_worktree(project, worktree));
                }
                None => kept += 1,
            }
        }
        if kept > 0 {
            self.status = Some(TransientNotice::warning(format!(
                "{} {} open in this window, so kept",
                worktrees(kept),
                if kept == 1 { "isn’t" } else { "aren’t" }
            )));
        }
        if leaving && self.active_workspace != before {
            tasks.push(self.open_candidates(None));
        }
        Task::batch(tasks)
    }

    pub(super) fn candidates_selection_dialog(&self) -> Option<Element<'_, Message>> {
        let dialog = self.candidates_selection_ui.dialog.as_ref()?;
        let count = dialog.members.len();
        let deletable = dialog.worktrees().count();
        // Blockers clear in the background, as a deletion finishes or an
        // editor saves, so they are read live; Confirm reads them again.
        let blockers = self.dismissal_blockers(dialog);
        let members = widget::column::with_children(
            dialog
                .members
                .iter()
                .map(|member| {
                    let blocker = member
                        .worktree
                        .as_ref()
                        .and_then(|(_, worktree, _)| blockers.get(worktree).cloned());
                    let detail: Element<'_, Message> = match blocker {
                        Some(blocker) => widget::text::caption(blocker)
                            .class(cosmic::theme::Text::Custom(design::warning_text))
                            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                            .width(Length::Fill)
                            .into(),
                        None => super::notice_detail(member.detail.as_str()),
                    };
                    widget::column::with_children(vec![
                        super::notice_body(member.title.as_str()),
                        detail,
                    ])
                    .into()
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
                format!("Also delete the {} this window lists", worktrees(deletable))
            };
            rows.push(
                crate::ui_controls::field::checkbox(dialog.delete_worktrees)
                    .label(label)
                    .on_toggle(|on| Message::CandidatesSelection(Action::DeleteWorktrees(on)))
                    .into(),
            );
            if dialog.delete_worktrees {
                let paths: Vec<&Path> = dialog.worktrees().map(|(_, _, path)| path).collect();
                let dirty = dialog
                    .worktrees()
                    .filter(|(project, worktree, _)| {
                        self.sidebar_model
                            .project(*project)
                            .and_then(|project| {
                                project.worktrees.iter().find(|row| row.id == *worktree)
                            })
                            .and_then(|row| row.dirty.as_ref())
                            .is_some_and(crate::repository::DirtyState::is_dirty)
                    })
                    .count();
                if dirty > 0 && !crate::device::is_remote() {
                    rows.push(
                        widget::text::body(if dirty == 1 {
                            "1 of these worktrees has uncommitted changes, which are discarded."
                                .to_owned()
                        } else {
                            format!(
                                "{dirty} of these worktrees have uncommitted changes, which are discarded."
                            )
                        })
                        .class(cosmic::theme::Text::Custom(design::warning_text))
                        .width(Length::Fill)
                        .into(),
                    );
                }
                if let Some(cascade) = self.worktree_session_cascade(&paths, "these worktrees") {
                    rows.push(super::notice_body(cascade));
                }
                rows.push(super::notice_detail(project_ui::worktree_deletion_note(
                    deletable > 1,
                )));
            }
        }
        let confirm = match (dialog.delete_worktrees && deletable > 0, count) {
            (false, _) => format!("Dismiss {}", candidates(count)),
            (true, _) => format!("Dismiss and delete {}", worktrees(deletable)),
        };
        let actions = dialog_ui::confirmation_actions(
            crate::ui_controls::button::secondary("Cancel")
                .id(close_focus_id())
                .on_press(Message::CandidatesSelection(Action::Dismiss)),
            crate::ui_controls::button::destructive(confirm)
                .id(focus_id())
                .on_press_maybe(
                    blockers
                        .is_empty()
                        .then_some(Message::CandidatesSelection(Action::Confirm)),
                ),
        );
        Some(dialog_ui::confirmation_surface(
            dialog_ui::Question::DismissCandidates,
            widget::column::with_children(rows).spacing(space::M),
            actions,
            500.0,
        ))
    }
}
