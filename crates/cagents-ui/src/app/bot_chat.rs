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
    /// What they had the keyboard in then.
    focused: Option<CardId>,
    /// They asked for a chat on the bot's page, which nothing there shows
    /// otherwise.
    from_page: bool,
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
    /// While its row is marked for what a notice says, such as that a run was
    /// skipped, the page comes first: it tells of that, and no chat does.
    pub(super) fn open_bot(&mut self, id: Uuid) -> Task<Message> {
        // One still looked for is no longer what they want.
        self.bot_chat_sought = None;
        if self.workspace.pending_close().is_some() {
            return Task::none();
        }
        let load_inspector = self.ensure_bot_loaded(id);
        let marked_for_notice = self
            .sidebar_model
            .bots
            .iter()
            .any(|bot| bot.id == id && bot.marked_for_notice());
        let open = if marked_for_notice {
            Some(self.open_automation(id))
        } else if self.bot_chats_are_known(id) {
            self.open_known_bot_chat(id)
        } else {
            None
        };
        let open = match open {
            Some(open) => open,
            None if self.bot_has_run(id) => self.find_bot_chat(id, false),
            None => self.open_automation(id),
        };
        self.sync_sidebar_bots();
        Task::batch([open, load_inspector])
    }

    /// Whether the newest chat this window knows of is the bot's latest: it
    /// keeps to one, or never ran. The rest start each run in a new one, which
    /// this window may never have shown.
    fn bot_chats_are_known(&self, id: Uuid) -> bool {
        !self.bot_has_run(id)
            || self
                .bot_row(id)
                .is_some_and(|row| row.reuse_agent.is_some())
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
    pub(super) fn find_bot_chat(&mut self, bot: Uuid, from_page: bool) -> Task<Message> {
        self.bot_chat_sought = Some(bot);
        let generation = self.workspace_view_generation;
        let focused = self.workspace.focused();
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
                focused,
                from_page,
                result,
            })))
        })
    }

    /// Opens what was found, unless the person has gone on elsewhere.
    pub(super) fn bot_chat_found(&mut self, found: Found) -> Task<Message> {
        let Found {
            bot,
            generation,
            focused,
            from_page,
            result,
        } = found;
        if self.bot_chat_sought != Some(bot) {
            return Task::none();
        }
        self.bot_chat_sought = None;
        if generation != self.workspace_view_generation
            || focused != self.workspace.focused()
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
            missing => match self.open_known_bot_chat(bot) {
                Some(open) => open,
                None if from_page => {
                    self.status = Some(match missing {
                        Err(error) => TransientNotice::warning(
                            Raised::Asked,
                            "Couldn’t look for this bot’s latest chat.",
                        )
                        .with_details(design::failure_cause(&error)),
                        Ok(_) => TransientNotice::warning(
                            Raised::Asked,
                            "None of this bot’s chats can be opened any more.",
                        ),
                    });
                    Task::none()
                }
                None => self.open_automation(bot),
            },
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
            focused: app.workspace.focused(),
            from_page: false,
            result: Ok(None),
        };
        let another_view = Found {
            generation: app.workspace_view_generation.wrapping_sub(1),
            ..gone(&app)
        };
        let another_pane = Found {
            focused: Some(CardId::new()),
            ..gone(&app)
        };
        for stale in [another_view, another_pane] {
            drop(app.find_bot_chat(bot, false));
            drop(app.bot_chat_found(stale));
            assert!(app.utility_card(&CardKind::Automations).is_none());
        }

        let unasked = gone(&app);
        drop(app.bot_chat_found(unasked));
        assert!(app.utility_card(&CardKind::Automations).is_none());

        drop(app.find_bot_chat(bot, false));
        let found = gone(&app);
        drop(app.bot_chat_found(found));
        assert!(app.utility_card(&CardKind::Automations).is_some());
        assert!(app.status.is_none(), "{:?}", app.status);
    }

    /// The next bot chosen needs no lookup, so nothing else would replace the
    /// one still under way.
    #[test]
    fn choosing_another_bot_gives_up_the_chat_still_looked_for() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        drop(app.find_bot_chat(Uuid::new_v4(), false));
        assert!(app.bot_chat_sought.is_some());
        drop(app.open_bot(Uuid::new_v4()));
        assert_eq!(app.bot_chat_sought, None);
    }

    /// The page tells more of what a notice says, as why a run was skipped.
    /// What is more pressing than that is in the chat.
    #[test]
    fn a_bot_marked_for_its_notice_opens_its_page() {
        use crate::sidebar::{BotWarning, SidebarBot};
        use cagents_ui_kit::bot::End;
        let missed = Some("Scheduled run skipped");
        for (notice, end, failed, working, opens_page) in [
            (missed, None, None, false, true),
            (
                Some("Automation paused"),
                Some(End::Paused),
                Some(false),
                false,
                true,
            ),
            (missed, None, None, true, false),
            (missed, Some(End::WaitsForInput), None, false, false),
            (missed, Some(End::Failed), Some(true), false, false),
            // It has been looked at.
            (None, Some(End::Paused), Some(false), false, false),
        ] {
            let (mut app, model, pane, _) =
                crate::app::workspace_model_sync::tests::mounted_automation_chat();
            let crate::agent_execution::Origin::Automation { id } = model.agents[0].origin else {
                unreachable!("an automation started it");
            };
            app.sidebar_model.set_bots(vec![SidebarBot {
                id,
                notice: notice.map(str::to_owned),
                end,
                warning: failed.map(|failed| BotWarning {
                    reason: "Why".into(),
                    failed,
                }),
                working,
                ..SidebarBot::default()
            }]);
            drop(app.open_bot(id));
            let page = app.utility_card(&CardKind::Automations);
            assert_eq!(page.is_some(), opens_page, "{notice:?} {end:?} {working}");
            let shown = page.unwrap_or(pane.id);
            assert_eq!(app.workspace.focused(), Some(shown), "{notice:?} {end:?}");
        }
    }

    #[test]
    fn a_bot_at_work_in_a_new_chat_has_its_latest_looked_for() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let mut bot = crate::automation_ui::test_support::automation();
        bot.enabled = true;
        let mut row = bot.summary(Some(crate::automations::FiringState::Running));
        row.active_firing = Some(Uuid::new_v4());
        row.reuse_agent = None;
        list(&mut app, vec![row.clone()]);
        assert!(!app.bot_chats_are_known(bot.id));
        row.reuse_agent = Some(crate::model::AgentId::new());
        list(&mut app, vec![row]);
        assert!(app.bot_chats_are_known(bot.id));
    }

    fn list(app: &mut Cagents, rows: Vec<crate::automations::Summary>) {
        let Some(crate::automation_ui::Effect::Request { sequence, .. }) = app
            .automation_ui
            .update(crate::automation_ui::Action::ReadList)
        else {
            panic!("the list is read");
        };
        drop(app.update(Message::AutomationReceived {
            sequence,
            result: Arc::new(Ok(Response::Listed(rows))),
            receipt_source: None,
            open_from: None,
        }));
    }

    #[test]
    fn open_chat_on_a_page_says_when_none_can_be_opened() {
        for (result, said) in [
            (Ok(None), "None of this bot’s chats can be opened any more."),
            (
                Err("No daemon".to_owned()),
                "Couldn’t look for this bot’s latest chat.",
            ),
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let bot = Uuid::new_v4();
            drop(app.find_bot_chat(bot, true));
            let found = Found {
                bot,
                generation: app.workspace_view_generation,
                focused: app.workspace.focused(),
                from_page: true,
                result,
            };
            drop(app.bot_chat_found(found));
            assert_eq!(app.status.as_ref().unwrap().message, said);
        }
    }
}
