//! The page beside the list of work: the pull request pane directly after
//! the Work pane, which shows whichever of the list's cards is selected.
//!
//! One pane in each strip serves every card, whatever its project. Moving the selection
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

/// A pull request pane the list opened as its page, saved with the window so
/// that the list turns the same one after a restart. The list has one in each
/// strip it was used in: a pane is filed in a channel or a worktree, which it
/// leaves only once the daemon has moved it, and the list goes wherever it is
/// asked for.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Page {
    pane: CardId,
    /// The pull request the list turned it to. Once another is open there the
    /// pane is the person's, and the list opens a page of its own again.
    number: Option<u64>,
    /// What of the list it shows, once this window has turned it.
    #[serde(skip)]
    shown: Option<Shown>,
}

impl Page {
    /// Whether what `pane` is on is still the list's doing, or nothing.
    fn holds(&self, pane: &PullRequestPane) -> bool {
        let opens = pane
            .pending_number
            .is_none_or(|number| self.number == Some(number));
        let shows = !pane.review.is_open()
            || self
                .number
                .is_some_and(|number| pane.review.answers_for(number));
        opens && shows
    }
}

#[derive(Debug, Clone)]
struct Shown {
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
            .filter(|(_, shown)| shown.card == card && shown.subject == subject)
            .map(|(pane, _)| pane);
        // Every slot of the workspace is taken: going into the pull request
        // opens it in the marked one, as opening it from elsewhere does.
        if enter
            && self.slots_shown()
            && self.slots_full()
            && self.list_page().is_none()
            && let Subject::PullRequest { source, number } = &subject
            && let Some(project) = self
                .project_here(&source.worktree)
                .map(|project| project.id)
        {
            return self.review_pull_request(project, *number, false);
        }
        let (pane, turned) = match shown {
            Some(pane) => (pane, Task::none()),
            None => match self.turn_candidate_page(Shown { card, subject }) {
                Ok(turned) => turned,
                Err(stayed) => return stayed,
            },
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

    /// Opens or turns the page for `next`, or gives what is left to do where
    /// it can't, which the window has said.
    fn turn_candidate_page(
        &mut self,
        next: Shown,
    ) -> Result<(CardId, Task<Message>), Task<Message>> {
        let project = next.card.project.clone();
        self.forget_closed_pages();
        let Some((pane, opened)) = self.candidate_pane(&project) else {
            return Err(Task::none());
        };
        let turned = match self.turn_page(pane, &project, &next.subject) {
            Ok(turned) => turned,
            // The review it is on has something it can't leave yet, which
            // the pane says where it may not be looked at.
            Err(reason) => {
                self.status = Some(TransientNotice::warning(reason).answering_gesture());
                return Err(opened);
            }
        };
        self.candidate_pages.retain(|page| page.pane != pane);
        self.candidate_pages.push(Page {
            pane,
            number: match &next.subject {
                Subject::PullRequest { number, .. } => Some(*number),
                Subject::Note(_) => None,
            },
            shown: Some(next),
        });
        let saved = self.save_window_view_soon();
        Ok((pane, Task::batch([opened, turned, saved])))
    }

    /// Looks again at a card the page has no pull request for: one may have
    /// been opened since, or its project here.
    pub(super) fn refresh_candidate_note(&mut self) -> Task<Message> {
        let Some((_, shown)) = self.shown_page() else {
            return Task::none();
        };
        if !matches!(shown.subject, Subject::Note(_)) {
            return Task::none();
        }
        let card = shown.card.clone();
        match self.candidate_subject(&card) {
            Some(subject) if subject != shown.subject => {
                match self.turn_candidate_page(Shown { card, subject }) {
                    Ok((_, turned)) => turned,
                    Err(stayed) => stayed,
                }
            }
            _ => Task::none(),
        }
    }

    /// The card the page beside the list shows: none before the first, once
    /// its pane is closed, or once the person opens something else in it.
    pub(super) fn shown_candidate(&self) -> Option<&CardRef> {
        self.shown_page().map(|(_, shown)| &shown.card)
    }

    /// The pane that is the list's page, while both are open and the list is
    /// what turned it to what it is on.
    pub(super) fn list_page(&self) -> Option<CardId> {
        self.page_on_screen().map(|(page, _)| page.pane)
    }

    /// Whether the list opened `card`, which stays about this computer's
    /// pull requests after the person takes it for something else.
    pub(super) fn opened_as_a_page(&self, card: CardId) -> bool {
        self.candidate_pages.iter().any(|page| page.pane == card)
    }

    /// Where a pane opened from the list goes after: its page, when the two
    /// are side by side, so that the page stays in view beside the list.
    pub(super) fn page_directly_after(&self, list: CardId) -> Option<CardId> {
        let page = self.list_page()?;
        let mut order = self.workspace.order();
        (order.any(|card| card == list)
            && self.utility_card(&CardKind::Work) == Some(list)
            && order.next() == Some(page))
        .then_some(page)
    }

    /// Where the list goes in the strip on screen, which has its page from
    /// before: directly before it. Anywhere else its rows could turn a page
    /// out of view.
    pub(super) fn list_insertion_indices(&self) -> Option<(usize, usize)> {
        let (page, _) = self.held_page()?;
        Some((
            self.workspace.order().position(|card| card == page.pane)?,
            self.durable
                .cards
                .iter()
                .position(|card| card.id == page.pane)?,
        ))
    }

    fn page_on_screen(&self) -> Option<(&Page, &PullRequestPane)> {
        self.utility_card(&CardKind::Work)?;
        self.held_page()
    }

    fn held_page(&self) -> Option<(&Page, &PullRequestPane)> {
        // The one turned last, where the person has handed another back.
        self.candidate_pages.iter().rev().find_map(|page| {
            let pane = self.page_pane(page.pane)?;
            page.holds(pane).then_some((page, pane))
        })
    }

    fn shown_page(&self) -> Option<(CardId, &Shown)> {
        let (page, pane) = self.page_on_screen()?;
        let shown = page.shown.as_ref()?;
        let shows = match &shown.subject {
            Subject::PullRequest { source, number } => {
                pane.repository == source.worktree && pane.review.answers_for(*number)
            }
            Subject::Note(note) => pane.note.as_ref() == Some(note),
        };
        shows.then_some((page.pane, shown))
    }

    /// The page, where the workspace has given its slot to something else:
    /// it is still open, only not on screen.
    fn page_without_a_slot(&self) -> Option<CardId> {
        if !self.slots_shown() {
            return None;
        }
        let page = self.candidate_pages.iter().rev().find(|page| {
            self.is_open_page(page)
                && self.workspace.card(page.pane).is_none()
                && matches!(self.cards.get(&page.pane), Some(CardRuntime::PullRequests(pane))
                    if page.holds(pane))
        })?;
        Some(page.pane)
    }

    fn is_open_page(&self, page: &Page) -> bool {
        self.card_state(page.pane)
            .is_some_and(|state| state.existence.is_open())
    }

    fn forget_closed_pages(&mut self) {
        let mut pages = std::mem::take(&mut self.candidate_pages);
        pages.retain(|page| self.is_open_page(page));
        self.candidate_pages = pages;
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
        let Some(project) = self.project_here(&card.project) else {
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

    /// The project of this window at `repository`: this computer's, where
    /// another computer has one at the same path.
    fn project_here(&self, repository: &Path) -> Option<&SidebarProject> {
        let at = || {
            self.sidebar_model
                .projects
                .iter()
                .filter(|project| project.repository == repository)
        };
        at().find(|project| !self.project_elsewhere(project.id))
            .or_else(|| at().next())
    }

    /// The page's pane: the one this strip has, or else a new one directly
    /// after the list. None where the workspace has no slot left for it, which the
    /// window has said.
    fn candidate_pane(&mut self, repository: &Path) -> Option<(CardId, Task<Message>)> {
        if let Some(pane) = self.list_page() {
            return Some((pane, Task::none()));
        }
        let list = self.utility_card(&CardKind::Work)?;
        let without_a_slot = self.page_without_a_slot();
        if self.slots_shown() && self.refuse_another_slot() {
            return None;
        }
        if let Some(pane) = without_a_slot {
            return Some((pane, self.open_slot_after(pane, list)));
        }
        let (pane, opened) = self.add_pull_requests_card_beside(repository.to_path_buf(), list);
        self.candidate_pages.push(Page {
            pane,
            number: None,
            shown: None,
        });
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
        pane.turning = true;
        let saved = self.card_state(card).map(|state| state.kind.clone());
        if self.cards.get(&card).is_some_and(
            |runtime| matches!(runtime, CardRuntime::PullRequests(pane) if pane.repository != repository),
        ) {
            self.point_pull_requests_card(card, repository.to_path_buf());
        }
        let turned = match subject {
            Subject::PullRequest { source, number } => {
                if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
                    pane.note = None;
                    pane.review.set_unavailable_reason(None);
                    pane.review.set_unavailable_link(None);
                }
                // A list names a pull request without its description, which
                // looking it up reads on its own, ahead of its files.
                let open = self
                    .project_here(&source.worktree)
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
        };
        if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
            pane.turning = false;
        }
        // One save for the turn: a shared view holds the pane's kind, and
        // each step of it would otherwise be published.
        if let Some(state) = self.card_state_mut(card)
            && let CardKind::PullRequests(view) = &mut state.kind
        {
            view.selected_number = match subject {
                Subject::PullRequest { number, .. } => Some(*number),
                Subject::Note(_) => None,
            };
        }
        if self.card_state(card).map(|state| &state.kind) != saved.as_ref() {
            self.persist();
        }
        Ok(turned)
    }
}

#[cfg(test)]
pub(super) use tests::{going_through_the_list, listed_pull_request};
#[cfg(test)]
mod tests;
