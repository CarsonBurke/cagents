//! What the daemon says stopped chats left unfinished, by the panes that show
//! them. The daemon decides what is unfinished and in which words; a window
//! only finds the pane.
use super::*;
use crate::{
    chat::{
        Session,
        unfinished::{Chat, Fact, Request},
    },
    control::ControlError,
};

#[derive(Default)]
pub(in crate::app) struct Unfinished {
    chats: Vec<Chat>,
    sessions: HashMap<TerminalId, usize>,
    conversations: HashMap<String, usize>,
}

impl Unfinished {
    fn new(chats: Vec<Chat>) -> Self {
        let mut unfinished = Self::default();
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
    sent: &mut Vec<Chat>,
) -> Result<(), String> {
    let chats = match client.chat_unfinished(Request::Read) {
        Ok(reply) => reply.unwrap_or_default().chats,
        Err(error @ ControlError::Remote { .. }) => {
            tracing::debug!(%error, "the daemon did not say which chats are unfinished");
            return Ok(());
        }
        Err(error) => return Err(error.to_string()),
    };
    if chats == *sent {
        return Ok(());
    }
    sent.clone_from(&chats);
    sender
        .send_blocking(Action::Unfinished(chats))
        .map_err(|error| error.to_string())
}

impl Cagents {
    pub(super) fn unfinished_changed(&mut self, chats: Vec<Chat>) {
        self.notification_ui.unfinished = Unfinished::new(chats);
        self.refresh_sidebar_channels();
    }

    /// The person says `row`'s stopped chats left nothing to do.
    pub(in crate::app) fn mark_row_done(&mut self, row: sidebar::SelectionRow) {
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
            _ => return,
        };
        self.settle_cards(&cards);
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
                CardKind::Chat(session) => Some(unfinished.chat(session)?.session),
                _ => None,
            })
            .collect();
        if settled.is_empty() {
            return;
        }
        // Shown at once; the daemon tells every window.
        let chats = unfinished
            .chats
            .iter()
            .filter(|chat| !settled.contains(&chat.session))
            .cloned()
            .collect();
        self.notification_ui
            .changed(|pending| pending.settled.extend(settled));
        self.unfinished_changed(chats);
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
