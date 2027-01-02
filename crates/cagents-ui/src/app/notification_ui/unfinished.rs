//! What the daemon says stopped chats left unfinished, by the panes that show
//! them. The daemon decides what is unfinished and in which words; a window
//! only finds the pane.
use super::*;
use crate::{
    chat::{
        Session,
        unfinished::{CONSOLE_DISCONNECTED, Chat, Fact, Reply, Request},
    },
    control::ControlError,
};

#[derive(Default)]
pub(in crate::app) struct Unfinished {
    chats: Vec<Chat>,
    sessions: HashMap<TerminalId, usize>,
    conversations: HashMap<String, usize>,
    /// Those the person marked as done, until each one's next turn.
    settled: HashSet<TerminalId>,
    /// Those that were cut off and wait to go on by themselves.
    waiting: Vec<Chat>,
    /// Those of `waiting` that need a newer version of cagents first.
    waiting_for_newer: Vec<TerminalId>,
}

impl Unfinished {
    pub(in crate::app) fn is_empty(&self) -> bool {
        self.chats.is_empty()
    }

    fn new(reply: Reply) -> Self {
        let Reply {
            chats,
            settled,
            waiting,
            waiting_for_newer,
            ..
        } = reply;
        let mut unfinished = Self {
            settled: settled.into_iter().collect(),
            waiting,
            waiting_for_newer,
            ..Self::default()
        };
        for (index, chat) in chats.iter().enumerate() {
            unfinished.sessions.entry(chat.session).or_insert(index);
            // Newest first, so a conversation says what it left last.
            if let Some(conversation) = &chat.conversation {
                unfinished
                    .conversations
                    .entry(conversation.clone())
                    .or_insert(index);
            }
        }
        unfinished.chats = chats;
        unfinished
    }

    fn chat(&self, session: &Session) -> Option<&Chat> {
        self.sessions
            .get(&session.id)
            .or_else(|| self.conversations.get(session.launch.session_id.as_ref()?))
            .map(|&index| &self.chats[index])
            .filter(|chat| chat.provider == session.launch.provider)
    }

    /// What the chat `card` shows left unfinished: itself, or an earlier
    /// session of its conversation. A terminal has only a disconnected console.
    pub(in crate::app) fn fact(&self, card: &CardState) -> Option<&Fact> {
        match &card.kind {
            CardKind::Chat(session) => Some(&self.chat(session)?.fact),
            CardKind::Terminal(session) => self.console_disconnected(session.id),
            _ => None,
        }
    }

    /// [`Self::fact`] beside what the `window` says of the same pane. The
    /// turn a usage limit stopped is recorded as failed, and is no more than
    /// that limit.
    pub(in crate::app) fn fact_beside(
        &self,
        card: &CardState,
        window: Option<&Fact>,
    ) -> Option<&Fact> {
        let limited = window.is_some_and(|fact| fact.kind == sidebar::OUT_OF_USAGE);
        self.fact(card)
            .filter(|fact| !(limited && fact.kind == crate::chat::unfinished::FAILED))
    }

    /// Why the agent whose console `terminal` is runs on without it.
    fn console_disconnected(&self, terminal: TerminalId) -> Option<&Fact> {
        self.sessions
            .get(&terminal)
            .map(|&index| &self.chats[index].fact)
            .filter(|fact| fact.kind == CONSOLE_DISCONNECTED)
    }
}

/// Sends the window what `client` says is unfinished, where that differs from
/// `sent`. A daemon that can't say so shows nothing.
pub(super) fn observe(
    client: &mut ControlClient,
    sender: &async_channel::Sender<Action>,
    sent: &mut Reply,
) -> Result<(), String> {
    let unfinished = match client.chat_unfinished(Request::Read) {
        Ok(reply) => reply.unwrap_or_default(),
        Err(error @ ControlError::Remote { .. }) => {
            tracing::debug!(%error, "the background service did not say which chats are unfinished");
            return Ok(());
        }
        Err(error) => return Err(error.to_string()),
    };
    if unfinished == *sent {
        return Ok(());
    }
    sent.clone_from(&unfinished);
    sender
        .send_blocking(Action::Unfinished(unfinished))
        .map_err(|error| error.to_string())
}

/// Whether `chat` is `session`, or an earlier one of its conversation.
fn is_of(chat: &Chat, session: &Session) -> bool {
    chat.session == session.id
        || chat.provider == session.launch.provider
            && chat.conversation.is_some()
            && chat.conversation == session.launch.session_id
}

