//! The open create pull request dialog, as the window's next process opens it
//! again.

use super::*;

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(in crate::app) struct KeptPullRequest {
    repository: Option<GitHubRepoKey>,
    project: Option<ProjectId>,
    worktree: Option<PathBuf>,
    branch: String,
    base: String,
    head: String,
    title: String,
    body: String,
    draft: bool,
    candidate: Option<crate::candidates::CandidateId>,
}

impl Cagents {
    /// The open dialog, for the window's next process. What was written in it
    /// is kept apart, and put back as the dialog opens.
    pub(in crate::app) fn kept_pull_request(&self) -> Option<KeptPullRequest> {
        let dialog = self.dialogs.pull_request.as_ref()?;
        // JSON names no other path.
        if (dialog.worktree.as_deref()).is_some_and(|path| path.to_str().is_none()) {
            return None;
        }
        let (title, body) = if dialog.edited {
            Default::default()
        } else {
            let filled = dialog.reading.as_ref().map(|state| &state.filled);
            let title = if filled.and_then(|filled| filled.title.as_ref()) == Some(&dialog.title) {
                String::new()
            } else {
                dialog.title.clone()
            };
            let body = if pull_request_branch::untouched(
                &dialog.body,
                filled.and_then(|filled| filled.body.as_deref()),
            ) {
                String::new()
            } else {
                dialog.body.0.text()
            };
            (title, body)
        };
        Some(KeptPullRequest {
            repository: Some(dialog.repository.clone()),
            project: Some(dialog.project_id),
            worktree: dialog.worktree.clone(),
            branch: dialog.branch.clone(),
            base: dialog.base.clone(),
            head: dialog.head.clone(),
            title,
            body,
            draft: dialog.draft,
            candidate: dialog.candidate,
        })
    }

    pub(in crate::app) fn reopen_pull_request(&mut self, kept: KeptPullRequest) -> Task<Message> {
        let (Some(repository), Some(project)) = (kept.repository, kept.project) else {
            return Task::none();
        };
        if self.workspace_inputs_blocked() {
            return Task::none();
        }
        self.open_pull_request_dialog(PullRequestDialog {
            repository,
            project_id: project,
            worktree: kept.worktree,
            branch: kept.branch,
            base: kept.base,
            head: kept.head,
            title: kept.title,
            body: kept.body.into(),
            draft: kept.draft,
            retry_confirmation: None,
            candidate: kept.candidate,
            edited: false,
            reading: None,
        })
    }
}
