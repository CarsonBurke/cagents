//! What a closed chat never sent, as the picker lists it: read from the
//! drafts the window keeps for closed chats, so its row says so, its preview
//! shows the text, and a search finds the words.
//!
//! A chat never started has no transcript to be found by, so its kept draft
//! is all that lists it.
use super::*;
use crate::model::{KeptChatDraft, SentAfter};

/// The most of one message the preview lays out, whose lines hold it to less.
const SHOWN_CHARS: usize = 2_000;
/// The most messages, and the most files, it names.
const SHOWN_ITEMS: usize = 20;
/// The most of it a search looks in, as of what a transcript's messages
/// asked: each row in view is looked through again whenever it is drawn.
const SEARCHED_CHARS: usize = 1_500;
/// The most of a message's first line that names a chat never started.
const TITLE_CHARS: usize = 120;

/// How long before it is let go of the preview says so.
const LAST_DAYS_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// The unsent work of one conversation, no more of it than the picker needs.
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
    /// Whether some of it was saved only by its beginning. Who wrote that isn't
    /// always known.
    pub(super) cut: bool,
    /// When the first of it is let go of, in Unix milliseconds.
    kept_until_unix_ms: i64,
}

/// The person's messages that were still queued as `draft` was kept, unless
/// they already went back to them. What another agent sent isn't theirs.
fn waiting(draft: &KeptChatDraft, returned: bool) -> impl Iterator<Item = &chat::QueuedMessage> {
    draft.persons_waiting().filter(move |_| !returned)
}

fn trimmed(text: Cow<'_, str>) -> Cow<'_, str> {
    match text {
        Cow::Borrowed(text) => Cow::Borrowed(text.trim()),
        Cow::Owned(text) => Cow::Owned(text.trim().to_owned()),
    }
}

/// The messages of `draft`, oldest first. `returned` is whether its queue
/// already went back to the reader.
fn messages(draft: &KeptChatDraft, returned: bool) -> impl Iterator<Item = Cow<'_, str>> {
    let sent = draft.unconfirmed.iter().map(|sent| sent.text.as_str());
    let waiting = waiting(draft, returned).filter_map(|message| match message.cut_text() {
        Some(beginning) => Some(Cow::Borrowed(beginning)),
        None => message.persons_text(),
    });
    sent.map(Cow::Borrowed)
        .chain(waiting)
        .chain(std::iter::once(Cow::Borrowed(draft.text.as_str())))
        .filter(|text| !text.trim().is_empty())
        .map(trimmed)
}

fn files(draft: &KeptChatDraft, returned: bool) -> impl Iterator<Item = &chat::Attachment> {
    let sent = draft.unconfirmed.iter().flat_map(|sent| &sent.attachments);
    let waiting = waiting(draft, returned);
    sent.chain(waiting.flat_map(|message| &message.attachments))
        .chain(&draft.attachments)
}

/// Whether the conversation may have received some of `draft` as it closed.
fn in_doubt(draft: &KeptChatDraft, returned: bool) -> bool {
    // A queue nobody saw the end of may have been sent.
    let queue = draft.confirmed_waiting.is_none() && waiting(draft, returned).next().is_some();
    draft.sending || !draft.unconfirmed.is_empty() || queue
}

/// Whether `draft` has been kept for as long as one is, so it is let go.
pub(super) fn expired(draft: &KeptChatDraft) -> bool {
    unix_millis().saturating_sub(draft.closed_at_unix_ms) > KeptChatDraft::RETENTION_MS
}

impl Unsent {
    /// What `drafts` of one conversation hold, oldest first, or `None` for no
    /// words and no file. `undelivered` names the files kept beside them that
    /// a device never received.
    pub(super) fn of(
        drafts: &[&KeptChatDraft],
        returned: bool,
        undelivered: Vec<String>,
    ) -> Option<Self> {
        let written = || {
            drafts
                .iter()
                .flat_map(move |draft| messages(draft, returned))
        };
        let begins = |text: Cow<'_, str>| text.chars().take(SHOWN_CHARS).collect::<String>();
        let shown: Vec<_> = written().take(SHOWN_ITEMS).map(begins).collect();
        let files: Vec<_> = drafts
            .iter()
            .flat_map(|draft| files(draft, returned))
            .map(chat::Attachment::label)
            .chain(undelivered)
            .take(SHOWN_ITEMS)
            .collect();
        if shown.is_empty() && files.is_empty() {
            return None;
        }
        let mut left = SEARCHED_CHARS;
        let mut words = Vec::new();
        let named = files.iter().map(|file| Cow::Borrowed(file.as_str()));
        for text in named.chain(written()) {
            if left == 0 {
                break;
            }
            let text: String = text.chars().take(left).collect();
            left -= text.chars().count();
            words.push(text);
        }
        Some(Self {
            messages: shown,
            files,
            words,
            cut: drafts
                .iter()
                .flat_map(|draft| waiting(draft, returned))
                .any(|message| message.cut_text().is_some()),
            doubtful: drafts.iter().any(|draft| in_doubt(draft, returned)),
            kept_until_unix_ms: drafts
                .iter()
                .map(|draft| draft.closed_at_unix_ms)
                .min()?
                .saturating_add(KeptChatDraft::RETENTION_MS),
        })
    }

