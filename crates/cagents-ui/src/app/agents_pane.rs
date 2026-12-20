//! The Work pane's Agents view: reads live multi-agent sessions from the daemon
//! off the UI thread and focuses any clicked session or pending approval.
use std::time::{SystemTime, UNIX_EPOCH};

use super::work_ui::transport;
use super::*;
use crate::agent_execution::{
    Operation, Reply,
    directory::{Listed, Listing, Scope, Sessions},
};
use crate::agents_ui::{Action, Effect, SessionUsage};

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
            .map_or_else(Task::none, fetch_agents)
    }

    /// Snapshots live token and spend figures from open chat panes so the
    /// Agents view rolls up provider-reported and API-equivalent spend by
    /// session, project, worktree, and channel with no extra daemon RPCs.
    fn sync_agents_session_usage(&mut self) {
        let mut usage_map = HashMap::new();
        for runtime in self.cards.values() {
            if let CardRuntime::Chat(runtime) = runtime {
                let usage = runtime.usage();
                if usage.input_tokens > 0
                    || usage.output_tokens > 0
                    || usage.cost_microusd.is_some()
                    || usage.cost_estimate.is_some()
                {
                    usage_map.insert(
                        runtime.session.id,
                        SessionUsage {
                            input_tokens: usage.input_tokens,
                            output_tokens: usage.output_tokens,
                            cost_microusd: usage.cost_microusd,
                            cost_estimate: usage.cost_estimate,
                        },
                    );
                }
            }
        }
        self.agents_ui.set_session_usage(usage_map);
    }

    /// Triggers an immediate refresh when the Agents view comes on screen.
    pub(super) fn agents_shown(&mut self) -> Task<Message> {
        self.agents_ui
            .offer_candidates(self.work_ui.offers_candidates());
        self.sync_agents_session_usage();
        self.agents_ui
            .begin_fetch()
            .map_or_else(Task::none, fetch_agents)
    }

    /// Opens the Work pane directly on the Agents topology & rollups view.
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
        if matches!(action, Action::Loaded { .. } | Action::Refresh) {
            self.sync_agents_session_usage();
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
            Effect::Fetch(ticket) => fetch_agents(ticket),
            Effect::FocusSession(session) => {
                self.handle_chat_ui(chat_ui::Action::OpenSession(session.to_string()))
            }
        }
    }
}

fn fetch_agents(ticket: crate::live_read::Ticket) -> Task<Message> {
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
            Ok(Box::new((sessions, now_ms())))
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
