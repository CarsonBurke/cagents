//! The Linear issue a new worktree starts from: its branch name comes from
//! Linear, and the worktree is linked to it once it exists.
//!
//! An answer belongs to the text it was asked about, so an edit needs no
//! bookkeeping: whatever was known about the old text stops applying.

use super::*;
use crate::linear::{self, IssuePreview};

/// Typing goes on this long after the last key before Linear is asked.
const TYPING: Duration = Duration::from_millis(400);
/// How long an answer is worth waiting for: the keyring may ask to be
/// unlocked, and Linear may be out of reach.
const PATIENCE: Duration = Duration::from_secs(20);
/// The longest key Linear gives a team.
const TEAM_KEY: usize = 7;

/// An issue as text names it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Named {
    key: String,
    /// The workspace a URL is in.
    workspace: Option<String>,
    /// Whether it can only mean an issue. `fix-12` is a branch name as well.
    certain: bool,
}

fn named(text: &str) -> Option<Named> {
    let key = linear::issue_reference(text).ok()?;
    if text.contains("://") {
        return Some(Named {
            key,
            workspace: workspace(text),
            certain: true,
        });
    }
    // Not a UUID: nobody types one, and it is a fine branch name.
    let (team, number) = text.rsplit_once('-')?;
    (team.len() <= TEAM_KEY && !team.contains('-') && number.bytes().all(|b| b.is_ascii_digit()))
        .then(|| Named {
            certain: team.bytes().all(|byte| byte.is_ascii_uppercase()),
            key,
            workspace: None,
        })
}

/// The workspace in `https://linear.app/WORKSPACE/issue/…`.
fn workspace(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    let first = url.path_segments()?.next()?;
    (first != "issue").then(|| first.to_ascii_lowercase())
}

/// What is known about the issue the Branch field named when it read `typed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueLookup {
    typed: String,
    answer: IssueAnswer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueAnswer {
    Asking,
    Found(Box<IssuePreview>),
    /// Why there is no issue to show; the text stands as it is.
    Unknown(String),
    /// The person wants the text itself as the branch.
    Declined,
}

impl WorktreeDraft {
    fn answer(&self) -> Option<&IssueAnswer> {
        self.issue
            .as_ref()
            .filter(|lookup| lookup.typed == self.branch.trim())
            .map(|lookup| &lookup.answer)
    }

    /// Whether the text names an issue Linear knows, or was just asked about.
    pub(super) fn awaits_or_has_issue(&self) -> bool {
        matches!(
            self.answer(),
            Some(IssueAnswer::Asking | IssueAnswer::Found(_))
        )
    }

    /// The issue the worktree is made for.
    pub(in crate::app) fn found_issue(&self) -> Option<&IssuePreview> {
        match self.answer()? {
            IssueAnswer::Found(issue) => Some(issue),
            _ => None,
        }
    }

    /// What the request asks for: Linear's name for the issue's branch, or
    /// what was typed.
    pub(in crate::app) fn requested_branch(&self) -> &str {
        self.found_issue()
            .map_or(self.branch.as_str(), |issue| issue.branch_name.as_str())
    }

    /// Asks again about an issue there was no answer about: a key may be
    /// saved or Linear reachable since.
    pub(super) fn forget_unanswered(&mut self) {
        if !matches!(
            self.answer(),
            Some(IssueAnswer::Found(_) | IssueAnswer::Declined)
        ) {
            self.issue = None;
        }
    }

    pub(super) fn settle(&mut self, answer: IssueAnswer) {
        self.issue = Some(IssueLookup {
            typed: self.branch.trim().to_owned(),
            answer,
        });
    }
}

impl WorktreeDialog {
    fn named_issue(&self) -> Option<Named> {
        if self.checkout_notice.is_some() || self.draft.recreates.is_some() {
            return None;
        }
        named(self.draft.branch.trim())
    }

    /// Whether a branch here or on a remote has exactly the typed name.
    fn typed_exists(&self) -> bool {
        // A link names the issue, whatever branch its title would make.
        self.refs
            .as_ref()
            .filter(|_| !self.draft.branch.contains("://"))
            .and_then(|refs| refs.outcome(&self.draft.branch, ""))
            .is_some_and(|outcome| outcome.checks_out_existing())
    }

    pub(in crate::app) fn edit_branch(&mut self, value: String) -> Task<Message> {
        if self.busy() {
            return Task::none();
        }
        self.edit(WorktreeField::Branch, value);
        self.ask_linear()
    }

    pub(in crate::app) fn ask_linear_again(&mut self) -> Task<Message> {
        if self.busy() {
            return Task::none();
        }
        self.draft.forget_unanswered();
        self.ask_linear()
    }

