//! A reader that opened on a conversation's end goes on to what came before.
//!
//! The end is enough for the newest pages, but not for what is worked out over
//! the whole conversation: its opening title, its plan and its earlier agents.
//! So the reader opens once more on all of it, from the same place in the file,
//! and goes on where the pages handed over so far begin.
//!
//! That can take longer than a command may, so it is done on a thread of its
//! own. Whoever asked hears at once that the page is loading, and the chat can
//! be read on and closed meanwhile.
use super::*;
use std::sync::mpsc;

/// How often to look whether the rest has been read.
const LOOK: Duration = Duration::from_millis(50);

/// The conversation before an indexed end, asked for and learned from.
#[derive(Default)]
pub(super) struct HistoryRest {
    reading: Option<Underway>,
    /// What is still to be said with the first page of it.
    unsaid: Unsaid,
}

struct Underway {
    read: mpsc::Receiver<Answer>,
    look: Instant,
}

/// The end that was read on from, and the reader to go on with.
struct Answer {
    ending: History,
    whole: Result<Whole, String>,
}

struct Whole {
    reader: Claude,
    history: History,
    opened: Step,
}

/// What a reader learned once it had read all of the conversation.
#[derive(Default)]
struct Unsaid {
    /// About the conversation, but none of its rows.
    events: Vec<Event>,
    /// Said about its saved messages, ahead of them.
    notices: Vec<Item>,
}

impl HistoryRest {
    pub(super) fn wake(&self) -> Option<super::super::MetadataWake> {
        let at = self.reading.as_ref()?.look;
        Some(super::super::MetadataWake::retry(at))
    }
}

impl Claude {
    /// The page before those handed over, or word that it is loading. `None`
    /// if that needs all of the conversation read first and `read_rest`
    /// doesn't say to.
    pub(super) fn load_earlier(&mut self, read_rest: bool) -> Result<Option<Step>, String> {
        if self.history_rest.reading.is_some() {
            // The page is on its way already.
            return Ok(read_rest.then(Step::default));
        }
        let Some(mut history) = self.history.take() else {
            return Err("Claude has no earlier persisted history".into());
        };
        let from = history.offset;
        let page = history.page();
        if !page
            .as_ref()
            .is_err_and(|error| history.goes_on_after(error))
        {
            return self.replay_earlier(history, from, page).map(Some);
        }
        history.offset = from;
        if !read_rest {
            self.history = Some(history);
            return Ok(None);
        }
        self.read_rest(history)?;
        Ok(Some(Step {
            events: vec![Event::HistoryLoading(true)],
            ..Step::default()
        }))
    }

    /// Hands over `page`, which `history` read from `from` back.
    fn replay_earlier(
        &mut self,
        mut history: History,
        from: usize,
        page: Result<Vec<HistoryRecord>, String>,
    ) -> Result<Step, String> {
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
        let unsaid = std::mem::take(&mut self.history_rest.unsaid);
        let mut items = settled(step.events);
        self.stop_earlier_steps(&mut items);
        items.splice(0..0, unsaid.notices);
        let has_earlier = history.offset > 0;
        let unfetched = Some(history.unfetched(from - history.offset, items.len()));
        self.history = Some(history);
        let mut events = unsaid.events;
        events.push(Event::History {
            items,
            has_earlier,
            unfetched,
        });
        Ok(Step {
            events,
            ..Step::default()
        })
    }

    /// Starts to read all of the conversation `ending` is the end of. On an
    /// error this reader is as it was.
    fn read_rest(&mut self, ending: History) -> Result<(), String> {
        let mut reader = Self {
            session_id: self.session_id.clone(),
            resumed: self.resumed,
            restore_durable_schedule: self.restore_durable_schedule,
            owned_schedule: self.owned_schedule,
            history_only: self.history_only,
            forced_history: self.forced_history,
            cwd: self.cwd.clone(),
            saved_root: self.saved_root.clone(),
            ..Self::default()
        };
        let blocked_calls = self.history_blocked_calls.clone();
        let (give, take) = mpsc::sync_channel::<History>(1);
        let (done, read) = mpsc::sync_channel(1);
        let started = std::thread::Builder::new()
            .name("claude-history".into())
            .spawn(move || {
                let Ok(ending) = take.recv() else {
                    return;
                };
                let whole = ending
                    .index_rest(reader.saved_root.as_deref())
                    .map_err(|error| error.to_string())
                    .and_then(|(mut history, place)| {
                        history.blocked_calls = blocked_calls;
                        reader.history = Some(history);
                        let opened = reader.initialize()?;
                        let mut history = reader
                            .history
                            .take()
                            .ok_or("Claude has no earlier persisted history")?;
                        history.offset = place;
                        Ok(Whole {
                            reader,
                            history,
                            opened,
                        })
                    });
                // Nobody waits for it once the chat has closed.
                let _ = done.send(Answer { ending, whole });
            });
        if let Err(error) = started {
            self.history = Some(ending);
            return Err(format!("Earlier messages could not be read: {error}"));
        }
        // Its thread is there to take it.
        let _ = give.send(ending);
        self.history_rest.reading = Some(Underway {
            read,
            look: Instant::now() + LOOK,
        });
        Ok(())
    }

