//! What a closed chat never sent, as the picker lists it: read from the
//! drafts the window keeps for closed chats, so its row says so, its preview
//! shows the text, and a search finds the words.
//!
//! A chat never started has no transcript to be found by, so its kept draft
//! is all that lists it.
use super::*;
use crate::model::KeptChatDraft;

/// The most of one message the preview lays out, whose lines hold it to less.
const SHOWN_CHARS: usize = 2_000;
/// The most messages, and the most files, it names.
const SHOWN_ITEMS: usize = 20;
/// The most of a draft a search looks in.
const SEARCHED_CHARS: usize = 16 * 1024;
/// The most of a message's first line that names a chat never started.
const TITLE_CHARS: usize = 120;

/// The unsent work of one closed chat, no more of it than the picker needs.
/// It holds the reader's private words, so it has no `Debug` that could put
/// them in a log.
pub(super) struct Unsent {
    /// How each message begins, in the order they were written.
    pub(super) messages: Vec<String>,
    /// What the attached files are called.
    pub(super) files: Vec<String>,
    /// What a search looks in, a message or a file each.
    pub(super) words: Vec<String>,
    /// Whether the conversation may have received some of it as it closed.
    doubtful: bool,
}

/// The messages of `draft`, oldest first. `returned` is whether its queue
/// already went back to the reader.
fn messages(draft: &KeptChatDraft, returned: bool) -> impl Iterator<Item = &str> {
    let sent = draft.unconfirmed.iter().map(|sent| sent.text.as_str());
    let waiting = draft.waiting.iter().filter(move |_| !returned);
    sent.chain(waiting.map(|message| message.text.as_str()))
        .chain(std::iter::once(draft.text.as_str()))
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn files(draft: &KeptChatDraft, returned: bool) -> impl Iterator<Item = &chat::Attachment> {
    let sent = draft.unconfirmed.iter().flat_map(|sent| &sent.attachments);
    let waiting = draft.waiting.iter().filter(move |_| !returned);
    sent.chain(waiting.flat_map(|message| &message.attachments))
        .chain(&draft.attachments)
}

/// Whether `draft` has been kept for as long as one is, so it is let go.
pub(super) fn expired(draft: &KeptChatDraft) -> bool {
    unix_millis().saturating_sub(draft.closed_at_unix_ms) > KeptChatDraft::RETENTION_MS
}

impl Unsent {
    /// What `draft` holds, or `None` for no words and no file.
    pub(super) fn of(draft: &KeptChatDraft, returned: bool) -> Option<Self> {
        let begins = |text: &str| text.chars().take(SHOWN_CHARS).collect::<String>();
        let shown: Vec<_> = messages(draft, returned)
            .take(SHOWN_ITEMS)
            .map(begins)
            .collect();
        let files: Vec<_> = files(draft, returned)
            .take(SHOWN_ITEMS)
            .map(chat::Attachment::label)
            .collect();
        if shown.is_empty() && files.is_empty() {
            return None;
        }
        let mut left = SEARCHED_CHARS;
        let mut words = Vec::new();
        for text in files
            .iter()
            .map(String::as_str)
            .chain(messages(draft, returned))
        {
            if left == 0 {
                break;
            }
            let text: String = text.chars().take(left).collect();
            left -= text.chars().count();
            words.push(text);
        }
        // A queue nobody saw the end of may have been sent.
        let queue_in_doubt =
            !returned && draft.confirmed_waiting.is_none() && !draft.waiting.is_empty();
        Some(Self {
            messages: shown,
            files,
            words,
            doubtful: draft.sending || !draft.unconfirmed.is_empty() || queue_in_doubt,
        })
    }

    pub(super) fn label(&self) -> &'static str {
        if self.doubtful {
            "May not have been sent"
        } else {
            "Unsent message"
        }
    }

    /// The first line written, or the first file: what tells a chat never
    /// started from the others.
    pub(super) fn beginning(&self) -> Option<String> {
        self.messages
            .iter()
            .find_map(|text| text.lines().map(str::trim).find(|line| !line.is_empty()))
            .or_else(|| self.files.first().map(String::as_str))
            .map(|line| line.chars().take(TITLE_CHARS).collect())
    }
}

impl Cagents {
    fn kept_queue_returned(&self, card: CardId, draft: &KeptChatDraft) -> bool {
        draft
            .confirmed_waiting
            .as_ref()
            .and_then(|proof| proof.receipt_key())
            .is_some_and(|key| self.returned_chat_queue(card, key))
    }

    /// Whether reopening the closed chat `entry` puts words or files of it
    /// back in a message box. While its conversation is open in a pane, that
    /// pane's row is the way to them instead.
    pub(super) fn offers_unsent_work(&self, entry: &SavedConversation) -> bool {
        let Some(draft) = self
            .durable
            .kept_chat_drafts
            .get(&entry.card)
            .filter(|draft| !expired(draft))
        else {
            return false;
        };
        let returned = self.kept_queue_returned(entry.card, draft);
        if messages(draft, returned).next().is_none() && files(draft, returned).next().is_none() {
            return false;
        }
        // A queue its stopped agent confirmed opens in a new chat, whatever
        // else is open.
        if self.recoverable_queued_draft(entry).is_some() {
            return true;
        }
        if entry.session.launch.session_id.is_none() && self.kept_beside_open_terminal(entry.card) {
            return false;
        }
        self.conversation_holder(&entry.session, true).is_none()
    }

    /// What the row of the closed chat `entry` says it had not sent.
    pub(super) fn unsent_work(&self, entry: &SavedConversation) -> Option<Unsent> {
        if !self.offers_unsent_work(entry) {
            return None;
        }
        let draft = self.durable.kept_chat_drafts.get(&entry.card)?;
        Unsent::of(draft, self.kept_queue_returned(entry.card, draft))
    }

    /// The open pane that holds the conversation of `session`, or is being
    /// reopened for it. To `recover_draft`, one that only reads its history
    /// does not count, having no message box to take it.
    pub(super) fn conversation_holder(
        &self,
        session: &chat::Session,
        recover_draft: bool,
    ) -> Option<CardId> {
        let unnamed = session.launch.session_id.is_none();
        self.existing_conversation_card_where(session, |card| {
            let CardKind::Chat(held) = &card.kind else {
                return !unnamed;
            };
            // Chats their agent has not named are not one conversation for
            // being in one folder.
            if unnamed && held.id != session.id {
                return false;
            }
            !recover_draft
                || !self.durable.local_only_cards.contains(&card.id)
                || !(self.reopen_awaits_stop_for_history(card.id)
                    || self.chat_only_holds_history(card.id, held))
        })
    }
}
