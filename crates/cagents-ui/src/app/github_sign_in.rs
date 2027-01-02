//! Putting right what keeps the window's projects from GitHub: its CLI is
//! signed in from a terminal on the computer whose projects need it, and one
//! that isn't there is got from its page. GitHub is asked again for every
//! project that lacks it as soon as that terminal ends.

use super::account_ui::signed_in;
use super::*;
use crate::github_sign_in::{CLI_PAGE, recipe, signs_in};
use crate::sidebar::GitHubRefusal;

/// The sign-ins whose terminals ended since GitHub was last asked again.
#[derive(Debug, Default)]
pub(super) struct State {
    ended: Vec<CardId>,
}

/// Why nothing can be done on GitHub, naming the computer to put it right on.
pub(super) fn guidance(availability: &GitHubAvailability) -> String {
    match GitHubRefusal::of(availability) {
        Some(
            refusal @ (GitHubRefusal::SignedOut | GitHubRefusal::NoCli | GitHubRefusal::OldCli),
        ) => format!("{}.", refusal.reason(device().as_deref())),
        _ => availability.guidance(),
    }
}

/// As [`guidance`], for a place without a control that puts it right.
pub(super) fn guidance_elsewhere(availability: &GitHubAvailability) -> String {
    let mut said = guidance(availability);
    if availability.needs_setup() {
        said.push_str(" The project's menu in the sidebar can set it up.");
    }
    said
}

/// The device this window works on, if it isn't this computer.
fn device() -> Option<String> {
    crate::device::is_remote()
        .then(crate::device::selected)
        .flatten()
        .map(|device| device.name.clone())
}

impl Cagents {
    /// What the sidebar's own message about a project without GitHub says,
    /// until GitHub answers for it.
    pub(super) fn github_missing_notice(&self, project: ProjectId) -> TransientNotice {
        TransientNotice::warning(Raised::Asked, self.github_missing(project))
            .with_key(NoticeKey::GitHubMissing(project))
    }

    /// What puts `project`'s GitHub right, as a short control beside the
    /// reason, while something does.
    pub(super) fn github_remedy(&self, project: ProjectId) -> Option<&'static str> {
        let availability = self.repository_load.github_availability.get(&project)?;
        match GitHubRefusal::of(availability)? {
            GitHubRefusal::SignedOut => Some("Sign in"),
            GitHubRefusal::NoCli | GitHubRefusal::OldCli => Some("Get GitHub CLI"),
            GitHubRefusal::Because(_) => None,
        }
    }

    /// Signs the GitHub CLI in for `project`, or opens the page to get it from.
    pub(super) fn set_up_github(&mut self, project: ProjectId) -> Task<Message> {
        let Some(refusal) = self
            .repository_load
            .github_availability
            .get(&project)
            .and_then(GitHubRefusal::of)
        else {
            // It has answered since this was offered.
            return Task::none();
        };
        // What is typed in it is kept.
        let closed = if self.dialogs.pull_request.is_some() {
            self.update(Message::CancelDialog)
        } else {
            Task::none()
        };
        let opened = match refusal {
            GitHubRefusal::SignedOut => self.sign_in_to_github(),
            GitHubRefusal::NoCli | GitHubRefusal::OldCli => {
                self.open_clicked_link(Url::parse(CLI_PAGE).expect("the page's address is valid"))
            }
            GitHubRefusal::Because(_) => Task::none(),
        };
        Task::batch([closed, opened])
    }

    fn sign_in_to_github(&mut self) -> Task<Message> {
        // One is enough for every project, and it may be in another than the
        // one on screen.
        let running = self.durable.cards.iter().find(|card| {
            card.existence.is_open()
                && matches!(&card.kind, CardKind::Terminal(session)
                    if signs_in(&session.launch) && !terminal_ended(session))
        });
        if let Some(card) = running.map(|card| card.id) {
            return cosmic::task::message(Message::Sidebar(SidebarAction::OpenCard { card }));
        }
        self.open_script_terminal("Sign in to GitHub".to_owned(), |shell| {
            recipe(shell, crate::device::is_remote())
        })
        .unwrap_or_else(|error| {
            self.status = Some(TransientNotice::failure(
                Raised::Asked,
                "Couldn't open the sign-in to GitHub.",
                error,
            ));
            Task::none()
        })
    }

    pub(super) fn card_signs_in_to_github(&self, card: CardId) -> bool {
        matches!(
            self.card_state(card).map(|state| &state.kind),
            Some(CardKind::Terminal(session)) if signs_in(&session.launch)
        )
    }

    /// Notes that the sign-in in `card` ended, however it did: one called off
    /// at its last question has signed in already.
    pub(super) fn github_sign_in_ended(&mut self, card: CardId) {
        self.github_sign_in.ended.push(card);
    }

    /// Follows the sign-ins that ended, at the end of an update, and withdraws
    /// the messages about projects GitHub has answered for.
    pub(super) fn sync_github_sign_in(&mut self) -> Task<Message> {
        let answered: Vec<_> = self
            .notices
            .entries
            .iter()
            .filter_map(|entry| match &entry.notice.key {
                Some(NoticeKey::GitHubMissing(project)) => Some(*project),
                _ => None,
            })
            .filter(|project| {
                matches!(
                    self.repository_load.github_availability.get(project),
                    Some(GitHubAvailability::Ready { .. })
                )
            })
            .collect();
        for project in answered {
            self.resolve_notice(NoticeKey::GitHubMissing(project));
        }
        let ended = std::mem::take(&mut self.github_sign_in.ended);
        if ended.is_empty() {
            return Task::none();
        }
        let lacking: Vec<_> = self
            .sidebar_model
            .projects
            .iter()
            .filter(|project| project.kind == ProjectKind::Git && project.unreachable.is_none())
            .map(|project| project.id)
            // Another computer's has a GitHub CLI of its own.
            .filter(|project| !self.project_elsewhere(*project))
            .filter(|project| {
                !matches!(
                    self.repository_load.github_availability.get(project),
                    Some(GitHubAvailability::Ready { .. } | GitHubAvailability::Loading { .. })
                )
            })
            .collect();
        let mut tasks: Vec<_> = lacking
            .into_iter()
            .map(|project| self.ask_github_again(project))
            .collect();
        // One that worked and is still being looked at closes by itself. For a
        // reader who has gone elsewhere, its tab says that it worked.
        for card in ended {
            if self.ended_terminal(card).is_some_and(signed_in)
                && self.remembered_focus() == Some(card)
                && !self.workspace_inputs_blocked()
            {
                tasks.push(self.tidy_ended_terminal(card));
            }
        }
        Task::batch(tasks)
    }

    /// Asks GitHub for `project` now rather than when a wait after failures is
    /// over, as what it failed for may have been put right.
    pub(super) fn ask_github_again(&mut self, project: ProjectId) -> Task<Message> {
        let host = self
            .device_github_host(project)
            .unwrap_or_else(|| "github.com".to_owned());
        if crate::device::is_remote() {
            crate::github::polling::with_scope(&Self::device_polling_scope(), || {
                crate::github::polling::succeeded(&host);
            });
            self.read_device_github(project, false)
        } else {
            crate::github::polling::succeeded(&host);
            self.github_read_task(project)
        }
    }
}

#[cfg(test)]
mod tests;
