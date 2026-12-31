//! Closing a chat's card leaves its conversation in history, so the reader
//! can open it again, as a new card. What they had written but not sent goes
//! with it: the composer's text and attachments, a first message or
//! follow-ups held for the next turn, and what the provider was still
//! holding when the close stopped it. The card that reopens the
//! conversation takes all of it back into its composer, less anything the
//! conversation shows arrived.
//!
//! The window keeps this with its workspace, so it survives a restart, for
//! every closed chat, for as long as [`KeptChatDraft::RETENTION_MS`]. Only
//! what the reader confirmed a close discards is not kept. Attachments its
//! device never received are kept too, in [`State::kept_attachments`], and
//! only as long as this window's files last.
use super::*;
use crate::model::{ConfirmedQueueSource, KeptChatDraft, SentAfter, UnconfirmedMessage};

/// The most room the images closed chats' devices never received take. The
/// oldest give way, and the chat closed last always keeps its own.
const KEPT_ATTACHMENT_BYTES: usize = if cfg!(test) { 1 << 20 } else { 256 << 20 };

/// A message taken anywhere in this window stays taken. Only a saved
/// recipient may make that true of the next window too.
#[derive(Default)]
pub(super) struct ReturnedQueueMessages {
    taken: HashMap<QueueConversation, HashSet<String>>,
    pub(super) drafts: Arc<HashMap<CardId, DraftedQueue>>,
}

impl ReturnedQueueMessages {
    pub(super) fn restore(&mut self, card: CardId, receipt: DraftedQueue) {
        self.taken
            .entry(receipt.conversation.clone())
            .or_default()
            .extend(receipt.ids.iter().cloned());
        Arc::make_mut(&mut self.drafts).insert(card, receipt);
    }

    pub(super) fn take(
        &mut self,
        card: CardId,
        conversation: &QueueConversation,
        id: &str,
    ) -> bool {
        if !conversation.follows_account_moves() || !DraftedQueue::valid_id(id) {
            return true;
        }
        if !self
            .taken
            .entry(conversation.clone())
            .or_default()
            .insert(id.to_owned())
        {
            return false;
        }
        let receipt = Arc::make_mut(&mut self.drafts)
            .entry(card)
            .or_insert_with(|| DraftedQueue::new(conversation.clone()));
        if &receipt.conversation != conversation {
            *receipt = DraftedQueue::new(conversation.clone());
        }
        receipt.remember(id.to_owned());
        true
    }

    fn move_draft(&mut self, from: CardId, to: CardId) {
        if from == to || !self.drafts.contains_key(&from) {
            return;
        }
        let receipts = Arc::make_mut(&mut self.drafts);
        let moved = receipts.remove(&from).expect("the draft's receipt");
        if let Some(current) = receipts.get_mut(&to)
            && current.conversation == moved.conversation
        {
            for id in moved.ids {
                current.remember(id);
            }
        } else {
            receipts.insert(to, moved);
        }
    }

    /// Drop the durable association once the reader has emptied the composer.
    /// An in-progress reopen keeps its draft until it has a saved recipient.
    pub(super) fn checkpoint(
        &mut self,
        state: &mut Arc<WorkspaceState>,
        pending: &HashSet<CardId>,
    ) {
        let kept = |card: &CardId| {
            pending.contains(card)
                || state.chat_drafts.contains_key(card)
                || state.chat_draft_attachments.contains_key(card)
                || state
                    .kept_chat_drafts
                    .get(card)
                    .is_some_and(|draft| !draft.text.is_empty() || !draft.attachments.is_empty())
        };
        if self.drafts.keys().any(|card| !kept(card)) {
            Arc::make_mut(&mut self.drafts).retain(|card, _| kept(card));
        }
        if !Arc::ptr_eq(&state.drafted_chat_queues, &self.drafts)
            && !(state.drafted_chat_queues.is_empty() && self.drafts.is_empty())
        {
            Arc::make_mut(state).drafted_chat_queues = Arc::clone(&self.drafts);
        }
    }
}

impl Cagents {
    /// The files a device didn't receive and the messages the draft did
    /// receive both follow the text, even when its pane changes.
    pub(super) fn move_draft_recovery(&mut self, from: CardId, to: CardId) {
        self.chat_ui.returned_queue_messages.move_draft(from, to);
        self.carried.move_unread_attachments(from, to);
    }
}

fn same_queue_conversation(proof: &ConfirmedQueueSource, recipient: &chat::Session) -> bool {
    QueueConversation::confirmed(proof)
        .is_some_and(|conversation| QueueConversation::of(recipient) == Some(conversation))
}

/// What was kept of a chat's unsent work, and for how long. Of several
/// chats, the greatest speaks for all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::app) enum KeptWork {
    #[default]
    Nothing,
    /// All of it is saved with the window.
    Saved,
    /// Some of it is attachments a device never received. This window has them
    /// again after an update or a crash, and nothing else does.
    UntilWindowCloses,
}

/// What the reader confirmed a close discards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum ConfirmedLoss {
    /// A draft whose conversation couldn't start: the composer is the
    /// message, so nothing is kept.
    Draft,
    /// The first message, still on its way. Anything else written since is
    /// kept.
    FirstMessage,
}

impl ConfirmedLoss {
    /// What answering `question` with its destructive choice discards.
    pub(in crate::app) fn of(question: dialog_ui::Question) -> Option<Self> {
        match question {
            dialog_ui::Question::DiscardUnsentMessage => Some(Self::Draft),
            dialog_ui::Question::StopSendingFirstMessage => Some(Self::FirstMessage),
            _ => None,
        }
    }
}

impl Cagents {
    /// What closing `card` now would keep for its conversation to reopen
    /// with, once `loss` is discarded. Empty when it is not a chat or has
    /// nothing else unsent.
    pub(in crate::app) fn draft_to_keep(
        &self,
        card: CardId,
        loss: Option<ConfirmedLoss>,
    ) -> KeptChatDraft {
        self.collect_unsent_work(card, loss, self.durable.kept_chat_drafts.get(&card))
    }

    /// [`Self::draft_to_keep`] for a close that ends the chat, with what was
    /// typed for its questions, which end with it. Where the agent goes on,
    /// its question does too and keeps them.
    fn draft_of_closing_chat(&self, card: CardId, loss: Option<ConfirmedLoss>) -> KeptChatDraft {
        let draft = self.draft_to_keep(card, loss);
        if self.close_only_removes_pane(card) {
            draft
        } else {
            self.with_words_for_questions(card, draft)
        }
    }

    /// `draft` with what was typed for the questions of `card`'s chat, which
    /// this pane no longer shows, ahead of the rest.
    fn with_words_for_questions(&self, card: CardId, mut draft: KeptChatDraft) -> KeptChatDraft {
        if let Some((words, sent)) = self.words_for_questions(card) {
            draft.text = if draft.text.is_empty() {
                words
            } else {
                format!("{words}\n{}", draft.text)
            };
            // Nothing can tell which part of the text arrived.
            if sent || draft.sending {
                draft.sending = true;
                draft.sent_after = SentAfter::Unseen;
            }
        }
        draft
    }

