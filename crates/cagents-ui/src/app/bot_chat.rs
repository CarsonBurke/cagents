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

/// What a bot's latest chat is looked for over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sought {
    /// The bot was chosen, and its place shows nothing else.
    Bot,
    /// A chat was asked for on the bot's page, which nothing there shows
    /// otherwise.
    Page,
    /// The bot's place came back with the chat of an earlier run.
    Arrival,
}

/// What came of looking for a bot's latest chat.
#[derive(Debug, Clone)]
pub struct Found {
    bot: Uuid,
    /// The view the person was in when they asked.
    generation: u64,
    /// What they had the keyboard in then.
    focused: Option<CardId>,
    over: Sought,
    result: Result<Option<OpenedRun>, String>,
}

#[cfg(test)]
impl Found {
    /// What a place that came back to `bot` finds, with the person still in it.
    pub(super) fn on_arrival(app: &Cagents, bot: Uuid, opened: OpenedRun) -> Self {
        Self {
            bot,
            generation: app.workspace_view_generation,
            focused: app.workspace.focused(),
            over: Sought::Arrival,
            result: Ok(Some(opened)),
        }
    }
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
    /// Goes to the place of a bot chosen in the sidebar, which is found as it
    /// was left. It starts with the bot's latest chat, or else its page, and
    /// choosing the bot again there goes to that chat. That is also looking at
    /// what its row was marked for: a run that never began, of which no chat
    /// tells, is said in passing, with the way to the page.
    pub(super) fn open_bot(&mut self, id: Uuid) -> Task<Message> {
        if self.workspace.pending_close().is_some() {
            self.bot_chat_sought = None;
            return Task::none();
        }
        let missed = self
            .bot_row(id)
            .and_then(|row| self.missed_run_line(id, &crate::hidden_text::shown_line(&row.name)));
        let open = self.go_to_bot(id);
        self.acknowledge_automation_pauses(id);
        // Its page, where it has no chat, says all of it.
        let on_page = self.bot_chat_sought.is_none()
            && self
                .utility_card(&CardKind::Automations)
                .is_some_and(|page| self.workspace.focused() == Some(page));
        if let Some(missed) = missed.filter(|_| !on_page) {
            self.status = Some(
                TransientNotice::new(Raised::Asked, NoticeSeverity::News, missed)
                    .with_key(NoticeKey::BotRunMissed(id)),
            );
        }
        open
    }