    /// Asks Linear about the issue the Branch field names, unless it was
    /// asked or a branch already has that name.
    pub(super) fn ask_linear(&mut self) -> Task<Message> {
        let named = self.named_issue().filter(|_| !self.typed_exists());
        if named.is_some() && self.draft.answer().is_some() {
            return Task::none();
        }
        self.issue_probe.cancel();
        let Some(named) = named else {
            self.draft.issue = None;
            return Task::none();
        };
        self.draft.settle(IssueAnswer::Asking);
        self.issue_probe = CancellationToken::new();
        let token = self.issue_probe.clone();
        let typed = self.draft.branch.trim().to_owned();
        cosmic::task::future(async move {
            tokio::time::sleep(TYPING).await;
            let answer = if token.is_cancelled() {
                None
            } else {
                Some(ask(named).await)
            };
            Message::WorktreeIssueAnswered {
                typed,
                // An edit since may have asked about the same text again.
                answer: answer.filter(|_| !token.is_cancelled()).map(Box::new),
            }
        })
    }

    /// Once the branches are read, a name one of them has is that branch, not
    /// an issue.
    pub(super) fn keep_existing_branch(&mut self) {
        if self.resolving.is_none() && self.draft.issue.is_some() && self.typed_exists() {
            self.issue_probe.cancel();
            self.draft.issue = None;
        }
    }

    fn awaits_linear(&self) -> bool {
        self.draft.answer() == Some(&IssueAnswer::Asking)
    }

    /// Whether Create has to wait to know what the text names: Linear may
    /// still answer, or a branch may turn out to have that name, which a base
    /// has no part in.
    pub(super) fn waits(&self) -> bool {
        let needs_refs_for_prefix = !self.refs_settled
            && self
                .active_branch_prefix()
                .is_some_and(|prefix| !self.draft.branch.trim().starts_with(prefix))
            && self.draft.found_issue().is_none()
            && !self.draft.branch.trim().is_empty();
        needs_refs_for_prefix
            || match self.draft.answer() {
                Some(IssueAnswer::Asking) => true,
                Some(IssueAnswer::Found(_) | IssueAnswer::Unknown(_)) => !self.refs_settled,
                Some(IssueAnswer::Declined) | None => {
                    !self.refs_settled
                        && self.checkout_notice.is_none()
                        && !self.told_existing()
                        && !self.draft.base.trim().is_empty()
                }
            }
    }

    /// Whether a Create that waited goes ahead now. One whose base turns out
    /// not to be used stops, unless the person was told before.
    fn goes_ahead(&mut self) -> bool {
        !self.waits()
            && std::mem::take(&mut self.create_when_answered)
            && (self.told_existing() || !self.base_unused())
    }

    /// Takes `answer` about `typed`. A waiting Create goes on only if the
    /// answer is what the text led the person to expect; another one is shown
    /// before anything is created from it.
    fn take_answer(&mut self, typed: &str, answer: IssueAnswer) {
        if !self.awaits_linear() || self.draft.branch.trim() != typed {
            return;
        }
        let expected = self.named_issue().is_some_and(|named| match &answer {
            // An issue that moved to another team answers under a new key.
            IssueAnswer::Found(issue) => named.certain && issue.identifier == named.key,
            _ => !named.certain,
        });
        self.create_when_answered &= expected;
        self.draft.settle(answer);
    }

    /// Keeps the name as typed, and returns to it.
    pub(in crate::app) fn decline_issue(&mut self) -> Task<Message> {
        if self.busy() {
            return Task::none();
        }
        self.draft.settle(IssueAnswer::Declined);
        // An error about the branch was about the one Linear named.
        if self
            .error
            .as_ref()
            .is_some_and(|error| error.field == Some(WorktreeField::Branch))
        {
            self.error = None;
        }
        WorktreeField::Branch.focus()
    }

    /// Why there is no issue, and the branch the text makes without one.
    fn without_issue(&self, named: &Named, reason: &str) -> String {
        let branch = self
            .resolved_branch_input()
            .unwrap_or_else(|_| named.key.clone());
        format!("{reason} Branch: {branch}")
    }

    /// What a screen reader hears about the issue once Linear has answered.
    /// That it was asked is not worth a word: that changes with each key.
    pub(super) fn issue_words(&self) -> Option<String> {
        let named = self.named_issue()?;
        match self.draft.answer()? {
            IssueAnswer::Found(issue) => Some(format!(
                "{}: {} ({}). Branch: {}.",
                issue.identifier, issue.title, issue.state, issue.branch_name
            )),
            IssueAnswer::Unknown(reason) if named.certain => {
                Some(format!("{}.", self.without_issue(&named, reason)))
            }
            IssueAnswer::Unknown(_) | IssueAnswer::Asking | IssueAnswer::Declined => None,
        }
    }