    fn collect_unsent_work(
        &self,
        card: CardId,
        loss: Option<ConfirmedLoss>,
        kept: Option<&KeptChatDraft>,
    ) -> KeptChatDraft {
        let mut queue = self.chat_waiting_to_save(card);
        // A shared view may still mark the physically retired origin open.
        // Its checked final queue remains separate from an observed queue.
        let confirmed = kept.and_then(|draft| {
            if queue.restored.is_none() {
                queue.restored.clone_from(&draft.restored_queue);
            }
            let proof = draft.confirmed_waiting.as_ref()?;
            queue.messages.clone_from(&draft.waiting);
            Some(proof.clone())
        });
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
            _ => self.chat_ui.parked.get(&card).map(Box::as_ref),
        };
        // Discarding what was not sent says nothing of what may have been.
        let unconfirmed = runtime.map_or_else(
            || {
                self.chat_ui
                    .unconfirmed
                    .get(&card)
                    .cloned()
                    .unwrap_or_default()
            },
            |runtime| {
                runtime
                    .commands
                    .unconfirmed_to_save(commands::Leaving::Chat)
            },
        );
        if loss == Some(ConfirmedLoss::Draft) {
            return KeptChatDraft {
                unconfirmed,
                waiting: if confirmed.is_some() {
                    queue.messages
                } else {
                    Vec::new()
                },
                confirmed_waiting: confirmed,
                restored_queue: queue.restored,
                ..KeptChatDraft::default()
            };
        }
        let (mut text, mut attachments, mut sending) = match runtime {
            Some(runtime) => runtime.kept_draft(loss != Some(ConfirmedLoss::FirstMessage)),
            // A card without a runtime holds its draft where the last one left it.
            None => (
                self.chat_ui.drafts.get(&card).cloned().unwrap_or_default(),
                self.chat_ui
                    .draft_attachments
                    .get(&card)
                    .cloned()
                    .unwrap_or_default(),
                self.chat_ui.sending_on_close.get(&card).cloned(),
            ),
        };
        if runtime.is_none()
            && sending != Some(SentAfter::Different)
            && attachments.is_empty()
            && let Some(delivery) = self.chat_ui.draft_deliveries.get(&card)
            && delivery.matches_draft(&text)
            && self.card_state(card).is_some_and(|state| {
                matches!(&state.kind, CardKind::Chat(session) if delivery.matches_session(session))
            })
        {
            sending = Some(SentAfter::Same(delivery.anchor.clone()));
        }
        if let Some(held) = self.chat_ui.held_for_start.get(&card) {
            text = if text.is_empty() {
                held.text.clone()
            } else {
                sending = sending.map(|_| SentAfter::Unseen);
                format!("{}\n{text}", held.text)
            };
        }
        // Prompts saved for this pane before it reopened and not yet sent
        // are kept as what was written first.
        if let Some(held) = self.chat_ui.held_for_update.get(&card) {
            let written = held.iter().map(|prompt| prompt.text.as_str());
            text = written
                .chain((!text.is_empty()).then_some(text.as_str()))
                .collect::<Vec<_>>()
                .join("\n");
            sending = sending.map(|_| SentAfter::Unseen);
            let mut kept: Vec<_> = held
                .iter()
                .flat_map(|prompt| prompt.attachments.iter().cloned())
                .collect();
            kept.append(&mut attachments);
            attachments = kept;
        }
        // What a chat that stopped left out of its draft was only told of there,
        // so it waits for the chat to be reopened, which tells of it again.
        let notice = match runtime {
            Some(runtime) => runtime.restored_waiting.as_ref(),
            None => self.chat_ui.restored_draft_queues.get(&card),
        };
        if confirmed.is_none()
            && let Some(notice) = notice
        {
            for message in notice.left_out() {
                if !queue.messages.iter().any(|held| held.id == message.id) {
                    queue.messages.push(message.clone());
                }
                if let Some(receipt) = &mut queue.restored {
                    receipt.ids.retain(|id| *id != message.id);
                }
            }
            // Each stop can add to the notice until it is dismissed.
            queue.messages.truncate(chat::QueuedMessage::LIMIT);
        }
        KeptChatDraft {
            text,
            attachments,
            waiting: queue.messages,
            confirmed_waiting: confirmed,
            restored_queue: queue.restored,
            sending: sending.is_some(),
            sent_after: sending.unwrap_or_default(),
            unconfirmed,
            unsent_attachments: self.attachments_left_unsent(card).is_some(),
            ..KeptChatDraft::default()
        }
    }

    /// What the attachments kept from the closed `card` are called, which its
    /// device never received.
    pub(in crate::app) fn kept_attachment_names(&self, card: CardId) -> Vec<String> {
        self.chat_ui
            .kept_attachments
            .get(&card)
            .map_or_else(Vec::new, attachment_inserts::Unsent::names)
    }

    /// The attachments the device of `card`'s chat hasn't received.
    fn attachments_left_unsent(&self, card: CardId) -> Option<attachment_inserts::Unsent> {
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => self.chat_ui.parked.get(&card),
        };
        match runtime {
            Some(runtime) => runtime.attachment_inserts.left_unsent(),
            None => self.chat_ui.unsent_attachments.get(&card).cloned(),
        }
    }

    /// Keeps what `card`'s chat had not sent, as its card closes and before
    /// its runtime is dropped, less what the reader confirmed this close
    /// discards.
    pub(in crate::app) fn keep_unsent_on_close(&mut self, card: CardId) -> KeptWork {
        self.checkpoint_card_recovered_prompts(card);
        let session = match self.card_state(card).map(|state| &state.kind) {
            Some(CardKind::Chat(session)) => session.id,
            Some(CardKind::Terminal(terminal)) => {
                let id = terminal.id;
                if self.chat_has_parked_runtime(card) {
                    return self.keep_chat_on_terminal_return(card, id, None);
                }
                if let Some(origin) = self.terminal_return_draft(id, None)
                    && let Some(draft) = self.durable.kept_chat_drafts.get(&origin)
                    && self.kept_chat_entry(origin).is_some()
                {
                    let unsent = self.chat_ui.kept_attachments.get(&origin).cloned();
                    return self.record_kept_draft(origin, draft.clone(), unsent);
                }
                if !self.chat_ui.drafts.contains_key(&card)
                    && !self.chat_ui.draft_attachments.contains_key(&card)
                    && !self.chat_ui.unsent_attachments.contains_key(&card)
                    && !self.chat_ui.unconfirmed.contains_key(&card)
                    && !self.chat_ui.held_for_update.contains_key(&card)
                    && !self.chat_ui.waiting.contains_key(&card)
                {
                    return KeptWork::Nothing;
                }
                let source = conversion(terminal)
                    .ok()
                    .filter(|chat| chat.launch.session_id.is_some());
                return self.keep_chat_on_terminal_return(card, id, source);
            }
            _ => return KeptWork::Nothing,
        };
        // A confirmation answers for the conversation it asked about, and
        // for a blocked draft only while that draft is still blocked.
        let loss = self
            .chat_ui
            .confirmed_losses
            .remove(&card)
            .filter(|(asked, _)| *asked == session)
            .map(|(_, loss)| loss)
            .filter(|loss| {
                *loss != ConfirmedLoss::Draft || self.blocked_draft_discard(card) == Some(session)
            });
        let draft = self.draft_of_closing_chat(card, loss);
        let unsent = self.attachments_left_unsent(card);
        if !self.close_only_removes_pane(card) {
            self.forget_unsent_answers(card, session);
        }
        self.record_kept_draft(card, draft, unsent)
    }

    /// Keeps what a stopped chat's queue left, as a shared view takes its pane.
    /// The pane goes without asking, as nothing written is left in it, so this
    /// is all that still says a message was queued.
    pub(in crate::app) fn keep_stopped_queue(&mut self, card: CardId) {
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => self.chat_ui.parked.get(&card),
        };
        let left = runtime.is_some_and(|runtime| {
            runtime.restored_waiting.is_some()
                || (runtime.latest_snapshot().exited
                    && runtime.waiting_messages().iter().any(|message| {
                        !(runtime.restored_queue.as_ref())
                            .is_some_and(|receipt| receipt.contains(&message.id))
                    }))
        });
        if left {
            let kept = self.keep_unsent_on_close(card);
            self.report_kept_chat_work(&[(card, kept)]);
        }
    }

    /// A visibility change can remove the pane while the automation keeps
    /// its actor. Save the window's unfinished work for the same CardId.
    pub(in crate::app) fn keep_unsent_on_automation_hide(&mut self, card: CardId) {
        self.checkpoint_card_recovered_prompts(card);
        let draft = self.with_words_for_questions(card, self.draft_to_keep(card, None));
        let unsent = self.attachments_left_unsent(card);
        if let Some(chat) = self.chat_return_session(card) {
            self.forget_unsent_answers(card, chat.id);
        }
        self.forget_archived_work(card);
        let kept = self.record_kept_draft(card, draft, unsent);
        if kept != KeptWork::Nothing {
            self.report_notice(TransientNotice::success(
                Raised::Asked,
                if kept == KeptWork::UntilWindowCloses {
                    "Unsent chat work was kept. Attachments that weren't sent are kept until this window closes. Open the automation agent again to recover it."
                } else {
                    "Unsent chat work was saved. Open the automation agent again to recover it."
                },
            ));
        }
    }

    /// Lets go of what `card` held apart from a runtime, once collected.
    fn forget_archived_work(&mut self, card: CardId) {
        self.forget_saved_chat_draft(card);
        self.chat_ui.held_for_start.remove(&card);
        self.chat_ui.held_for_update.remove(&card);
        self.chat_ui.waiting.remove(&card);
        self.chat_ui.restored_queues.remove(&card);
        self.chat_ui.restored_draft_queues.remove(&card);
    }

    /// Returns any unsent draft, attachments, unconfirmed messages, waiting
    /// queue, and `returned_chat_queues` pointer held on the unattached pane
    /// `from` back to its saved origin `origin` in `durable.kept_chat_drafts`.
    ///
    /// Used when a live-agent attach falls back to an unsaved `Reopening`
    /// preparation or read-only history reader, so `persistent_workspace()`
    /// continues to save the draft on disk and `start_reopened` reclaims it
    /// once preparation succeeds.
    pub(in crate::app) fn return_unsent_to_origin(&mut self, from: CardId, origin: CardId) {
        let existing = self.durable.kept_chat_drafts.get(&origin).cloned();
        let mut draft = self.collect_unsent_work(from, None, existing.as_ref());
        if !draft.sending
            && draft.attachments.is_empty()
            && let Some(delivery) = self.chat_ui.draft_deliveries.get(&from)
            && delivery.matches_draft(&draft.text)
            && self.card_state(origin).is_some_and(|state| {
                matches!(&state.kind, CardKind::Chat(session) if delivery.matches_session(session))
            })
        {
            draft.sending = true;
            draft.sent_after = SentAfter::Same(delivery.anchor.clone());
        }
        if let Some(existing) = existing.as_ref() {
            if draft.text.is_empty() {
                draft.text.clone_from(&existing.text);
            }
            if draft.attachments.is_empty() {
                draft.attachments.clone_from(&existing.attachments);
            }
            if draft.unconfirmed.is_empty() {
                draft.unconfirmed.clone_from(&existing.unconfirmed);
            }
            if draft.returned_terminal.is_none() {
                draft.returned_terminal = existing.returned_terminal;
            }
        }
        let unsent = self
            .attachments_left_unsent(from)
            .or_else(|| self.chat_ui.kept_attachments.get(&origin).cloned());
        draft.unsent_attachments = unsent.is_some();
        self.move_draft_recovery(from, origin);
        self.forget_archived_work(from);
        if self.durable.returned_chat_queues.contains_key(&origin)
            && let Some(queues) = Arc::make_mut(&mut self.durable)
                .returned_chat_queues
                .get_mut(&origin)
        {
            for recipient in queues.values_mut().filter(|target| **target == Some(from)) {
                *recipient = Some(origin);
            }
        }
        let _ = self.record_kept_draft(origin, draft, unsent);
    }

    /// Keeps `draft` under `card`, with the attachments `unsent` it says a
    /// device never received.
    fn record_kept_draft(
        &mut self,
        card: CardId,
        mut draft: KeptChatDraft,
        unsent: Option<attachment_inserts::Unsent>,
    ) -> KeptWork {
        match unsent.filter(|_| draft.unsent_attachments) {
            Some(unsent) => {
                self.chat_ui.kept_attachments.insert(card, unsent);
            }
            None => {
                draft.unsent_attachments = false;
                self.chat_ui.kept_attachments.remove(&card);
            }
        }
        if !draft.has_saved_data() {
            if self.durable.kept_chat_drafts.contains_key(&card) {
                Arc::make_mut(&mut self.durable)
                    .kept_chat_drafts
                    .remove(&card);
            }
            return KeptWork::Nothing;
        }
        let has_work = draft.holds_unsent_work();
        let now = unix_millis();
        draft.closed_at_unix_ms = now;
        Arc::make_mut(&mut self.durable)
            .kept_chat_drafts
            .insert(card, draft);
        self.retain_kept_work(now);
        if !has_work || !self.durable.kept_chat_drafts.contains_key(&card) {
            KeptWork::Nothing
        } else if self.chat_ui.kept_attachments.contains_key(&card) {
            KeptWork::UntilWindowCloses
        } else {
            KeptWork::Saved
        }
    }

    /// Lets go of the kept drafts past their bounds, and of the attachments
    /// kept with them, which it says: their chats were promised them for as
    /// long as the window is open.
    fn retain_kept_work(&mut self, now: i64) {
        let drafts = &mut Arc::make_mut(&mut self.durable).kept_chat_drafts;
        KeptChatDraft::retain_recent(drafts, now);
        let kept = &mut self.chat_ui.kept_attachments;
        let mut lost = Vec::new();
        kept.retain(|card, _| {
            let holds = drafts
                .get(card)
                .is_some_and(|draft| draft.unsent_attachments);
            if !holds {
                lost.push(*card);
            }
            holds
        });
        let mut newest = kept
            .iter()
            .map(|(card, unsent)| (drafts[card].closed_at_unix_ms, *card, unsent.byte_len()))
            .collect::<Vec<_>>();
        newest.sort_unstable_by(|a, b| b.cmp(a));
        let mut held = 0;
        for (index, (_, card, bytes)) in newest.into_iter().enumerate() {
            held += bytes;
            if index == 0 || held <= KEPT_ATTACHMENT_BYTES {
                continue;
            }
            kept.remove(&card);
            lost.push(card);
            if let Some(draft) = drafts.get_mut(&card) {
                draft.unsent_attachments = false;
                if !draft.has_saved_data() {
                    drafts.remove(&card);
                }
            }
        }
        if lost.is_empty() {
            return;
        }
        let chats = lost
            .into_iter()
            .map(|card| {
                self.notice_pane_name(card)
                    .unwrap_or_else(|| "a closed chat".to_owned())
            })
            .collect::<Vec<_>>()
            .join(", ");
        self.report_notice(TransientNotice::warning(
            Raised::Asked,
            format!("Attachments that weren't sent from {chats} are no longer kept, as a window keeps only so much of closed chats. Attach them again if you still need them."),
        ));
    }

    /// Follows a kept draft moved from closed card `from` to closed card `to`.
    pub(in crate::app) fn move_kept_attachments(&mut self, from: CardId, to: CardId) {
        if let Some(unsent) = self.chat_ui.kept_attachments.remove(&from) {
            self.chat_ui.kept_attachments.insert(to, unsent);
        }
        self.move_draft_recovery(from, to);
    }

    /// Key the draft separately from the pane, whose saved descriptor is
    /// changing into a terminal. A later reuse of the pane cannot claim it.
    pub(super) fn keep_chat_on_terminal_return(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        source: Option<chat::Session>,
    ) -> KeptWork {
        let Some(source) = source.or_else(|| self.chat_return_session(card)) else {
            return KeptWork::Nothing;
        };
        let existing = self.terminal_return_draft(terminal, Some(&source));
        let draft = self.collect_unsent_work(
            card,
            None,
            existing.and_then(|origin| self.durable.kept_chat_drafts.get(&origin)),
        );
        let mut draft = self.with_words_for_questions(card, draft);
        if existing.is_none() && draft.is_empty() {
            return KeptWork::Nothing;
        }
        draft.returned_terminal = Some(terminal);
        let unsent = self.attachments_left_unsent(card);
        let origin = existing.unwrap_or_default();
        if existing.is_none()
            && !self.save_closed_draft_origin(card, origin, source, "chat returned to terminal")
        {
            return KeptWork::Nothing;
        }
        self.move_draft_recovery(card, origin);
        self.record_kept_draft(origin, draft, unsent)
    }

    fn save_closed_draft_origin(
        &mut self,
        card: CardId,
        origin: CardId,
        source: chat::Session,
        reason: &str,
    ) -> bool {
        let Some(mut archive) = self.card_state(card).cloned() else {
            return false;
        };
        archive.title = self.card_display_title(&archive).to_owned();
        archive.id = origin;
        archive.existence = super::super::project_ui::removed_existence(reason);
        archive.kind = CardKind::Chat(source);
        Arc::make_mut(&mut self.durable).cards.push(archive);
        true
    }

    pub(in crate::app) fn terminal_return_draft(
        &self,
        terminal: TerminalId,
        source: Option<&chat::Session>,
    ) -> Option<CardId> {
        self.durable
            .kept_chat_drafts
            .iter()
            .filter(|(_, draft)| draft.returned_terminal == Some(terminal))
            .filter(|(id, _)| {
                source.is_none_or(|source| {
                    self.card_state(**id).is_some_and(|state| {
                        matches!(&state.kind, CardKind::Chat(saved)
                        if super::super::resume_ui::same_conversation(saved, source))
                    })
                })
            })
            .max_by_key(|(id, draft)| (draft.closed_at_unix_ms, **id))
            .map(|(id, _)| *id)
    }

    /// A successful terminal-to-chat handoff can reclaim its own draft
    /// before the new runtime reconciles the saved queue.
    pub(super) fn reclaim_terminal_return_draft(
        &mut self,
        card: CardId,
        requested: &chat::Session,
        confirmed: &chat::Session,
    ) {
        let Some(source) = requested.terminal.as_ref() else {
            return;
        };
        if !self.card_state(card).is_some_and(
            |state| matches!(&state.kind, CardKind::Terminal(current) if current.id == source.id),
        ) {
            return;
        }
        let origin = super::super::resume_ui::same_conversation(requested, confirmed)
            .then(|| self.terminal_return_draft(source.id, Some(confirmed)))
            .flatten();
        self.reclaim_terminal_archive(card, source.id, origin);
    }

    /// Another window switched `card`'s chat to `terminal`. What this window
    /// had not sent waits with its conversation, which that terminal can
    /// leave for another before the pane is a chat again.
    pub(in crate::app) fn keep_chat_on_shared_terminal(
        &mut self,
        card: CardId,
        terminal: &TerminalSession,
    ) {
        // A message on its way back is kept with the queue that lists it. One
        // the provider has let go of is only here.
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            let last = runtime.latest_snapshot();
            runtime.settle_recalls(&last);
        }
        // A message written in a draft goes with the conversation that was
        // started from it, though this window never saw it as a chat.
        let started = self
            .chat_return_session(card)
            .filter(chat::Session::is_unstarted)
            .and_then(|_| conversion(terminal).ok())
            .filter(|chat| chat.launch.session_id.is_some());
        let chat = self.chat_return_session(card);
        let kept = self.keep_chat_on_terminal_return(card, terminal.id, started);
        if let Some(chat) = chat {
            self.forget_unsent_answers(card, chat.id);
        }
        if kept != KeptWork::Nothing {
            // A chat that wasn't connected here held it for its pane, which
            // would hand it to whatever chat the pane shows next.
            self.forget_archived_work(card);
            self.report_notice(TransientNotice::success(
                Raised::Background,
                if kept == KeptWork::UntilWindowCloses {
                    "A chat was switched to its terminal in another window. What you hadn't sent comes back when it's a chat again. Attachments that weren't sent are kept until this window closes."
                } else {
                    "A chat was switched to its terminal in another window. What you hadn't sent comes back when it's a chat again."
                },
            ));
        }
    }

    /// Another window made a chat of `terminal`, shown in `card`. What this
    /// window kept comes back only to the conversation it was written for.
    pub(in crate::app) fn reclaim_shared_terminal_draft(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        canonical: &chat::Session,
    ) {
        if self.chat_ui.parked.contains_key(&card) {
            self.keep_chat_on_terminal_return(card, terminal, None);
            self.chat_ui.parked.remove(&card);
        }
        let origin = canonical
            .launch
            .session_id
            .is_some()
            .then(|| self.terminal_return_draft(terminal, Some(canonical)))
            .flatten();
        self.reclaim_terminal_archive(card, terminal, origin);
    }

    fn reclaim_terminal_archive(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        origin: Option<CardId>,
    ) {
        let Some(latest) = self.terminal_return_draft(terminal, None) else {
            return;
        };
        let reclaimed = origin.is_some_and(|origin| self.reclaim_kept_draft_for_actor(origin));
        if reclaimed || origin != Some(latest) {
            // The archive is authoritative when recovered. A different
            // thread cannot inherit this terminal's saved composer mirror.
            self.forget_saved_chat_draft(card);
            self.chat_ui.held_for_update.remove(&card);
            self.chat_ui.waiting.remove(&card);
            self.chat_ui.restored_queues.remove(&card);
            self.chat_ui.restored_draft_queues.remove(&card);
        }
        if let Some(origin) = origin.filter(|_| reclaimed) {
            self.move_chat_draft(origin, card);
        }
    }

    /// The draft of the ended terminal `card`, for the chat continuing its
    /// conversation; see [`Self::reclaim_stopped_terminal_draft`].
    pub(in crate::app) fn reclaim_ended_terminal_draft(&mut self, card: CardId) -> Option<CardId> {
        let CardKind::Terminal(terminal) = &self.card_state(card)?.kind else {
            return None;
        };
        let (terminal, source) = (terminal.id, conversion(terminal).ok()?);
        self.reclaim_stopped_terminal_draft(card, terminal, &source)
    }

    /// The draft kept from the chat a stopped terminal was switched from, for
    /// the chat it is now switched to, whether that continues the conversation
    /// or is empty. Transfer the archive once, and keep exact confirmed queues
    /// on their usual recovery path.
    pub(super) fn reclaim_stopped_terminal_draft(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        source: &chat::Session,
    ) -> Option<CardId> {
        let Some(latest) = self.terminal_return_draft(terminal, None) else {
            // Older saves held only the terminal card's composer.
            return Some(card);
        };
        let origin = self.terminal_return_draft(terminal, Some(source))?;
        if self.durable.kept_chat_drafts[&origin]
            .confirmed_waiting
            .is_some()
        {
            return None;
        }
        let source = self.kept_chat_entry(origin).map(|entry| entry.session.id);
        if let Some(source) = source
            && self.reclaim_kept_draft(origin)
        {
            self.forget_saved_chat_draft(card);
            self.restore_reopened_queue_to_unstarted_draft(origin, source);
            Some(origin)
        } else {
            (origin == latest).then_some(card)
        }
    }

    /// Says that closing chats kept what they had not sent, of what each of
    /// `closed` kept, and offers the chat back where it is only one.
    pub(in crate::app) fn report_kept_chat_work(&mut self, closed: &[(CardId, KeptWork)]) {
        let kept: Vec<_> = closed
            .iter()
            .filter(|(_, kept)| *kept != KeptWork::Nothing)
            .collect();
        let attachments = if kept
            .iter()
            .any(|(_, kept)| *kept == KeptWork::UntilWindowCloses)
        {
            " Attachments that weren't sent are kept until this window closes."
        } else {
            ""
        };
        let notice = match kept[..] {
            [] => return,
            [&(card, _)] => {
                // A terminal's chat keeps its work apart from the terminal.
                let origin = self
                    .card_state(card)
                    .map_or(card, |state| self.returned_reopen_origin(state));
                TransientNotice::success(
                    Raised::Asked,
                    format!("Your unsent message is kept. Find it in Resume chat.{attachments}"),
                )
                .with_key(NoticeKey::KeptDraft(origin))
            }
            _ => TransientNotice::success(
                Raised::Asked,
                format!(
                    "Unsent messages from {} chats are kept. Open Resume chat to get them back.{attachments}",
                    kept.len()
                ),
            ),
        };
        self.report_notice(notice);
    }

    /// Replace the original pane's last observed queue with the exact
    /// stopped actor's final queue. Keep it with the closed draft while
    /// its replacement is still being prepared or after a refusal.
    pub(in crate::app) fn keep_reopened_queue(
        &mut self,
        closed: CardId,
        source: &chat::Session,
        queue: &chat::ExitedQueue,
    ) -> bool {
        let key = completed_queue_key(source.id, &queue.messages);
        if key.is_some_and(|key| self.returned_chat_queue(closed, key)) {
            return false;
        }
        let open_origin = if let Some(card) = self.card_state(closed) {
            if !matches!(&card.kind, CardKind::Chat(current) if current == source) {
                return false;
            }
            card.existence.is_open()
        } else {
            false
        };
        let saved = self.durable.kept_chat_drafts.get(&closed);
        let live_receipt = open_origin
            .then(|| self.chat_waiting_to_save(closed).restored)
            .flatten();
        let receipt = saved
            .and_then(|draft| draft.restored_queue.as_ref())
            .or(live_receipt.as_ref())
            .filter(|receipt| receipt.source == source.id);
        let waiting = queue
            .messages
            .iter()
            .filter(|message| !receipt.is_some_and(|receipt| receipt.contains(&message.id)))
            .cloned()
            .collect::<Vec<_>>();
        let has_waiting = !waiting.is_empty();
        if saved.is_none() && !has_waiting {
            return false;
        }
        let confirmed = has_waiting.then(|| {
            Box::new(ConfirmedQueueSource {
                source: source.clone(),
                account_scope: queue.account_scope,
                confirmed_session: queue.confirmed_session.clone(),
                fingerprint: key.map(|key| key.1),
                direct_queue_ids: None,
            })
        });
        let now = unix_millis();
        let drafts = &mut Arc::make_mut(&mut self.durable).kept_chat_drafts;
        let draft = drafts.entry(closed).or_default();
        draft.confirmed_waiting = confirmed;
        draft.waiting = waiting;
        draft.closed_at_unix_ms = now;
        self.retain_kept_work(now);
        has_waiting
    }

    /// Only an independently captured account of the current running
    /// recipient can claim an exact closed provider's final queue.
    pub(in crate::app) fn restore_attested_reopened_queues(
        &mut self,
        winner: CardId,
        recipient: &chat::Session,
        account: [u8; 32],
    ) -> bool {
        if self.reopen_pending(winner)
            || !self.card_state(winner).is_some_and(|card| {
                card.existence.is_open()
                    && matches!(&card.kind, CardKind::Chat(current) if current == recipient)
            })
        {
            return false;
        }
        let mut waiting: Vec<_> = self
            .durable
            .kept_chat_drafts
            .iter()
            .filter_map(|(closed, draft)| {
                let proof = draft.confirmed_waiting.as_ref()?;
                if *closed == winner
                    || draft.waiting.is_empty()
                    || proof
                        .receipt_key()
                        .is_some_and(|key| self.returned_chat_queue(*closed, key))
                    || proof.account_scope != Some(account)
                    || !same_queue_conversation(proof, recipient)
                    || self
                        .card_state(*closed)
                        .is_some_and(|card| card.existence.is_open())
                {
                    return None;
                }
                Some((
                    draft.closed_at_unix_ms,
                    *closed,
                    proof.source.id,
                    proof.receipt_key(),
                    draft.waiting.clone(),
                ))
            })
            .collect();
        // Each recovered queue is prepended to the composer. Process the
        // newer queues first so the older ones are still read first.
        waiting.sort_unstable_by_key(|(time, card, ..)| std::cmp::Reverse((*time, *card)));
        let mut changed = false;
        for (_, closed, source, key, queue) in waiting {
            changed |=
                self.return_closed_exit_queue(closed, source, key, winner, recipient, &queue);
        }
        changed
    }

    pub(in crate::app) fn has_attested_queue_candidate(&self, recipient: &chat::Session) -> bool {
        self.durable.kept_chat_drafts.iter().any(|(closed, draft)| {
            !draft.waiting.is_empty()
                && draft.confirmed_waiting.as_ref().is_some_and(|proof| {
                    !proof
                        .receipt_key()
                        .is_some_and(|key| self.returned_chat_queue(*closed, key))
                        && proof.account_scope.is_some()
                        && same_queue_conversation(proof, recipient)
                })
        })
    }

    /// What proves the queue the closed pane `origin` kept in `draft`, while any
    /// message of it is the person's and has yet to go back to them.
    pub(in crate::app) fn kept_queue_to_return<'a>(
        &self,
        origin: CardId,
        draft: &'a KeptChatDraft,
    ) -> Option<&'a ConfirmedQueueSource> {
        let proof = draft.confirmed_waiting.as_deref()?;
        let returned = proof
            .receipt_key()
            .is_some_and(|key| self.returned_chat_queue(origin, key));
        (!returned && draft.persons_waiting().next().is_some()).then_some(proof)
    }

    pub(in crate::app) fn returned_chat_queue(&self, origin: CardId, key: ExitedQueueKey) -> bool {
        self.durable
            .returned_chat_queues
            .get(&origin)
            .is_some_and(|queues| queues.contains_key(&key))
    }

    /// A reopened conversation has a new ID, and can be offered a receipt this
    /// window read under an earlier one. Whether a draft already took these
    /// messages. A closed pane still keeping them for the conversation gives
    /// them up to `recipient`, which has them from now on.
    ///
    /// Only these providers' receipts follow a conversation to another ID.
    /// Nothing shows that message IDs never repeat across chats, so they count
    /// only within one conversation. Where either side's isn't known, this
    /// settles nothing: messages returned twice beat messages lost.
    pub(super) fn settle_queue_under_other_ids(
        &mut self,
        recipient: CardId,
        source: &chat::Session,
        (_, fingerprint): ExitedQueueKey,
    ) -> bool {
        if !matches!(source.launch.provider, Provider::Claude | Provider::Codex) {
            return false;
        }
        let Some(conversation) = QueueConversation::of(source) else {
            return false;
        };
        let returned = self
            .durable
            .returned_chat_queues
            .iter()
            .flat_map(|(origin, queues)| queues.keys().map(|key| (*origin, *key)))
            .any(|returned| {
                returned.1.1 == fingerprint
                    && self.chat_ui.returned_queue_conversations.get(&returned)
                        == Some(&conversation)
            });
        let kept: Vec<_> = self
            .durable
            .kept_chat_drafts
            .iter()
            .filter_map(|(closed, draft)| {
                let proof = draft.confirmed_waiting.as_ref()?;
                let key = proof.receipt_key()?;
                (key.1 == fingerprint && same_queue_conversation(proof, source))
                    .then(|| (*closed, key, draft.waiting.clone()))
            })
            .collect();
        for (closed, key, queue) in kept {
            self.checkpoint_returned_chat_queue(closed, key, recipient, Some(conversation.clone()));
            // The checkpoint is saved only while the closed pane still names
            // the chat it held, so it can't be all that keeps these from
            // coming back after a restart.
            self.give_up_kept_queue(closed, key.0, &queue);
        }
        returned
    }

    pub(super) fn checkpoint_returned_chat_queue(
        &mut self,
        origin: CardId,
        key: ExitedQueueKey,
        recipient: CardId,
        conversation: Option<QueueConversation>,
    ) {
        if let Some(conversation) = conversation {
            self.chat_ui
                .returned_queue_conversations
                .entry((origin, key))
                .or_insert(conversation);
        }
        let queues = Arc::make_mut(&mut self.durable)
            .returned_chat_queues
            .entry(origin)
            .or_default();
        if let std::collections::btree_map::Entry::Vacant(entry) = queues.entry(key) {
            entry.insert(Some(recipient));
            self.chat_ui.pending_queue_checkpoints.insert((origin, key));
        }
    }

    pub(in crate::app) fn acknowledge_returned_chat_queue(
        &mut self,
        origin: CardId,
        key: ExitedQueueKey,
    ) {
        self.chat_ui
            .pending_queue_checkpoints
            .remove(&(origin, key));
        Arc::make_mut(&mut self.durable)
            .returned_chat_queues
            .entry(origin)
            .or_default()
            .insert(key, None);
    }

    fn return_closed_exit_queue(
        &mut self,
        closed: CardId,
        source: TerminalId,
        key: Option<ExitedQueueKey>,
        winner: CardId,
        destination: &chat::Session,
        queue: &[chat::QueuedMessage],
    ) -> bool {
        if key.is_some_and(|key| self.returned_chat_queue(closed, key)) {
            return false;
        }
        let kept_receipt = self
            .durable
            .kept_chat_drafts
            .get(&closed)
            .and_then(|draft| draft.restored_queue.as_ref())
            .filter(|receipt| receipt.source == source);
        let waiting = self.chat_waiting_to_save(winner);
        let messages = queue
            .iter()
            .filter(|message| {
                !kept_receipt.is_some_and(|receipt| receipt.contains(&message.id))
                    && !waiting.messages.iter().any(|held| held.id == message.id)
            })
            .cloned()
            .collect::<Vec<_>>();
        let runtime = match self.cards.get_mut(&winner) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => self.chat_ui.parked.get_mut(&winner),
        };
        let delivery = RecoveredDelivery::for_provider_exit(destination.launch.provider);
        let returned = [QueueForDraft::of(destination, &messages)];
        if let Some(runtime) = runtime {
            if runtime.session.id != destination.id {
                return false;
            }
            let snapshot = runtime.latest_snapshot();
            runtime.restore_confirmed_queue(
                &snapshot,
                &returned,
                delivery,
                &mut self.chat_ui.returned_queue_messages,
            );
        } else {
            self.restore_saved_exit_queue(winner, destination.id, &returned, delivery);
        }

        if let Some(key) = key {
            self.checkpoint_returned_chat_queue(
                closed,
                key,
                winner,
                QueueConversation::of(destination),
            );
        }
        self.give_up_kept_queue(closed, source, queue);
        true
    }

    /// Another chat's draft has `queue` now. The one kept for `closed` lets go
    /// of it, in the same save, and remembers only that it came back.
    fn give_up_kept_queue(
        &mut self,
        closed: CardId,
        source: TerminalId,
        queue: &[chat::QueuedMessage],
    ) {
        let now = unix_millis();
        let drafts = &mut Arc::make_mut(&mut self.durable).kept_chat_drafts;
        if !queue.is_empty() || drafts.contains_key(&closed) {
            let draft = drafts.entry(closed).or_default();
            draft.waiting.clear();
            draft.confirmed_waiting = None;
            let mut receipt = draft
                .restored_queue
                .take()
                .filter(|receipt| receipt.source == source)
                .unwrap_or_else(|| RestoredQueue {
                    source,
                    ids: Vec::new(),
                });
            for message in queue.iter().filter(|message| message.editable) {
                receipt.remember(&message.id);
            }
            draft.restored_queue = (!receipt.ids.is_empty()).then_some(receipt);
            if draft.closed_at_unix_ms == 0 {
                draft.closed_at_unix_ms = now;
            }
            self.retain_kept_work(now);
        }
    }

    /// Takes back the draft kept when `closed` closed, to be moved with
    /// [`Self::move_chat_draft`] into the card reopening its conversation.
    /// Whether there was one.
    pub(in crate::app) fn reclaim_kept_draft(&mut self, closed: CardId) -> bool {
        self.reclaim_kept_draft_mode(closed, false)
    }

    pub(in crate::app) fn reclaim_kept_draft_for_actor(&mut self, closed: CardId) -> bool {
        self.reclaim_kept_draft_mode(closed, true)
    }

    /// A shared pane now holds another conversation. Its local composer may
    /// return as unsent work, while any waiting messages keep their origin.
    pub(super) fn reclaim_reused_pane_draft(
        &mut self,
        card: CardId,
        source: chat::Session,
    ) -> bool {
        if !self.durable.kept_chat_drafts.contains_key(&card) {
            return false;
        }
        let mut draft = Arc::make_mut(&mut self.durable)
            .kept_chat_drafts
            .remove(&card)
            .expect("the pane has a saved draft");
        let unsent = self.chat_ui.kept_attachments.remove(&card);
        draft.unsent_attachments = false;
        if unix_millis().saturating_sub(draft.closed_at_unix_ms) > KeptChatDraft::RETENTION_MS {
            return true;
        }
        if !draft.text.is_empty() {
            let current = self.chat_ui.drafts.entry(card).or_default();
            if !current.is_empty() {
                draft.text.push('\n');
                draft.text.push_str(current);
            }
            *current = std::mem::take(&mut draft.text);
        }
        if !draft.attachments.is_empty() {
            let attachments = self.chat_ui.draft_attachments.entry(card).or_default();
            draft.attachments.append(attachments);
            *attachments = std::mem::take(&mut draft.attachments);
        }
        if let Some(mut unsent) = unsent {
            if let Some(later) = self.chat_ui.unsent_attachments.remove(&card) {
                unsent.append(later);
            }
            self.chat_ui.unsent_attachments.insert(card, unsent);
        }
        // They were sent to the conversation that was here before, but their
        // words are the reader's, so they stay where they can be read.
        if !draft.unconfirmed.is_empty() {
            self.chat_ui
                .unconfirmed
                .entry(card)
                .or_default()
                .extend(std::mem::take(&mut draft.unconfirmed));
        }
        draft.sending = false;
        draft.sent_after = SentAfter::default();
        if !draft.waiting.is_empty()
            && !draft
                .confirmed_waiting
                .as_ref()
                .and_then(|proof| proof.receipt_key())
                .is_some_and(|key| self.returned_chat_queue(card, key))
        {
            let origin = CardId::new();
            if self.save_closed_draft_origin(card, origin, source, "chat pane reused") {
                Arc::make_mut(&mut self.durable)
                    .kept_chat_drafts
                    .insert(origin, draft);
            }
        }
        true
    }

    /// Puts what was written for the open chat `card`, in panes this window
    /// closed, in its message box: ahead of what is typed there, with its
    /// files and the attachments its device never received. Another window or
    /// a phone can reopen a chat this one closed, so its pane comes back here
    /// while the text stays kept.
    ///
    /// Only the reader going back to the chat asks for it, so nothing is
    /// written in a box while they look elsewhere. A queue, and the record of
    /// one, stay kept: only the chat they came from can settle those.
    pub(in crate::app) fn return_kept_text(&mut self, card: CardId) -> Task<Message> {
        // While the workspace reopens, its saved copy may yet replace this
        // one and bring the kept text back: it stays kept until then.
        if self.workspace_write_held() {
            return Task::none();
        }
        // Newest first, each going ahead of the last, so they read in the
        // order they were written.
        let mut origins = self.kept_text_for(card);
        origins.sort_unstable_by_key(|origin| std::cmp::Reverse(*origin));
        if origins.is_empty() {
            return Task::none();
        }
        let mut ask = false;
        for (_, origin) in &origins {
            let Some((written, unsent)) = self.take_kept_text(*origin) else {
                continue;
            };
            ask |= !written.unconfirmed.is_empty();
            let sent_after = written.sending.then_some(written.sent_after);
            self.put_kept_text(
                card,
                written.text,
                written.attachments,
                written.unconfirmed,
                sent_after,
            );
            if let Some(unsent) = unsent {
                self.put_kept_attachments(card, unsent);
            }
            self.move_draft_recovery(*origin, card);
        }
        self.recently_closed
            .retain(|(closed, _)| !origins.iter().any(|(_, origin)| *origin == closed.id));
        self.persist();
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) if ask => {
                let target = runtime.target;
                self.ask_unconfirmed(target)
            }
            _ => Task::none(),
        }
    }

    /// Takes the words and files kept from the closed pane `origin`, with the
    /// attachments its device never received. A queue, and the record of one,
    /// stay kept.
    fn take_kept_text(
        &mut self,
        origin: CardId,
    ) -> Option<(KeptChatDraft, Option<attachment_inserts::Unsent>)> {
        let drafts = &mut Arc::make_mut(&mut self.durable).kept_chat_drafts;
        let draft = drafts.get_mut(&origin)?;
        let taken = KeptChatDraft {
            text: std::mem::take(&mut draft.text),
            attachments: std::mem::take(&mut draft.attachments),
            unconfirmed: std::mem::take(&mut draft.unconfirmed),
            sending: std::mem::take(&mut draft.sending),
            sent_after: std::mem::take(&mut draft.sent_after),
            unsent_attachments: std::mem::take(&mut draft.unsent_attachments),
            ..KeptChatDraft::default()
        };
        if !draft.has_saved_data() {
            drafts.remove(&origin);
        }
        self.resolve_notice(NoticeKey::KeptDraft(origin));
        Some((taken, self.chat_ui.kept_attachments.remove(&origin)))
    }

    /// Lets go of the words and files kept from the closed pane `origin`.
    pub(in crate::app) fn discard_kept_text(&mut self, origin: CardId) {
        drop(self.take_kept_text(origin));
    }

    /// The closed panes that keep words or files for the open chat `card`,
    /// with when each closed.
    pub(in crate::app) fn kept_text_for(&self, card: CardId) -> Vec<(i64, CardId)> {
        let Some(CardKind::Chat(current)) = self.card_state(card).map(|state| &state.kind) else {
            return Vec::new();
        };
        // A pane being reopened takes what its own chat kept once it starts,
        // and one that only reads a transcript has no message box.
        if self.reopen_pending(card)
            || self.chat_awaiting_admission(card)
            || self.chat_only_holds_history(card, current)
        {
            return Vec::new();
        }
        self.kept_text_of(current)
    }

    /// The closed panes that keep words or files written in the conversation
    /// `current` holds, wherever that is open now, with when each closed.
    pub(in crate::app) fn kept_text_of(&self, current: &chat::Session) -> Vec<(i64, CardId)> {
        if current.launch.session_id.is_none() {
            return Vec::new();
        }
        let now = unix_millis();
        self.durable
            .kept_chat_drafts
            .iter()
            .filter(|(origin, draft)| {
                let holds_words = !draft.text.is_empty()
                    || !draft.attachments.is_empty()
                    || !draft.unconfirmed.is_empty()
                    || draft.unsent_attachments;
                // A checked queue reopens in a chat of its own, together with
                // what was written beside it.
                let reopens_apart = self.kept_queue_to_return(**origin, draft).is_some();
                holds_words
                    && !reopens_apart
                    && now.saturating_sub(draft.closed_at_unix_ms) <= KeptChatDraft::RETENTION_MS
                    && self.card_state(**origin).is_some_and(|state| {
                        matches!(&state.kind, CardKind::Chat(written)
                            if super::super::resume_ui::same_conversation(written, current))
                    })
            })
            .map(|(origin, draft)| (draft.closed_at_unix_ms, *origin))
            .collect()
    }

    /// Puts one closed pane's text and files ahead of what `card` holds, in
    /// its message box or, until it connects, where that will be read from.
    fn put_kept_text(
        &mut self,
        card: CardId,
        text: String,
        mut attachments: Vec<Attachment>,
        unconfirmed: Vec<UnconfirmedMessage>,
        sent_after: Option<SentAfter>,
    ) {
        let nothing_written = text.is_empty() && attachments.is_empty();
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.commands.restore_unconfirmed(unconfirmed);
            if nothing_written {
                return;
            }
            let held_in_doubt = runtime.draft_may_have_arrived();
            let files = !attachments.is_empty();
            runtime.prepend_to_draft_with_selection(&text, attachments, true);
            if let Some(after) = &sent_after {
                let leads = *after != SentAfter::Unseen;
                runtime.note_returned_may_have_arrived(&text, files, leads);
            }
            // The conversation is looked through for one message, which the
            // draft begins with. Two in doubt, or other text ahead of one,
            // stay in doubt until the reader settles them.
            let after = if held_in_doubt && (sent_after.is_some() || !text.is_empty()) {
                Some(SentAfter::Unseen)
            } else {
                sent_after
            };
            if let Some(after) = after {
                let session = runtime.session.clone();
                runtime.await_reconnected_draft_echo(&session, after);
            }
            return;
        }
        if !unconfirmed.is_empty() {
            self.chat_ui
                .unconfirmed
                .entry(card)
                .or_default()
                .extend(unconfirmed);
        }
        if nothing_written {
            return;
        }
        if !text.is_empty() || sent_after.is_some() {
            // What is held may itself have been sent. With other text ahead of
            // it, nothing can tell which part was, so all of it is in doubt.
            // So is a message of files alone, which has no words to look for.
            let held_in_doubt = self.chat_ui.draft_deliveries.remove(&card).is_some()
                || self.chat_ui.sending_on_close.contains_key(&card);
            let doubt = match sent_after {
                Some(SentAfter::Different) if !held_in_doubt && !text.is_empty() => {
                    Some(SentAfter::Different)
                }
                None if !held_in_doubt => None,
                _ => Some(SentAfter::Unseen),
            };
            if let Some(doubt) = doubt {
                self.chat_ui.sending_on_close.insert(card, doubt);
            }
        }
        if !text.is_empty() {
            let held = self.chat_ui.drafts.entry(card).or_default();
            *held = if held.is_empty() {
                text
            } else {
                format!("{}\n{held}", text.trim_end())
            };
        }
        if !attachments.is_empty() {
            let held = self.chat_ui.draft_attachments.entry(card).or_default();
            for attachment in std::mem::take(held) {
                if !attachments.contains(&attachment) {
                    attachments.push(attachment);
                }
            }
            *held = attachments;
        }
    }

    /// Puts attachments a device never received, from one closed pane, ahead
    /// of those `card` holds.
    fn put_kept_attachments(&mut self, card: CardId, mut unsent: attachment_inserts::Unsent) {
        // The message they waited to go with is part of another draft now.
        unsent.send = None;
        let held = match self.cards.get_mut(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime.attachment_inserts.unsent.take(),
            _ => self.chat_ui.unsent_attachments.remove(&card),
        };
        if let Some(held) = held {
            unsent.append(held);
        }
        match self.cards.get_mut(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime.attachment_inserts.unsent = Some(unsent),
            _ => {
                self.chat_ui.unsent_attachments.insert(card, unsent);
            }
        }
    }

    fn reclaim_kept_draft_mode(&mut self, closed: CardId, await_recipient: bool) -> bool {
        if !self.durable.kept_chat_drafts.contains_key(&closed) {
            if self.reclaim_returned_unsent(closed) {
                return true;
            }
            let Some((draft, aside_card)) = self.carried.take_aside_kept_draft(closed) else {
                return false;
            };
            return self.reclaim_taken_kept_draft(closed, draft, None, aside_card, await_recipient);
        }
        let Some(draft) = Arc::make_mut(&mut self.durable)
            .kept_chat_drafts
            .remove(&closed)
        else {
            return false;
        };
        let unsent = self.chat_ui.kept_attachments.remove(&closed);
        if let Some(aside) = self
            .carried
            .aside_kept_draft(closed)
            .and_then(carried_state::kept_draft_prompt)
        {
            self.chat_ui.restore_aside(closed, aside);
        }
        self.reclaim_taken_kept_draft(closed, draft, unsent, None, await_recipient)
    }

    fn reclaim_taken_kept_draft(
        &mut self,
        closed: CardId,
        mut draft: KeptChatDraft,
        unsent: Option<attachment_inserts::Unsent>,
        aside_card: Option<CardState>,
        await_recipient: bool,
    ) -> bool {
        if unix_millis().saturating_sub(draft.closed_at_unix_ms) > KeptChatDraft::RETENTION_MS {
            return false;
        }
        if draft
            .confirmed_waiting
            .as_ref()
            .and_then(|proof| proof.receipt_key())
            .is_some_and(|key| self.returned_chat_queue(closed, key))
        {
            draft.confirmed_waiting = None;
            draft.waiting.clear();
        }
        let mut checkpoint = KeptChatDraft {
            restored_queue: draft.restored_queue.clone(),
            closed_at_unix_ms: draft.closed_at_unix_ms,
            ..KeptChatDraft::default()
        };
        let mut final_queue = draft.confirmed_waiting.take();
        if await_recipient && final_queue.is_some() {
            // Preparation alone does not attest the account this successor
            // will open. Keep the final queue reachable from its origin.
            checkpoint.waiting = std::mem::take(&mut draft.waiting);
            checkpoint.confirmed_waiting = final_queue.take();
            draft.restored_queue = None;
        }
        if !draft.text.is_empty() || !draft.attachments.is_empty() {
            self.chat_ui.draft_deliveries.remove(&closed);
            self.chat_ui.sending_on_close.remove(&closed);
            if draft.sending {
                let unplaced = match draft.sent_after {
                    SentAfter::Same(anchor) => {
                        let delivery = match self
                            .card_state(closed)
                            .or(aside_card.as_ref())
                            .map(|state| &state.kind)
                        {
                            Some(CardKind::Chat(session)) if draft.attachments.is_empty() => {
                                ChatDraftDelivery::new(session, anchor, &draft.text)
                            }
                            _ => None,
                        };
                        match delivery {
                            Some(delivery) => {
                                self.chat_ui.draft_deliveries.insert(closed, delivery);
                                None
                            }
                            None => Some(SentAfter::Unseen),
                        }
                    }
                    after => Some(after),
                };
                if let Some(after) = unplaced {
                    self.chat_ui.sending_on_close.insert(closed, after);
                }
            }
        }
        if !draft.text.is_empty() {
            self.chat_ui.drafts.insert(closed, draft.text);
        }
        if !draft.attachments.is_empty() {
            self.chat_ui
                .draft_attachments
                .insert(closed, draft.attachments);
        }
        if let Some(unsent) = unsent {
            self.chat_ui.unsent_attachments.insert(closed, unsent);
        }
        if !draft.unconfirmed.is_empty() {
            self.chat_ui.unconfirmed.insert(closed, draft.unconfirmed);
        }
        if let Some(receipt) = draft.restored_queue {
            self.chat_ui.restored_queues.insert(closed, receipt);
        }
        if !await_recipient && let Some(proof) = final_queue {
            // Fold the checked queue into the inert draft before inserting
            // the new card saves it. The same save records the old IDs at
            // their origin, even though the inert draft has no session yet.
            self.restore_saved_exit_queue(
                closed,
                proof.source.id,
                &[QueueForDraft {
                    messages: &draft.waiting,
                    conversation: QueueConversation::confirmed(&proof),
                }],
                RecoveredDelivery::for_provider_exit(proof.source.launch.provider),
            );
            checkpoint.restored_queue = self.chat_ui.restored_queues.remove(&closed);
            if let Some(key) = proof.receipt_key() {
                self.checkpoint_returned_chat_queue(
                    closed,
                    key,
                    closed,
                    QueueConversation::confirmed(&proof),
                );
            }
            checkpoint.closed_at_unix_ms = unix_millis();
        } else if !draft.waiting.is_empty() {
            // An observed queue still needs the attached conversation to
            // tell which messages it already has.
            self.chat_ui.waiting.insert(
                closed,
                SavedQueue {
                    messages: draft.waiting,
                    stopped: true,
                    ..SavedQueue::default()
                },
            );
        }
        if checkpoint.has_saved_data() {
            Arc::make_mut(&mut self.durable)
                .kept_chat_drafts
                .insert(closed, checkpoint);
        }
        true
    }

    /// Takes what the closed pane `closed`, which a shared view put back and
    /// keeps out of sight until it goes, holds of what its close kept, to be
    /// moved as a kept draft is. One awaiting admission holds it in its
    /// composer. Whether there was any.
    fn reclaim_returned_unsent(&mut self, closed: CardId) -> bool {
        if !self.returned_close_is_hidden(closed) {
            return false;
        }
        if let Some(CardRuntime::Chat(_)) = self.cards.get(&closed) {
            self.stash_unsent_chat(closed);
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&closed) {
                runtime.followups.clear();
                runtime.replace_draft(text_editor::Content::new());
                runtime.replace_attachments(Vec::new());
                runtime.attachment_inserts.unsent = None;
                runtime.commands.forget_unconfirmed();
            }
        }
        self.chat_ui.drafts.contains_key(&closed)
            || self.chat_ui.draft_attachments.contains_key(&closed)
            || self.chat_ui.unsent_attachments.contains_key(&closed)
            || self.chat_ui.unconfirmed.contains_key(&closed)
            || self.chat_ui.waiting.contains_key(&closed)
            || self.chat_ui.restored_queues.contains_key(&closed)
            || self.chat_ui.sending_on_close.contains_key(&closed)
            || self.chat_ui.held_for_update.contains_key(&closed)
    }

    /// Gives `card` the unsent draft `source` holds without a runtime.
    pub(in crate::app) fn move_chat_draft(&mut self, source: CardId, card: CardId) {
        self.resolve_notice(NoticeKey::KeptDraft(source));
        if self.durable.returned_chat_queues.contains_key(&source) {
            let queues = Arc::make_mut(&mut self.durable)
                .returned_chat_queues
                .get_mut(&source)
                .expect("the draft's exact history checkpoint");
            for recipient in queues
                .values_mut()
                .filter(|target| **target == Some(source))
            {
                *recipient = Some(card);
            }
        }
        if let Some(attachments) = self.chat_ui.draft_attachments.remove(&source) {
            self.chat_ui.draft_attachments.insert(card, attachments);
        }
        if let Some(unsent) = self.chat_ui.unsent_attachments.remove(&source) {
            self.chat_ui.unsent_attachments.insert(card, unsent);
        }
        self.move_draft_recovery(source, card);
        if let Some(held) = self.chat_ui.held_for_update.remove(&source) {
            self.chat_ui
                .held_for_update
                .entry(card)
                .or_default()
                .extend(held);
        }
        if let Some(messages) = self.chat_ui.unconfirmed.remove(&source) {
            self.chat_ui
                .unconfirmed
                .entry(card)
                .or_default()
                .extend(messages);
        }
        if let Some(draft) = self.chat_ui.drafts.remove(&source) {
            self.chat_ui.draft_deliveries.remove(&card);
            if let Some(delivery) = self.chat_ui.draft_deliveries.remove(&source) {
                self.chat_ui.draft_deliveries.insert(card, delivery);
            }
            self.chat_ui.drafts.insert(card, draft);
        }
        if let Some(after) = self.chat_ui.sending_on_close.remove(&source) {
            self.chat_ui.sending_on_close.insert(card, after);
        }
        if let Some(receipt) = self.chat_ui.restored_queues.remove(&source) {
            self.chat_ui.restored_queues.insert(card, receipt);
        }
        if let Some(notice) = self.chat_ui.restored_draft_queues.remove(&source) {
            self.chat_ui.restored_draft_queues.insert(card, notice);
        }
        if let Some(aside) = self.chat_ui.aside_drafts.remove(&source) {
            self.carried.note_reopened_aside_origin(source, card);
            for prompt in aside {
                self.chat_ui.restore_aside(card, prompt);
            }
        }
        // Only messages no provider holds go with the draft; another
        // card's queue stays its own.
        if self
            .chat_ui
            .waiting
            .get(&source)
            .is_some_and(|queue| queue.stopped)
            && let Some(queue) = self.chat_ui.waiting.remove(&source)
        {
            self.chat_ui.waiting.insert(card, queue);
        }
    }

    /// Records what the reader confirmed closing `card` discards, for the
    /// conversation `session` they were asked about, replacing any earlier
    /// answer.
    pub(in crate::app) fn confirm_close_loss(
        &mut self,
        card: CardId,
        session: TerminalId,
        question: dialog_ui::Question,
    ) {
        match ConfirmedLoss::of(question) {
            Some(loss) => {
                self.chat_ui.confirmed_losses.insert(card, (session, loss));
            }
            None => {
                self.chat_ui.confirmed_losses.remove(&card);
            }
        }
    }

    /// Whether answering `question` by closing `card` keeps anything of the
    /// person's for its conversation to reopen with.
    pub(in crate::app) fn close_keeps_unsent(
        &self,
        card: CardId,
        question: dialog_ui::Question,
    ) -> bool {
        self.draft_of_closing_chat(card, ConfirmedLoss::of(question))
            .holds_unsent_work()
    }

    /// Forgets what an earlier close of `card` was confirmed to discard.
    pub(in crate::app) fn forget_close_loss(&mut self, card: CardId) {
        self.chat_ui.confirmed_losses.remove(&card);
    }
}

