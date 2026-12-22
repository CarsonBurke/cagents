//! The page beside the list of work: the pull request pane directly after
//! the Work pane, which shows whichever of the list's cards is selected.
//!
//! One pane serves every card, whatever its project. Moving the selection
//! turns it to another pull request in place, and neither the keyboard nor
//! the active pane leaves the list until the person asks for the page.
use super::*;
use crate::github::PullRequestKey;
use crate::pull_request_review::{Action, ReviewSource};
use crate::work_ui::CardRef;
use cosmic::app::Task;

/// How long the selection stays put before GitHub is read for it, so that
/// holding an arrow key reads nothing for the cards it passes. What this
/// computer already has of a pull request shows at once.
const REST: Duration = Duration::from_millis(150);

/// What the page was last turned to.
#[derive(Debug, Clone)]
pub(super) struct Page {
    pane: CardId,
    card: CardRef,
    subject: Subject,
}

/// What there is to show of a card.
#[derive(Debug, Clone, PartialEq)]
enum Subject {
    PullRequest {
        source: ReviewSource,
        number: u64,
    },
    /// It has no pull request, or one this window can't read.
    Note(PageNote),
}

/// What a pull request pane says while the card it was turned to has no
/// pull request to show there.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct PageNote {
    pub(super) title: String,
    pub(super) detail: String,
    /// Where it can be read instead.
    pub(super) link: Option<Url>,
}

impl Cagents {
    /// Shows `card` on the page beside the list, opening the page the first
    /// time. The keyboard stays where it is, unless `enter` asks for the
    /// page itself. A card the board no longer lists changes nothing, and
    /// neither does the one the page already shows.
    pub(super) fn show_candidate(&mut self, card: CardRef, enter: bool) -> Task<Message> {
        let Some(subject) = self.candidate_subject(&card) else {
            return Task::none();
        };
        let shown = self
            .shown_page()
            .filter(|page| page.card == card && page.subject == subject)
            .map(|page| page.pane);
        let (pane, turned) = match shown {
            Some(pane) => (pane, Task::none()),
            None => {
                let Some((pane, opened)) = self.candidate_pane(&card.project) else {
                    return Task::none();
                };
                let turned = match self.turn_page(pane, &card.project, &subject) {
                    Ok(turned) => turned,
                    // The review it is on has something it can't leave yet,
                    // which the pane says where it may not be looked at.
                    Err(reason) => {
                        self.status = Some(TransientNotice::warning(reason).answering_gesture());
                        return opened;
                    }
                };
                self.candidate_page = Some(Page {
                    pane,
                    card,
                    subject,
                });
                (pane, Task::batch([opened, turned]))
            }
        };
        let at = if enter {
            cosmic::task::message(Message::FocusCard(pane))
        } else if shown.is_none() {
            let update = self.workspace.reveal_beside_focused(pane);
            self.apply_viewport(update, true, DurableChange::None)
        } else {
            Task::none()
        };
        Task::batch([turned, at])
    }

    /// The card the page beside the list shows: none before the first, once
    /// its pane is closed, or once the person opens something else in it.
    pub(super) fn shown_candidate(&self) -> Option<&CardRef> {
        self.shown_page().map(|page| &page.card)
    }

    fn shown_page(&self) -> Option<&Page> {
        let page = self.candidate_page.as_ref()?;
        let pane = self.page_pane(page.pane)?;
        let shows = match &page.subject {
            Subject::PullRequest { source, number } => {
                pane.repository == source.worktree && pane.review.answers_for(*number)
            }
            Subject::Note(note) => pane.note.as_ref() == Some(note),
        };
        shows.then_some(page)
    }

    /// The pull request pane `card` is, while the strip on screen holds it.
    fn page_pane(&self, card: CardId) -> Option<&PullRequestPane> {
        self.workspace.card(card)?;
        let going = self
            .workspace
            .pending_close()
            .is_some_and(|handoff| handoff.unmounting == card);
        match self.cards.get(&card) {
            Some(CardRuntime::PullRequests(pane)) if !going => Some(pane),
            _ => None,
        }
    }

