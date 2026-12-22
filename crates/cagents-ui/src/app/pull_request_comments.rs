//! The comments kept with a pull request, as the application drives them:
//! reading and keeping them through the daemon, off the update thread, and
//! going from the field on through the list beside it.
use super::request_failure::{self, Activity};
use super::work_ui::transport;
use super::*;
use crate::candidates::items::{ItemRecord, ItemRequest};
use crate::pull_request_comments::{About, Action, Context, Drafts, Effect, Key, State as Pages};
use cosmic::app::Task;

/// How long a pull request stays on the page before its comments are read,
/// so that going past it reads nothing. What this window has of them shows
/// at once.
const REST: Duration = Duration::from_millis(150);

#[derive(Default)]
pub(super) struct State {
    pages: Pages,
    /// The page whose comments are about to be read.
    resting: Option<(CardId, Key)>,
}

impl State {
    pub(super) fn restored(view: Option<&WindowView>) -> Self {
        Self {
            pages: view
                .map(|view| Pages::restored(&view.comment_drafts))
                .unwrap_or_default(),
            resting: None,
        }
    }

    pub(super) fn drafts(&self) -> Drafts {
        self.pages.drafts()
    }
}

#[derive(Debug, Clone)]
pub(super) enum Event {
    /// Something was done on the page of a pane.
    Page { card: CardId, action: Action },
    /// The pull request on a pane has been there for a moment.
    Rested { card: CardId, page: Key },
    Answered {
        page: Key,
        result: Result<Option<Vec<ItemRecord>>, String>,
    },
}

impl Event {
    /// Whether a dialog over the window keeps it from running.
    pub(super) fn waits_for_dialogs(&self) -> bool {
        matches!(self, Self::Page { .. })
    }
}

/// The field of a pane's page.
pub(super) fn field_id(card: CardId) -> widget::Id {
    card_control_id(card, "comment")
}