    /// What the line under the Branch field says about the issue.
    pub(super) fn issue_note(&self, editable: bool) -> Option<Element<'_, Message>> {
        let named = self.named_issue()?;
        let caption = |text: String| {
            widget::text::caption(text)
                .size(design::text_caption())
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .width(Length::Fill)
        };
        match self.draft.answer()? {
            IssueAnswer::Asking => (named.certain || self.create_when_answered)
                .then(|| caption(format!("Looking up {} in Linear…", named.key)).into()),
            IssueAnswer::Found(issue) => Some(
                widget::row::with_capacity(2)
                    .push(
                        widget::column::with_capacity(2)
                            .push(caption(format!(
                                "{}: {} ({})",
                                issue.identifier, issue.title, issue.state
                            )))
                            .push(caption(format!("Branch: {}", issue.branch_name)))
                            .width(Length::Fill),
                    )
                    // A link is no branch name, so there is nothing to keep.
                    .push_maybe((!self.draft.branch.contains("://")).then(|| {
                        let typed = self.draft.branch.trim();
                        let declined = self
                            .active_branch_prefix()
                            .filter(|prefix| {
                                !typed.starts_with(prefix)
                                    && !self
                                        .refs
                                        .as_ref()
                                        .is_some_and(|refs| refs.matches_existing(typed))
                            })
                            .map_or_else(|| typed.to_owned(), |prefix| format!("{prefix}{typed}"));
                        crate::ui_controls::button::quiet(format!("Name it {declined}"))
                            .id(widget::Id::new("dialog.worktree.decline-issue"))
                            .on_press_maybe(editable.then_some(Message::DeclineWorktreeIssue))
                    }))
                    .spacing(space::S)
                    .align_y(Alignment::Center)
                    .into(),
            ),
            IssueAnswer::Unknown(reason) => named.certain.then(|| {
                widget::row::with_capacity(2)
                    .push(caption(self.without_issue(&named, reason)))
                    .push(
                        crate::ui_controls::button::quiet("Look up again")
                            .id(widget::Id::new("dialog.worktree.retry-issue"))
                            .on_press_maybe(editable.then_some(Message::RetryWorktreeIssue)),
                    )
                    .spacing(space::S)
                    .align_y(Alignment::Center)
                    .into()
            }),
            IssueAnswer::Declined => None,
        }
    }
}

impl Cagents {
    pub(in crate::app) fn finish_worktree_issue(
        &mut self,
        typed: &str,
        answer: IssueAnswer,
    ) -> Task<Message> {
        let Some(dialog) = &mut self.dialogs.worktree else {
            return Task::none();
        };
        dialog.take_answer(typed, answer);
        self.continue_worktree_dialog()
    }

    /// Goes on with what is known now: how far the base is behind, and a
    /// Create that waited for it.
    pub(super) fn continue_worktree_dialog(&mut self) -> Task<Message> {
        let create = self
            .dialogs
            .worktree
            .as_mut()
            .is_some_and(WorktreeDialog::goes_ahead);
        let compare = self.compare_worktree_base();
        if create {
            Task::batch([compare, self.submit_worktree_dialog()])
        } else {
            compare
        }
    }
}

async fn ask(named: Named) -> IssueAnswer {
    let key = named.key.clone();
    let asked =
        tokio::task::spawn_blocking(move || answer(&named, IssuePreview::fetch(&named.key, None)));
    match tokio::time::timeout(PATIENCE, asked).await {
        Ok(Ok(answer)) => answer,
        _ => IssueAnswer::Unknown(format!("Linear didn't answer about {key}.")),
    }
}

/// What Linear's `result` means for the text that named the issue.
fn answer(named: &Named, result: Result<IssuePreview, linear::Error>) -> IssueAnswer {
    let key = &named.key;
    let reason = match result {
        // The same identifier names another issue in another workspace.
        Ok(issue) if named.workspace.is_some() && workspace(&issue.url) != named.workspace => {
            format!("{key} is in a Linear workspace your saved key isn't for.")
        }
        Ok(issue)
            if crate::repository::ValidatedBranchName::parse(issue.branch_name.as_str())
                .is_err() =>
        {
            format!("Linear's branch name for {key} isn't one Git accepts.")
        }
        Ok(issue) => return IssueAnswer::Found(Box::new(issue)),
        Err(error) => {
            tracing::debug!(
                kind = error.kind,
                "a new worktree's Linear issue wasn't found"
            );
            match error.kind {
                "linear_auth_required" => format!(
                    "{key} wasn't looked up: save a Linear key with `cagents linear key set`."
                ),
                "linear_auth_rejected" | "linear_auth_invalid" => {
                    format!("{key} wasn't looked up: your Linear key doesn't work.")
                }
                "linear_rate_limited" => {
                    format!("{key} wasn't looked up: Linear has had too many requests for now.")
                }
                "linear_keyring_unavailable" => {
                    format!(
                        "{key} wasn't looked up: the keyring with your Linear key is locked or missing."
                    )
                }
                "linear_graphql" | "linear_issue_invalid" => {
                    format!("Linear has no issue {key} you can see.")
                }
                _ => format!("Linear couldn't be reached about {key}."),
            }
        }
    };
    IssueAnswer::Unknown(reason)
}

#[cfg(test)]
mod tests;