    fn candidate_subject(&self, card: &CardRef) -> Option<Subject> {
        let item = self.work_ui.item(card)?;
        let Some(pull_request) = &item.pull_request else {
            return Some(Subject::Note(PageNote {
                title: item.label(),
                detail: "This work has no pull request yet.".to_owned(),
                link: None,
            }));
        };
        let unread = |detail: String| {
            Some(Subject::Note(PageNote {
                title: format!("{} #{}", pull_request.title, pull_request.number),
                detail,
                link: Url::parse(&pull_request.url).ok(),
            }))
        };
        let project = self
            .sidebar_model
            .projects
            .iter()
            .find(|project| project.repository == card.project);
        let Some(project) = project else {
            return unread(format!(
                "Open {} in this window to read its pull requests here.",
                item.project_name
            ));
        };
        if let Some(device) = self.project_elsewhere_device(project.id) {
            return unread(device_refusals::pull_request_elsewhere_notice(device));
        }
        let named = PullRequestKey::from_url(&pull_request.url)
            .ok()
            .map(|key| key.repository);
        let read = self.repository_load.read_repository(project.id).cloned();
        let repository = match (read, named) {
            (Some(read), Some(named)) if !read.same_repository(&named) => {
                return unread(format!(
                    "It is in {}/{}, and {} reads its pull requests from {}/{}.",
                    named.owner, named.name, project.name, read.owner, read.name
                ));
            }
            (Some(repository), _) | (None, Some(repository)) => repository,
            (None, None) => {
                return unread("This window can't tell which repository it is in.".to_owned());
            }
        };
        Some(Subject::PullRequest {
            source: ReviewSource {
                repository,
                worktree: card.project.clone(),
            },
            number: pull_request.number,
        })
    }

    /// The page's pane: the one it had, or else the pull request pane
    /// directly after the list, or else a new one there. After a restart
    /// that is the pane it had before.
    fn candidate_pane(&mut self, repository: &Path) -> Option<(CardId, Task<Message>)> {
        let held = self
            .candidate_page
            .as_ref()
            .map(|page| page.pane)
            .filter(|pane| self.page_pane(*pane).is_some());
        if let Some(pane) = held {
            return Some((pane, Task::none()));
        }
        let list = self.utility_card(&CardKind::Work)?;
        let beside = self
            .workspace
            .order()
            .skip_while(|card| *card != list)
            .nth(1)
            .filter(|card| self.page_pane(*card).is_some());
        if let Some(pane) = beside {
            return Some((pane, Task::none()));
        }
        let (pane, opened) = self.add_pull_requests_card_beside(repository.to_path_buf(), list);
        let room = self.make_room_beside(list, pane);
        Some((pane, Task::batch([opened, room])))
    }

    /// Halves the window between the list and the page opened after it, when
    /// they don't both fit and the window has room for two.
    fn make_room_beside(&mut self, list: CardId, page: CardId) -> Task<Message> {
        // The workspace shares the window among its own slots.
        if self.slots_shown() {
            return Task::none();
        }
        let viewport = self.workspace.viewport_width();
        let geometry = self.workspace.geometry();
        let fits = match (geometry.card(list), geometry.card(page)) {
            (Some(list), Some(page)) => page.end - list.start <= viewport,
            _ => true,
        };
        let Some(CardWidth::Fraction(half)) = self.workspace.fitted_width(2) else {
            return Task::none();
        };
        if fits || viewport < design::NARROW_WORKSPACE_WIDTH || half > 0.5 {
            return Task::none();
        }
        let mut tasks = Vec::with_capacity(2);
        for card in [list, page] {
            if let Some(state) = self.card_state_mut(card) {
                state.width_fraction = half;
            }
            if let Ok(update) = self
                .workspace
                .animate_card_width(card, CardWidth::Fraction(half))
            {
                tasks.push(self.apply_viewport(update, true, DurableChange::Content));
            }
        }
        Task::batch(tasks)
    }

    /// Turns `card`'s pane to `subject`, or says why it can't leave the
    /// review it is on.
    fn turn_page(
        &mut self,
        card: CardId,
        repository: &Path,
        subject: &Subject,
    ) -> Result<Task<Message>, String> {
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) else {
            return Ok(Task::none());
        };
        let stays = matches!(subject, Subject::PullRequest { number, .. }
            if pane.repository == repository && pane.review.answers_for(*number));
        if !stays {
            pane.review.leave()?;
        }
        pane.review.rest_until(Instant::now() + REST);
        if pane.repository != repository {
            self.point_pull_requests_card(card, repository.to_path_buf());
        }
        Ok(match subject {
            Subject::PullRequest { source, number } => {
                if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
                    pane.note = None;
                    pane.review.set_unavailable_reason(None);
                    pane.review.set_unavailable_link(None);
                }
                // A list names a pull request without its description, which
                // looking it up reads on its own, ahead of its files.
                let open = self
                    .sidebar_model
                    .projects
                    .iter()
                    .find(|project| project.repository == source.worktree)
                    .and_then(|project| self.pull_request_target(project.id, *number))
                    .filter(|target| target.pull_request.body.is_some())
                    .map_or(Action::OpenNumber(*number), Action::Open);
                Task::batch([
                    self.apply_pull_request_review(card, Action::SetSource(Some(source.clone()))),
                    self.apply_pull_request_review(card, open),
                    self.apply_pull_request_review(card, Action::ShowDescription(*number)),
                ])
            }
            Subject::Note(note) => {
                let source = self.ensure_pull_request_source(card);
                let closed = self.apply_pull_request_review(card, Action::Close);
                if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
                    pane.note = Some(note.clone());
                }
                Task::batch([source, closed])
            }
        })
    }
}

#[cfg(test)]
mod tests;
