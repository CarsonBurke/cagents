//! The Agents at once settings: reads how many agents may run and which hold
//! the places from the daemon while they are on screen, and sends it what the
//! person changes.

use super::work_ui::transport;
use super::*;
use crate::agent_execution::concurrency::{Change, Places};
use crate::live_read::{LiveRead, Ticket};
use crate::model::AgentId;
use cagents_ui_settings::{AgentPlaces, AgentPlacesAction};
use std::collections::VecDeque;

/// How often the places are read while they are on screen.
const POLL: Duration = Duration::from_secs(5);

pub(super) struct State {
    read: LiveRead,
    places: Option<Places>,
    /// The changes the daemon has not answered yet. The first is on its way
    /// and the rest follow one at a time, so the last choice is written last.
    changes: VecDeque<Change>,
    /// Why the last choice of a limit wasn't made.
    refused: Option<String>,
    /// The agent that wasn't closed, and why.
    unclosed: Option<(AgentId, String)>,
    all: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            read: LiveRead::new(POLL),
            places: None,
            changes: VecDeque::new(),
            refused: None,
            unclosed: None,
            all: false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    Asked(AgentPlacesAction),
    /// The next read fell due.
    Due,
    Loaded {
        ticket: Ticket,
        result: Result<Places, String>,
    },
    Changed(Result<Places, String>),
}

impl State {
    pub(super) fn owe(&mut self) {
        self.read.owe(Instant::now());
    }

    pub(super) fn shown(&self) -> AgentPlaces<'_> {
        AgentPlaces {
            places: self.places.as_ref(),
            chosen: self.places.as_ref().and_then(|places| {
                let mut limits = places.limits;
                let mut chosen = false;
                for change in &self.changes {
                    if let Change::Limits { per_caller, total } = *change {
                        limits.per_caller = per_caller.unwrap_or(limits.per_caller);
                        limits.total = total.unwrap_or(limits.total);
                        chosen = true;
                    }
                }
                chosen.then_some(limits)
            }),
            unread: self.read.error(),
            refused: self.refused.as_deref(),
            unclosed: self
                .unclosed
                .as_ref()
                .map(|(agent, error)| (*agent, error.as_str())),
            closing: self.changes.iter().find_map(|change| match change {
                Change::CloseInterrupted { agent, .. } => Some(*agent),
                Change::Limits { .. } => None,
            }),
            all: self.all,
        }
    }

    /// Takes `change`, which the settings show as made until it is answered,
    /// and returns it if it is to be sent now.
    fn begin(&mut self, change: Change) -> Option<Change> {
        match change {
            Change::Limits { .. } => self.refused = None,
            Change::CloseInterrupted { .. } => self.unclosed = None,
        }
        self.changes.push_back(change);
        // A read from before the change would show what it replaced.
        self.read.cancel();
        (self.changes.len() == 1).then_some(change)
    }

    /// The answer to the change on its way. Returns the one to send next.
    fn finish(&mut self, result: Result<Places, String>) -> Option<Change> {
        let change = self.changes.pop_front()?;
        match (result, change) {
            (Ok(places), change) => {
                self.places = Some(places);
                // Of an earlier choice, which this one replaced.
                if matches!(change, Change::Limits { .. }) {
                    self.refused = None;
                }
            }
            (Err(error), Change::Limits { .. }) => self.refused = Some(error),
            (Err(error), Change::CloseInterrupted { agent, .. }) => {
                self.unclosed = Some((agent, error));
            }
        }
        self.owe();
        self.changes.front().copied()
    }
}

impl Cagents {
    /// Whether Settings shows the places, on the page that has them or while
    /// a search may find them.
    pub(super) fn agent_places_on_screen(&self) -> bool {
        (self.settings_ui.category == SettingsCategory::NativeChat
            || !self.settings_ui.search.trim().is_empty())
            && self.durable.cards.iter().any(|card| {
                card.kind == CardKind::Settings
                    && card.existence.is_open()
                    && self.workspace.visibility(card.id) == Some(VisibilityClass::Visible)
            })
    }

    fn agent_places_watched(&self) -> bool {
        self.refresh_ui.watching() && !self.modal_is_open() && self.agent_places_on_screen()
    }

    pub(super) fn agent_places_subscription(&self) -> Subscription<Message> {
        if !self.agent_places_watched() {
            return Subscription::none();
        }
        super::live_panes::deadline(
            super::live_panes::LivePane::AgentPlaces,
            self.agent_places.read.next(),
        )
    }

    /// Reads the places when a read is due and nothing is being changed,
    /// whose answer brings them.
    pub(super) fn agent_places_caught_up(&mut self) -> Task<Message> {
        if !self.agent_places_watched() || !self.agent_places.changes.is_empty() {
            return Task::none();
        }
        self.agent_places
            .read
            .freshen(Instant::now())
            .map_or_else(Task::none, read)
    }

