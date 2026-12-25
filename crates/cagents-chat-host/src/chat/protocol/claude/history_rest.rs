//! A reader that opened on a conversation's end goes on to what came before.
//!
//! The end is enough for the newest pages, but not for what is worked out over
//! the whole conversation: its opening title, its plan and its earlier agents.
//! So the reader opens once more on all of it, from the same place in the file,
//! and goes on where the pages handed over so far begin.
use super::*;

/// What a reader learned once it had read all of the conversation.
#[derive(Default)]
struct Rest {
    /// About the conversation, but none of its rows.
    events: Vec<Event>,
    /// Said about its saved messages, ahead of them.
    notices: Vec<Item>,
}

impl Claude {
    /// The page before those handed over. `None` if that needs all of the
    /// conversation read first and `read_rest` doesn't say to.
    pub(super) fn load_earlier(&mut self, read_rest: bool) -> Result<Option<Step>, String> {
        let Some(mut history) = self.history.take() else {
            return Err("Claude has no earlier persisted history".into());
        };
        let mut from = history.offset;
        let mut page = history.page();
        let mut rest = Rest::default();
        if page
            .as_ref()
            .is_err_and(|error| history.goes_on_after(error))
        {
            if !read_rest {
                history.offset = from;
                self.history = Some(history);
                return Ok(None);
            }
            page = match self.read_rest(&mut history) {
                Ok((whole, learned)) => {
                    history = whole;
                    rest = learned;
                    from = history.offset;
                    history.page()
                }
                Err(error) => Err(error),
            };
        }
        // An earlier page replays launches whose agents settled long
        // ago; which agents are still running is already known.
        let running = self.background_agents.clone();
        // Nor does it change the plan the newer history left: its
        // tasks were created before the ones the plan already has.
        let plan_tasks = std::mem::take(&mut self.plan_tasks);
        let plan_calls = std::mem::take(&mut self.plan_calls);
        let replay = page.and_then(|frames| self.replay_history_page(&frames));
        self.plan_tasks = plan_tasks;
        self.plan_calls = plan_calls;
        let step = match replay {
            Ok(step) => step,
            Err(error) => {
                // Validation refused the page. Retry reads the same records.
                history.offset = from;
                self.history = Some(history);
                return Err(error);
            }
        };
        self.background_agents = running;
        let mut items = settled(step.events);
        self.stop_earlier_steps(&mut items);
        items.splice(0..0, rest.notices);
        let has_earlier = history.offset > 0;
        let unfetched = Some(history.unfetched(from - history.offset, items.len()));
        self.history = Some(history);
        let mut events = rest.events;
        events.push(Event::History {
            items,
            has_earlier,
            unfetched,
        });
        Ok(Some(Step {
            events,
            ..Step::default()
        }))
    }

    /// Reads all of the conversation `ending` is the end of, and takes over as
    /// its reader. On an error this reader and `ending` are as they were.
    fn read_rest(&mut self, ending: &mut History) -> Result<(History, Rest), String> {
        let (mut whole, place) = ending
            .index_rest(self.saved_root.as_deref())
            .map_err(|error| error.to_string())?;
        whole.blocked_calls.clone_from(&self.history_blocked_calls);
        let mut reader = Self {
            session_id: self.session_id.clone(),
            resumed: self.resumed,
            restore_durable_schedule: self.restore_durable_schedule,
            owned_schedule: self.owned_schedule,
            history_only: self.history_only,
            forced_history: self.forced_history,
            cwd: self.cwd.clone(),
            saved_root: self.saved_root.clone(),
            history: Some(whole),
            ..Self::default()
        };
        let opened = reader.initialize()?;
        let mut whole = reader
            .history
            .take()
            .ok_or("Claude has no earlier persisted history")?;
        whole.offset = place;
        whole.handed = ending.handed;
        whole.tail = ending.tail.take();
        whole.recovered_tail = ending.recovered_tail.take();

        reader.prepared_identity = self.prepared_identity.take();
        reader.restore_settings = std::mem::take(&mut self.restore_settings);
        reader.saved_source = self.saved_source.take();
        reader.titles = self.titles.take();
        reader.selected = self.selected.take();
        reader.reasoning = self.reasoning.take();
        reader.plans = self.plans.take();
        reader.login = std::mem::take(&mut self.login);
        *self = reader;

        // The agents in the end are shown already.
        let known = |id: &str| ending.agent_tools.contains_key(id);
        let mut rest = Rest::default();
        for event in opened.events {
            match event {
                Event::Item(item) => rest.notices.push(item),
                // The page and the state the reader opened with.
                Event::History { .. }
                | Event::ReadOnlyHistory { .. }
                | Event::Status { .. }
                | Event::Exited { .. } => {}
                Event::Subagent { ref id, .. }
                | Event::SubagentItem { ref id, .. }
                | Event::SubagentTextDelta { ref id, .. }
                | Event::SubagentItemsRemoved { ref id, .. }
                | Event::ToolSettlement {
                    parent: Some(ref id),
                    ..
                } if known(id) => {}
                Event::AgentAddress(ref address) if known(&address.subagent) => {}
                event => rest.events.push(event),
            }
        }
        if ending.damaged + ending.oversized > 0 {
            // It said so when it opened.
            rest.notices.clear();
        }
        Ok((whole, rest))
    }
}
