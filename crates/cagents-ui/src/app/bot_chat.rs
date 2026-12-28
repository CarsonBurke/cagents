//! Where a bot chosen in the sidebar opens: its latest chat, wherever that is
//! and even if it was closed or has ended, or else its own page.

use super::{
    automation_ui::{open_run_on_client, transport},
    steward_ui::{OpenedRun, RunChatLookup, find_run_chat, seen_with_run},
    *,
};
use crate::automations::{Firing, Request, Response};
use uuid::Uuid;

/// The newest runs looked through for one whose chat can still be opened.
const RUNS: usize = 10;

/// What came of looking for a bot's latest chat.
#[derive(Debug, Clone)]
pub struct Found {
    bot: Uuid,
    /// The view the person was in when they asked.
    generation: u64,
    result: Result<Option<OpenedRun>, String>,
}

/// The runs that had a chat of their own, newest first and each chat once.
fn runs_with_chats(firings: Vec<Firing>) -> impl Iterator<Item = (Firing, CardId)> {
    let mut seen = HashSet::new();
    firings.into_iter().filter_map(move |firing| {
        let agent = firing.agent?;
        seen.insert(agent)
            .then(|| (firing, CardId::from_uuid(agent.as_uuid())))
    })
}

fn latest_chat(
    store: Option<&crate::persistence::StateStore>,
    context: transport::Context,
    bot: Uuid,
    opens_writable_pane: bool,
) -> Result<Option<RunChatLookup>, String> {
    let history = Request::History {
        id: Some(bot),
        before: None,
        limit: RUNS,
    };
    let (response, ..) = open_run_on_client(context.clone(), history, false, false)?;
    let Response::History(page) = response else {
        return Err("The background service sent an unexpected answer.".to_owned());
    };
    for (firing, card) in runs_with_chats(page.firings) {
        let found = find_run_chat(
            store,
            context.clone(),
            card,
            firing.id,
            opens_writable_pane,
            !firing.state.is_active(),
        )?;
        if !matches!(found.0, OpenedRun::Unavailable(_)) {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

impl Cagents {
    /// Opens a bot chosen in the sidebar: its latest chat, or else its page.
    pub(super) fn open_bot(&mut self, id: Uuid) -> Task<Message> {
        if self.workspace.pending_close().is_some() {
            return Task::none();
        }
        let load_inspector = self.ensure_bot_loaded(id);
        let open = if self.bot_chats_are_known(id) {
            self.open_known_bot_chat(id)
        } else {
            None
        };
        let open = match open {
            Some(open) => open,
            None if self.bot_has_run(id) => self.find_bot_chat(id),
            None => self.open_automation(id),
        };
        self.sync_sidebar_bots();
        Task::batch([open, load_inspector])
    }

    /// Whether the newest chat this window knows of is the bot's latest: it
    /// keeps to one, or is at work in it. The rest start each run in a new
    /// one, which this window may never have shown.
    fn bot_chats_are_known(&self, id: Uuid) -> bool {
        self.bot_row(id).is_none_or(|row| {
            row.reuse_agent.is_some() || row.active_firing.is_some() || row.last_state.is_none()
        })
    }

    fn bot_has_run(&self, id: Uuid) -> bool {
        self.bot_row(id)
            .is_some_and(|row| row.last_state.is_some() || row.active_firing.is_some())
    }

    fn bot_row(&self, id: Uuid) -> Option<&crate::automations::Summary> {
        self.automation_ui
            .summaries()
            .iter()
            .find(|row| row.id == id)
    }

    /// Looks through the bot's newest runs for a chat to open.
    pub(super) fn find_bot_chat(&mut self, bot: Uuid) -> Task<Message> {
        self.bot_chat_sought = Some(bot);
        let generation = self.workspace_view_generation;
        let store = self.session.as_ref().map(SessionRuntime::operation_store);
        let context = transport::Context::capture();
        let opens_writable_pane = !self.workspace_write_held();
        iced::Task::future(async move {
            tokio::task::spawn_blocking(move || {
                latest_chat(store.as_deref(), context, bot, opens_writable_pane)
            })
            .await
            .unwrap_or_else(|error| {
                let activity = request_failure::Activity::ViewAutomations;
                Err(request_failure::Failure::of(activity, error).into_text())
            })
        })
        .then(move |looked| {
            let (seen, result) = match looked {
                Ok(Some((opened, labels, model))) => {
                    (seen_with_run(labels, model), Ok(Some(opened)))
                }
                Ok(None) => (Task::none(), Ok(None)),
                Err(error) => (Task::none(), Err(error)),
            };
            seen.chain(cosmic::task::message(Message::BotChatFound(Found {
                bot,
                generation,
                result,
            })))
        })
    }

    /// Opens what was found, unless the person has gone on elsewhere.
    pub(super) fn bot_chat_found(&mut self, found: Found) -> Task<Message> {
        let Found {
            bot,
            generation,
            result,
        } = found;
        if self.bot_chat_sought != Some(bot) {
            return Task::none();
        }
        self.bot_chat_sought = None;
        if generation != self.workspace_view_generation
            || self.workspace.pending_close().is_some()
            || self.workspace_inputs_blocked()
            || self.navigation_completion_blocked()
        {
            return Task::none();
        }
        let open = match result {
            Ok(Some(opened)) => {
                let card = match &opened {
                    OpenedRun::Saved(entry) => Some(entry.card),
                    OpenedRun::Run { agent, .. } => Some(CardId::from_uuid(agent.id.as_uuid())),
                    OpenedRun::Unavailable(_) => None,
                };
                // One that is open here is gone to, wherever it is.
                card.and_then(|card| self.reveal_bot_card(bot, card))
                    .unwrap_or_else(|| self.show_opened_run(opened))
            }
            Ok(None) | Err(_) => self
                .open_known_bot_chat(bot)
                .unwrap_or_else(|| self.open_automation(bot)),
        };
        self.sync_sidebar_bots();
        open
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chat_several_runs_shared_is_looked_for_once_from_the_newest() {
        use crate::automation_ui::test_support::{automation, firing};
        let mut firing = firing(&automation());
        let mut with = |agent| {
            firing.id = Uuid::new_v4();
            firing.agent = agent;
            firing.clone()
        };
        let [newest, older] = [(); 2].map(|()| crate::model::AgentId::new());
        let firings = vec![
            with(None),
            with(Some(newest)),
            with(Some(newest)),
            with(Some(older)),
        ];
        let expected = [
            (firings[1].id, CardId::from_uuid(newest.as_uuid())),
            (firings[3].id, CardId::from_uuid(older.as_uuid())),
        ];
        let found: Vec<_> = runs_with_chats(firings)
            .map(|(firing, card)| (firing.id, card))
            .collect();
        assert_eq!(found, expected);
    }

    #[test]
    fn a_bot_whose_chats_are_gone_opens_its_page_unless_the_person_moved_on() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let bot = Uuid::new_v4();
        let gone = |app: &Cagents| Found {
            bot,
            generation: app.workspace_view_generation,
            result: Ok(None),
        };
        drop(app.find_bot_chat(bot));
        let stale = Found {
            generation: app.workspace_view_generation.wrapping_sub(1),
            ..gone(&app)
        };
        drop(app.bot_chat_found(stale));
        assert!(app.utility_card(&CardKind::Automations).is_none());

        let unasked = gone(&app);
        drop(app.bot_chat_found(unasked));
        assert!(app.utility_card(&CardKind::Automations).is_none());

        drop(app.find_bot_chat(bot));
        let found = gone(&app);
        drop(app.bot_chat_found(found));
        assert!(app.utility_card(&CardKind::Automations).is_some());
        assert!(app.status.is_none(), "{:?}", app.status);
    }
}