impl Cagents {
    pub(super) fn unfinished_changed(&mut self, reply: Reply) {
        self.notification_ui.unfinished = Unfinished::new(reply);
        // Dealt with here, in another window or by carrying on: the
        // Attention filter keeps its row in place, as an answered wait's.
        let failing: BTreeSet<_> = self.failures().map(|(card, _)| card).collect();
        let settled: Vec<_> = self
            .sidebar_state
            .failed_cards()
            .filter(|card| !failing.contains(card))
            .collect();
        if !settled.is_empty() {
            let listed = self.attention_listed_rows();
            for card in settled {
                let placement = self.attention_placement(card, &listed);
                self.sidebar_state.settle_failed_agent(card, &placement);
            }
        }
        self.refresh_limit_rows();
    }

    /// What the daemon says of the agent whose console the pane `card` shows,
    /// while only that console is disconnected from it.
    pub(in crate::app) fn disconnected_console(&self, card: CardId) -> Option<&Fact> {
        let CardKind::Terminal(session) = &self.card_state(card)?.kind else {
            return None;
        };
        self.notification_ui
            .unfinished
            .console_disconnected(session.id)
    }

    /// What `session`, or an earlier one of its conversation, left unfinished.
    pub(in crate::app) fn left_unfinished(&self, session: &Session) -> Option<&Fact> {
        Some(&self.notification_ui.unfinished.chat(session)?.fact)
    }

    /// How `session`, or an earlier one of its conversation, was cut off,
    /// while it waits to go on by itself, and whether it needs a newer version
    /// of cagents for that.
    pub(in crate::app) fn waits_after_cut(&self, session: &Session) -> Option<(&Fact, bool)> {
        let unfinished = &self.notification_ui.unfinished;
        let chat = unfinished
            .waiting
            .iter()
            .find(|chat| is_of(chat, session))?;
        let newer = unfinished.waiting_for_newer.contains(&chat.session);
        Some((&chat.fact, newer))
    }

    /// The daemon no longer has `session` go on. It tells every window of what
    /// waits too, a moment later.
    pub(in crate::app) fn waits_no_more_after_cut(&mut self, session: &Session) {
        self.notification_ui
            .unfinished
            .waiting
            .retain(|chat| !is_of(chat, session));
    }

    /// Every open chat whose last run went wrong, and how, until it is
    /// tried again, carries on or is marked as done, and every one that
    /// could not start.
    fn failures(&self) -> impl Iterator<Item = (CardId, sidebar::Failure)> {
        self.unfinished_cards()
            .chain(
                self.notification_ui
                    .refused_starts
                    .iter()
                    .map(|(card, fact)| (*card, fact)),
            )
            .filter_map(|(card, fact)| Some((card, sidebar::Failure::of(fact)?)))
    }

    /// Gives the sidebar the failures its marks and rows show.
    pub(in crate::app) fn sync_failures(&mut self) {
        if self.notification_ui.unfinished.is_empty()
            && self.notification_ui.refused_starts.is_empty()
        {
            if self.sidebar_state.has_any_failures() {
                self.sidebar_state.set_failures(BTreeMap::new());
            }
            return;
        }
        let failures = self.failures().collect();
        self.sidebar_state.set_failures(failures);
    }

    /// The person says `row`'s stopped chats left nothing to do, which also
    /// says they know of them: their news is read.
    pub(in crate::app) fn mark_row_done(&mut self, row: sidebar::SelectionRow) -> Task<Message> {
        let cards: BTreeSet<_> = match row {
            sidebar::SelectionRow::Channel(id) => self
                .durable
                .channels
                .iter()
                .find(|channel| channel.id == id)
                .map(|channel| channel.cards.iter().copied().collect())
                .unwrap_or_default(),
            sidebar::SelectionRow::Worktree(project, worktree) => {
                self.row_unfinished_cards(sidebar::ChatRow::Worktree(project, worktree))
            }
            // A tab speaks for its own chat alone, which may have no row.
            sidebar::SelectionRow::Card(card) => {
                let mut cards = self.row_unfinished_cards(sidebar::ChatRow::Card(card));
                cards.insert(card);
                cards
            }
            _ => return Task::none(),
        };
        let done: Vec<_> = self
            .unfinished_cards()
            .map(|(card, _)| card)
            .filter(|card| cards.contains(card))
            .collect();
        self.settle_cards(&cards);
        self.mark_cards_read(done)
    }

