//! Keeping what a person wrote in the create pull request dialog until the
//! pull request exists, however the dialog or the window went.

use super::*;
use crate::github::PullRequest;
use crate::model::UnsentPullRequest;
use cosmic::app::Task;

mod kept;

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

    /// What the person wrote here. What was filled in from the branch, and
    /// that they left as it was, is empty: it is filled in anew next time.
    fn unsent(&self, sent: bool) -> UnsentPullRequest {
        let filled = self.reading.as_ref().map(|state| &state.filled);
        let written = |field: &String, ours: Option<&String>| {
            if ours == Some(field) {
                String::new()
            } else {
                field.clone()
            }
        };
        let body = filled.and_then(|filled| filled.body.as_deref());
        UnsentPullRequest {
            project: self.project_id,
            worktree: self.worktree.clone(),
            branch: self.branch.clone(),
            base: written(&self.base, filled.and_then(|filled| filled.base.as_ref())),
            head: written(&self.head, filled.and_then(|filled| filled.head.as_ref())),
            title: written(&self.title, filled.and_then(|filled| filled.title.as_ref())),
            body: if pull_request_branch::untouched(&self.body, body) {
                String::new()
            } else {
                self.body.0.text()
            },
            draft: self.draft,
            candidate: self.candidate,
            sent,
        }
    }

    /// Whether `unsent`, written for this dialog, holds anything to keep. A
    /// dialog without a branch to read always has a head, and maybe a base,
    /// that the person didn't write.
    fn wrote(&self, unsent: &UnsentPullRequest) -> bool {
        let written = |field: &str| !field.trim().is_empty();
        written(&unsent.title)
            || written(&unsent.body)
            || (self.reading.is_some()
                && (unsent.draft || written(&unsent.base) || written(&unsent.head)))
    }

    /// Whether `existing` says all that is written here, so nothing is lost
    /// without it. GitHub may end lines and the text itself differently.
    pub(super) fn is_said_by(&self, existing: &PullRequest) -> bool {
        let same = |ours: &str, theirs: &str| {
            let (ours, theirs) = (ours.trim_end(), theirs.trim_end());
            ours.lines().eq(theirs.lines())
        };
        existing.title.trim() == self.title.trim()
            && (existing.body.as_deref()).is_some_and(|body| same(&self.body.0.text(), body))
    }
    fn put_back(&mut self, unsent: UnsentPullRequest) {
        // A branch that wasn't known yet when it was written may be now.
        if !unsent.base.trim().is_empty() {
            self.base = unsent.base;
            if let Some(state) = &mut self.reading {
                state.filled.base = None;
            }
        }
        if !unsent.head.trim().is_empty() {
            self.head = unsent.head;
            if let Some(state) = &mut self.reading {
                state.filled.head = None;
            }
        }
        // Neither was written where cagents or GitHub went before the answer.
        self.edited = !unsent.title.is_empty() || !unsent.body.is_empty();
        self.title = unsent.title;
        self.body = unsent.body.into();
        self.draft = unsent.draft;
        self.candidate = unsent.candidate;
        self.retry_confirmation = unsent.sent.then_some(false);
    }
}

impl Cagents {
    /// Opens the create pull request dialog, with what was last written for
    /// its checkout and branch and never created.
    pub(super) fn open_pull_request_dialog(
        &mut self,
        mut dialog: PullRequestDialog,
    ) -> Task<Message> {
        dialog.reading = pull_request_branch::BranchState::of(&dialog);
        let unsent = &self.dialogs.unsent_pull_requests;
        if let Some(unsent) = unsent.iter().find(|unsent| dialog.takes_back(unsent)) {
            dialog.put_back(unsent.clone());
        }
        self.dialogs.pull_request_generation = self.dialogs.pull_request_generation.wrapping_add(1);
        let generation = self.dialogs.pull_request_generation;
        self.dialogs.pull_request_refs = None;
        self.dialogs.pull_request_branch_field = None;
        let repository = dialog.worktree.clone().or_else(|| {
            self.sidebar_model
                .project(dialog.project_id)
                .map(|project| project.repository.clone())
        });
        self.dialogs.pull_request = Some(dialog);
        let focus =
            iced::widget::operation::focus(pull_request_dialog_focus_id()).map(cosmic::Action::App);
        let load_refs = repository.map_or_else(Task::none, |repository| {
            cosmic::task::future(async move {
                let refs = tokio::task::spawn_blocking(move || {
                    let cancel = CancellationToken::default();
                    cagents_ui_kit::worktree_creation::load_branches(&repository, &cancel)
                        .ok()
                        .map(Box::new)
                })
                .await
                .ok()
                .flatten();
                Message::PullRequestBranchRefsLoaded { generation, refs }
            })
        });
        Task::batch([focus, self.read_pull_request_branch(), load_refs])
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
        let dialog = dialog.clone();
        let unsent = dialog.unsent(sent);
        self.forget_pull_request(&dialog);
        // One that may exist asks to check GitHub first, whatever it says.
        if sent || dialog.wrote(&unsent) {
            self.keep_pull_request(unsent);
        }
        self.save_unsent_text_soon()
    }

