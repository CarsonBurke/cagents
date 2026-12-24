//! Keeping what a person wrote in the create pull request dialog until the
//! pull request exists, however the dialog or the window went.

use super::*;
use crate::model::UnsentPullRequest;
use cosmic::app::Task;

impl PullRequestDialog {
    /// Whether `unsent` was written for this dialog's checkout and branch.
    fn takes_back(&self, unsent: &UnsentPullRequest) -> bool {
        self.project_id == unsent.project
            && self.worktree == unsent.worktree
            && self.branch == unsent.branch
    }

    fn unsent(&self, sent: bool) -> UnsentPullRequest {
        UnsentPullRequest {
            project: self.project_id,
            worktree: self.worktree.clone(),
            branch: self.branch.clone(),
            base: self.base.clone(),
            head: self.head.clone(),
            title: self.title.clone(),
            body: self.body.0.text(),
            draft: self.draft,
            candidate: self.candidate,
            sent,
        }
    }

    fn put_back(&mut self, unsent: UnsentPullRequest) {
        self.base = unsent.base;
        self.head = unsent.head;
        self.title = unsent.title;
        self.body = unsent.body.into();
        self.draft = unsent.draft;
        self.candidate = unsent.candidate;
        self.retry_confirmation = unsent.sent.then_some(false);
        self.edited = true;
    }
}

impl Cagents {
    /// Opens the create pull request dialog, with what was last written for
    /// its checkout and branch and never created.
    pub(super) fn open_pull_request_dialog(
        &mut self,
        mut dialog: PullRequestDialog,
    ) -> Task<Message> {
        let unsent = &self.dialogs.unsent_pull_requests;
        if let Some(unsent) = unsent.iter().find(|unsent| dialog.takes_back(unsent)) {
            dialog.put_back(unsent.clone());
        }
        self.dialogs.pull_request_generation = self.dialogs.pull_request_generation.wrapping_add(1);
        self.dialogs.pull_request = Some(dialog);
        iced::widget::operation::focus(pull_request_dialog_focus_id()).map(cosmic::Action::App)
    }

    /// Saves the open dialog soon, after the person changed it.
    pub(super) fn pull_request_edited(&mut self) -> Task<Message> {
        let Some(dialog) = &mut self.dialogs.pull_request else {
            return Task::none();
        };
        dialog.edited = true;
        let sent = dialog.retry_confirmation.is_some();
        let written =
            sent || !dialog.title.trim().is_empty() || !dialog.body.0.text().trim().is_empty();
        let dialog = dialog.clone();
        self.forget_pull_request(&dialog);
        if written {
            self.keep_pull_request(&dialog, sent);
        }
        self.save_unsent_text_soon()
    }

    /// Saves at once that `dialog` is being sent. If cagents goes before
    /// GitHub answers, it comes back asking to check GitHub first.
    pub(super) fn pull_request_sending(&mut self, dialog: &PullRequestDialog) {
        self.forget_pull_request(dialog);
        self.keep_pull_request(dialog, true);
        self.save_snapshot();
    }

    /// Settles what is kept of `dialog` once its creation answers. Its text
    /// stays unless the pull request was created: the person may have closed
    /// the dialog meanwhile, or opened and changed it again.
    pub(super) fn pull_request_answered(
        &mut self,
        dialog: &PullRequestDialog,
        result: &Result<PullRequestCreationOutcome, PullRequestNotSent>,
    ) -> Task<Message> {
        match result {
            Ok(PullRequestCreationOutcome::Created { .. }) => self.forget_pull_request(dialog),
            Ok(PullRequestCreationOutcome::OutcomeUnknown { .. }) => {}
            Ok(PullRequestCreationOutcome::NotCreated { .. }) | Err(_) => {
                for unsent in &mut self.dialogs.unsent_pull_requests {
                    if dialog.takes_back(unsent) {
                        unsent.sent = false;
                    }
                }
            }
        }
        self.save_unsent_text_soon()
    }

    fn forget_pull_request(&mut self, dialog: &PullRequestDialog) {
        self.dialogs
            .unsent_pull_requests
            .retain(|unsent| !dialog.takes_back(unsent));
    }

    fn keep_pull_request(&mut self, dialog: &PullRequestDialog, sent: bool) {
        // JSON, which keeps them, can't name any other path.
        if dialog
            .worktree
            .as_deref()
            .is_none_or(|path| path.to_str().is_some())
        {
            self.dialogs.unsent_pull_requests.push(dialog.unsent(sent));
        }
    }
}
