//! What the daemon says stopped chats left unfinished, by the panes that show
//! them. The daemon decides what is unfinished and in which words; a window
//! only finds the pane.
use super::*;
use crate::{
    chat::{
        Session,
        unfinished::{Chat, Fact, Reply, Request},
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
}

impl Unfinished {
    fn new(Reply { chats, settled, .. }: Reply) -> Self {
        let mut unfinished = Self {
            settled: settled.into_iter().collect(),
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

    pub(in crate::app) fn settled(&self) -> &HashSet<TerminalId> {
        &self.settled
    }

    /// What the chat `card` shows left unfinished: itself, or an earlier
    /// session of its conversation.
    pub(in crate::app) fn fact(&self, card: &CardState) -> Option<&Fact> {
        let CardKind::Chat(session) = &card.kind else {
            return None;
        };
        Some(&self.chat(session)?.fact)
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
            tracing::debug!(%error, "the daemon did not say which chats are unfinished");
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
        self.refresh_sidebar_channels();
        self.sync_decision_inbox_summary();
    }

    /// Every open chat whose last run went wrong, and how, until it is
    /// tried again, carries on or is marked as done.
    fn failures(&self) -> impl Iterator<Item = (CardId, sidebar::Failure)> {
        self.unfinished_cards()
            .filter_map(|(card, fact)| Some((card, sidebar::Failure::of(fact)?)))
    }

    /// Gives the sidebar the failures its marks and rows show.
    pub(in crate::app) fn sync_failures(&mut self) {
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
            sidebar::SelectionRow::Card(card) => {
                self.row_unfinished_cards(sidebar::ChatRow::Card(card))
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

    /// The person says the chats `cards` show left nothing to do.
    pub(in crate::app) fn settle_cards(&mut self, cards: &BTreeSet<CardId>) {
        let unfinished = &self.notification_ui.unfinished;
        let settled: HashSet<_> = self
            .durable
            .cards
            .iter()
            .filter(|card| cards.contains(&card.id))
            .filter_map(|card| match &card.kind {
                CardKind::Chat(session) => Some(unfinished.chat(session)?.session),
                _ => None,
            })
            .collect();
        if settled.is_empty() {
            return;
        }
        // Shown at once; the daemon tells every window.
        let reply = Reply {
            chats: unfinished
                .chats
                .iter()
                .filter(|chat| !settled.contains(&chat.session))
                .cloned()
                .collect(),
            settled: unfinished.settled.union(&settled).copied().collect(),
            ..Reply::default()
        };
        self.notification_ui
            .changed(|pending| pending.settled.extend(settled));
        self.unfinished_changed(reply);
    }

    /// The open chats outside the channels that `row` speaks for and that
    /// left something unfinished.
    fn row_unfinished_cards(&self, row: sidebar::ChatRow) -> BTreeSet<CardId> {
        self.sidebar_state
            .chat_rows(
                &self.durable,
                &self.sidebar_model.projects,
                self.unfinished_cards().map(|(card, _)| (card, card)),
            )
            .remove(&row)
            .unwrap_or_default()
            .into_iter()
            .collect()
    }

    /// Every open chat that left something unfinished, by its pane.
    pub(in crate::app) fn unfinished_cards(&self) -> impl Iterator<Item = (CardId, &Fact)> {
        self.durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .filter_map(|card| Some((card.id, self.notification_ui.unfinished.fact(card)?)))
    }
}