    /// Saves at once that `dialog` is being sent. If cagents goes before
    /// GitHub answers, it comes back asking to check GitHub first.
    pub(super) fn pull_request_sending(&mut self, dialog: &PullRequestDialog) {
        self.forget_pull_request(dialog);
        self.keep_pull_request(dialog.unsent(true));
        self.persist();
    }

    /// Settles what is kept of `dialog` once its creation answers. Its text
    /// goes once a pull request says it, also from a dialog that was opened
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
        let (exists, said) = match result {
            Ok(PullRequestCreationOutcome::Created { .. }) => (true, true),
            Ok(PullRequestCreationOutcome::NotCreated {
                existing: Some(existing),
                ..
            }) => (true, dialog.is_said_by(existing)),
            _ => (false, false),
        };
        let open = self.dialogs.pull_request.as_ref();
        let open = open.map(|open| open.unsent(true));
        if exists {
            // One closed again meanwhile is among those kept.
            dialog.candidate = dialog.candidate.or_else(|| {
                (open.iter().chain(&self.dialogs.unsent_pull_requests))
                    .filter(|unsent| dialog.takes_back(unsent))
                    .find_map(|unsent| unsent.candidate)
            });
        }
        if said {
            self.dialogs
                .unsent_pull_requests
                .retain(|unsent| !dialog.is_as_sent(unsent));
            if !self.pull_request_dictating() && open.is_some_and(|open| dialog.is_as_sent(&open)) {
                self.dialogs.pull_request = None;
                self.dialogs.pull_request_refs = None;
                self.dialogs.pull_request_branch_field = None;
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
        self.dialogs
            .unsent_pull_requests
            .retain(|unsent| unsent.sent || !dialog.takes_back(unsent) || dialog.wrote(unsent));
        if let Some(open) = &mut self.dialogs.pull_request
            && dialog.takes_back(&open.unsent(unknown))
        {
            open.retry_confirmation = unknown.then(|| open.retry_confirmation.unwrap_or(false));
        }
        Task::batch([closed, self.save_unsent_text_soon()])
    }

    /// Opens the page of the pull request a dialog became, and shows it in
    /// `project` as `read`, where it was.
    pub(super) fn show_pull_request(
        &mut self,
        project: ProjectId,
        url: Url,
        read: Option<&PullRequest>,
    ) -> Task<Message> {
        let reread = self.show_created_pull_request(project, read);
        // Only the page waits for an open dialog: the form this answers may
        // itself be open again.
        let open = cosmic::task::message(Message::OpenCreatedPullRequest(url));
        Task::batch([open, reread])
    }

    /// Records that the candidate `dialog` was opened from is `existing`, if
    /// that is from the candidate's own branch, whatever it says.
    pub(super) fn promote_to_existing(
        &mut self,
        dialog: &PullRequestDialog,
        existing: &PullRequest,
    ) -> Task<Message> {
        match dialog.candidate {
            Some(candidate) if self.is_from_checkout(dialog, existing) => self.promote_candidate(
                candidate,
                existing.url.to_string(),
                Some(existing.head_ref_name.clone()),
            ),
            _ => Task::none(),
        }
    }

    /// Whether `existing` is from the branch of `dialog`'s checkout, in the
    /// repository that is pushed to.
    pub(super) fn is_from_checkout(
        &self,
        dialog: &PullRequestDialog,
        existing: &PullRequest,
    ) -> bool {
        let existing = SidebarPullRequest::from_github(dialog.project_id, existing);
        self.sidebar_model
            .project(dialog.project_id)
            .into_iter()
            .flat_map(|project| &project.worktrees)
            .any(|worktree| {
                dialog.worktree.as_ref() == Some(&worktree.path)
                    && existing.matches_worktree(worktree)
            })
    }

    fn forget_pull_request(&mut self, dialog: &PullRequestDialog) {
        self.dialogs
            .unsent_pull_requests
            .retain(|unsent| !dialog.takes_back(unsent));
    }

    fn keep_pull_request(&mut self, unsent: UnsentPullRequest) {
        // JSON, which keeps them, can't name any other path.
        if unsent
            .worktree
            .as_deref()
            .is_none_or(|path| path.to_str().is_some())
        {
            self.dialogs.unsent_pull_requests.push(unsent);
        }
    }
}
