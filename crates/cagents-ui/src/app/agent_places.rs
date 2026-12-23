//! The Agents at once settings: reads how many agents may run and which hold
//! the places from the daemon while they are on screen, and sends it what the
//! person changes.

use super::work_ui::transport;
use super::*;
use crate::agent_execution::concurrency::{Change, Limits, Places};
use crate::live_read::{LiveRead, Ticket};
use cagents_ui_settings::{AgentPlaces, AgentPlacesAction};

/// How often the places are read while they are on screen.
const POLL: Duration = Duration::from_secs(5);

pub(super) struct State {
    read: LiveRead,
    places: Option<Places>,
    /// The change the daemon has not answered yet, and its number: an answer
    /// to an earlier one says nothing of the last.
    change: Option<(u64, Change)>,
    changes: u64,
    refused: Option<String>,
    all: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            read: LiveRead::new(POLL),
            places: None,
            change: None,
            changes: 0,
            refused: None,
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
    Changed {
        change: u64,
        result: Result<Places, String>,
    },
}

impl State {
    pub(super) fn owe(&mut self) {
        self.read.owe(Instant::now());
    }

    pub(super) fn shown(&self) -> AgentPlaces<'_> {
        AgentPlaces {
            places: self.places.as_ref(),
            chosen: match self.change {
                Some((_, Change::Limits(limits))) => Some(limits),
                _ => None,
            },
            unread: self.read.error(),
            refused: self.refused.as_deref(),
            closing: match self.change {
                Some((_, Change::CloseInterrupted { agent, .. })) => Some(agent),
                _ => None,
            },
            all: self.all,
        }
    }

    /// Numbers `change`, which the settings show as made until it is answered.
    fn begin(&mut self, change: Change) -> u64 {
        self.changes += 1;
        self.change = Some((self.changes, change));
        self.refused = None;
        // A read from before the change would show what it replaced.
        self.read.cancel();
        self.changes
    }

    fn finish(&mut self, change: u64, result: Result<Places, String>) {
        if self.change.is_none_or(|(waiting, _)| waiting != change) {
            return;
        }
        self.change = None;
        match result {
            Ok(places) => self.places = Some(places),
            Err(error) => self.refused = Some(error),
        }
        self.owe();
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
        if !self.agent_places_watched() || self.agent_places.change.is_some() {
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
            Action::Changed { change, result } => {
                self.agent_places.finish(change, result);
                self.agent_places_caught_up()
            }
            Action::Asked(AgentPlacesAction::Limits(limits)) => {
                self.change_agent_places(Change::Limits(limits))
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
        let number = self.agent_places.begin(change);
        ask(
            Some(change),
            super::request_failure::Activity::ChangeAgentPlaces,
            move |result| Action::Changed {
                change: number,
                result,
            },
        )
    }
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
    fn the_last_choice_shows_until_its_own_answer() {
        let mut state = State::default();
        state.places = Some(places(32));
        let first = state.begin(Change::Limits(places(16).limits));
        let last = state.begin(Change::Limits(places(64).limits));
        state.finish(first, Ok(places(16)));
        assert_eq!(state.shown().chosen, Some(places(64).limits));
        state.finish(last, Err("The agent limits could not be saved".into()));
        let shown = state.shown();
        assert_eq!(shown.chosen, None);
        assert_eq!(shown.places, Some(&places(32)));
        assert!(shown.refused.is_some());
        assert!(
            state.read.due(Instant::now()),
            "what holds now is read again"
        );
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