    /// Until when it is kept, once that is within a week of `now`.
    pub(super) fn ends(&self, now: i64) -> Option<String> {
        if self.kept_until_unix_ms.saturating_sub(now) > LAST_DAYS_MS {
            return None;
        }
        let until = crate::ui_controls::timestamp_ms(self.kept_until_unix_ms.try_into().ok()?)?;
        crate::ui_controls::Calendar::at_unix_ms(now.try_into().ok()?).until(until)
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
            .or_else(|| self.carried.aside_kept_draft(entry.card))
            .filter(|draft| !expired(draft) && !self.is_discarded(entry.card))
        else {
            return false;
        };
        let returned = self.kept_queue_returned(entry.card, draft);
        if messages(draft, returned).next().is_none()
            && files(draft, returned).next().is_none()
            && self.kept_attachment_names(entry.card).is_empty()
        {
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

    /// What the row of the chat `entry` says was not sent: what it kept when
    /// it closed, or, where it is open again, what panes closed here still
    /// keep for it. The queue of one of those doesn't come back to an open
    /// chat, so it isn't offered there.
    pub(super) fn unsent_work(&self, entry: &SavedConversation) -> Option<Unsent> {
        if entry.open {
            let undelivered = self
                .closed_panes_of_open_chat(entry)
                .into_iter()
                .flat_map(|card| self.kept_attachment_names(card))
                .collect();
            return Unsent::of(&self.kept_for_open_chat(entry), true, undelivered);
        }
        if !self.offers_unsent_work(entry) {
            return None;
        }
        let draft = self
            .durable
            .kept_chat_drafts
            .get(&entry.card)
            .or_else(|| self.carried.aside_kept_draft(entry.card))?;
        Unsent::of(
            &[draft],
            self.kept_queue_returned(entry.card, draft),
            self.kept_attachment_names(entry.card),
        )
    }

    /// The drafts panes closed here keep for the open chat `entry`, oldest
    /// first.
    fn kept_for_open_chat(&self, entry: &SavedConversation) -> Vec<&KeptChatDraft> {
        self.closed_panes_of_open_chat(entry)
            .iter()
            .filter_map(|card| self.durable.kept_chat_drafts.get(card))
            .collect()
    }

    /// The panes that keep those drafts, in the same order.
    pub(super) fn closed_panes_of_open_chat(&self, entry: &SavedConversation) -> Vec<CardId> {
        let mut kept = if self.open_outside_window(entry) {
            self.kept_text_of(&entry.session)
        } else {
            self.existing_conversation_card(&entry.session, None)
                .map_or_else(Vec::new, |card| self.kept_text_for(card))
        };
        kept.sort_unstable();
        kept.into_iter()
            .map(|(_, card)| card)
            .filter(|card| !self.is_discarded(*card))
            .collect()
    }

    /// Copies the words kept here for the chat `entry`, which another window
    /// has open, so the person can go on with them there. They stay kept, as
    /// a copy is easily lost, but from then on may have been sent. `None`
    /// where no words are kept.
    pub(super) fn copy_unsent_words(&mut self, entry: &SavedConversation) -> Option<Task<Message>> {
        let kept = self.kept_for_open_chat(entry);
        let words: Vec<_> = kept
            .iter()
            .flat_map(|draft| messages(draft, true))
            .collect();
        if words.is_empty() {
            return None;
        }
        let words = words.join("\n");
        let files = kept.iter().any(|draft| files(draft, true).next().is_some())
            || self
                .closed_panes_of_open_chat(entry)
                .into_iter()
                .any(|card| !self.kept_attachment_names(card).is_empty());
        let mut said = "This chat is open in another window, so its unsent message was copied. Paste it there.".to_owned();
        said.push_str(if files {
            " It stays kept here too, with its files."
        } else {
            " It stays kept here too."
        });
        if kept.iter().any(|draft| in_doubt(draft, true)) {
            said.push_str(" It may have been sent already, so check the chat first.");
        }
        for card in self.closed_panes_of_open_chat(entry) {
            let drafts = &mut Arc::make_mut(&mut self.durable).kept_chat_drafts;
            // This window doesn't see what is sent in the other one, so
            // nothing can tell later which message was this.
            if let Some(draft) = drafts.get_mut(&card)
                && !draft.sending
                && !draft.text.trim().is_empty()
            {
                draft.sending = true;
                draft.sent_after = SentAfter::Unseen;
            }
        }
        self.persist();
        let copied = self.handle_chat_ui(chat_ui::Action::CopyLiteral(words));
        self.close_resume();
        self.status = Some(TransientNotice::success(Raised::Asked, said));
        Some(copied)
    }

    /// What opening the closed chat of `row`, whose folder is gone, does with
    /// its unsent message while its agent isn't known to have stopped. Until
    /// then the message can't go to a new chat, as the agent may yet send
    /// what waited.
    pub(super) fn unsent_while_agent_runs(&self, row: &Row) -> Option<&'static str> {
        let Source::Saved(entry) = &row.source else {
            return None;
        };
        if row.unsent.is_none()
            || self.recoverable_queued_draft(entry).is_some()
            || !self.has_background_close(&entry.session)
        {
            return None;
        }
        Some(if entry.session.launch.reads_history_once_gone() {
            "Its folder no longer exists, so it opens read-only. Its unsent message stays kept."
        } else {
            "Its folder no longer exists, but its agent hasn't stopped yet."
        })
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