    /// Whether the chat of `card` left something the person can settle.
    pub(in crate::app) fn can_mark_done(&self, card: CardId) -> bool {
        self.unfinished_cards()
            .any(|(left, fact)| left == card && sidebar::can_be_settled(fact))
    }

    /// The person says the chats `cards` show left nothing to do.
    pub(in crate::app) fn settle_cards(&mut self, cards: &BTreeSet<CardId>) {
        let unfinished = &self.notification_ui.unfinished;
        let settled: BTreeSet<_> = self
            .durable
            .cards
            .iter()
            .filter(|card| cards.contains(&card.id))
            .filter_map(|card| match &card.kind {
                CardKind::Chat(session) => unfinished
                    .chat(session)
                    .filter(|chat| sidebar::can_be_settled(&chat.fact))
                    .map(|chat| chat.session),
                _ => None,
            })
            .collect();
        self.settle_chats(settled);
    }

    /// The person says these chats, or earlier sessions of their
    /// conversations, left nothing to do. Their news is read, as
    /// [`Self::mark_row_done`]'s is.
    pub(in crate::app) fn mark_chats_done(&mut self, chats: &[TerminalId]) -> Task<Message> {
        let (cards, left_by_open): (Vec<_>, Vec<_>) = self
            .open_chats_left()
            .filter(|(_, session, _)| chats.contains(session))
            .map(|(card, _, chat)| (card, chat.session))
            .unzip();
        let settled = chats.iter().copied().chain(left_by_open).collect();
        self.settle_chats(settled);
        self.mark_cards_read(cards)
    }

    fn settle_chats(&mut self, settled: BTreeSet<TerminalId>) {
        let unfinished = &self.notification_ui.unfinished;
        let (left, chats): (Vec<_>, Vec<_>) = unfinished
            .chats
            .iter()
            .cloned()
            .partition(|chat| settled.contains(&chat.session));
        // Of a chat the window knows nothing of, the person saw nothing that
        // the daemon could be told of.
        if left.is_empty() {
            return;
        }
        // Shown at once; the daemon tells every window.
        let reply = Reply {
            chats,
            settled: left
                .iter()
                .map(|chat| chat.session)
                .chain(unfinished.settled.iter().copied())
                .collect(),
            waiting: unfinished.waiting.clone(),
            waiting_for_newer: unfinished.waiting_for_newer.clone(),
            ..Reply::default()
        };
        self.notification_ui.changed(|pending| {
            pending
                .settled
                .extend(left.iter().map(|chat| (chat.session, chat.seen())));
        });
        self.unfinished_changed(reply);
    }

    /// The open chats outside the channels that `row` speaks for and that
    /// left something unfinished.
    fn row_unfinished_cards(&self, row: sidebar::ChatRow) -> BTreeSet<CardId> {
        self.sidebar_state
            .chat_rows(
                &sidebar::ChatPlaces::new(&self.durable, &self.sidebar_model.projects),
                self.unfinished_cards().map(|(card, _)| (card, card)),
            )
            .remove(&row)
            .unwrap_or_default()
            .into_iter()
            .collect()
    }

    /// What each stopped chat left unfinished, whether or not a pane shows
    /// it. An open chat also has what an earlier session of its conversation
    /// left.
    pub(in crate::app) fn unfinished_chats(&self) -> impl Iterator<Item = (TerminalId, &Fact)> {
        self.notification_ui
            .unfinished
            .chats
            .iter()
            .map(|chat| (chat.session, chat))
            .chain(
                self.open_chats_left()
                    .map(|(_, session, chat)| (session, chat)),
            )
            .filter(|(_, chat)| chat.fact.unfinished)
            .map(|(session, chat)| (session, &chat.fact))
    }

    /// The open chats that left something, by pane and session, each with
    /// the record of it, which can be an earlier session's.
    fn open_chats_left(&self) -> impl Iterator<Item = (CardId, TerminalId, &Chat)> {
        let limit = if self.notification_ui.unfinished.is_empty() {
            0
        } else {
            usize::MAX
        };
        self.durable
            .cards
            .iter()
            .take(limit)
            .filter(|card| card.existence.is_open())
            .filter_map(|card| match &card.kind {
                CardKind::Chat(session) => Some((
                    card.id,
                    session.id,
                    self.notification_ui.unfinished.chat(session)?,
                )),
                _ => None,
            })
    }