    /// The page that was asked for, once the rest has been read.
    pub(super) fn earlier_page_read(&mut self) -> Option<Step> {
        let now = Instant::now();
        let reading = self
            .history_rest
            .reading
            .as_mut()
            .filter(|reading| reading.look <= now)?;
        let read = match reading.read.try_recv() {
            Err(mpsc::TryRecvError::Empty) => {
                reading.look = now + LOOK;
                return None;
            }
            read => read,
        };
        self.history_rest.reading = None;
        let page = match read {
            Ok(Answer {
                ending,
                whole: Ok(whole),
            }) => {
                let mut history = self.go_on_with(whole, ending);
                let from = history.offset;
                let page = history.page();
                self.replay_earlier(history, from, page)
            }
            Ok(Answer {
                ending,
                whole: Err(error),
            }) => {
                self.history = Some(ending);
                Err(error)
            }
            Err(_) => Err("Reading the earlier messages stopped. Open the chat again.".into()),
        };
        Some(match page {
            Ok(mut step) => {
                step.events.push(Event::HistoryLoading(false));
                step
            }
            Err(error) => Step {
                events: vec![Event::HistoryLoading(false), Event::HistoryError(error)],
                ..Step::default()
            },
        })
    }

    /// Takes over as `whole`'s reader from the one that opened on `ending`.
    fn go_on_with(&mut self, whole: Whole, mut ending: History) -> History {
        let Whole {
            mut reader,
            mut history,
            opened,
        } = whole;
        history.handed = ending.handed;
        history.tail = ending.tail.take();
        history.recovered_tail = ending.recovered_tail.take();

        reader.prepared_identity = self.prepared_identity.take();
        reader.restore_settings = std::mem::take(&mut self.restore_settings);
        reader.saved_source = self.saved_source.take();
        reader.titles = self.titles.take();
        reader.naming = std::mem::take(&mut self.naming);
        reader.selected = self.selected.take();
        reader.reasoning = self.reasoning.take();
        reader.plans = self.plans.take();
        reader.login = std::mem::take(&mut self.login);
        *self = reader;

        // The agents in the end are shown already.
        let known = |id: &str| ending.agent_tools.contains_key(id);
        let unsaid = &mut self.history_rest.unsaid;
        for event in opened.events {
            match event {
                Event::Item(item) => unsaid.notices.push(item),
                // The page and the state the reader opened with.
                Event::History { .. }
                | Event::ReadOnlyHistory { .. }
                | Event::Status { .. }
                | Event::Exited { .. } => {}
                Event::Subagent { ref id, .. }
                | Event::SubagentItem { ref id, .. }
                | Event::SubagentHistory { ref id, .. }
                | Event::SubagentTextDelta { ref id, .. }
                | Event::SubagentItemsRemoved { ref id, .. }
                | Event::ToolSettlement {
                    parent: Some(ref id),
                    ..
                } if known(id) => {}
                Event::AgentAddress(ref address) if known(&address.subagent) => {}
                event => unsaid.events.push(event),
            }
        }
        if history.unplaced == ending.unplaced {
            // It said so when it opened, or there is nothing to say.
            unsaid.notices.clear();
        } else if !ending.unplaced.is_empty() {
            // What it said then is on screen, where the new count replaces it.
            let notices = std::mem::take(&mut unsaid.notices);
            unsaid.events.extend(notices.into_iter().map(Event::Item));
        }
        history
    }
}