impl Runtime {
    /// What closing this conversation's card would keep of what the reader
    /// has not sent, with what they had said before it where that begins
    /// with the message still being sent. A first message the provider already
    /// took is in the conversation, so it is not kept again, nor one
    /// `with_first` excludes.
    fn kept_draft(&self, with_first: bool) -> (String, Vec<Attachment>, Option<SentAfter>) {
        let delivered = self
            .handle()
            .is_some_and(|handle| handle.has_accepted_user_input());
        let first = self.queued.as_ref().filter(|_| with_first && !delivered);
        let (text, attachments) = self.unsent_with_held(first);
        // The first message still on its way leads what is kept, ahead of
        // anything written after it, which stays however it went.
        let sending = self
            .commands
            .sending_draft(first.is_some())
            .filter(|(sent, _)| attachments.is_empty() && leading(&text, sent).is_some())
            .map(|(_, after)| after.clone())
            .or_else(|| {
                self.pending_draft_delivery(&text, &attachments)
                    .map(|delivery| SentAfter::Same(delivery.anchor.clone()))
            })
            // Nothing can find the message in the conversation, but it may
            // be there all the same.
            .or_else(|| {
                self.commands
                    .draft_may_have_gone(first.is_some())
                    .then_some(SentAfter::Unseen)
            })
            .or_else(|| {
                self.may_have_arrived()
                    .then(|| self.draft_in_doubt())
                    .flatten()
            });
        (text, attachments, sending)
    }
}