    /// Keeps the sidebar's marks for the chats that could not start or send
    /// their message and are not on screen, where each says why itself.
    /// Whether they changed.
    pub(in crate::app) fn note_refused_starts(&mut self) -> bool {
        let refused: BTreeMap<_, _> = self
            .cards
            .keys()
            .copied()
            // Read after every message: what rules out nearly every pane
            // comes first.
            .filter_map(|card| Some((card, self.refused_send_reason(card)?)))
            .filter(|(card, _)| {
                self.workspace.visibility(*card) != Some(VisibilityClass::Visible)
                    && self.card_index(*card).is_some()
            })
            .map(|(card, (starts, detail))| {
                let fact = Fact {
                    kind: crate::chat::unfinished::START_REFUSED.into(),
                    words: if starts {
                        "couldn’t start"
                    } else {
                        "couldn’t send"
                    }
                    .into(),
                    unfinished: true,
                    at_ms: None,
                    detail: Some(detail),
                    restarted_at_ms: None,
                    pull_request: None,
                };
                (card, fact)
            })
            .collect();
        if refused == self.notification_ui.refused_starts {
            return false;
        }
        self.notification_ui.refused_starts = refused;
        self.refresh_sidebar_channels();
        true
    }

    /// What this window itself knows of its open chats, by pane: those whose
    /// accounts have no usage left, and those that could not start or send.
    pub(in crate::app) fn window_facts(&self) -> BTreeMap<CardId, Fact> {
        // A later one stands for a pane an earlier one names too.
        self.waiting_facts()
            .map(|(card, _, fact)| (card, fact))
            .chain(
                self.cards
                    .iter()
                    .filter_map(|(card, runtime)| match runtime {
                        CardRuntime::Chat(runtime) => Some((*card, runtime.limit_fact()?)),
                        _ => None,
                    }),
            )
            .chain(
                self.notification_ui
                    .refused_starts
                    .iter()
                    .map(|(card, fact)| (*card, fact.clone())),
            )
            .collect()
    }

    /// When one of [`Self::window_facts`] next says something else by itself: a
    /// limit's "until tomorrow" is true for a day at most.
    pub(in crate::app) fn window_facts_change_at(&self, now: u64) -> Option<u64> {
        self.cards
            .values()
            .filter_map(|runtime| match runtime {
                CardRuntime::Chat(runtime) => runtime.limit_fact_changes_at(now),
                _ => None,
            })
            .chain(self.waiting_facts_change_at(now))
            .min()
    }

    /// Single-card equivalent of [`Self::window_facts`] with identical
    /// precedence: `refused_starts` overrides runtime `limit_fact`, which
    /// overrides daemon `waiting_facts`.
    pub(in crate::app) fn window_fact_for_card(&self, card: CardId, now: u64) -> Option<Fact> {
        if let Some(fact) = self.notification_ui.refused_starts.get(&card) {
            return Some(fact.clone());
        }
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card)
            && let Some(fact) = runtime.limit_fact()
        {
            return Some(fact);
        }
        self.waiting_fact_for_card(card, now)
    }

    /// Every row that speaks for a chat whose usage limit changed says so, and
    /// the count of failed agents leaves out one its limit stopped.
    pub(in crate::app) fn refresh_limit_rows(&mut self) {
        self.refresh_sidebar_channels();
        self.refresh_candidate_halts();
        self.sync_decision_inbox_summary();
    }

    /// Every open chat that left something unfinished, by its pane.
    fn unfinished_cards(&self) -> impl Iterator<Item = (CardId, &Fact)> {
        let limit = if self.notification_ui.unfinished.is_empty() {
            0
        } else {
            usize::MAX
        };
        self.durable
            .cards
            .iter()
            .take(limit)
            .filter(|card| card.existence.is_open())
            .filter_map(|card| Some((card.id, self.notification_ui.unfinished.fact(card)?)))
    }

    /// What the rows say of the open chats: what they left unfinished, and
    /// what `window` says of them.
    pub(in crate::app) fn row_facts<'a>(
        &'a self,
        window: &'a BTreeMap<CardId, Fact>,
    ) -> impl Iterator<Item = (CardId, &'a Fact)> {
        let unfinished = &self.notification_ui.unfinished;
        let limit = if unfinished.is_empty() { 0 } else { usize::MAX };
        self.durable
            .cards
            .iter()
            .take(limit)
            .filter(|card| card.existence.is_open())
            .filter_map(|card| {
                let fact = unfinished.fact_beside(card, window.get(&card.id))?;
                Some((card.id, fact))
            })
            .chain(window.iter().map(|(card, fact)| (*card, fact)))
    }
}
