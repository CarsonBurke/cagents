//! The Work pane's Agents view: reads the daemon's sessions off the UI thread,
//! adds what this window knows of the ones it has open, and opens the one
//! chosen.
use std::time::{SystemTime, UNIX_EPOCH};

use super::work_ui::transport;
use super::*;
use crate::agent_execution::{
    Operation, Reply,
    directory::{Listed, Listing, Scope, Sessions},
};
use crate::{
    agents_ui::{Action, Chat, Effect, Pane, PullRequest, Read, Window},
    chat::latest::Mark,
    workspace_model::is_unnamed_chat,
};

impl Cagents {
    /// Reads the daemon's session directory again when it falls due, while
    /// the Agents view is on screen in a window someone can see: every few
    /// seconds while reads succeed, and less often while they fail. Hidden
    /// views and windows pay nothing.
    pub(super) fn agents_subscription(&self) -> Subscription<Message> {
        if !self.agents_watched() {
            return Subscription::none();
        }
        super::live_panes::deadline(super::live_panes::LivePane::Agents, self.agents_ui.due_at())
    }

    /// Whether the Agents view is on screen in a window someone can see,
    /// with nothing over it.
    pub(super) fn agents_watched(&self) -> bool {
        self.refresh_ui.watching()
            && !self.modal_is_open()
            && self.work_ui.shows_agents()
            && self.work_pane_visible()
    }

    /// Reads the directory when a read is due, as the view comes back in
    /// front of the reader or its schedule falls due.
    pub(super) fn agents_caught_up(&mut self) -> Task<Message> {
        if !self.agents_watched() {
            return Task::none();
        }
        self.agents_ui
            .freshen()
            .map_or_else(Task::none, |ticket| self.fetch_agents(ticket))
    }

    fn fetch_agents(&self, ticket: crate::live_read::Ticket) -> Task<Message> {
        fetch_agents(ticket, self.agents_ui.mark())
    }

    /// Hands the view what this window calls its panes and channels, which
    /// panes hold unread news and what their stopped chats left unfinished,
    /// while it is on screen: a row says what its tab does.
    pub(super) fn sync_agents_panes(&mut self) {
        if !self.work_ui.shows_agents() || !self.work_pane_visible() {
            return;
        }
        let window = self.agents_window();
        self.agents_ui.set_window(window);
        let projects = &self.sidebar_model.projects;
        self.agents_ui.set_pull_requests(
            crate::sidebar::SharedRevisioned::revision(projects),
            || {
                projects
                    .iter()
                    .flat_map(|project| &project.worktrees)
                    .filter_map(|worktree| {
                        let row = worktree.pull_request()?;
                        let pull_request = PullRequest {
                            number: row.number,
                            state: row.shown_state(),
                        };
                        Some((worktree.path.clone(), pull_request))
                    })
                    .collect()
            },
        );
    }

    /// The daemon titles a chat its provider has not named after its channel,
    /// so an agent started by another would read as the one it helps. Its tab
    /// says what it was started as, and a renamed channel's first chat has the
    /// channel's name there.
    pub(super) fn agents_window(&self) -> Window {
        let mut channels_of = HashMap::new();
        let mut titled_channels = HashMap::new();
        for channel in &self.durable.channels {
            for card in &channel.cards {
                channels_of.entry(*card).or_insert(channel);
                if !channel.title.is_empty() {
                    titled_channels.entry(*card).or_insert(channel);
                }
            }
        }
        let now = now_ms();
        let panes = self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .filter_map(|card| {
                let session = notification_ui::card_session(card)?;
                let named = self.given_pane_name(card.id).is_some()
                    || self.managed_agent_title(card).is_some();
                let titled = match &card.kind {
                    CardKind::Chat(chat) => {
                        Some(named || !is_unnamed_chat(&card.title, chat.launch.provider))
                    }
                    _ => None,
                };
                let untitled = titled == Some(false);
                let pane = Pane {
                    name: titled.unwrap_or(named).then(|| {
                        self.card_display_title_in_channel(card, || {
                            self.leading_channel(card, titled_channels.get(&card.id).copied())
                        })
                        .to_owned()
                    }),
                    untitled,
                    unread: self.sidebar_state.has_card_update(card.id),
                    stopped: self.notification_ui.unfinished.fact(card).cloned(),
                    chat: self.begun_chat(
                        card,
                        channels_of.get(&card.id).copied(),
                        titled_channels.get(&card.id).copied(),
                    ),
                    pull_request: self.pull_request_memory.worked_on(session, now),
                };
                (pane != Pane::default()).then_some((session, pane))
            })
            .collect();
        let channels = self
            .durable
            .channels
            .iter()
            .filter(|channel| !channel.title.is_empty())
            .map(|channel| (channel.id, channel.title.clone()))
            .collect();
        Window {
            panes,
            channels,
            settled: self.notification_ui.unfinished.settled().clone(),
        }
    }

