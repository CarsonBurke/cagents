//! The Work pane's Agents view: reads live multi-agent sessions from the daemon
//! off the UI thread and focuses any clicked session or pending approval.
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::work_ui::transport;
use super::*;
use crate::agent_execution::{
    Operation, Reply,
    directory::{Listed, Listing, Scope, Sessions},
};
use crate::agents_ui::{Action, Effect, SessionUsage};

/// How often the live agent directory is refreshed while on screen.
const POLL_INTERVAL: Duration = Duration::from_secs(3);

impl Cagents {
    /// Polls the daemon's session directory while the Agents view is visible in
    /// the focused window. Hidden or unfocused windows pay zero overhead.
    pub(super) fn agents_subscription(&self) -> Subscription<Message> {
        let visible = self.durable.cards.iter().any(|card| {
            card.kind == CardKind::Work
                && card.existence.is_open()
                && self.workspace.visibility(card.id) == Some(VisibilityClass::Visible)
        });
        if !self.refresh_ui.watching() || !visible || !self.work_ui.shows_agents() {
            return Subscription::none();
        }
        cosmic::iced::time::every(POLL_INTERVAL).map(|_| Message::AgentsUi(Action::Refresh))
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
        match self.agents_ui.begin_fetch() {
            Some(ticket) => fetch_agents(ticket),
            None => Task::none(),
        }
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

fn fetch_agents(ticket: u64) -> Task<Message> {
    let context = transport::Context::capture();
    let scoped = context.is_scoped();
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            let mut client = context.connect(true, transport::Purpose::Read)?;
            let sessions = read_sessions(&mut client, context.authority()).map_err(|error| {
                super::request_failure::message(
                    error,
                    super::request_failure::Activity::ViewWork,
                    scoped,
                )
            })?;
            Ok(Box::new((sessions, now_ms())))
        })
        .await
        .unwrap_or_else(|error| Err(error.to_string()));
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
