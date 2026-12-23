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
    /// The worktrees a confirmed dismissal deletes, by candidate: exactly
    /// those its dialog named, taken once the daemon has dismissed their
    /// candidates.
    pub(super) confirmed: HashMap<CandidateId, Listed>,
    /// The inspected device checkout and Git registration each confirmed
    /// worktree deletion is bound to.
    pub(super) confirmed_checkouts:
        HashMap<CandidateId, crate::device_service::worktree_removal::CheckoutIdentity>,
    /// Numbers each dialog's device checks, so an answer for a dialog
    /// since closed is dropped.
    next_check: u64,
}

#[derive(Debug, Clone)]
pub enum Action {
    /// Also delete the worktrees, or not.
    DeleteWorktrees(bool),
    /// The device's answer about a worktree it would delete, asked by the
    /// dialog numbered `check`.
    DeviceChecked {
        check: u64,
        worktree: WorktreeId,
        answer: project_ui::DeviceRemoval,
    },
    Confirm,
    Dismiss,
}

/// A worktree as this window lists it.
pub(super) type Listed = (ProjectId, WorktreeId, PathBuf);

#[derive(Debug)]
pub(super) struct Dialog {
    members: Vec<Member>,
    delete_worktrees: bool,
    check: u64,
    /// What a device has said about deleting each of its worktrees, once
    /// asked; until it answers, nothing is confirmed.
    device: HashMap<WorktreeId, DeviceCheck>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DeviceCheck {
    Asking,
    Removable(Option<crate::device_service::worktree_removal::CheckoutIdentity>),
    Refused(String),
    /// The device could not be asked; deleting asks it again.
    Unasked,
}

#[derive(Debug)]
struct Member {
    id: CandidateId,
    title: String,
    /// The project and branch, which tell sibling attempts apart.
    detail: String,
    /// The worktree this window lists for it, which can be deleted with it.
    worktree: Option<Listed>,
}

impl Dialog {
    #[cfg(test)]
    pub(super) fn seed_device_check(&mut self, worktree: WorktreeId) -> u64 {
        self.device.insert(worktree, DeviceCheck::Asking);
        self.check
    }

    /// Where the question opens. `ready` is false when Confirm was refused,
    /// which disables it.
    fn focus_target(&self, ready: bool) -> widget::Id {
        dialog_ui::Question::DismissCandidates.initial_focus_if(ready, close_focus_id(), focus_id())
    }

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