#[cfg(test)]
pub(in crate::app) mod tests {
    use super::super::tests::{
        KNOWN_THREAD, answer_start, attach_start, chat_runtime, chat_sending_its_first_message,
        draft_chat_in, fixture_handle, live_chat_in, submit, write,
    };
    use super::*;
    use crate::model::BootId;
    use crate::persistence::SavedConversation;

    fn dialog_text(app: &Cagents) -> String {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree},
        };
        #[derive(Default)]
        struct Texts(Vec<String>);
        impl Operation for Texts {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
                self.0.push(text.to_owned());
            }
        }
        let renderer = crate::app::tests::headless_renderer();
        let mut element = app.chat_close_dialog();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1200.0, 860.0)),
        );
        let mut text = Texts::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut text);
        text.0.join("\n")
    }

    /// A finished agent's command, such as a server it was asked to bring
    /// up, ends with its chat, so End chat asks and names it.
    #[test]
    fn ending_a_finished_chat_names_the_command_it_left_running() {
        use crate::agent::background::{Task, Tasks};
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.ready = true;
        snapshot.left_running = Tasks::new([Task::new(None, "npm run dev", true)]);
        handle.publish_snapshot_for_test(snapshot.clone());

        drop(app.update(Message::EndCard(card)));
        assert!(app.chat_close_asked(card));
        let text = dialog_text(&app);
        assert!(
            text.contains(
                "A background command is still running: npm run dev. Ending this chat stops that too"
            ),
            "{text}"
        );
        assert!(!text.contains("still working"), "{text}");
        drop(app.update(Message::CancelChatClose));
        assert!(!app.chat_close_asked(card));

        // Once it ended, the close has nothing to ask.
        snapshot.left_running = Tasks::default();
        snapshot.generation += 1;
        handle.publish_snapshot_for_test(snapshot);
        assert_eq!(app.chat_working_session(card), None);
    }

    /// The question says what the chat does now, not what it did when the
    /// question opened (#2254).
    #[test]
    fn the_close_question_follows_what_the_chat_does() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.ready = true;
        snapshot.busy = true;
        handle.publish_snapshot_for_test(snapshot.clone());
        drop(app.update(Message::EndCard(card)));
        assert!(dialog_text(&app).contains("It is still working"));

        snapshot.waiting = true;
        snapshot.generation += 1;
        handle.publish_snapshot_for_test(snapshot.clone());
        let text = dialog_text(&app);
        assert!(text.contains("It is waiting for your answer"), "{text}");

        snapshot.waiting = false;
        snapshot.busy = false;
        snapshot.generation += 1;
        handle.publish_snapshot_for_test(snapshot);
        assert!(app.chat_close_dialog_visible());
        let text = dialog_text(&app);
        assert!(!text.contains("working"), "{text}");
        assert!(!text.contains("Stop"), "{text}");
        close_confirmed(&mut app, card);
    }

    /// Closes `card` as its close button does, which has nothing to ask, and
    /// checks the card is gone.
    pub(in crate::app) fn close(app: &mut Cagents, card: CardId) {
        drop(app.update(Message::EndCard(card)));
        assert!(!app.chat_close_asked(card), "the close asks a question");
        finish_close(app, card);
    }

    /// [`close`], for a chat that still works or sends: its close asks first,
    /// and this confirms it.
    pub(in crate::app) fn close_confirmed(app: &mut Cagents, card: CardId) {
        drop(app.update(Message::EndCard(card)));
        assert!(app.chat_close_asked(card), "the close asks no question");
        drop(app.update(Message::ConfirmChatClose));
        finish_close(app, card);
    }

    /// Lets the close of `card` under way finish, and checks the card is gone.
    fn finish_close(app: &mut Cagents, card: CardId) {
        if let Some(Phase::Closing {
            target,
            restart: None,
        }) = app.chat_ui.phases.get(&card)
        {
            let target = *target;
            let source = app.chat_return_session(card).unwrap();
            drop(app.update(Message::ChatUi(Action::HeldCloseFinished(
                target,
                Box::new(source),
                Ok(()),
            ))));
        }
        // A close running in the background, which the daemon now confirms.
        let stopping = app
            .chat_ui
            .background_closes
            .keys()
            .copied()
            .filter(|target| target.card == card)
            .collect::<Vec<_>>();
        for target in stopping {
            drop(app.update(Message::ChatUi(Action::Retired(target, Ok(())))));
        }
        assert!(!app.workspace.order().any(|id| id == card));
        assert!(!app.card_state(card).unwrap().existence.is_open());
    }

    fn queued(id: &str, text: &str) -> chat::QueuedMessage {
        chat::QueuedMessage {
            id: id.into(),
            text: text.into(),
            editable: true,
            delivery: Default::default(),
            attachments: Vec::new(),
        }
    }

    fn user_said(id: &str, text: &str) -> Arc<chat::Item> {
        Arc::new(chat::Item {
            id: id.into(),
            role: chat::Role::User,
            at: None,
            started_at: None,
            content: ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
        })
    }

    /// Reopens `card`'s conversation from history, connected to a provider
    /// whose transcript holds `items`, and returns the new card.
    fn reopen_with(app: &mut Cagents, card: CardId, items: Vec<Arc<chat::Item>>) -> CardId {
        reopen_with_page(app, card, items, false)
    }

    /// [`reopen_with`], with `has_earlier` saying the transcript's earlier
    /// messages are not loaded.
    fn reopen_with_page(
        app: &mut Cagents,
        card: CardId,
        items: Vec<Arc<chat::Item>>,
        has_earlier: bool,
    ) -> CardId {
        let reopened = begin_reopen(app, card);
        let target = app.chat_ui.attempt(reopened).unwrap().target;
        let handle = fixture_handle(app, reopened, Some("kept"));
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.items = items;
        snapshot.has_earlier = has_earlier;
        handle.publish_snapshot_for_test(snapshot.clone());
        answer_start(app, target, Ok(handle));
        // The transcript, shown as the focused card it opens as.
        super::super::show_chat_snapshot_for_test(app, reopened, snapshot);
        reopened
    }

    /// Opens `card`'s conversation from history in a new card, still connecting.
    fn begin_reopen(app: &mut Cagents, card: CardId) -> CardId {
        drop(app.resume_saved_conversation(saved(app, card)));
        let reopened = app.workspace.focused().unwrap();
        assert_ne!(reopened, card);
        reopened
    }

    /// The conversation `card` held, as history lists it once its card closed.
    pub(in crate::app) fn saved(app: &Cagents, card: CardId) -> SavedConversation {
        let CardKind::Chat(mut session) = app.card_state(card).unwrap().kind.clone() else {
            panic!("a chat");
        };
        // Resumed directly, without a daemon to prepare it.
        session.native_continuity = chat::NativeContinuity::ReconnectOnly;
        SavedConversation {
            card,
            title: "Kept".into(),
            session,
            open: false,
            updated_at_unix_ms: 0,
        }
    }

    #[test]
    fn an_idle_close_notices_the_kept_work_and_can_reopen_it() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let card = draft_chat_in(&mut app, Provider::Claude, directory.path());
        write(&mut app, card, "Unsent draft");

        drop(app.update(Message::EndCard(card)));
        assert!(!app.chat_close_asked(card));
        assert!(
            app.notices.recent().any(|entry| entry.notice.message
                == "Your unsent message is kept. Find it in Resume chat.")
        );
        finish_close(&mut app, card);
        // Simulate losing the in-memory reopen list on restart.
        app.recently_closed.clear();
        drop(app.reopen_closed_pane(card));
        let reopened = app.workspace.focused().unwrap();
        assert_ne!(reopened, card);
        assert_eq!(chat_runtime(&app, reopened).composer.text(), "Unsent draft");
        assert!(!app.durable.kept_chat_drafts.contains_key(&card));
    }

    /// What the notices offer to reopen.
    fn reopen_offer(app: &Cagents) -> Option<Message> {
        app.notices
            .recent()
            .flat_map(|entry| app.logged_actions(entry))
            .find(|action| action.label == "Reopen")
            .map(|action| action.message)
    }

    #[test]
    fn the_close_notice_reopens_its_own_chat_after_other_tabs_closed() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let card = draft_chat_in(&mut app, Provider::Claude, directory.path());
        write(&mut app, card, "Unsent draft");
        close(&mut app, card);
        let later = draft_chat_in(&mut app, Provider::Claude, directory.path());
        close(&mut app, later);

        let reopen = reopen_offer(&app).expect("the notice offers the chat back");
        drop(app.update(reopen));
        let reopened = app.workspace.focused().unwrap();
        assert_eq!(chat_runtime(&app, reopened).composer.text(), "Unsent draft");
        assert!(!app.durable.kept_chat_drafts.contains_key(&card));
        assert!(
            reopen_offer(&app).is_none(),
            "there is nothing left to offer"
        );
    }

    #[test]
    fn closing_several_chats_says_where_their_messages_are() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.report_kept_chat_work(&[
            (CardId::new(), KeptWork::Saved),
            (CardId::new(), KeptWork::Nothing),
            (CardId::new(), KeptWork::UntilWindowCloses),
        ]);
        assert!(app.notices.recent().any(|entry| {
            entry.notice.message
                == "Unsent messages from 2 chats are kept. Open Resume chat to get them back. Attachments that weren't sent are kept until this window closes."
        }));
        assert!(reopen_offer(&app).is_none());
    }

    #[test]
    fn a_local_return_to_terminal_keeps_the_original_draft() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let card = draft_chat_in(&mut app, Provider::Claude, directory.path());
        write(&mut app, card, "Draft before the switch");
        let caption = leave_unsent(&mut app, card, 16);
        drop(app.handle_chat_ui(Action::Switch(card)));
        let target = app.chat_ui.phases[&card].target();
        drop(app.handle_chat_ui(Action::ReturnedLocally(target, Ok(()))));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert!(matches!(
            app.card_state(app.workspace.focused().unwrap())
                .unwrap()
                .kind,
            CardKind::Terminal(_)
        ));
        assert_eq!(
            app.persistent_workspace().kept_chat_drafts[&card].text,
            "Draft before the switch"
        );
        assert_eq!(app.chat_ui.kept_attachments[&card].caption(), caption);
        assert!(
            app.notices
                .recent()
                .any(|entry| entry.notice.message.contains("until this window closes"))
        );
        assert_eq!(app.window_close_transient_blocker(), None);
    }

    /// Has the conversation in `card` go on in a terminal there. What it was
    /// and the terminal.
    pub(in crate::app) fn switch_to_terminal(
        app: &mut Cagents,
        card: CardId,
    ) -> (chat::Session, TerminalSession) {
        let original = app.chat_return_session(card).unwrap();
        let mut terminal = return_terminal(&original).unwrap();
        let proof = original.proof.as_ref().unwrap();
        terminal.continuity = crate::model::TerminalContinuity::Live {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        };
        drop(app.handle_chat_ui(Action::Switch(card)));
        let target = app.chat_ui.phases[&card].target();
        drop(app.handle_chat_ui(Action::HandoffFinished(
            target,
            Ok(Box::new(terminal.clone())),
        )));
        (original, terminal)
    }

    #[test]
    fn an_exact_return_keeps_the_draft_across_terminal_projection_and_switch_back() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let card = live_chat_in(
            &mut app,
            Provider::Claude,
            directory.path(),
            Some("68f91b66-a707-41cc-8a69-d55bc9fc1d2e"),
        );
        write(&mut app, card, "Native draft");
        let (original, terminal) = switch_to_terminal(&mut app, card);
        let origin = app.terminal_return_draft(terminal.id, None).unwrap();
        assert_eq!(
            app.persistent_workspace().kept_chat_drafts[&origin].text,
            "Native draft"
        );
        assert_eq!(
            app.kept_chat_entry(origin)
                .unwrap()
                .session
                .launch
                .session_id,
            original.launch.session_id
        );
        assert_eq!(app.durable.chat_drafts[&card], "Native draft");

        // The terminal-to-chat return must be for the exact provider thread.
        let mut requested = conversion(&terminal).unwrap();
        let mut wrong = requested.clone();
        wrong.launch.session_id = Some("other thread".into());
        app.reclaim_terminal_return_draft(card, &requested, &wrong);
        assert!(app.durable.kept_chat_drafts.contains_key(&origin));

        // The saved terminal recipe supplies its provider identity on conversion.
        requested
            .launch
            .session_id
            .clone_from(&original.launch.session_id);
        app.reclaim_terminal_return_draft(card, &requested, &original);
        assert_eq!(app.chat_ui.drafts[&card], "Native draft");
        assert!(!app.durable.kept_chat_drafts.contains_key(&origin));
    }

    /// Someone closes a working chat with a draft written, a follow-up held
    /// for the next turn and a message the provider queued. The routine
    /// question says they come back; reopening the conversation from history
    /// brings every one of them back to its composer, in the order written,
    /// and says which the provider may have had.
    #[test]
    fn a_working_chat_closed_with_unsent_messages_reopens_with_them() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.busy = true;
        snapshot.queued_messages = vec![queued("q-1", "queued with the provider")];
        handle.publish_snapshot_for_test(snapshot);
        if let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) {
            runtime.followups.push(Followup::new(
                0,
                "held for the next turn".into(),
                Vec::new(),
                None,
            ));
        }
        write(&mut app, card, "still writing");

        drop(app.update(Message::EndCard(card)));
        assert!(app.chat_close_asked(card));
        let text = dialog_text(&app);
        assert!(text.contains("It is still working"), "{text}");
        assert!(
            text.contains(
                "Unsent and queued messages come back when you reopen this chat in this window."
            ),
            "{text}"
        );
        close_confirmed(&mut app, card);

        let kept = app.durable.kept_chat_drafts[&card].clone();
        assert_eq!(kept.text, "held for the next turn\nstill writing");
        assert_eq!(
            kept.waiting,
            vec![queued("q-1", "queued with the provider")]
        );
        assert!(kept.closed_at_unix_ms > 0);
        assert_eq!(
            app.persistent_workspace().kept_chat_drafts[&card],
            kept,
            "it is saved with the workspace"
        );

        drop(app.resume_saved_conversation(saved(&app, card)));
        let reopened = app.workspace.focused().unwrap();
        assert_ne!(reopened, card);
        assert!(app.durable.kept_chat_drafts.is_empty(), "taken back once");
        let target = app.chat_ui.attempt(reopened).unwrap().target;
        let handle = fixture_handle(&app, reopened, Some("kept"));
        answer_start(&mut app, target, Ok(handle));
        let runtime = chat_runtime(&app, reopened);
        assert_eq!(
            runtime.composer.text().trim_end(),
            "queued with the provider\nheld for the next turn\nstill writing"
        );
        assert_eq!(
            runtime.restored_waiting,
            Some(RestoredWaiting {
                count: 1,
                cut: Vec::new(),
                others: Vec::new(),
                whole: true,
                delivery: RecoveredDelivery::Uncertain,
            }),
            "the composer says the agent may have had the queued message"
        );
    }

    /// A chat closed with only another agent's prompt queued keeps that, but
    /// doesn't say that a message of the person's is kept.
    #[test]
    fn closing_with_only_anothers_message_queued_says_nothing_is_kept() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = CardId::new();
        let mut draft = KeptChatDraft {
            waiting: vec![super::super::tests::prompt_of_its_owner("sent")],
            ..KeptChatDraft::default()
        };
        assert_eq!(
            app.record_kept_draft(card, draft.clone(), None),
            KeptWork::Nothing
        );
        assert_eq!(app.durable.kept_chat_drafts[&card].waiting, draft.waiting);
        draft.waiting.push(queued("mine", "Then the tests"));
        assert_eq!(app.record_kept_draft(card, draft, None), KeptWork::Saved);
    }

    /// Puts `card` in a channel of its own.
    fn channel_with(app: &mut Cagents, card: CardId) -> crate::model::ChannelId {
        let channel = crate::model::ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(crate::model::ProjectChannel {
                id: channel,
                project_id: crate::model::ProjectId::new(),
                title: "Investigation".into(),
                title_source: Default::default(),
                ordinal: 0,
                shared: false,
                cards: vec![card],
                focused: Some(card),
                checkout: None,
            });
        channel
    }

    /// The registry says that `card` was closed in `channel`.
    fn retire(app: &mut Cagents, channel: crate::model::ChannelId, card: CardId) {
        use crate::workspace_model::views::{Scope, View};
        let scope = Scope::Channel(channel);
        app.initialize_terminal_save_test_scope(scope.clone());
        app.workspace_model.views = vec![View {
            scope,
            revision: 1,
            panes: Vec::new(),
            retired: vec![card],
            chat_pane_successions: Vec::new(),
        }];
        drop(app.reconcile_shared_views());
    }

    /// The window that closes a chat keeps its queue. Another window showing
    /// the chat has the same queue, and a copy kept there would offer the
    /// messages again after they were sent from the first.
    #[test]
    fn a_chat_closed_in_another_window_leaves_no_second_copy_of_its_queue() {
        use crate::app::chat_ui::tests::{prompt_of_its_owner, publish};
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        let channel = channel_with(&mut app, card);
        let target = chat_runtime(&app, card).target;
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.queued_messages = vec![
                queued("mine", "Then the tests"),
                prompt_of_its_owner("theirs"),
            ];
            snapshot.exited = true;
        });

        retire(&mut app, channel, card);
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert!(app.durable.kept_chat_drafts.is_empty());
        assert!(app.status.is_none(), "nothing was asked here");
    }

    /// A notice left standing adds up what each stop left out. What a close
    /// keeps of it has the limit any queue has, the person's own first.
    #[test]
    fn a_closed_chat_keeps_no_more_messages_than_a_queue_holds() {
        use crate::app::chat_ui::tests::{prompt_of_its_owner, publish};
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        let target = chat_runtime(&app, card).target;
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        let mine = queued("mine", "Then the tests");
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.queued_messages = vec![mine.clone()];
        });
        let others: Vec<_> = (0..chat::QueuedMessage::LIMIT)
            .map(|sent| prompt_of_its_owner(&format!("theirs-{sent}")))
            .collect();
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.restored_waiting =
            RestoredWaiting::collect(&others, RecoveredDelivery::Uncertain).map(|told| told.2);

        let kept = app.draft_to_keep(card, None).waiting;
        assert_eq!(kept.len(), chat::QueuedMessage::LIMIT);
        assert_eq!(kept[0], mine);
    }

    /// A message saved only in part is told of until that is dismissed, not
    /// again each time the chat is reopened.
    #[test]
    fn a_dismissed_message_saved_in_part_is_told_of_once() {
        use crate::app::chat_ui::tests::publish;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        let target = chat_runtime(&app, card).target;
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        let long = "x".repeat(chat::QueuedMessage::PREVIEW_BYTES + 1);
        let cut = chat::QueuedMessage::new("long".into(), long);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.queued_messages = vec![cut.clone()];
            snapshot.exited = true;
        });
        app.chat_runtime_mut(target)
            .unwrap()
            .restore_exited_queue(&mut Default::default());
        assert_eq!(app.draft_to_keep(card, None).waiting, [cut]);

        drop(app.handle_chat_ui(Action::DismissRestoredWaiting(target)));
        assert!(app.draft_to_keep(card, None).waiting.is_empty());
        app.chat_runtime_mut(target)
            .unwrap()
            .restore_exited_queue(&mut Default::default());
        assert_eq!(chat_runtime(&app, card).restored_waiting, None);
    }

    /// Deleting a channel stops its chat before the pane goes, which puts the
    /// person's queued message in the draft that is kept. What another agent
    /// sent stays out of it, and the reopened chat still tells of that.
    #[test]
    fn a_chat_reopened_after_its_channel_was_deleted_tells_of_anothers_message() {
        use crate::app::channel_ui;
        use crate::app::chat_ui::tests::{prompt_of_its_owner, publish};
        // The registry can say the pane is gone before this window's deletion
        // is through, and before the window has read that the chat stopped.
        for (with_own, told, pane_first) in [
            (false, true, false),
            (true, true, false),
            (false, true, true),
            (true, true, true),
            (false, false, true),
            (true, false, true),
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let project = tempfile::tempdir().unwrap();
            let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
            let channel = channel_with(&mut app, card);
            let theirs = prompt_of_its_owner("theirs");
            let mut messages = vec![theirs.clone()];
            messages.extend(with_own.then(|| queued("mine", "Then the tests")));
            let target = chat_runtime(&app, card).target;
            let handle = chat_runtime(&app, card).handle().unwrap().clone();
            publish(&mut app, target, &handle, |snapshot| {
                snapshot.busy = true;
                snapshot.queued_messages = messages;
            });

            drop(app.delete_channel(channel));
            let operation = app.channel_ui.close_operation(channel);
            publish(&mut app, target, &handle, |snapshot| {
                snapshot.busy = false;
                snapshot.exited = true;
            });
            if told {
                app.chat_runtime_mut(target)
                    .unwrap()
                    .restore_exited_queue(&mut Default::default());
            }
            if pane_first {
                retire(&mut app, channel, card);
                // What the person wrote holds the pane until they delete it.
                let held = with_own && told;
                assert_eq!(app.card_state(card).unwrap().existence.is_open(), held);
            }
            drop(app.handle_channel_ui(channel_ui::Action::SessionsClosed(
                channel,
                operation,
                Ok(()),
            )));
            assert!(!app.card_state(card).unwrap().existence.is_open());

            let reopened = reopen_with(&mut app, card, Vec::new());
            let target = chat_runtime(&app, reopened).target;
            let runtime = chat_runtime(&app, reopened);
            let draft = if with_own { "Then the tests" } else { "" };
            assert_eq!(runtime.composer.text().trim_end(), draft);
            let notice = runtime.restored_waiting.as_ref();
            let mut said = "A message from “Land the open changes” was still queued when this chat stopped. Copy it if you still want the agent to have it.".to_owned();
            // Read only from what is kept, the person's own is told of too.
            if with_own && !told {
                said.insert_str(0, "Back in your draft: a message that was still queued when this chat stopped. It has not been resent; the agent may already have received it. ");
            }
            assert_eq!(
                notice.map(RestoredWaiting::caption),
                Some(said),
                "with the person's own: {with_own}, told: {told}, pane first: {pane_first}"
            );
            assert_eq!(notice.unwrap().others, [theirs]);

            // Dismissed, it is told no more.
            drop(app.handle_chat_ui(Action::DismissRestoredWaiting(target)));
            close(&mut app, reopened);
            let kept = app.durable.kept_chat_drafts.get(&reopened);
            assert!(kept.is_none_or(|kept| kept.waiting.is_empty()));
        }
    }

    /// Resuming a crashed Codex takes its queue out before the chat runs
    /// again, so should it then not run, only the window still has it.
    #[test]
    fn a_queue_outlives_a_failed_resume_and_the_closing_of_its_tab() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let card = live_chat_in(&mut app, Provider::Codex, project.path(), Some("kept"));
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.generation += 1;
        snapshot.exited = true;
        snapshot.error = Some(format!("{}exit status: 3", chat::failure::PROVIDER_EXITED));
        snapshot.queued_messages = vec![queued("q-1", "queued with Codex")];
        handle.publish_snapshot_for_test(snapshot);
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.refresh();
        runtime.after_stop = AfterStop::Known(true);

        drop(app.update(Message::ChatUi(Action::Reconnect(target))));
        let attempt = app.chat_ui.attempt(card).expect("Resume starts").target;
        answer_start(
            &mut app,
            attempt,
            Err(chat::StartFailure::retry("fixture: Codex did not start")),
        );
        close(&mut app, card);
        assert_eq!(
            app.durable.kept_chat_drafts[&card].waiting,
            [queued("q-1", "queued with Codex")]
        );
    }

    /// Closing a chat keeps the attachments its device didn't receive, so it
    /// neither asks about them nor says that they are discarded. The window
    /// itself can't go, nor be updated, while they are there.
    #[test]
    fn a_close_asks_nothing_about_attachments_it_keeps() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("unsent"));
        write(&mut app, card, "read this");
        app.leave_attachment_unsent(card);
        assert_eq!(
            app.window_close_transient_blocker(),
            Some(UNSENT_ATTACHMENT_BLOCKER)
        );
        assert!(app.window_update_blocker().is_some());

        // A working chat asks whether to stop it, and only that.
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.busy = true;
        handle.publish_snapshot_for_test(snapshot.clone());
        drop(app.update(Message::EndCard(card)));
        let text = dialog_text(&app);
        assert!(text.contains("It is still working"), "{text}");
        assert!(text.contains("come back when you reopen"), "{text}");
        assert!(!text.to_lowercase().contains("discard"), "{text}");
        drop(app.update(Message::CancelChatClose));

        snapshot.busy = false;
        snapshot.generation += 1;
        handle.publish_snapshot_for_test(snapshot);
        close(&mut app, card);
        assert!(app.chat_ui.kept_attachments.contains_key(&card));
        assert_eq!(app.durable.kept_chat_drafts[&card].text, "read this");
    }

    /// A message the reopened conversation's history shows arrived is not
    /// offered again.
    #[test]
    fn a_queued_message_that_arrived_is_not_brought_back() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.busy = true;
        snapshot.queued_messages = vec![queued("q-1", "it got there")];
        handle.publish_snapshot_for_test(snapshot);
        close_confirmed(&mut app, card);

        let reopened = reopen_with(&mut app, card, vec![user_said("q-1", "it got there")]);
        let runtime = chat_runtime(&app, reopened);
        assert!(runtime.composer.is_empty());
        assert_eq!(runtime.restored_waiting, None);
    }

    /// The provider's queued messages wait with the reopened card, saved with
    /// it, until it connects; closing it again before then keeps them again.
    #[test]
    fn queued_messages_survive_a_reopened_card_that_never_connected() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.busy = true;
        snapshot.queued_messages = vec![queued("q-1", "not yet read")];
        handle.publish_snapshot_for_test(snapshot);
        close_confirmed(&mut app, card);

        let reopened = begin_reopen(&mut app, card);
        let saved = app.persistent_workspace().chat_waiting_messages[&reopened].clone();
        assert!(saved.stopped, "no provider holds them: {saved:?}");
        assert_eq!(saved.messages, vec![queued("q-1", "not yet read")]);

        close(&mut app, reopened);
        assert_eq!(
            app.durable.kept_chat_drafts[&reopened].waiting,
            vec![queued("q-1", "not yet read")]
        );
    }

    /// Ends a chat of `provider` whose agent can't be stopped, then opens it
    /// again from the notice saying so. Returns the new card, still connecting
    /// to the agent that runs.
    fn reopen_onto_what_runs(app: &mut Cagents, provider: Provider, project: &Path) -> CardId {
        let card = live_chat_in(app, provider, project, Some(KNOWN_THREAD));
        let source = app.chat_return_session(card).unwrap();
        drop(app.update(Message::EndCard(card)));
        assert!(!app.chat_close_asked(card), "an idle chat ends unasked");
        let stop = app.background_close_for_test(card).expect("it is stopping");
        drop(app.update(Message::ChatUi(Action::Retired(
            stop,
            Err("The agent is still running.".into()),
        ))));
        drop(app.update(Message::ChatUi(Action::ReopenRefusedClose(source.id))));
        let reopened = app.workspace.focused().unwrap();
        assert_ne!(reopened, card);
        assert_eq!(
            app.chat_ui.attempt(reopened).unwrap().intent,
            chat::Intent::Restore
        );
        reopened
    }

    /// Whether the agent of `card` was, or is being, told to stop.
    fn stopping(app: &Cagents, card: CardId) -> bool {
        app.background_close_for_test(card).is_some()
            || app
                .chat_ui
                .retiring
                .iter()
                .any(|target| target.card == card)
    }

    /// A chat reopening onto an agent known to run still can't say yet that
    /// the agent is idle, so End chat asks. Confirmed, it ends the agent.
    #[test]
    fn ending_a_chat_that_reopens_onto_a_running_agent_asks() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let reopened = reopen_onto_what_runs(&mut app, Provider::Codex, project.path());
        let start = app.chat_ui.attempt(reopened).unwrap().target;
        let handle = fixture_handle(&app, reopened, Some(KNOWN_THREAD));

        drop(app.update(Message::EndCard(reopened)));
        assert!(app.chat_close_asked(reopened), "the close asks no question");
        let text = dialog_text(&app);
        assert!(text.contains("It may still be working"), "{text}");
        assert!(app.card_state(reopened).unwrap().existence.is_open());

        drop(app.update(Message::ConfirmChatClose));
        assert!(!app.card_state(reopened).unwrap().existence.is_open());
        // The agent it was connecting to is given up as the connection lands.
        answer_start(&mut app, start, Ok(handle));
        assert!(stopping(&app, reopened));
    }

    /// A reopened chat whose agent had stopped has nothing at work to lose
    /// while it starts, so ending it asks nothing.
    #[test]
    fn ending_a_chat_that_reopens_with_no_agent_running_asks_nothing() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        close(&mut app, card);
        let reopened = begin_reopen(&mut app, card);
        assert!(app.chat_start_pending(reopened));

        close(&mut app, reopened);
    }

    /// Once connected, the reopened chat says itself whether its agent is at
    /// work, and an idle one ends unasked.
    #[test]
    fn ending_a_chat_reopened_onto_an_idle_agent_asks_nothing_once_connected() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let reopened = reopen_onto_what_runs(&mut app, Provider::Codex, project.path());
        attach_start(&mut app, reopened, Some(KNOWN_THREAD));

        close(&mut app, reopened);
    }

    /// An idle agent connecting under the open question neither answers it nor
    /// takes it away: the person still decides.
    #[test]
    fn the_close_question_stays_when_an_idle_agent_connects_under_it() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let reopened = reopen_onto_what_runs(&mut app, Provider::Codex, project.path());
        drop(app.update(Message::EndCard(reopened)));
        assert!(app.chat_close_asked(reopened), "the close asks no question");

        attach_start(&mut app, reopened, Some(KNOWN_THREAD));
        assert_eq!(app.chat_working_session(reopened), None, "it is idle");
        assert!(app.chat_close_dialog_visible());
        let text = dialog_text(&app);
        assert!(!text.contains("working"), "{text}");
        assert!(app.card_state(reopened).unwrap().existence.is_open());
        assert!(chat_runtime(&app, reopened).connected());
        assert!(!app.chat_ui.phases.contains_key(&reopened));
        assert!(!stopping(&app, reopened));

        drop(app.update(Message::ConfirmChatClose));
        assert!(!app.chat_close_asked(reopened));
        finish_close(&mut app, reopened);
    }

    /// Closing only the tab of a chat that reopens onto a running agent leaves
    /// the agent going, and the chat connects to it out of sight.
    #[test]
    fn closing_the_tab_of_a_chat_that_reopens_onto_a_running_agent_hides_it() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        live_chat_in(&mut app, Provider::Claude, project.path(), Some("beside"));
        let reopened = reopen_onto_what_runs(&mut app, Provider::Codex, project.path());

        drop(app.update(Message::CloseCard(reopened)));
        assert!(!app.chat_close_asked(reopened), "nothing stops");
        assert!(app.is_put_away(reopened));
        assert!(!app.workspace.shown().any(|card| card == reopened));
        assert!(app.chat_start_pending(reopened));

        attach_start(&mut app, reopened, Some(KNOWN_THREAD));
        assert!(app.is_put_away(reopened));
        assert!(chat_runtime(&app, reopened).connected());
        assert!(!stopping(&app, reopened));
    }

    /// Trying again after the connection failed is the same reopening: the
    /// agent still runs, so End chat asks.
    #[test]
    fn ending_a_chat_that_retries_onto_a_running_agent_asks() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        // Another provider's conversation would open to be read instead.
        let reopened = reopen_onto_what_runs(&mut app, Provider::Muse, project.path());
        let start = app.chat_ui.attempt(reopened).unwrap().target;
        answer_start(
            &mut app,
            start,
            Err(chat::StartFailure::retry("The connection was lost.")),
        );
        assert!(matches!(
            app.cards.get(&reopened),
            Some(CardRuntime::Failed(_))
        ));
        drop(app.update(Message::RetryCard(reopened)));
        assert!(app.chat_ui.attempt(reopened).is_some());

        drop(app.update(Message::EndCard(reopened)));
        assert!(app.chat_close_asked(reopened), "the close asks no question");
        let text = dialog_text(&app);
        assert!(text.contains("It may still be working"), "{text}");
    }

    /// A message still being sent as the chat closed comes back, unless the
    /// reopened conversation shows it arrived.
    #[test]
    fn a_message_still_being_sent_comes_back_only_if_it_did_not_arrive() {
        for arrived in [false, true] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let project = tempfile::tempdir().unwrap();
            let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
            write(&mut app, card, "run the migration");
            submit(&mut app, card);
            assert!(
                chat_runtime(&app, card).commands.in_flight().is_some(),
                "still sending"
            );
            close_confirmed(&mut app, card);
            let kept = &app.durable.kept_chat_drafts[&card];
            assert_eq!(kept.text, "run the migration");
            assert!(kept.sending);

            let items = if arrived {
                vec![
                    user_said("u-1", "an earlier message"),
                    user_said("u-2", "run the migration"),
                ]
            } else {
                vec![user_said("u-1", "an earlier message")]
            };
            let reopened = reopen_with(&mut app, card, items);
            assert_eq!(
                chat_runtime(&app, reopened).composer.text().trim_end(),
                if arrived { "" } else { "run the migration" },
                "arrived {arrived}"
            );
            assert_eq!(
                chat_runtime(&app, reopened).composer_note(),
                (!arrived).then_some(composer_note::MAY_HAVE_ARRIVED),
                "back in the composer, it says that it may have arrived"
            );
        }
    }

    /// What was written after a message still being sent stays when the
    /// chat reopens, whether or not that message arrived; only the message
    /// itself is dropped once the conversation shows it.
    #[test]
    fn what_was_written_after_a_message_still_being_sent_stays() {
        for arrived in [false, true] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let project = tempfile::tempdir().unwrap();
            let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
            write(&mut app, card, "run the migration");
            submit(&mut app, card);
            write(&mut app, card, "then the seed");
            close_confirmed(&mut app, card);
            let kept = &app.durable.kept_chat_drafts[&card];
            assert_eq!(kept.text, "run the migration\nthen the seed");
            assert!(kept.sending);

            let mut items = vec![user_said("u-1", "an earlier message")];
            if arrived {
                items.push(user_said("u-2", "run the migration"));
            }
            let reopened = reopen_with(&mut app, card, items);
            assert_eq!(
                chat_runtime(&app, reopened).composer.text().trim_end(),
                if arrived {
                    "then the seed"
                } else {
                    "run the migration\nthen the seed"
                },
                "arrived {arrived}"
            );
            assert_eq!(
                chat_runtime(&app, reopened).may_have_arrived(),
                !arrived,
                "what was written later was never sent"
            );
        }
    }

    /// Closes a chat still sending `run the migration`, and reopens it before
    /// its conversation shows.
    fn reopen_in_doubt(project: &Path) -> (Cagents, CardId) {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_in(&mut app, Provider::Claude, project, Some("kept"));
        write(&mut app, card, "run the migration");
        submit(&mut app, card);
        close_confirmed(&mut app, card);
        let reopened = reopen_with(&mut app, card, Vec::new());
        assert!(chat_runtime(&app, reopened).may_have_arrived());
        (app, reopened)
    }

    fn edit(app: &mut Cagents, card: CardId, action: text_editor::Action) {
        let target = chat_runtime(app, card).target;
        drop(app.update(Message::ChatUi(Action::Composer(target, action))));
    }

    /// Pasting something else over a message that may have arrived never
    /// empties the composer, but what is there now was never sent.
    #[test]
    fn what_replaces_a_message_that_may_have_arrived_was_never_sent() {
        let project = tempfile::tempdir().unwrap();
        let (mut app, card) = reopen_in_doubt(project.path());
        edit(&mut app, card, text_editor::Action::SelectAll);
        write(&mut app, card, "an unrelated question");
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer_note(), None);
        assert!(!runtime.may_have_arrived());
        assert!(app.persistent_workspace().chat_drafts_sending.is_empty());
    }

    /// A message of one word isn't still there because another word has it in
    /// it. Written on from, it is.
    #[test]
    fn a_short_message_is_not_found_inside_another_word() {
        let project = tempfile::tempdir().unwrap();
        let (mut app, card) = reopen_in_doubt(project.path());
        let target = chat_runtime(&app, card).target;
        let mut doubt = |after: &str| {
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.replace_draft(text_editor::Content::with_text("yes"));
            runtime.note_may_have_arrived(true);
            runtime.replace_draft(text_editor::Content::with_text(after));
            (runtime.may_have_arrived(), runtime.begins_with_maybe_sent())
        };
        assert_eq!(doubt("yesterday it passed"), (false, false));
        assert_eq!(doubt("the eyes"), (false, false));
        assert_eq!(doubt("yesterday I said yes."), (true, false));
        assert_eq!(doubt("yes, and the seed too"), (true, true));
    }

    /// Writing more below a message that may have arrived neither ends its
    /// note nor stops the check for it in the conversation.
    #[test]
    fn a_message_that_may_have_arrived_is_still_looked_for_after_an_edit() {
        let project = tempfile::tempdir().unwrap();
        let (mut app, card) = reopen_in_doubt(project.path());
        let end = text_editor::Action::Move(text_editor::Motion::DocumentEnd);
        edit(&mut app, card, end);
        write(&mut app, card, "\nthen the seed");
        assert_eq!(
            chat_runtime(&app, card).composer_note(),
            Some(composer_note::MAY_HAVE_ARRIVED)
        );
        assert_eq!(
            app.persistent_workspace().chat_drafts_sending[&card],
            SentAfter::Different
        );

        let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
        snapshot.items = vec![user_said("u-1", "run the migration")];
        super::super::show_chat_snapshot_for_test(&mut app, card, snapshot);
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer.text().trim_end(), "then the seed");
        assert_eq!(runtime.composer_note(), None);
    }

    /// Something else said of the pane neither hides nor forgets that the
    /// message may have arrived.
    #[test]
    fn another_note_does_not_replace_that_a_message_may_have_arrived() {
        let project = tempfile::tempdir().unwrap();
        let (mut app, card) = reopen_in_doubt(project.path());
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.note_standing(composer_note::Standing::Unshared, "It stays here.");
        assert_eq!(
            runtime.composer_note(),
            Some(composer_note::MAY_HAVE_ARRIVED)
        );
        assert_eq!(app.persistent_workspace().chat_drafts_sending.len(), 1);

        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.dismiss_composer_note();
        assert_eq!(runtime.composer_note(), Some("It stays here."));
        assert!(!runtime.may_have_arrived());
    }

    /// Looking through sent prompts sets the message aside, with what is said
    /// of it.
    #[test]
    fn a_sent_prompt_shown_instead_is_not_the_message_that_may_have_arrived() {
        let project = tempfile::tempdir().unwrap();
        let (mut app, card) = reopen_in_doubt(project.path());
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.remember("an older prompt".into());
        runtime.recall(true);
        runtime.settle_composer_note();
        assert_eq!(runtime.composer.text().trim(), "an older prompt");
        assert_eq!(runtime.composer_note(), None);
        assert!(runtime.may_have_arrived());
        runtime.recall(false);
        assert_eq!(runtime.composer.text().trim(), "run the migration");
        assert_eq!(
            runtime.composer_note(),
            Some(composer_note::MAY_HAVE_ARRIVED)
        );
    }

    /// Setting aside a draft that may have arrived while editing a recalled
    /// prompt keeps the mark with the waiting text: it hides on the edited
    /// prompt, stays persisted, warns when recalled, returns when the edited
    /// prompt is sent, and clears once the restored draft is replaced or sent.
    #[test]
    fn a_message_that_may_have_arrived_keeps_its_warning_when_set_aside() {
        let project = tempfile::tempdir().unwrap();
        let (mut app, card) = reopen_in_doubt(project.path());
        let target = chat_runtime(&app, card).target;
        app.chat_runtime_mut(target)
            .unwrap()
            .remember("an older prompt".into());
        let typed = || text_editor::Action::Edit(text_editor::Edit::Insert('!'));

        drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
        edit(&mut app, card, typed());
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer.text().trim(), "!an older prompt");
        assert_eq!(runtime.composer_note(), None);
        assert!(runtime.may_have_arrived());
        let saved = app.persistent_workspace();
        assert_eq!(saved.chat_drafts_sending[&card], SentAfter::Unseen);
        let mut restored = restart_with_saved_draft(&saved, project.path());
        assert_eq!(
            restored.persistent_workspace().chat_drafts_sending,
            saved.chat_drafts_sending
        );

        // Walking back to the waiting draft shows its warning; stepping past it
        // to the sent prompt or back to the edited draft hides it again.
        drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
        assert_eq!(
            chat_runtime(&app, card).composer.text().trim(),
            "run the migration"
        );
        assert_eq!(
            chat_runtime(&app, card).composer_note(),
            Some(composer_note::MAY_HAVE_ARRIVED)
        );
        drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
        assert_eq!(
            chat_runtime(&app, card).composer.text().trim(),
            "an older prompt"
        );
        assert_eq!(chat_runtime(&app, card).composer_note(), None);
        drop(app.update(Message::ChatUi(Action::HistoryNewer(target))));
        assert_eq!(
            chat_runtime(&app, card).composer_note(),
            Some(composer_note::MAY_HAVE_ARRIVED)
        );
        drop(app.update(Message::ChatUi(Action::HistoryNewer(target))));
        assert_eq!(
            chat_runtime(&app, card).composer.text().trim(),
            "!an older prompt"
        );
        assert_eq!(chat_runtime(&app, card).composer_note(), None);

        // Sending the edited prompt returns the set-aside draft with its mark.
        submit(&mut app, card);
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer.text().trim(), "run the migration");
        assert_eq!(
            runtime.composer_note(),
            Some(composer_note::MAY_HAVE_ARRIVED)
        );
        assert!(runtime.history.set_aside().is_empty());

        // Replacing the returned draft clears the warning cleanly.
        edit(&mut app, card, text_editor::Action::SelectAll);
        write(&mut app, card, "something else");
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer_note(), None);
        assert!(!runtime.may_have_arrived());
        assert!(app.persistent_workspace().chat_drafts_sending.is_empty());
    }

    /// Writing on in a waiting marked draft keeps its warning on that draft
    /// alone, replacing it clears the mark, dismissing while viewing it clears
    /// only that waiting draft's mark, and folding set-aside drafts back into
    /// the composer keeps the warning.
    #[test]
    fn a_set_aside_message_that_may_have_arrived_swaps_dismisses_and_returns() {
        let typed = || text_editor::Action::Edit(text_editor::Edit::Insert('!'));

        // 1. Editing the waiting marked draft swaps it back to live with its
        // warning, while the other draft waits without one.
        let project = tempfile::tempdir().unwrap();
        let (mut app, card) = reopen_in_doubt(project.path());
        let target = chat_runtime(&app, card).target;
        app.chat_runtime_mut(target)
            .unwrap()
            .remember("older".into());
        drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
        edit(&mut app, card, typed());
        assert_eq!(chat_runtime(&app, card).composer.text().trim(), "!older");
        assert_eq!(chat_runtime(&app, card).composer_note(), None);

        drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
        edit(&mut app, card, typed());
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer.text().trim(), "!run the migration");
        assert_eq!(
            runtime.composer_note(),
            Some(composer_note::MAY_HAVE_ARRIVED)
        );
        submit(&mut app, card);
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer.text().trim(), "!older");
        assert_eq!(runtime.composer_note(), None);
        assert!(!runtime.may_have_arrived());

        // 2. Replacing the recalled waiting draft clears its mark immediately.
        let project = tempfile::tempdir().unwrap();
        let (mut app, card) = reopen_in_doubt(project.path());
        let target = chat_runtime(&app, card).target;
        app.chat_runtime_mut(target)
            .unwrap()
            .remember("older".into());
        drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
        edit(&mut app, card, typed());
        drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
        edit(&mut app, card, text_editor::Action::SelectAll);
        write(&mut app, card, "brand new");
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer.text().trim(), "brand new");
        assert_eq!(runtime.composer_note(), None);
        assert!(!runtime.may_have_arrived());

        // 3. Dismissing the warning while viewing the waiting draft clears its
        // mark without affecting the edited draft, and updates unsent marks.
        let project = tempfile::tempdir().unwrap();
        let (mut app, card) = reopen_in_doubt(project.path());
        let target = chat_runtime(&app, card).target;
        app.chat_runtime_mut(target)
            .unwrap()
            .remember("older".into());
        drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
        edit(&mut app, card, typed());
        drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
        let mark_before = app.unsent_marks().find(|(id, _)| *id == card);
        drop(app.update(Message::ChatUi(Action::DismissComposerNote(target))));
        let mark_after = app.unsent_marks().find(|(id, _)| *id == card);
        assert_ne!(mark_before, mark_after);
        assert_eq!(chat_runtime(&app, card).composer_note(), None);
        assert!(!chat_runtime(&app, card).may_have_arrived());
        assert!(app.persistent_workspace().chat_drafts_sending.is_empty());
        drop(app.update(Message::ChatUi(Action::HistoryNewer(target))));
        submit(&mut app, card);
        assert_eq!(
            chat_runtime(&app, card).composer.text().trim(),
            "run the migration"
        );
        assert_eq!(chat_runtime(&app, card).composer_note(), None);

        // 4. Returning set-aside drafts into the composer (e.g. closed in
        // another window) keeps the mark with the combined text.
        let project = tempfile::tempdir().unwrap();
        let (mut app, card) = reopen_in_doubt(project.path());
        let target = chat_runtime(&app, card).target;
        app.chat_runtime_mut(target)
            .unwrap()
            .remember("older".into());
        drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
        edit(&mut app, card, typed());
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.return_set_aside();
        runtime.settle_composer_note();
        assert_eq!(runtime.composer.text().trim(), "run the migration\n!older");
        assert_eq!(
            runtime.composer_note(),
            Some(composer_note::MAY_HAVE_ARRIVED)
        );
    }

    /// A file that may have arrived stays warned on an edited recalled prompt
    /// that carries it, clears if that file is removed or sent, and keeps the
    /// waiting text warned when the text itself may have arrived.
    #[test]
    fn a_file_that_may_have_arrived_follows_when_borrowed_or_stays_aside() {
        let project = tempfile::tempdir().unwrap();
        let notes = project.path().join("notes.txt");
        std::fs::write(&notes, "notes").unwrap();
        let file = Attachment::file(&notes);
        let typed = || text_editor::Action::Edit(text_editor::Edit::Insert('!'));

        // 1. Text + file both in doubt: borrowing the file warns on the edited
        // prompt, and sending it leaves the waiting text warned on return.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        write(&mut app, card, "read this");
        let target = chat_runtime(&app, card).target;
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_attachments(vec![file.clone()]);
        submit(&mut app, card);
        close_confirmed(&mut app, card);
        let reopened = reopen_with(&mut app, card, vec![user_said("u-1", "read this")]);
        let target = chat_runtime(&app, reopened).target;
        app.chat_runtime_mut(target)
            .unwrap()
            .remember("older".into());
        drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
        edit(&mut app, reopened, typed());
        let runtime = chat_runtime(&app, reopened);
        assert_eq!(runtime.composer.text().trim(), "!older");
        assert_eq!(runtime.attachments, [file.clone()]);
        assert_eq!(
            runtime.composer_note(),
            Some(composer_note::MAY_HAVE_ARRIVED)
        );
        submit(&mut app, reopened);
        let runtime = chat_runtime(&app, reopened);
        assert_eq!(runtime.composer.text().trim(), "read this");
        assert!(runtime.attachments.is_empty());
        assert_eq!(
            runtime.composer_note(),
            Some(composer_note::MAY_HAVE_ARRIVED)
        );

        // 2. Removing the borrowed file from the recalled prompt leaves that
        // prompt unwarned while keeping the file and warning on the set-aside draft.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        write(&mut app, card, "read this");
        let target = chat_runtime(&app, card).target;
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_attachments(vec![file.clone()]);
        submit(&mut app, card);
        close_confirmed(&mut app, card);
        let reopened = reopen_with(&mut app, card, vec![user_said("u-1", "read this")]);
        let target = chat_runtime(&app, reopened).target;
        app.chat_runtime_mut(target)
            .unwrap()
            .remember("older".into());
        drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(runtime.remove_attachment(0));
        runtime.settle_composer_note();
        assert_eq!(runtime.composer.text().trim(), "older");
        assert!(runtime.attachments.is_empty());
        assert_eq!(runtime.composer_note(), None);
        assert!(runtime.may_have_arrived());
        submit(&mut app, reopened);
        let runtime = chat_runtime(&app, reopened);
        assert_eq!(runtime.composer.text().trim(), "read this");
        assert_eq!(runtime.attachments, [file.clone()]);
        assert_eq!(
            runtime.composer_note(),
            Some(composer_note::MAY_HAVE_ARRIVED)
        );

        // 3. Picture-only doubt beside unrelated text: sending the borrowed
        // file with the edited prompt leaves the returning unrelated text clear.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        closed_while_sending(&mut app, project.path(), 1, "", vec![file.clone()]);
        let open = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        write(&mut app, open, "typed since");
        drop(app.return_kept_text(open));
        let target = chat_runtime(&app, open).target;
        app.chat_runtime_mut(target)
            .unwrap()
            .remember("older".into());
        drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
        edit(&mut app, open, typed());
        assert_eq!(
            chat_runtime(&app, open).composer_note(),
            Some(composer_note::MAY_HAVE_ARRIVED)
        );
        submit(&mut app, open);
        let runtime = chat_runtime(&app, open);
        assert_eq!(runtime.composer.text().trim(), "typed since");
        assert!(runtime.attachments.is_empty());
        assert_eq!(runtime.composer_note(), None);
        assert!(!runtime.may_have_arrived());
    }

    /// Local composer commands (such as `/permissions` and `/resume`) clear or
    /// swap the text via `finish_history_walk_after_send(&[])` while leaving
    /// attachments in the composer; a doubtful attachment kept there must keep
    /// its warning, whether or not an unmarked draft returns from `set_aside`.
    #[test]
    fn local_command_keeps_warning_on_retained_doubtful_attachment() {
        let project = tempfile::tempdir().unwrap();
        let notes = project.path().join("notes.txt");
        std::fs::write(&notes, "notes").unwrap();
        let file = Attachment::file(&notes);

        // 1. No set-aside draft: clearing the command text keeps the file mark.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        closed_while_sending(&mut app, project.path(), 1, "", vec![file.clone()]);
        let open = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        write(&mut app, open, "/permissions");
        drop(app.return_kept_text(open));
        let target = chat_runtime(&app, open).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(
            runtime.composer_note(),
            Some(composer_note::MAY_HAVE_ARRIVED)
        );
        runtime.finish_history_walk_after_send(&[]);
        runtime.settle_composer_note();
        assert!(runtime.composer.text().trim().is_empty());
        assert_eq!(runtime.attachments, [file.clone()]);
        assert_eq!(
            runtime.composer_note(),
            Some(composer_note::MAY_HAVE_ARRIVED)
        );
        assert!(runtime.remove_attachment(0));
        runtime.settle_composer_note();
        assert_eq!(runtime.composer_note(), None);
        assert!(!runtime.may_have_arrived());

        // 2. Unmarked set-aside draft: returning it keeps the retained file's
        // warning without marking the returning text itself.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        closed_while_sending(&mut app, project.path(), 1, "", vec![file.clone()]);
        let open = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        write(&mut app, open, "waiting draft");
        let target = chat_runtime(&app, open).target;
        app.chat_runtime_mut(target)
            .unwrap()
            .remember("/permissions".into());
        drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
        edit(
            &mut app,
            open,
            text_editor::Action::Edit(text_editor::Edit::Insert(' ')),
        );
        drop(app.return_kept_text(open));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(
            runtime.composer_note(),
            Some(composer_note::MAY_HAVE_ARRIVED)
        );
        runtime.finish_history_walk_after_send(&[]);
        runtime.settle_composer_note();
        assert_eq!(runtime.composer.text().trim(), "waiting draft");
        assert_eq!(runtime.attachments, [file]);
        assert_eq!(
            runtime.composer_note(),
            Some(composer_note::MAY_HAVE_ARRIVED)
        );
        assert!(runtime.remove_attachment(0));
        runtime.settle_composer_note();
        assert_eq!(runtime.composer.text().trim(), "waiting draft");
        assert_eq!(runtime.composer_note(), None);
        assert!(!runtime.may_have_arrived());
    }

    /// A message with a file can't be found in the conversation by its words,
    /// so it comes back saying it may have arrived. That holds through
    /// another restart, and ends with the draft.
    #[test]
    fn a_message_with_a_file_still_being_sent_says_it_may_have_arrived() {
        let project = tempfile::tempdir().unwrap();
        let notes = project.path().join("notes.txt");
        std::fs::write(&notes, "notes").unwrap();
        let file = Attachment::file(&notes);
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        write(&mut app, card, "read this");
        let target = chat_runtime(&app, card).target;
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_attachments(vec![file.clone()]);
        submit(&mut app, card);
        assert!(chat_runtime(&app, card).commands.in_flight().is_some());
        close_confirmed(&mut app, card);
        let kept = &app.durable.kept_chat_drafts[&card];
        assert!(kept.sending);
        assert_eq!(kept.sent_after, SentAfter::Unseen);

        let reopened = reopen_with(&mut app, card, vec![user_said("u-1", "read this")]);
        let runtime = chat_runtime(&app, reopened);
        assert_eq!(runtime.composer.text().trim_end(), "read this");
        assert_eq!(runtime.attachments, [file]);
        assert!(runtime.may_have_arrived());
        let saved = app.persistent_workspace();
        assert_eq!(saved.chat_drafts_sending[&reopened], SentAfter::Unseen);
        let mut restored = restart_with_saved_draft(&saved, project.path());
        assert_eq!(
            restored.persistent_workspace().chat_drafts_sending,
            saved.chat_drafts_sending
        );

        let target = chat_runtime(&app, reopened).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.replace_draft(text_editor::Content::new());
        runtime.replace_attachments(Vec::new());
        write(&mut app, reopened, "something else");
        assert!(!chat_runtime(&app, reopened).may_have_arrived());
        assert!(app.persistent_workspace().chat_drafts_sending.is_empty());
    }

    /// A window that stops while a new chat's first message is on its way
    /// saved it as the draft. The next window says it may have arrived.
    #[test]
    fn a_first_message_on_its_way_is_saved_as_one_that_may_have_arrived() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = chat_sending_its_first_message(&mut app);
        assert!(
            app.persistent_workspace().chat_drafts_sending.is_empty(),
            "nothing has it before its conversation is there"
        );
        super::super::tests::attach_start(&mut app, card, Some("first"));
        assert!(chat_runtime(&app, card).commands.first_prompt_going());
        let saved = app.persistent_workspace();
        assert_eq!(saved.chat_drafts[&card].trim(), "hello");
        assert_eq!(saved.chat_drafts_sending[&card], SentAfter::Different);
    }

    /// A message that may have arrived says so after a restart, and after
    /// its card is closed and opened again: it is neither lost nor put in
    /// the composer, where sending it would look safe. The conversation
    /// lets go of it once it shows it.
    #[test]
    fn a_message_not_confirmed_stays_so_after_a_restart_and_a_close() {
        let project = tempfile::tempdir().unwrap();
        let (mut app, card) = {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
            (app, card)
        };
        write(&mut app, card, "run the migration");
        submit(&mut app, card);
        let (target, id) = {
            let runtime = chat_runtime(&app, card);
            (runtime.target, runtime.commands.in_flight().unwrap().id)
        };
        drop(app.update(Message::ChatUi(Action::CommandFinished(
            target,
            id,
            Err(chat::failure::delivery::LOST_DELIVERY_OUTCOME.into()),
        ))));
        let key = chat_runtime(&app, card).commands.unconfirmed()[0]
            .outgoing
            .delivery;
        let saved = app.persistent_workspace();
        assert_eq!(saved.chat_unconfirmed[&card][0].text, "run the migration");
        assert_eq!(saved.chat_unconfirmed[&card][0].sending.key, key);
        assert!(!saved.chat_drafts.contains_key(&card));

        let mut restored = restart_with_saved_draft(&saved, project.path());
        assert_eq!(
            restored.persistent_workspace().chat_unconfirmed,
            saved.chat_unconfirmed
        );

        close(&mut app, card);
        assert_eq!(app.durable.kept_chat_drafts[&card].unconfirmed.len(), 1);
        let reopened = reopen_with(&mut app, card, vec![user_said("u-1", "run the migration")]);
        let runtime = chat_runtime(&app, reopened);
        // An earlier message that reads the same isn't this one.
        assert_eq!(runtime.commands.unconfirmed().len(), 1);
        assert_eq!(runtime.commands.unconfirmed()[0].outgoing.delivery, key);
        assert!(runtime.composer.text().trim().is_empty());
        assert!(runtime.commands.is_idle(), "nothing sends it again");
        assert_eq!(
            app.persistent_workspace().chat_unconfirmed[&reopened].len(),
            1
        );
    }

    /// A chat closed here and reopened in another window comes back as that
    /// window's pane. Going back to it brings what was written here, once,
    /// ahead of what was typed in it since.
    #[test]
    fn going_back_to_a_chat_reopened_elsewhere_brings_its_kept_text() {
        let project = tempfile::tempdir().unwrap();
        let file = |name: &str| {
            let path = project.path().join(name);
            std::fs::write(&path, name).unwrap();
            Attachment::file(&path)
        };
        let (left, since) = (file("left.txt"), file("since.txt"));
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let write_with = |app: &mut Cagents, card, text, file: &Attachment| {
            write(app, card, text);
            let target = chat_runtime(app, card).target;
            app.chat_runtime_mut(target)
                .unwrap()
                .replace_attachments(vec![file.clone()]);
        };
        let closed = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        write_with(&mut app, closed, "left unsent", &left);
        close(&mut app, closed);
        let open = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        write_with(&mut app, open, "typed since", &since);
        let panes = app.workspace.order().count();
        assert_eq!(app.durable.kept_chat_drafts[&closed].text, "left unsent");

        for _ in 0..2 {
            drop(app.reopen_closed_pane(closed));
            drop(app.resume_saved_conversation(saved(&app, closed)));
            assert_eq!(app.workspace.order().count(), panes, "no second pane");
            let runtime = chat_runtime(&app, open);
            assert_eq!(
                runtime.composer.text().trim_end(),
                "left unsent\ntyped since"
            );
            assert_eq!(runtime.attachments, [left.clone(), since.clone()]);
            assert!(runtime.commands.is_idle(), "nothing is sent");
            assert!(!app.durable.kept_chat_drafts.contains_key(&closed));
        }
        assert_eq!(
            app.persistent_workspace().chat_drafts[&open].trim_end(),
            "left unsent\ntyped since"
        );
    }

    /// The same, for a pane still connecting, whose draft waits beside it. A
    /// queue the closed chat's agent held stays kept, and text kept for
    /// another conversation stays with that.
    #[test]
    fn kept_text_waits_with_a_pane_still_connecting() {
        let project = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let other = live_chat_in(&mut app, Provider::Claude, project.path(), Some("other"));
        write(&mut app, other, "for another chat");
        close(&mut app, other);
        let closed = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        write(&mut app, closed, "left unsent");
        close(&mut app, closed);
        Arc::make_mut(&mut app.durable)
            .kept_chat_drafts
            .get_mut(&closed)
            .unwrap()
            .waiting = vec![queued("q-1", "with the agent")];
        let open = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        app.cards.insert(open, CardRuntime::Loading);
        app.chat_ui.drafts.insert(open, "typed since".into());

        drop(app.return_kept_text(open));
        drop(app.return_kept_text(open));
        assert_eq!(app.chat_ui.drafts[&open], "left unsent\ntyped since");
        assert!(app.chat_ui.sending_on_close.is_empty());
        let kept = &app.durable.kept_chat_drafts;
        assert_eq!(kept[&closed].waiting, [queued("q-1", "with the agent")]);
        assert!(kept[&closed].text.is_empty());
        assert_eq!(kept[&other].text, "for another chat");
    }

    /// A notification or a sidebar row goes back to the chat as well, so its
    /// kept text comes with that too.
    #[test]
    fn going_to_a_chat_from_a_notification_brings_its_kept_text() {
        let project = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let closed = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        write(&mut app, closed, "left unsent");
        close(&mut app, closed);
        let open = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));

        drop(app.focus_attention_card(open));
        assert_eq!(app.workspace.focused(), Some(open));
        assert_eq!(
            chat_runtime(&app, open).composer.text().trim_end(),
            "left unsent"
        );
        assert!(!app.durable.kept_chat_drafts.contains_key(&closed));
    }

    /// A pane of the chat `kept`, closed `minutes` ago while it was sending
    /// `text` with `attachments`.
    fn closed_while_sending(
        app: &mut Cagents,
        project: &Path,
        minutes: i64,
        text: &str,
        attachments: Vec<Attachment>,
    ) {
        let card = live_chat_in(app, Provider::Claude, project, Some("kept"));
        close(app, card);
        let sent_after = if attachments.is_empty() {
            SentAfter::Different
        } else {
            SentAfter::Unseen
        };
        let kept = KeptChatDraft {
            text: text.into(),
            attachments,
            sending: true,
            sent_after,
            closed_at_unix_ms: unix_millis() - minutes * 60_000,
            ..KeptChatDraft::default()
        };
        Arc::make_mut(&mut app.durable)
            .kept_chat_drafts
            .insert(card, kept);
    }

    /// A picture that may have been sent stays in doubt whatever is typed
    /// beside it, in a pane that is connected and in one that isn't yet.
    #[test]
    fn a_picture_that_may_have_arrived_says_so_beside_other_text() {
        let project = tempfile::tempdir().unwrap();
        let path = project.path().join("picture.png");
        std::fs::write(&path, "picture").unwrap();
        for connected in [true, false] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let picture = Attachment::file(&path);
            closed_while_sending(&mut app, project.path(), 1, "", vec![picture]);
            let open = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
            if !connected {
                app.cards.insert(open, CardRuntime::Loading);
                app.chat_ui.drafts.insert(open, "typed since".into());
                drop(app.return_kept_text(open));
                assert_eq!(app.chat_ui.drafts[&open], "typed since");
                assert_eq!(app.chat_ui.sending_on_close[&open], SentAfter::Unseen);
                continue;
            }
            write(&mut app, open, "typed since");
            drop(app.return_kept_text(open));
            let target = chat_runtime(&app, open).target;
            let runtime = app.chat_runtime_mut(target).unwrap();
            assert!(runtime.may_have_arrived());
            runtime.replace_draft(text_editor::Content::with_text("something else"));
            assert!(runtime.may_have_arrived(), "the picture is still there");
            runtime.replace_attachments(Vec::new());
            assert!(!runtime.may_have_arrived());
        }
    }

    /// Two messages that may each have been sent are each in doubt until the
    /// person removes it, and neither is taken for the only one.
    #[test]
    fn two_messages_that_may_have_arrived_are_both_said_to() {
        let project = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        closed_while_sending(&mut app, project.path(), 2, "run the migration", Vec::new());
        closed_while_sending(&mut app, project.path(), 1, "then the seed", Vec::new());
        let open = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        drop(app.return_kept_text(open));
        assert_eq!(
            chat_runtime(&app, open).composer.text().trim_end(),
            "run the migration\nthen the seed"
        );
        assert_eq!(
            app.persistent_workspace().chat_drafts_sending[&open],
            SentAfter::Unseen
        );

        let target = chat_runtime(&app, open).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        let mut doubt = |left: &str| {
            runtime.replace_draft(text_editor::Content::with_text(left));
            runtime.may_have_arrived()
        };
        assert!(doubt("then the seed"));
        assert!(doubt("run the migration"));
        assert!(!doubt("something else"));
    }

    /// So do the attachments its device never received, with or without words
    /// beside them, ahead of those left there since, whether or not the pane
    /// has connected.
    #[test]
    fn going_back_to_a_chat_reopened_elsewhere_brings_its_unreceived_attachments() {
        for (written, connected) in [("", true), ("left unsent", true), ("", false)] {
            let project = tempfile::tempdir().unwrap();
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let closed = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
            write(&mut app, closed, written);
            leave_unsent(&mut app, closed, 16);
            close(&mut app, closed);
            let open = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
            if !connected {
                app.cards.insert(open, CardRuntime::Loading);
            }
            app.leave_attachment_unsent(open);
            let panes = app.workspace.order().count();

            for _ in 0..2 {
                if connected {
                    drop(app.reopen_closed_pane(closed));
                    drop(app.resume_saved_conversation(saved(&app, closed)));
                } else {
                    drop(app.return_kept_text(open));
                }
                assert_eq!(app.workspace.order().count(), panes, "no second pane");
                let unsent = if connected {
                    let runtime = chat_runtime(&app, open);
                    assert_eq!(runtime.composer.text().trim_end(), written);
                    runtime.attachment_inserts.unsent.as_ref()
                } else {
                    app.chat_ui.unsent_attachments.get(&open)
                };
                let sources = &unsent.unwrap().sources;
                assert_eq!(sources.len(), 3, "{written:?}, connected {connected}");
                assert!(matches!(sources[0], attachment_inserts::Source::Image(_)));
                assert!(app.chat_ui.kept_attachments.is_empty());
                assert!(!app.durable.kept_chat_drafts.contains_key(&closed));
            }
            assert!(app.window_close_transient_blocker().is_some());
        }
    }

    /// Closes a chat in `project` showing `items`, as `shown` further
    /// describes, while it is still sending `continue`.
    fn close_sending_continue(
        project: &Path,
        items: Vec<Arc<chat::Item>>,
        shown: impl FnOnce(&mut chat::Snapshot),
    ) -> (Cagents, CardId) {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_in(&mut app, Provider::Claude, project, Some("kept"));
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.items = items;
        shown(&mut snapshot);
        handle.publish_snapshot_for_test(snapshot.clone());
        super::super::show_chat_snapshot_for_test(&mut app, card, snapshot);
        write(&mut app, card, "continue");
        if chat_runtime(&app, card).snapshot.busy {
            // Queued behind the agent's work, as Send does not interrupt it.
            let target = chat_runtime(&app, card).target;
            drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Queue))));
        } else {
            submit(&mut app, card);
        }
        assert!(
            chat_runtime(&app, card).commands.in_flight().is_some(),
            "still sending"
        );
        close_confirmed(&mut app, card);
        assert!(app.durable.kept_chat_drafts[&card].sending);
        (app, card)
    }

    /// Someone sends `continue` again and closes the chat while that second
    /// one is still being sent. The first `continue` in the reopened
    /// conversation does not count as its arrival; only a later one does.
    #[test]
    fn a_repeated_message_still_being_sent_comes_back_unless_it_arrived() {
        for arrived in [false, true] {
            let project = tempfile::tempdir().unwrap();
            let (mut app, card) =
                close_sending_continue(project.path(), vec![user_said("u-1", "continue")], |_| {});
            assert_eq!(
                app.durable.kept_chat_drafts[&card].sent_after,
                SentAfter::Same("u-1".into())
            );
            let mut items = vec![user_said("u-1", "continue")];
            if arrived {
                items.push(user_said("u-2", "continue"));
            }
            let reopened = reopen_with(&mut app, card, items);
            assert_eq!(
                chat_runtime(&app, reopened).composer.text().trim_end(),
                if arrived { "" } else { "continue" },
                "arrived {arrived}"
            );
        }
    }

    #[test]
    fn a_repeated_message_that_arrives_after_reopening_leaves_the_untouched_draft() {
        let project = tempfile::tempdir().unwrap();
        let previous = vec![
            user_said("u-1:0", "continue"),
            Arc::new(chat::Item {
                id: "u-1:1".into(),
                role: chat::Role::User,
                at: None,
                started_at: None,
                content: ItemContent::Image {
                    path: String::new(),
                    description: "Previous attachment".into(),
                    reference: None,
                    steered: false,
                },
            }),
        ];
        let repeat = user_said("u-2", "continue");
        for edit in [false, true] {
            let (mut app, card) = close_sending_continue(project.path(), previous.clone(), |_| {});
            let reopened = reopen_with_page(&mut app, card, previous.clone(), true);
            assert_eq!(
                chat_runtime(&app, reopened).composer.text().trim_end(),
                "continue"
            );
            if edit {
                write(&mut app, reopened, "More detail\n");
            }
            let draft = chat_runtime(&app, reopened).composer.text();
            app.persist();
            assert_eq!(
                app.durable.chat_drafts[&reopened].trim_end(),
                draft.trim_end()
            );
            let (target, handle) = {
                let runtime = chat_runtime(&app, reopened);
                (runtime.target, runtime.handle().unwrap().clone())
            };
            let mut snapshot = (*handle.snapshot()).clone();
            snapshot.generation += 1;
            snapshot.items.extend([
                user_said("q-1:0", "continue"),
                user_said("q-1:1", "with additional input"),
            ]);
            handle.replace_snapshot_for_test(snapshot.clone());
            drop(app.update(Message::ChatUi(Action::Wake(target, Wake::Changed))));
            assert_eq!(chat_runtime(&app, reopened).composer.text(), draft);

            snapshot.generation += 1;
            snapshot
                .items
                .extend([repeat.clone(), user_said("u-3", "next task")]);
            handle.replace_snapshot_for_test(snapshot);
            drop(app.update(Message::ChatUi(Action::Wake(target, Wake::Changed))));
            assert_eq!(chat_runtime(&app, reopened).snapshot.items.len(), 6);
            if edit {
                assert_eq!(chat_runtime(&app, reopened).composer.text(), draft);
            } else {
                assert!(chat_runtime(&app, reopened).composer.is_empty());
                assert!(!app.durable.chat_drafts.contains_key(&reopened));
            }
        }
    }

    #[test]
    fn a_reopened_repeat_is_checked_after_workspace_restart() {
        for (save_before_attach, arrived_before_start) in
            [(false, false), (false, true), (true, true)]
        {
            let project = tempfile::tempdir().unwrap();
            let original = user_said("u-1", "continue");
            let repeat = user_said("u-2", "continue");
            let (mut app, closed) =
                close_sending_continue(project.path(), vec![original.clone()], |_| {});
            let card = if save_before_attach {
                begin_reopen(&mut app, closed)
            } else {
                reopen_with(&mut app, closed, vec![original.clone()])
            };
            let saved = app.persistent_workspace();
            assert_eq!(saved.chat_draft_deliveries[&card].anchor, "u-1");

            let mut restored = restart_with_saved_draft(&saved, project.path());
            // A save may run before a new runtime has attached to the chat.
            assert_eq!(
                restored.persistent_workspace().chat_draft_deliveries,
                saved.chat_draft_deliveries,
            );
            let target = restored.chat_ui.attempt(card).unwrap().target;
            let handle = fixture_handle(&restored, card, Some("kept"));
            let mut snapshot = (*handle.snapshot()).clone();
            snapshot.items.push(original);
            if arrived_before_start {
                snapshot.items.push(repeat.clone());
            }
            handle.publish_snapshot_for_test(snapshot.clone());
            answer_start(&mut restored, target, Ok(handle.clone()));
            super::super::show_chat_snapshot_for_test(&mut restored, card, snapshot.clone());
            assert_eq!(
                chat_runtime(&restored, card).composer.text().trim_end(),
                if arrived_before_start { "" } else { "continue" }
            );

            if !arrived_before_start {
                snapshot.generation += 1;
                snapshot.items.push(repeat);
                handle.replace_snapshot_for_test(snapshot);
                drop(restored.update(Message::ChatUi(Action::Wake(target, Wake::Changed))));
            }
            assert!(chat_runtime(&restored, card).composer.is_empty());
            let settled = restored.persistent_workspace();
            assert!(!settled.chat_drafts.contains_key(&card));
            assert!(!settled.chat_draft_deliveries.contains_key(&card));
        }
    }

    #[test]
    fn a_saved_delivery_check_does_not_follow_an_edited_draft_or_replaced_conversation() {
        let project = tempfile::tempdir().unwrap();
        let original = user_said("u-1", "continue");
        let (mut app, closed) =
            close_sending_continue(project.path(), vec![original.clone()], |_| {});
        let card = reopen_with(&mut app, closed, vec![original]);
        let saved = app.persistent_workspace();

        let mut edited_on_disk = (*saved).clone();
        edited_on_disk
            .chat_drafts
            .insert(card, "continue\nwith a new instruction".into());

        let mut replaced = (*saved).clone();
        let CardKind::Chat(session) = &mut replaced
            .cards
            .iter_mut()
            .find(|state| state.id == card)
            .unwrap()
            .kind
        else {
            panic!("a chat");
        };
        session.launch.session_id = Some("another chat".into());

        write(&mut app, card, "with a new instruction");
        let edited_in_composer = app.persistent_workspace();
        assert!(!edited_in_composer.chat_draft_deliveries.contains_key(&card));

        for saved in [&edited_on_disk, &replaced, &edited_in_composer] {
            let separate_store = tempfile::tempdir().unwrap();
            let restored = restart_with_saved_draft(saved, separate_store.path());
            assert!(!restored.durable.chat_draft_deliveries.contains_key(&card));
            assert_eq!(restored.chat_ui.drafts[&card], saved.chat_drafts[&card]);
        }
    }

    #[test]
    fn reopening_on_an_equivalent_provider_home_keeps_the_saved_delivery_check() {
        let project = tempfile::tempdir().unwrap();
        let home = project.path().join("provider-home");
        let alias = project.path().join("provider-alias");
        std::fs::create_dir(&home).unwrap();
        std::os::unix::fs::symlink(&home, &alias).unwrap();
        let original = user_said("u-1", "continue");
        let (mut app, closed) =
            close_sending_continue(project.path(), vec![original.clone()], |_| {});
        let card = reopen_with(&mut app, closed, vec![original]);
        let mut saved = (*app.persistent_workspace()).clone();
        let CardKind::Chat(session) = &mut saved
            .cards
            .iter_mut()
            .find(|state| state.id == card)
            .unwrap()
            .kind
        else {
            panic!("a chat");
        };
        let variable = "CLAUDE_CONFIG_DIR";
        session
            .launch
            .recipe
            .environment
            .insert(variable.into(), alias.to_str().unwrap().into());
        let delivery = ChatDraftDelivery::new(
            session,
            saved.chat_draft_deliveries[&card].anchor.clone(),
            &saved.chat_drafts[&card],
        )
        .unwrap();
        session
            .launch
            .recipe
            .environment
            .insert(variable.into(), home.to_str().unwrap().into());
        saved.chat_draft_deliveries.insert(card, delivery);

        let restored = restart_with_saved_draft(&saved, project.path());
        assert_eq!(restored.durable.chat_draft_deliveries[&card].anchor, "u-1");
    }

    fn restart_with_saved_draft(saved: &WorkspaceState, directory: &Path) -> Cagents {
        use crate::persistence::{SnapshotBase, StateStore};
        let path = directory.join("window.sqlite3");
        let store = StateStore::open(&path, BootId::new("before-restart")).unwrap();
        store
            .save_workspace(
                saved,
                SnapshotBase {
                    workspace: 0,
                    cards: &Default::default(),
                },
            )
            .unwrap();
        drop(store);
        let store = StateStore::open(&path, BootId::new("after-restart")).unwrap();
        let loaded = store.load_workspace(saved.id, None).unwrap().unwrap();
        let mut restored = crate::app::tests::context_inspector_test_app(false);
        restored.chat_ui = State::for_workspace(&loaded);
        restored.workspace = Cagents::rebuild_workspace(&loaded);
        restored.durable = Arc::new(loaded);
        drop(restored.initialize_runtimes());
        restored
    }

    #[test]
    fn a_repeat_waiting_behind_a_local_command_is_kept_as_unsent() {
        let project = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        let original = user_said("u-1", "continue");
        let runtime = chat_runtime(&app, card);
        let target = runtime.target;
        let mut snapshot = (*runtime.handle().unwrap().snapshot()).clone();
        snapshot.items.push(original.clone());
        super::super::show_chat_snapshot_for_test(&mut app, card, snapshot);
        drop(app.chat_send(target, Command::Refresh, false));
        write(&mut app, card, "continue");
        submit(&mut app, card);
        assert_eq!(chat_runtime(&app, card).commands.waiting(), 1);
        close_confirmed(&mut app, card);
        assert!(!app.durable.kept_chat_drafts[&card].sending);
        let reopened = reopen_with(&mut app, card, vec![original, user_said("u-2", "continue")]);
        assert_eq!(
            chat_runtime(&app, reopened).composer.text().trim_end(),
            "continue"
        );
    }

    #[test]
    fn a_late_message_cannot_remove_only_the_first_line_of_the_original_prompt() {
        let project = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        let original = user_said("u-1", "continue\nwith the plan");
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.items.push(original.clone());
        super::super::show_chat_snapshot_for_test(&mut app, card, snapshot);
        write(&mut app, card, "continue\nwith the plan");
        submit(&mut app, card);
        close_confirmed(&mut app, card);
        let reopened = reopen_with(&mut app, card, vec![original]);
        let handle = chat_runtime(&app, reopened).handle().unwrap().clone();
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.items.push(user_said("u-2", "continue"));
        super::super::show_chat_snapshot_for_test(&mut app, reopened, snapshot);
        assert_eq!(
            chat_runtime(&app, reopened).composer.text().trim_end(),
            "continue\nwith the plan"
        );
    }

    #[test]
    fn an_untouched_repeat_can_settle_after_closing_and_reopening_twice() {
        let project = tempfile::tempdir().unwrap();
        let original = user_said("u-1", "continue");
        let (mut app, card) =
            close_sending_continue(project.path(), vec![original.clone()], |_| {});
        let reopened = reopen_with(&mut app, card, vec![original.clone()]);
        close(&mut app, reopened);
        let again = reopen_with(
            &mut app,
            reopened,
            vec![original, user_said("u-2", "continue")],
        );
        assert!(chat_runtime(&app, again).composer.is_empty());
    }

    /// Where the reopened conversation can't show that a `continue` came
    /// after the one before the repeat, the repeat stays in the composer
    /// rather than being lost: that one is out of view or under another id,
    /// or the latest messages were out of view when it was sent.
    #[test]
    fn a_repeated_message_that_cannot_be_told_apart_comes_back() {
        let repeated = || {
            vec![
                user_said("item-1", "continue"),
                user_said("item-2", "continue"),
            ]
        };
        let project = tempfile::tempdir().unwrap();
        // Under other ids, as a provider that numbers replayed items gives.
        let (mut app, card) =
            close_sending_continue(project.path(), vec![user_said("u-1", "continue")], |_| {});
        let reopened = reopen_with(&mut app, card, repeated());
        assert_eq!(
            chat_runtime(&app, reopened).composer.text().trim_end(),
            "continue"
        );

        // Sent while reading an earlier page.
        let (mut app, card) = close_sending_continue(
            project.path(),
            vec![user_said("u-1", "continue")],
            |shown| {
                shown.has_later = true;
            },
        );
        assert_eq!(
            app.durable.kept_chat_drafts[&card].sent_after,
            SentAfter::Unseen
        );
        let reopened = reopen_with(&mut app, card, repeated());
        assert_eq!(
            chat_runtime(&app, reopened).composer.text().trim_end(),
            "continue"
        );

        // Sent with no message from the reader in view: a page of the
        // agent's work, its earlier messages not loaded.
        let (mut app, card) = close_sending_continue(project.path(), Vec::new(), |shown| {
            shown.has_earlier = true;
        });
        assert_eq!(
            app.durable.kept_chat_drafts[&card].sent_after,
            SentAfter::Unseen
        );
        let reopened = reopen_with(&mut app, card, repeated());
        assert_eq!(
            chat_runtime(&app, reopened).composer.text().trim_end(),
            "continue"
        );

        // Reopened on a page that starts after the message before it.
        let (mut app, card) =
            close_sending_continue(project.path(), vec![user_said("u-1", "continue")], |_| {});
        let reopened = reopen_with_page(&mut app, card, vec![user_said("u-2", "continue")], true);
        assert_eq!(
            chat_runtime(&app, reopened).composer.text().trim_end(),
            "continue"
        );
    }

    /// The agent is busy, so the first `continue` waits in the provider's
    /// queue as the second is sent, and the chat closes while that one is
    /// still being sent. The first arriving later does not count as the
    /// second's arrival.
    #[test]
    fn a_message_repeating_a_queued_one_comes_back() {
        let project = tempfile::tempdir().unwrap();
        let (mut app, card) =
            close_sending_continue(project.path(), vec![user_said("u-1", "start")], |shown| {
                shown.busy = true;
                shown.capabilities.queue = true;
                shown.queued_messages = vec![queued("q-1", "continue")];
            });
        assert_eq!(
            app.durable.kept_chat_drafts[&card].sent_after,
            SentAfter::Unseen
        );
        let reopened = reopen_with(
            &mut app,
            card,
            vec![user_said("u-1", "start"), user_said("q-1", "continue")],
        );
        assert_eq!(
            chat_runtime(&app, reopened).composer.text().trim_end(),
            "continue"
        );
    }

    /// A different message sent after `continue` still settles by the latest
    /// message alone, whatever its id.
    #[test]
    fn a_new_message_still_being_sent_settles_by_the_latest_message() {
        let project = tempfile::tempdir().unwrap();
        let (mut app, card) =
            close_sending_continue(project.path(), vec![user_said("u-1", "go on")], |_| {});
        assert_eq!(
            app.durable.kept_chat_drafts[&card].sent_after,
            SentAfter::Different
        );
        let reopened = reopen_with(
            &mut app,
            card,
            vec![
                user_said("item-1", "go on"),
                user_said("item-2", "continue"),
            ],
        );
        assert!(chat_runtime(&app, reopened).composer.is_empty());
    }

    /// A draft kept before what the reader said last was recorded settles
    /// by the latest message, as it did then.
    #[test]
    fn a_kept_draft_saved_without_a_position_settles_as_before() {
        let saved: KeptChatDraft =
            serde_json::from_str(r#"{"text":"continue","sending":true,"closed_at_unix_ms":1}"#)
                .unwrap();
        assert_eq!(saved.sent_after, SentAfter::Different);
    }

    /// Reopening the latest closed pane brings a never-started chat back with
    /// what was written in it, while a clone of an open chat starts empty.
    #[test]
    fn a_reopened_draft_comes_back_and_a_clone_starts_empty() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let card = super::super::tests::draft_chat_in(&mut app, Provider::Codex, project.path());
        write(&mut app, card, "an idea for later");
        close(&mut app, card);
        assert_eq!(
            app.durable.kept_chat_drafts[&card].text,
            "an idea for later"
        );

        drop(app.reopen_closed_pane(card));
        let reopened = app.workspace.focused().unwrap();
        assert_ne!(reopened, card);
        assert_eq!(
            chat_runtime(&app, reopened).composer.text().trim_end(),
            "an idea for later"
        );
        assert!(app.durable.kept_chat_drafts.is_empty());

        let source = app.card_state(reopened).unwrap().clone();
        drop(app.duplicate_pane(source));
        let clone = app.workspace.focused().unwrap();
        assert_ne!(clone, reopened);
        assert!(chat_runtime(&app, clone).composer.is_empty());
        assert_eq!(
            chat_runtime(&app, reopened).composer.text().trim_end(),
            "an idea for later"
        );
    }

    /// Leaves `card`'s draft an image of `bytes` and a file that its device
    /// didn't receive, and returns what the composer says of them.
    fn leave_unsent(app: &mut Cagents, card: CardId, bytes: usize) -> String {
        let image =
            clipboard_image::Image::try_from((vec![0; bytes], "image/png".to_owned())).unwrap();
        let pending = &mut super::super::tests::chat_runtime_mut(app, card).attachment_inserts;
        pending.leave_unsent_for_test(image, PathBuf::from("/fixture/notes.txt"));
        unsent_caption(app, card).unwrap()
    }

    fn unsent_caption(app: &Cagents, card: CardId) -> Option<String> {
        let unsent = chat_runtime(app, card).attachment_inserts.unsent.as_ref()?;
        Some(unsent.caption())
    }

    /// A closed chat reopens with the attachments its device never received,
    /// with or without anything written beside them, and says when it closes
    /// how long they are kept.
    #[test]
    fn attachments_a_device_never_received_come_back_with_their_chat() {
        for (written, listed) in [("", true), ("", false), ("Look at these", true)] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let project = tempfile::tempdir().unwrap();
            let card = draft_chat_in(&mut app, Provider::Claude, project.path());
            write(&mut app, card, written);
            let caption = leave_unsent(&mut app, card, 16);

            close(&mut app, card);
            assert!(
                app.notices.recent().any(|entry| {
                    let said = &entry.notice.message;
                    said.contains("Your unsent message is kept")
                        && said.contains("until this window closes")
                }),
                "{written:?}"
            );
            assert_eq!(app.window_close_transient_blocker(), None);
            if !listed {
                app.recently_closed.clear();
            }
            drop(app.reopen_closed_pane(card));
            let reopened = app.workspace.focused().unwrap();
            assert_ne!(reopened, card);
            assert_eq!(unsent_caption(&app, reopened), Some(caption));
            assert_eq!(
                chat_runtime(&app, reopened).composer.text().trim_end(),
                written
            );
            assert!(app.durable.kept_chat_drafts.is_empty());
            assert!(app.chat_ui.kept_attachments.is_empty());
        }
    }

    /// Closing the window would lose them, so it names them first, whether
    /// or not the chat has a runtime just then.
    #[test]
    fn closing_the_window_names_an_attachment_a_device_never_received() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let card = draft_chat_in(&mut app, Provider::Claude, project.path());
        leave_unsent(&mut app, card, 16);
        let window = cosmic::iced::window::Id::unique();
        app.core.set_main_window_id(Some(window));
        drop(app.update(Message::WindowCloseRequested(window)));
        assert!(app.window_exit.exit.is_none());
        assert_eq!(app.dialogs.transient_work_close, Some(window));
        drop(app.update(Message::CancelTransientWorkClose));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.transition_blocker(), None, "it can still switch");
        let session = runtime.session.clone();

        // Without a runtime its pane has no Retry or Discard to name.
        app.chat_forget(card);
        for runtime in [
            CardRuntime::Loading,
            CardRuntime::Failed("no daemon".into()),
        ] {
            app.cards.insert(card, runtime);
            assert_eq!(
                app.window_close_transient_blocker(),
                Some(UNCONNECTED_ATTACHMENT_BLOCKER)
            );
        }
        drop(app.open_chat_draft(card, session));
        assert_eq!(
            app.window_close_transient_blocker(),
            Some(UNSENT_ATTACHMENT_BLOCKER)
        );

        let target = chat_runtime(&app, card).target;
        drop(app.update(Message::ChatUi(Action::DiscardUnsentAttachments(target))));
        assert_eq!(app.window_close_transient_blocker(), None);

        // Closing the chat is the way out that every pane has.
        leave_unsent(&mut app, card, 16);
        app.chat_forget(card);
        app.cards
            .insert(card, CardRuntime::Failed("no daemon".into()));
        assert!(app.window_close_transient_blocker().is_some());
        close(&mut app, card);
        assert!(app.chat_ui.kept_attachments.contains_key(&card));
        assert_eq!(app.window_close_transient_blocker(), None);
    }

    /// A chat switched to its terminal keeps them only as long as the window,
    /// and says so. The terminal has no controls for them, so closing the
    /// window doesn't ask for any.
    #[test]
    fn switching_to_the_terminal_says_how_long_unreceived_attachments_are_kept() {
        const THREAD: &str = "68f91b66-a707-41cc-8a69-d55bc9fc1d2e";
        for provider in [Provider::Claude, Provider::Codex] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let directory = tempfile::tempdir().unwrap();
            let card = live_chat_in(&mut app, provider, directory.path(), Some(THREAD));
            let caption = leave_unsent(&mut app, card, 16);
            let mut original = app.chat_return_session(card).unwrap();
            original.launch.session_id = Some(THREAD.into());
            let mut terminal = return_terminal(&original).unwrap();
            let proof = original.proof.as_ref().unwrap();
            terminal.continuity = crate::model::TerminalContinuity::Live {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            };
            drop(app.handle_chat_ui(Action::Switch(card)));
            let target = app.chat_ui.phases[&card].target();
            drop(app.handle_chat_ui(Action::HandoffFinished(
                target,
                Ok(Box::new(terminal.clone())),
            )));
            assert_eq!(
                app.chat_has_parked_runtime(card),
                provider == Provider::Codex
            );
            assert!(
                app.notices.recent().any(|entry| {
                    let said = &entry.notice.message;
                    said.contains("Switch back to chat")
                        && said.contains("until this window closes")
                }),
                "{provider:?}"
            );
            assert_eq!(app.parked_chat_restart_blocker(), None, "{provider:?}");
            let origin = app.terminal_return_draft(terminal.id, None).unwrap();
            assert_eq!(app.chat_ui.kept_attachments[&origin].caption(), caption);
            // A message on its way there is still waited for.
            if let Some(parked) = app.chat_ui.parked.get_mut(&card) {
                parked.send_waits = true;
                assert_eq!(
                    app.parked_chat_restart_blocker(),
                    Some("Wait for your message to be sent first.")
                );
            }
        }
    }

    /// Closed chats' images take only so much memory. The oldest go first,
    /// and what was written beside them stays.
    #[test]
    fn the_images_closed_chats_hold_are_bounded() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let [older, newer] = [(); 2].map(|()| {
            let card = draft_chat_in(&mut app, Provider::Claude, project.path());
            write(&mut app, card, "Look at these");
            leave_unsent(&mut app, card, KEPT_ATTACHMENT_BYTES);
            close(&mut app, card);
            // Whatever closes next closes later.
            for draft in Arc::make_mut(&mut app.durable)
                .kept_chat_drafts
                .values_mut()
            {
                draft.closed_at_unix_ms -= 1;
            }
            card
        });
        assert_eq!(
            app.chat_ui.kept_attachments.keys().collect::<Vec<_>>(),
            [&newer]
        );
        let kept = &app.durable.kept_chat_drafts;
        assert!(kept[&newer].unsent_attachments);
        assert!(!kept[&older].unsent_attachments);
        assert_eq!(kept[&older].text, "Look at these");
        let says = |app: &Cagents, words: &str| {
            app.notices
                .recent()
                .any(|entry| entry.notice.message.contains(words))
        };
        assert!(says(&app, "are no longer kept"));

        // A chat closed with only words speaks only for itself.
        let speaks_of_words_alone = |app: &Cagents| {
            app.notices.recent().any(|entry| {
                entry.notice.message == "Your unsent message is kept. Find it in Resume chat."
            })
        };
        assert!(!speaks_of_words_alone(&app));
        let words = draft_chat_in(&mut app, Provider::Claude, project.path());
        write(&mut app, words, "Only words");
        close(&mut app, words);
        assert!(app.chat_ui.kept_attachments.contains_key(&newer));
        assert!(speaks_of_words_alone(&app));
    }

    /// Confirming the close of a chat still sending its first message
    /// discards that message, and only that: nothing else is kept when
    /// nothing else was written, and what was written since is.
    #[test]
    fn a_confirmed_first_message_discard_keeps_the_rest() {
        for written in [None, Some("and check the logs")] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let (card, target) = super::super::tests::starting_chat_in(
                &mut app,
                Provider::Claude,
                Path::new("/workspace/chat-fixture"),
            );
            // Connected, so the composer takes more while the first message
            // is still on its way.
            let handle = fixture_handle(&app, card, Some("sending"));
            answer_start(&mut app, target, Ok(handle));
            assert!(app.chat_first_message_on_its_way(card).is_some());
            if let Some(written) = written {
                write(&mut app, card, written);
            }
            drop(app.update(Message::EndCard(card)));
            assert!(app.chat_close_asked(card));
            let text = dialog_text(&app);
            assert!(text.contains("first message is still on its way"), "{text}");
            assert_eq!(
                text.contains(
                    "Anything else unsent comes back when you reopen this chat in this window."
                ),
                written.is_some(),
                "{text}"
            );
            close_confirmed(&mut app, card);
            assert_eq!(
                app.durable
                    .kept_chat_drafts
                    .get(&card)
                    .map(|kept| kept.text.as_str()),
                written
            );
        }
    }

    /// A discard confirmed for one conversation, or by a close that didn't
    /// go ahead, answers nothing about a later close.
    #[test]
    fn a_confirmed_discard_does_not_outlive_its_question() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = chat_sending_its_first_message(&mut app);
        drop(app.update(Message::EndCard(card)));
        drop(app.update(Message::CancelChatClose));
        assert!(!app.chat_ui.confirmed_losses.contains_key(&card));
        let session = app.chat_return_session(card).unwrap().id;
        app.confirm_close_loss(card, session, dialog_ui::Question::StopSendingFirstMessage);
        // A new close asks again, and starts from keeping.
        drop(app.update(Message::EndCard(card)));
        assert!(app.chat_close_asked(card));
        assert!(!app.chat_ui.confirmed_losses.contains_key(&card));
        drop(app.update(Message::CancelChatClose));

        // An answer about another conversation, left by a close that was
        // refused, doesn't discard this one's draft.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let live = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
        write(&mut app, live, "keep me");
        app.confirm_close_loss(live, session, dialog_ui::Question::DiscardUnsentMessage);
        drop(app.begin_chat_close(live));
        finish_close(&mut app, live);
        assert_eq!(app.durable.kept_chat_drafts[&live].text, "keep me");
    }

    /// A chat closed before its provider names its conversation is listed to
    /// reopen with what it had not sent, though another new chat beside it
    /// runs the same provider in the same directory: neither has a
    /// conversation yet, so they don't share one.
    #[test]
    fn a_new_chat_closed_beside_another_is_listed_to_reopen() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = tempfile::tempdir().unwrap();
        let other = live_chat_in(&mut app, Provider::Claude, project.path(), None);
        let card = live_chat_in(&mut app, Provider::Claude, project.path(), None);
        write(&mut app, card, "not sent yet");
        close(&mut app, card);
        assert!(
            app.card_state(other)
                .is_some_and(|state| state.existence.is_open())
        );
        assert!(
            app.recently_closed
                .iter()
                .any(|(closed, _)| closed.id == card)
        );
        assert_eq!(app.durable.kept_chat_drafts[&card].text, "not sent yet");
    }

    /// The edge case #2944's review left open: a first message still being
    /// sent while the chat's provider exits, or its connection drops, closes
    /// without a question. That state is reachable. What the provider never
    /// took is kept, so nothing is lost; what it took is in the conversation.
    #[test]
    fn a_first_message_its_stopped_provider_never_took_is_kept() {
        for (disconnect, delivered) in [(false, false), (true, false), (true, true)] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let (card, target) = super::super::tests::starting_chat_in(
                &mut app,
                Provider::Claude,
                Path::new("/workspace/chat-fixture"),
            );
            let handle = fixture_handle(&app, card, Some("stopped"));
            let mut snapshot = (*handle.snapshot()).clone();
            if delivered {
                snapshot.items = vec![Arc::new(chat::Item {
                    id: "user-1".into(),
                    role: chat::Role::User,
                    at: None,
                    started_at: None,
                    content: ItemContent::Text {
                        text: "hello".into(),
                        thinking: false,
                        phase: chat::Phase::Final,
                    },
                })];
            }
            let handle = Arc::new(ClientHandle::fixture(handle.session(), snapshot));
            answer_start(&mut app, target, Ok(handle.clone()));
            assert!(app.chat_first_message_on_its_way(card).is_some());
            let mut stopped = (*handle.snapshot()).clone();
            if disconnect {
                if let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) {
                    runtime.disconnected = true;
                }
            } else {
                stopped.exited = true;
                handle.publish_snapshot_for_test(stopped);
            }
            assert_eq!(
                app.chat_working_session(card),
                None,
                "disconnected {disconnect}: the close asks nothing"
            );
            drop(app.update(Message::EndCard(card)));
            assert!(!app.chat_close_asked(card));
            close(&mut app, card);
            let kept = app
                .durable
                .kept_chat_drafts
                .get(&card)
                .map(|kept| kept.text.as_str());
            assert_eq!(
                kept,
                (!delivered).then_some("hello"),
                "disconnected {disconnect}, delivered {delivered}"
            );
        }
    }

    #[test]
    fn a_window_keeps_every_recent_draft_and_the_newest_receipts() {
        let now = KeptChatDraft::RETENTION_MS * 2;
        let limit = KeptChatDraft::RECEIPT_LIMIT;
        let draft = |closed_at_unix_ms| KeptChatDraft {
            text: "draft".into(),
            closed_at_unix_ms,
            ..KeptChatDraft::default()
        };
        let receipt = |closed_at_unix_ms| KeptChatDraft {
            restored_queue: Some(RestoredQueue {
                source: TerminalId::new(),
                ids: vec!["returned".into()],
            }),
            closed_at_unix_ms,
            ..KeptChatDraft::default()
        };
        let mut drafts = (0..limit + 3)
            .map(|index| now - index as i64)
            .flat_map(|closed| [draft(closed), receipt(closed)])
            .map(|kept| (CardId::new(), kept))
            .collect::<HashMap<_, _>>();
        drafts.insert(CardId::new(), KeptChatDraft::default());
        drafts.insert(CardId::new(), draft(now - KeptChatDraft::RETENTION_MS - 1));
        KeptChatDraft::retain_recent(&mut drafts, now);
        let (receipts, written): (Vec<_>, Vec<_>) =
            drafts.values().partition(|draft| draft.is_empty());
        assert_eq!(written.len(), limit + 3, "text goes only by age");
        assert_eq!(receipts.len(), limit);
        assert!(
            receipts
                .iter()
                .all(|receipt| receipt.closed_at_unix_ms > now - limit as i64)
        );
    }
}