    fn go_to_bot(&mut self, id: Uuid) -> Task<Message> {
        // One still looked for is no longer what they want.
        self.bot_chat_sought = None;
        let load_inspector = self.ensure_bot_loaded(id);
        let place = bot_place::BotPlace::Bot(id);
        let was_here = self.slots_shown() || self.shown_bot_place() == Some(place);
        if !was_here && !self.bot_has_run(id) && !self.bot_place_holds_panes(id) {
            let open = match self.open_known_bot_chat(id) {
                Some(open) => {
                    self.expect_bot_chat(id);
                    self.expect_next_run_in_its_place(id);
                    open
                }
                None => self.open_automation(id),
            };
            return Task::batch([open, load_inspector]);
        }
        let chosen = self
            .chosen_channel(id)
            .filter(|_| !self.slots_shown() && self.bot_has_run(id));
        let shown = match chosen {
            // Its chats are among the others there.
            Some(channel) => self.navigate_to_channel(channel),
            None => self.show_bot_place(place),
        };
        if chosen.is_none()
            && !was_here
            && (self.shown_bot_place() != Some(place) || self.shows_beside_page())
        {
            // One that nobody chose may be of an earlier run by now.
            let latest = if self.shown_bot_place() == Some(place)
                && !self.bot_chats_are_known(id)
                && self.may_show_an_earlier_run(id)
            {
                self.find_bot_chat(id, Sought::Arrival)
            } else {
                Task::none()
            };
            return Task::batch([shown, latest, load_inspector]);
        }
        let empty = !self.shows_beside_page();
        let open = if self.bot_chats_are_known(id) {
            self.open_known_bot_chat(id)
        } else {
            None
        };
        let open = match open {
            Some(open) => {
                self.expect_bot_chat(id);
                open
            }
            None if self.bot_has_run(id) => self.find_bot_chat(id, Sought::Bot),
            None => self.open_automation(id),
        };
        if empty {
            self.expect_next_run_in_its_place(id);
        }
        self.sync_sidebar_bots();
        Task::batch([shown, open, load_inspector])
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
    pub(super) fn find_bot_chat(&mut self, bot: Uuid, over: Sought) -> Task<Message> {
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
                over,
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
            over,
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
        let empty = !self.shows_beside_page();
        let open = match result {
            Ok(Some(opened)) => {
                let card = match &opened {
                    OpenedRun::Saved(entry) => Some(entry.card),
                    OpenedRun::Run { agent, .. } => Some(CardId::from_uuid(agent.id.as_uuid())),
                    OpenedRun::Unavailable(_) => None,
                };
                if let Some(card) = card {
                    self.bot_places.runs.insert(card, bot);
                    // What is here stays as it was left, but for the chat of
                    // a run that wasn't the last. One closed here stays so.
                    if over == Sought::Arrival
                        && (self.workspace.order().any(|shown| shown == card)
                            || self.shared_views.closed.contains(&card)
                            || self.closed_pane(card).is_some())
                    {
                        return Task::none();
                    }
                }
                self.expect_bot_chat(bot);
                // One that is open here is gone to, wherever it is.
                let open = card
                    .and_then(|card| self.reveal_bot_card(card))
                    .unwrap_or_else(|| self.show_opened_run(opened));
                if over == Sought::Arrival
                    && let Some(card) = card
                {
                    self.show_latest_run(bot, card);
                }
                open
            }
            _ if over == Sought::Arrival => Task::none(),
            missing => match self.open_known_bot_chat(bot) {
                Some(open) => open,
                None if over == Sought::Page => {
                    self.status = Some(match missing {
                        Err(error) => TransientNotice::warning(
                            Raised::Asked,
                            "Couldn’t look for this bot’s latest chat.",
                        )
                        .with_details(design::failure_cause(&error)),
                        Ok(_) => {
                            TransientNotice::warning(Raised::Asked, "This bot’s chats are gone.")
                        }
                    });
                    Task::none()
                }
                None => self.open_automation(bot),
            },
        };
        if empty {
            self.expect_next_run_in_its_place(bot);
        }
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
            over: Sought::Bot,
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
            drop(app.find_bot_chat(bot, Sought::Bot));
            drop(app.bot_chat_found(stale));
            assert!(app.utility_card(&CardKind::Automations).is_none());
        }

        let unasked = gone(&app);
        drop(app.bot_chat_found(unasked));
        assert!(app.utility_card(&CardKind::Automations).is_none());

        drop(app.find_bot_chat(bot, Sought::Bot));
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
        drop(app.find_bot_chat(Uuid::new_v4(), Sought::Bot));
        assert!(app.bot_chat_sought.is_some());
        drop(app.open_bot(Uuid::new_v4()));
        assert_eq!(app.bot_chat_sought, None);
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

    /// What waits in the steward queue leads there where nothing takes it.
    #[test]
    fn the_pr_merger_opens_to_be_turned_on_or_added_back() {
        use crate::{automation_ui::test_support, automations::builtin};
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let mut merger = test_support::automation();
        merger.definition.builtin = Some(builtin::Reference {
            key: builtin::PR_MERGER.into(),
            version: 1,
        });
        let mut other = test_support::automation();
        other.id = Uuid::new_v4();
        list(&mut app, vec![other.summary(None), merger.summary(None)]);
        drop(app.open_pr_merger());
        assert_eq!(app.automation_ui.page_bot(), Some(merger.id));
        assert!(app.utility_card(&CardKind::Automations).is_some());

        // Not known yet: every bot, and not the one last shown.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        drop(app.open_automation(other.id));
        drop(app.open_pr_merger());
        assert_eq!(app.automation_ui.page_bot(), None);

        // Removed: the form to add it, or the bots where there is no project.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        list(&mut app, vec![other.summary(None)]);
        drop(app.open_pr_merger());
        assert_eq!(app.automation_ui.page_bot(), None);
        assert!(app.utility_card(&CardKind::Automations).is_some());
    }

    #[test]
    fn open_chat_on_a_page_says_when_none_can_be_opened() {
        for (result, said) in [
            (Ok(None), "This bot’s chats are gone."),
            (
                Err("No daemon".to_owned()),
                "Couldn’t look for this bot’s latest chat.",
            ),
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let bot = Uuid::new_v4();
            drop(app.find_bot_chat(bot, Sought::Page));
            let found = Found {
                bot,
                generation: app.workspace_view_generation,
                focused: app.workspace.focused(),
                over: Sought::Page,
                result,
            };
            drop(app.bot_chat_found(found));
            assert_eq!(app.status.as_ref().unwrap().message, said);
        }
    }
}