    /// Whether a device has yet to answer, or refused, so there is nothing
    /// to confirm.
    fn device_holds(&self) -> bool {
        self.delete_worktrees
            && self
                .device
                .values()
                .any(|check| matches!(check, DeviceCheck::Asking | DeviceCheck::Refused(_)))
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
        self.candidates_selection_ui.next_check += 1;
        let dialog = Dialog {
            members,
            delete_worktrees: false,
            check: self.candidates_selection_ui.next_check,
            device: HashMap::new(),
        };
        let focus = dialog.focus_target(true);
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

    /// Where the open dismissal question takes the keyboard back.
    pub(super) fn candidates_dismissal_focus(&self) -> Option<widget::Id> {
        let dialog = self.candidates_selection_ui.dialog.as_ref()?;
        let loses_work = dialog.delete_worktrees
            && dialog
                .worktrees()
                .any(|(project, worktree, _)| self.worktree_loss(project, worktree).is_some());
        let ready =
            !dialog.device_holds() && !loses_work && self.dismissal_blockers(dialog).is_empty();
        Some(dialog.focus_target(ready))
    }

    /// Why each worktree to delete can't go yet, as the sidebar says it,
    /// or as its device does.
    fn dismissal_blockers(&self, dialog: &Dialog) -> HashMap<WorktreeId, String> {
        if !dialog.delete_worktrees {
            return HashMap::new();
        }
        dialog
            .worktrees()
            .filter_map(|(project, worktree, _)| {
                self.selected_worktree_deletion_blocker(project, worktree)
                    .or_else(|| match dialog.device.get(&worktree) {
                        Some(DeviceCheck::Refused(refusal)) => Some(format!(
                            "{} won't delete this worktree. {}",
                            project_ui::device_label(),
                            project_ui::sentence(refusal)
                        )),
                        _ => None,
                    })
                    .map(|blocker| (worktree, blocker))
            })
            .collect()
    }

    /// Asks a remote device, as the sidebar's deletion does before its
    /// confirmation, whether it would delete each worktree the dialog lists
    /// that it hasn't been asked about.
    fn check_dismissal_worktrees(&self, dialog: &mut Dialog) -> Task<Message> {
        if !crate::device::is_remote() {
            return Task::none();
        }
        let mut asks = Vec::new();
        for (project, worktree, path) in dialog.worktrees() {
            if dialog.device.contains_key(&worktree) {
                continue;
            }
            let Some(main) = self
                .sidebar_model
                .project(project)
                .map(super::worktree_ui::project_main_checkout)
            else {
                continue;
            };
            // One outside the device's worktrees is already blocked.
            let Some(name) = project_ui::device_worktree_name(&main, path) else {
                continue;
            };
            asks.push((worktree, main, name));
        }
        let check = dialog.check;
        Task::batch(asks.into_iter().map(|(worktree, main, name)| {
            dialog.device.insert(worktree, DeviceCheck::Asking);
            cosmic::task::future(async move {
                let answer = tokio::task::spawn_blocking(move || {
                    project_ui::device_worktree_removable(&main, &name)
                })
                .await
                .unwrap_or_else(|error| project_ui::DeviceRemoval::Unasked(error.to_string()));
                Message::CandidatesSelection(Action::DeviceChecked {
                    check,
                    worktree,
                    answer,
                })
            })
        }))
    }

    pub(super) fn update_candidates_selection(&mut self, action: Action) -> Task<Message> {
        let Some(mut dialog) = self.candidates_selection_ui.dialog.take() else {
            return Task::none();
        };
        match action {
            Action::Dismiss => self.focus_after_dialog(),
            Action::DeleteWorktrees(delete) => {
                dialog.delete_worktrees = delete;
                let check = if delete {
                    self.check_dismissal_worktrees(&mut dialog)
                } else {
                    Task::none()
                };
                self.candidates_selection_ui.dialog = Some(dialog);
                check
            }
            Action::DeviceChecked {
                check,
                worktree,
                answer,
            } => {
                if dialog.check == check && dialog.device.contains_key(&worktree) {
                    dialog.device.insert(
                        worktree,
                        match answer {
                            project_ui::DeviceRemoval::Removable(checkout) => {
                                DeviceCheck::Removable(checkout.map(|checkout| *checkout))
                            }
                            project_ui::DeviceRemoval::Refused(refusal) => {
                                DeviceCheck::Refused(refusal)
                            }
                            project_ui::DeviceRemoval::Unasked(_) => DeviceCheck::Unasked,
                        },
                    );
                }
                self.candidates_selection_ui.dialog = Some(dialog);
                Task::none()
            }
            Action::Confirm => {
                // Any blocker holds the whole group, so the confirmation
                // never carries out a subset the person did not choose.
                if dialog.device_holds() || !self.dismissal_blockers(&dialog).is_empty() {
                    let focus = dialog.focus_target(false);
                    self.candidates_selection_ui.dialog = Some(dialog);
                    return iced::widget::operation::focus(focus).map(cosmic::Action::App);
                }
                // What the dialog showed is what goes: a worktree that turns
                // up for a candidate later is not deleted with it. Each
                // confirmation speaks only for its own candidates, so a batch
                // still running keeps what its dialog confirmed.
                let confirmed = &mut self.candidates_selection_ui.confirmed;
                let confirmed_checkouts = &mut self.candidates_selection_ui.confirmed_checkouts;
                for member in &dialog.members {
                    match member.worktree.clone().filter(|_| dialog.delete_worktrees) {
                        Some(worktree) => {
                            let checkout = match dialog.device.get(&worktree.1) {
                                Some(DeviceCheck::Removable(Some(checkout))) => {
                                    Some(checkout.clone())
                                }
                                _ => None,
                            };
                            confirmed.insert(member.id, worktree);
                            match checkout {
                                Some(checkout) => {
                                    confirmed_checkouts.insert(member.id, checkout);
                                }
                                None => {
                                    confirmed_checkouts.remove(&member.id);
                                }
                            }
                        }
                        None => {
                            confirmed.remove(&member.id);
                            confirmed_checkouts.remove(&member.id);
                        }
                    };
                }
                let ids = dialog.members.iter().map(|member| member.id).collect();
                let dismissal =
                    self.update_candidates_ui(crate::candidates_ui::Action::DismissConfirmed {
                        ids,
                        delete_worktrees: dialog.delete_worktrees,
                    });
                Task::batch([self.focus_after_dialog(), dismissal])
            }
        }
    }

    /// Deletes the worktrees the confirmation named for the candidates just
    /// dismissed, each once and through the checked deletion the sidebar
    /// uses, then says how the dismissal went: `text`, and any worktree kept
    /// because the window no longer lists it as it did.
    pub(super) fn delete_dismissed_worktrees(
        &mut self,
        dismissed: Vec<CandidateId>,
        text: String,
        details: Option<String>,
        warning: bool,
    ) -> Task<Message> {
        let confirmed = &mut self.candidates_selection_ui.confirmed;
        let confirmed_checkouts = &mut self.candidates_selection_ui.confirmed_checkouts;
        let mut seen = HashSet::new();
        let targets: Vec<(
            ProjectId,
            WorktreeId,
            PathBuf,
            Option<crate::device_service::worktree_removal::CheckoutIdentity>,
        )> = dismissed
            .iter()
            .filter_map(|id| {
                let checkout = confirmed_checkouts.remove(id);
                confirmed
                    .remove(id)
                    .map(|(project, worktree, path)| (project, worktree, path, checkout))
            })
            .filter(|(_, worktree, _, _)| seen.insert(*worktree))
            .collect();
        let paths: Vec<&Path> = targets
            .iter()
            .map(|(_, _, path, _)| path.as_path())
            .collect();
        // Deleting the worktree the window is in moves the window to its
        // project, and the list the person was triaging from goes with the
        // worktree's tabs. They asked to dismiss, not to leave, so the list
        // comes back where the window lands.
        let before = self.active_workspace.clone();
        let leaving = before
            .as_deref()
            .is_some_and(|active| paths.iter().any(|path| active.starts_with(path)));
        let mut tasks = Vec::new();
        let mut kept = Vec::new();
        for (project, worktree, path, checkout) in targets {
            // Only the checkout the person saw goes: the window must still
            // list it, under the same project and identity, at that path.
            let blocker = if self.listed_worktree(&path) == Some((project, worktree)) {
                self.selected_worktree_deletion_blocker(project, worktree)
            } else {
                Some("The worktree changed after you confirmed.".to_owned())
            };
            match blocker {
                Some(blocker) => kept.push(blocker),
                None => tasks.push(
                    self.delete_selected_worktree_with_confirmation(project, worktree, checkout),
                ),
            }
        }
        // The dismissal's summary leads, with any worktree kept after it.
        let notice = match kept.first() {
            None if warning => TransientNotice::warning(text),
            None => TransientNotice::success(text),
            Some(first) => {
                TransientNotice::warning(format!("{text}. Kept {}. {first}", worktrees(kept.len())))
            }
        };
        self.status = Some(match details {
            Some(details) => notice.with_details(details),
            None => notice,
        });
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
                let device = project_ui::device_label();
                let asking = dialog
                    .device
                    .values()
                    .filter(|check| **check == DeviceCheck::Asking)
                    .count();
                let unasked = dialog
                    .device
                    .values()
                    .filter(|check| **check == DeviceCheck::Unasked)
                    .count();
                if asking > 0 {
                    rows.push(super::notice_detail(format!(
                        "Checking with {device} that it can delete {}…",
                        if asking == 1 {
                            "this worktree".to_owned()
                        } else {
                            format!("these {}", worktrees(asking))
                        }
                    )));
                } else if unasked > 0 {
                    rows.push(super::notice_detail(format!(
                        "Couldn't check {} on {device}. Deleting asks {device} again before anything closes.",
                        if unasked == 1 {
                            "1 worktree".to_owned()
                        } else {
                            worktrees(unasked)
                        }
                    )));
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
                    (blockers.is_empty() && !dialog.device_holds())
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