    pub(super) fn update_agent_places(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Due => self.agent_places_caught_up(),
            Action::Loaded { ticket, result } => {
                if let Some(places) = self
                    .agent_places
                    .read
                    .finish(ticket, Instant::now(), result)
                {
                    self.agent_places.places = Some(places);
                }
                Task::none()
            }
            Action::Changed(result) => match self.agent_places.finish(result) {
                Some(next) => send(next),
                None => self.agent_places_caught_up(),
            },
            Action::Asked(AgentPlacesAction::Limits { per_caller, total }) => {
                self.change_agent_places(Change::Limits { per_caller, total })
            }
            Action::Asked(AgentPlacesAction::Close(agent, run)) => {
                self.change_agent_places(Change::CloseInterrupted { agent, run })
            }
            Action::Asked(AgentPlacesAction::Open(session)) => {
                self.handle_chat_ui(chat_ui::Action::OpenSession(session.to_string()))
            }
            Action::Asked(AgentPlacesAction::ShowAll(all)) => {
                self.agent_places.all = all;
                Task::none()
            }
            Action::Asked(AgentPlacesAction::Retry) => {
                self.agent_places.read.retry().map_or_else(Task::none, read)
            }
        }
    }

    fn change_agent_places(&mut self, change: Change) -> Task<Message> {
        self.agent_places
            .begin(change)
            .map_or_else(Task::none, send)
    }
}

fn send(change: Change) -> Task<Message> {
    ask(
        Some(change),
        super::request_failure::Activity::ChangeAgentPlaces,
        Action::Changed,
    )
}

fn read(ticket: Ticket) -> Task<Message> {
    ask(
        None,
        super::request_failure::Activity::ViewAgents,
        move |result| Action::Loaded { ticket, result },
    )
}

fn ask(
    change: Option<Change>,
    activity: super::request_failure::Activity,
    answer: impl FnOnce(Result<Places, String>) -> Action + Send + 'static,
) -> Task<Message> {
    let context = transport::Context::capture();
    let scoped = context.is_scoped();
    let purpose = if change.is_some() {
        transport::Purpose::Mutation
    } else {
        transport::Purpose::Read
    };
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            let mut client = context.connect_for(false, purpose, activity)?;
            client
                .agent_places(change)
                .map_err(|error| super::request_failure::message(error, activity, scoped))?
                .ok_or_else(|| {
                    "The background service is older than this window. Restart it to see this."
                        .to_owned()
                })
        })
        .await
        .unwrap_or_else(|error| {
            Err(super::request_failure::Failure::of(activity, error).into_text())
        });
        Message::AgentPlaces(answer(result))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_execution::concurrency::Limits;

    fn places(total: usize) -> Places {
        Places {
            limits: Limits {
                per_caller: 8,
                total,
            },
            problem: None,
            holders: Vec::new(),
        }
    }

    #[test]
    fn choices_are_sent_one_at_a_time_and_show_until_the_last_is_answered() {
        let total = |total| Change::Limits {
            per_caller: None,
            total: Some(total),
        };
        let mut state = State {
            places: Some(places(32)),
            ..State::default()
        };
        assert_eq!(state.begin(total(16)), Some(total(16)));
        assert_eq!(state.begin(total(64)), None);
        assert_eq!(state.shown().chosen, Some(places(64).limits));
        assert_eq!(state.finish(Ok(places(16))), Some(total(64)));
        assert_eq!(state.shown().chosen, Some(places(64).limits));
        assert_eq!(
            state.finish(Err("The agent limits could not be saved".into())),
            None
        );
        let shown = state.shown();
        assert_eq!(shown.chosen, None);
        assert_eq!(shown.places, Some(&places(16)));
        assert!(shown.refused.is_some());
        assert!(
            state.read.due(Instant::now()),
            "what holds now is read again"
        );

        // An earlier choice that failed is not told of a later one made.
        state.begin(total(48));
        state.begin(total(24));
        state.finish(Err("The agent limits could not be saved".into()));
        assert!(state.shown().refused.is_some());
        state.finish(Ok(places(24)));
        assert_eq!(state.shown().refused, None);
    }

    #[test]
    fn places_are_read_only_while_settings_shows_them() {
        let (mut app, _) =
            super::super::live_panes::tests::open_work_on(crate::work_ui::Layout::Agents);
        drop(app.open_utility_card(CardKind::Settings));
        let card = app
            .durable
            .cards
            .iter()
            .find(|card| card.kind == CardKind::Settings)
            .unwrap()
            .id;
        app.set_presence(card, Exposure::Visible, Residency::Hot);
        app.settings_ui.category = SettingsCategory::Appearance;
        drop(app.agent_places_caught_up());
        assert!(!app.agent_places.read.reading());
        app.settings_ui.category = SettingsCategory::NativeChat;
        drop(app.agent_places_caught_up());
        assert!(app.agent_places.read.reading());
    }
}
