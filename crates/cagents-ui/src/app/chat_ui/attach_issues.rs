//! Attaching GitHub issues to a message: the `+` menu's Issues lists those
//! open in the chat's repository, and the ones chosen go in the draft folded
//! to one chip.
use super::*;
use crate::{
    github::{GitHubRepoKey, GitHubService, OpenIssuePage},
    issue_picker::{self, Effect},
    process::CancellationToken,
};

/// The issues to choose from while they are shown. Dropping it stops what it
/// is reading.
pub(super) struct Open {
    picker: issue_picker::State,
    /// Tells its pages from those another opening asked for.
    opening: uuid::Uuid,
    reading: CancellationToken,
}

impl Open {
    pub(super) fn picker(&self) -> &issue_picker::State {
        &self.picker
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        self.reading.cancel();
    }
}

impl Cagents {
    /// The repository whose issues chat `card` can be given: that of the
    /// folder it works in, or else of the project it is shown in. This
    /// computer's `gh` reads them, so a chat on another device has none.
    pub(super) fn issues_from(&self, card: CardId) -> Option<GitHubRepoKey> {
        if crate::device::is_remote() || self.card_elsewhere(card) {
            return None;
        }
        let works_in = self
            .card_state(card)
            .and_then(worktree_ui::card_directory)
            .and_then(|directory| self.worktree_paths.checkout_of(directory))
            .map(|(project, _)| project);
        let shown_in = || {
            self.durable
                .channels
                .iter()
                .find(|channel| channel.cards.contains(&card))
                .map(|channel| channel.project_id)
        };
        self.repository_load
            .read_repository(works_in.or_else(shown_in)?)
            .cloned()
    }

    /// [`Action::IssuePicker`]. The issues take the menu's place, with those
    /// the draft already has ticked and the keyboard in their search.
    pub(super) fn open_issue_picker(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some(repository) = runtime
            .issues_from
            .clone()
            .filter(|_| runtime.composer_actions)
        else {
            return Task::none();
        };
        let attached = runtime
            .composer
            .issues_of(&issue_picker::name(&repository))
            .map(|(_, attached)| attached);
        let picker = issue_picker::State::new(
            repository,
            format!("card.{}.chat-issues", target.card),
            attached,
        );
        let search = picker.search_id();
        // The search it replaces doesn't report the keyboard gone.
        runtime.composer_search_focused = false;
        runtime.issue_picker = Some(Open {
            picker,
            opening: uuid::Uuid::new_v4(),
            reading: CancellationToken::default(),
        });
        Task::batch([
            self.read_issues(target, None),
            iced::widget::operation::focus(search).map(cosmic::Action::App),
        ])
    }

    /// Reads the page of issues at `cursor` for the open picker.
    fn read_issues(&self, target: Target, cursor: Option<String>) -> Task<Message> {
        let Some(open) = self
            .chat_runtime(target)
            .and_then(|runtime| runtime.issue_picker.as_ref())
        else {
            return Task::none();
        };
        // A test answers for GitHub itself.
        if cfg!(test) {
            return Task::none();
        }
        let repository = open.picker.repository().clone();
        let (opening, reading) = (open.opening, open.reading.clone());
        cosmic::task::future(async move {
            let at = cursor.clone();
            let page = tokio::task::spawn_blocking(move || {
                GitHubService::system("gh")
                    .open_issue_page(&repository, at.as_deref(), &reading)
                    .map_err(|error| error.to_string())
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            action(Action::IssuesRead {
                target,
                opening,
                cursor,
                page,
            })
        })
    }

    /// [`Action::IssuesRead`].
    pub(super) fn issues_read(
        &mut self,
        target: Target,
        opening: uuid::Uuid,
        cursor: Option<String>,
        page: Result<OpenIssuePage, String>,
    ) -> Task<Message> {
        // Out of the window while it is given the page, for the chats that
        // have the issues to be looked up beside it.
        let Some(mut open) = self.chat_runtime_mut(target).and_then(|runtime| {
            let menu = runtime.composer_actions;
            runtime
                .issue_picker
                .take_if(|open| open.opening == opening || !menu)
                .filter(|_| menu)
        }) else {
            return Task::none();
        };
        let effect = match page {
            Ok(page) => {
                let repository = open.picker.repository().clone();
                let now = unix_ms();
                open.picker.add(page, |linked| {
                    self.pull_request_holder(&repository, linked.number, now)
                })
            }
            Err(reason) => {
                open.picker.fail(cursor, reason);
                None
            }
        };
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.issue_picker = Some(open);
        }
        effect.map_or_else(Task::none, |effect| self.follow_picker(target, effect))
    }

    /// The title of the open pane whose agent wrote pull request `number`.
    fn pull_request_holder(
        &self,
        repository: &GitHubRepoKey,
        number: u64,
        now: u64,
    ) -> Option<String> {
        self.durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .find(|card| {
                notification_ui::card_session(card).is_some_and(|session| {
                    self.pull_request_memory
                        .holds(session, now, repository, number)
                })
            })
            .map(|card| self.card_display_title(card).to_owned())
    }

    /// [`Action::IssuePick`].
    pub(super) fn pick_issues(
        &mut self,
        target: Target,
        picked: issue_picker::Action,
    ) -> Task<Message> {
        self.chat_runtime_mut(target)
            .and_then(|runtime| runtime.issue_picker.as_mut())
            .and_then(|open| open.picker.update(picked))
            .map_or_else(Task::none, |effect| self.follow_picker(target, effect))
    }

    fn follow_picker(&mut self, target: Target, effect: Effect) -> Task<Message> {
        match effect {
            Effect::Read(cursor) => self.read_issues(target, cursor),
            Effect::Search => {
                let Some(search) = self
                    .chat_runtime(target)
                    .and_then(|runtime| runtime.issue_picker.as_ref())
                    .map(|open| open.picker.search_id())
                else {
                    return Task::none();
                };
                Task::batch([
                    widget::text_input::focus(search.clone()).map(cosmic::Action::App),
                    widget::text_input::move_cursor_to_end(search).map(cosmic::Action::App),
                ])
            }
            Effect::Attach(attached) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // A sent message shown again isn't what they were writing.
                runtime.restore_unsent_after_recall();
                runtime.change_quotes(|composer| composer.attach_issues(&attached));
                runtime.close_footer_menus();
                runtime.rest_composer_keys();
                iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                    .map(cosmic::Action::App)
            }
        }
    }
}

#[cfg(test)]
mod tests;