    /// The chat `card` shows, unless its first message is still to be sent.
    fn begun_chat(
        &self,
        card: &CardState,
        channel: Option<&crate::model::ProjectChannel>,
        titled: Option<&crate::model::ProjectChannel>,
    ) -> Option<Chat> {
        let CardKind::Chat(session) = &card.kind else {
            return None;
        };
        session.launch.session_id.as_ref()?;
        Some(Chat {
            provider: session.launch.provider,
            title: self
                .card_own_title_in_channel(card, || self.leading_channel(card, titled))
                .to_owned(),
            project: channel
                .and_then(|channel| self.sidebar_model.project(channel.project_id))
                .map(|project| project.name.clone()),
        })
    }

    /// Triggers an immediate refresh when the Agents view comes on screen.
    pub(super) fn agents_shown(&mut self) -> Task<Message> {
        self.agents_ui
            .offer_candidates(self.work_ui.offers_candidates());
        self.agents_ui
            .begin_fetch()
            .map_or_else(Task::none, |ticket| self.fetch_agents(ticket))
    }

    /// Opens the Work pane on the Agents view.
    pub(super) fn open_agents(&mut self) -> Task<Message> {
        let layout = self.update_work_ui(crate::work_ui::Action::Layout(
            crate::work_ui::Layout::Agents,
        ));
        let opened = self.open_utility_card(CardKind::Work);
        let fetched = self.agents_shown();
        Task::batch([layout, opened, fetched])
    }

    pub(super) fn update_agents_ui(&mut self, action: Action) -> Task<Message> {
        if matches!(action, Action::Due) {
            return self.agents_caught_up();
        }
        if matches!(action, Action::Loaded { .. }) {
            self.sync_agents_panes();
        }
        let Some(effect) = self.agents_ui.update(action) else {
            return Task::none();
        };
        match effect {
            Effect::Open => self.open_agents(),
            Effect::Focus(control) => {
                iced::widget::operation::focus(control).map(cosmic::Action::App)
            }
            Effect::Layout(layout) => self.update_work_ui(crate::work_ui::Action::Layout(layout)),
            Effect::Fetch(ticket) => self.fetch_agents(ticket),
            Effect::FocusSession(session) => {
                self.handle_chat_ui(chat_ui::Action::OpenSession(session.to_string()))
            }
        }
    }
}

fn fetch_agents(ticket: crate::live_read::Ticket, since: Option<Mark>) -> Task<Message> {
    let context = transport::Context::capture();
    let scoped = context.is_scoped();
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            // A read never starts a daemon: with none, there are no agents
            // to show, and the view says so until one answers again.
            let mut client = context.connect_for(
                false,
                transport::Purpose::Read,
                super::request_failure::Activity::ViewAgents,
            )?;
            let sessions = read_sessions(&mut client, context.authority()).map_err(|error| {
                super::request_failure::message(
                    error,
                    super::request_failure::Activity::ViewAgents,
                    scoped,
                )
            })?;
            let latest = match client.chat_latest(since) {
                Ok(latest) => latest,
                // The rows read without the words, so a daemon that refuses
                // them still lists its agents.
                Err(error @ crate::control::ControlError::Remote { .. }) => {
                    tracing::debug!(%error, "the background service did not say what its agents were asked");
                    None
                }
                Err(error) => {
                    return Err(super::request_failure::message(
                        error,
                        super::request_failure::Activity::ViewAgents,
                        scoped,
                    ));
                }
            };
            Ok(Box::new(Read {
                sessions,
                latest,
                now_ms: now_ms(),
            }))
        })
        .await
        .unwrap_or_else(|error| {
            Err(super::request_failure::Failure::of(
                super::request_failure::Activity::ViewAgents,
                error,
            )
            .into_text())
        });
        Message::AgentsUi(Action::Loaded { ticket, result })
    })
}

