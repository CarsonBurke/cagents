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

    /// Whether `other` is this pull request as it was sent, whichever way
    /// each was opened: only a candidate's page names a candidate.
    fn is_as_sent(&self, other: &UnsentPullRequest) -> bool {
        let sent = UnsentPullRequest {
            candidate: other.candidate,
            ..self.unsent(true)
        };
        *other == sent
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
        // A branch that wasn't known yet when it was written may be now.
        if !unsent.base.trim().is_empty() {
            self.base = unsent.base;
        }
        if !unsent.head.trim().is_empty() {
            self.head = unsent.head;
        }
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

    /// The person changed the open dialog: a Create waiting for the last
    /// dictated words no longer goes, and the dialog is saved soon.
    pub(super) fn pull_request_edited(&mut self) -> Task<Message> {
        self.withdraw_dictated_pull_request();
        self.save_open_pull_request()
    }

    /// Saves the open dialog soon, after what it holds changed.
    pub(super) fn save_open_pull_request(&mut self) -> Task<Message> {
        let Some(dialog) = &mut self.dialogs.pull_request else {
            return Task::none();
        };
        dialog.edited = true;
        let sent = dialog.retry_confirmation.is_some();
        let written = !dialog.title.trim().is_empty() || !dialog.body.0.text().trim().is_empty();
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
        self.persist();
    }

    /// Settles what is kept of `dialog` once its creation answers. Its text
    /// goes once the pull request exists, also from a dialog that was opened
    /// again meanwhile, unless more is being dictated into it. What the person
    /// has written since stays, and asks to check GitHub first only while the
    /// outcome is unknown. `dialog` learns the candidate it was opened again
    /// from, which the pull request is of.
    pub(super) fn pull_request_answered(
        &mut self,
        dialog: &mut PullRequestDialog,
        result: &Result<PullRequestCreationOutcome, PullRequestNotSent>,
    ) -> Task<Message> {
        let mut closed = Task::none();
        if let Ok(PullRequestCreationOutcome::Created { .. }) = result {
            let open = self.dialogs.pull_request.as_ref();
            let open = open.map(|open| open.unsent(true));
            // One closed again meanwhile is among those kept.
            dialog.candidate = dialog.candidate.or_else(|| {
                (open.iter().chain(&self.dialogs.unsent_pull_requests))
                    .filter(|unsent| dialog.takes_back(unsent))
                    .find_map(|unsent| unsent.candidate)
            });
            self.dialogs
                .unsent_pull_requests
                .retain(|unsent| !dialog.is_as_sent(unsent));
            if !self.pull_request_dictating() && open.is_some_and(|open| dialog.is_as_sent(&open)) {
                self.dialogs.pull_request = None;
                self.pull_request_dictation_forget();
                if !self.pull_request_restore_covered() {
                    closed = self.focus_after_dialog();
                }
            }
        }
        let unknown = matches!(
            result,
            Ok(PullRequestCreationOutcome::OutcomeUnknown { .. })
        );
        for unsent in &mut self.dialogs.unsent_pull_requests {
            if dialog.takes_back(unsent) {
                unsent.sent = unknown;
            }
        }
        if let Some(open) = &mut self.dialogs.pull_request
            && dialog.takes_back(&open.unsent(unknown))
        {
            open.retry_confirmation = unknown.then(|| open.retry_confirmation.unwrap_or(false));
        }
        Task::batch([closed, self.save_unsent_text_soon()])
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