impl Cagents {
    pub(super) fn update_pull_request_comments(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Page { card, action } => {
                let Some(about) = self.commented(card) else {
                    return Task::none();
                };
                let effects = self.comments.pages.update(&about, action, Instant::now());
                let mut tasks = Vec::with_capacity(effects.len() + 1);
                for effect in effects {
                    tasks.push(self.pull_request_comments_effect(card, &about, effect));
                }
                tasks.push(self.ask_for_comments(about.key()));
                Task::batch(tasks)
            }
            Event::Rested { card, page } => {
                if self.comments.resting.as_ref() == Some(&(card, page.clone())) {
                    self.comments.resting = None;
                }
                if self
                    .commented(card)
                    .is_some_and(|about| *about.key() == page)
                {
                    self.ask_for_comments(&page)
                } else {
                    Task::none()
                }
            }
            Event::Answered { page, result } => {
                if let Some(unkept) = self.comments.pages.answered(&page, result)
                    && !self.comments_on_screen(&page)
                {
                    self.status = Some(TransientNotice::failure(unkept.notice, unkept.error));
                }
                let next = self.ask_for_comments(&page);
                Task::batch([next, self.save_window_view_soon()])
            }
        }
    }

    fn pull_request_comments_effect(
        &mut self,
        card: CardId,
        about: &About,
        effect: Effect,
    ) -> Task<Message> {
        match effect {
            Effect::Walk(step) => self.walk_on_from_comment(card, about, step),
            Effect::Leave => match self.utility_card(&CardKind::Work) {
                Some(list) if self.comments_walk(card) => {
                    cosmic::task::message(Message::FocusCard(list))
                }
                _ => Task::none(),
            },
            Effect::Focus => {
                iced::widget::operation::focus(field_id(card)).map(cosmic::Action::App)
            }
            Effect::Save => self.save_window_view_soon(),
        }
    }

    /// Goes on in the list, whose next pull request takes the page's place
    /// and is ready for a comment too. At either end of the list the comment
    /// stays in the field.
    fn walk_on_from_comment(&mut self, card: CardId, about: &About, step: isize) -> Task<Message> {
        if !self.comments_walk(card) {
            return Task::none();
        }
        let before = self.shown_candidate().cloned();
        let walked = self.update_candidates_ui(crate::candidates_ui::Action::Walk(step));
        if self.shown_candidate() == before.as_ref() {
            return walked;
        }
        let mut tasks = vec![walked];
        if self.comments.pages.keep(about) {
            tasks.push(self.ask_for_comments(about.key()));
            tasks.push(self.save_window_view_soon());
        }
        if self.shows_comments(card) {
            tasks.push(iced::widget::operation::focus(field_id(card)).map(cosmic::Action::App));
        } else if let Some(list) = self.utility_card(&CardKind::Work) {
            tasks.push(cosmic::task::message(Message::FocusCard(list)));
        }
        Task::batch(tasks)
    }

    /// Whether the arrows go on through the list from `card`'s field.
    fn comments_walk(&self, card: CardId) -> bool {
        self.work_ui.shows_candidates() && self.list_page() == Some(card)
    }

    /// The pull request `card`'s comments are about.
    fn commented(&self, card: CardId) -> Option<About> {
        match self.cards.get(&card) {
            Some(CardRuntime::PullRequests(pane)) if pane.note.is_none() => pane.review.about(),
            _ => None,
        }
    }

    /// Whether `card` has the comments on it: with the description, and not
    /// with a file, which has its own.
    fn shows_comments(&self, card: CardId) -> bool {
        self.commented(card).is_some()
            && matches!(self.cards.get(&card), Some(CardRuntime::PullRequests(pane))
                if pane.review.target().is_none() || pane.review.shows_description())
    }

    /// The field of `card`, where that is what the keyboard goes to on it.
    pub(super) fn comment_focus(&self, card: CardId) -> Option<widget::Id> {
        (self.comments_walk(card) && self.shows_comments(card)).then(|| field_id(card))
    }

    /// The foot of `card`'s page.
    pub(super) fn pull_request_comments(&self, card: CardId) -> Option<Element<'_, Message>> {
        let about = self
            .shows_comments(card)
            .then(|| self.commented(card))
            .flatten()?;
        let comments = self.comments.pages.view(
            &about,
            Context {
                field: field_id(card),
                walks: self.comments_walk(card),
                modal_open: self.modal_is_open(),
            },
        );
        Some(comments.map(move |action| Message::PullRequestComments(Event::Page { card, action })))
    }

    /// Reads the comments of the pull request on `card` once it rests there,
    /// where this window doesn't have them as they are now.
    pub(super) fn rest_on_comments(&mut self, card: CardId) -> Task<Message> {
        let Some(about) = self.commented(card) else {
            return Task::none();
        };
        let resting = (card, about.key().clone());
        if !self.comments.pages.wants_read(&about)
            || self.comments.resting.as_ref() == Some(&resting)
        {
            return Task::none();
        }
        self.comments.resting = Some(resting);
        let page = about.key().clone();
        cosmic::task::future(async move {
            tokio::time::sleep(REST).await;
            Message::PullRequestComments(Event::Rested { card, page })
        })
    }

    /// The daemon says that what is kept with some work changed. A page out
    /// of view reads its comments when it comes back into it.
    pub(super) fn pull_request_comments_changed(&mut self) -> Task<Message> {
        self.comments.pages.changed();
        let shown: Vec<_> = self.comment_cards_on_screen().collect();
        Task::batch(
            shown
                .into_iter()
                .map(|card| self.rest_on_comments(card))
                .collect::<Vec<_>>(),
        )
    }

    /// A daemon can be asked again: it gets what an earlier one couldn't be
    /// told, from this window or before it was last closed.
    pub(super) fn pull_request_comments_reconnected(&mut self) -> Task<Message> {
        let unsent = self.comments.pages.reconnected();
        let mut tasks: Vec<_> = unsent
            .iter()
            .map(|page| self.ask_for_comments(page))
            .collect();
        tasks.push(self.pull_request_comments_changed());
        Task::batch(tasks)
    }

    fn comment_cards_on_screen(&self) -> impl Iterator<Item = CardId> + '_ {
        self.cards.iter().filter_map(|(card, runtime)| {
            (matches!(runtime, CardRuntime::PullRequests(_))
                && self.workspace.visibility(*card) == Some(VisibilityClass::Visible))
            .then_some(*card)
        })
    }

    fn comments_on_screen(&self, page: &Key) -> bool {
        self.comment_cards_on_screen().any(|card| {
            self.shows_comments(card)
                && self
                    .commented(card)
                    .is_some_and(|about| about.key() == page)
        })
    }

    /// Asks the daemon what `page` needs next, if it isn't answering that
    /// page already.
    fn ask_for_comments(&mut self, page: &Key) -> Task<Message> {
        let shown = self
            .comment_cards_on_screen()
            .filter_map(|card| self.commented(card))
            .find(|about| about.key() == page);
        let request = match &shown {
            Some(about) => self.comments.pages.read(about),
            None => self.comments.pages.write(page),
        };
        let Some(request) = request else {
            return Task::none();
        };
        let page = page.clone();
        let (may_start, purpose, activity) = if matches!(request, ItemRequest::Read { .. }) {
            (false, transport::Purpose::Read, Activity::ViewComments)
        } else {
            (true, transport::Purpose::Mutation, Activity::ChangeComments)
        };
        let context = transport::Context::capture();
        let scoped = context.is_scoped();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let mut client = context.connect_for(may_start, purpose, activity)?;
                client
                    .candidate_items(context.authority(), request)
                    .map_err(|error| request_failure::message(error, activity, scoped))
            })
            .await
            .unwrap_or_else(|error| Err(request_failure::Failure::of(activity, error).into_text()));
            Message::PullRequestComments(Event::Answered { page, result })
        })
    }
}

#[cfg(test)]
mod tests;