fn read_sessions(
    client: &mut crate::control::ControlClient,
    authority: crate::agent_execution::Authority,
) -> Result<Sessions, crate::control::ControlError> {
    if let Some(reply) =
        client.session_listing(authority.clone(), Listed::Scope(Scope::All), true)?
        && let Listing::Sessions(listing) = reply.listing
    {
        return Ok(listing.context.into_sessions());
    }
    match client.agent(authority, Operation::SessionsWithPlacement(Scope::All))? {
        Reply::SessionsWithPlacement(listing) => Ok(listing.context.into_sessions()),
        _ => Ok(Sessions {
            scope: Scope::All,
            caller: None,
            sessions: Vec::new(),
        }),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_millis().min(u64::MAX as u128) as u64
        })
}

#[cfg(test)]
mod tests {
    use super::super::live_panes::tests::open_work_on;
    use super::super::tests::KeyPress;
    use super::*;
    use crate::work_ui::Layout;

    /// Escape is the view's own only while it has a search to clear.
    fn searching(app: &Cagents) -> bool {
        let escape = KeyPress::named(keyboard::key::Named::Escape).event();
        app.agents_ui.key(&escape).is_some()
    }

    fn send(app: &mut Cagents, event: keyboard::Event, captured: bool) {
        drop(app.update(Message::KeyEvent { event, captured }));
    }

    #[test]
    fn a_row_is_called_what_its_tab_is() {
        use crate::model::{ChannelId, ChannelTitleSource, ProjectChannel, ProjectId};
        let provider = crate::agent::Provider::Codex;
        let mut app = super::super::tests::context_inspector_test_app(false);
        let mut chat =
            || super::super::chat_ui::tests::live_chat_for_provider(&mut app, provider, None);
        let (first, second, unnamed) = (chat(), chat(), chat());
        for (card, title) in [
            (first, "Rank results"),
            (second, "Count tokens"),
            (unnamed, provider.chat_title()),
        ] {
            app.card_state_mut(card).unwrap().title = title.into();
        }
        let channel = ChannelId::new();
        Arc::make_mut(&mut app.durable).channels = vec![ProjectChannel {
            id: channel,
            project_id: ProjectId::new(),
            title: "Search chores".into(),
            title_source: ChannelTitleSource::Manual,
            ordinal: 0,
            shared: true,
            cards: vec![first, second, unnamed],
            focused: Some(first),
            checkout: None,
        }];
        let window = app.agents_window();
        let pane = |card| {
            let session = notification_ui::card_session(app.card_state(card).unwrap()).unwrap();
            window.panes[&session].clone()
        };
        let named = |card| {
            let name = pane(card).name.unwrap();
            assert_eq!(
                name,
                app.card_display_title(app.card_state(card).unwrap()),
                "its tab says the same"
            );
            name
        };
        // The first chat of a channel the person renamed has its name.
        assert_eq!(named(first), "Search chores");
        assert_eq!(named(second), "Count tokens");
        // The listing calls this one what its channel is.
        assert!(pane(unnamed).untitled && pane(unnamed).name.is_none());
        assert_eq!(window.channels[&channel], "Search chores");
    }

    #[test]
    fn typing_searches_the_agents_only_where_the_view_has_the_keyboard() {
        let letter = || {
            let mut event = KeyPress::character("r").event();
            if let keyboard::Event::KeyPressed { text, .. } = &mut event {
                *text = Some("r".into());
            }
            event
        };

        let (mut app, _) = open_work_on(Layout::Agents);
        send(&mut app, letter(), true);
        assert!(!searching(&app), "a field took the letter");
        send(&mut app, letter(), false);
        assert!(searching(&app));
        send(
            &mut app,
            KeyPress::named(keyboard::key::Named::Escape).event(),
            false,
        );
        assert!(!searching(&app));

        let (mut app, _) = open_work_on(Layout::Board);
        send(&mut app, letter(), false);
        assert!(!searching(&app), "another view of the pane is on screen");
    }
}
