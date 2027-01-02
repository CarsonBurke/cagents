//! What a person has written in one pane's chat and not sent, or sent without
//! word that it arrived: what the next window has to have to go on with it.
//!
//! The window's snapshot and what it carries beside that both take it from
//! here, so that they can't tell the next window two different things.

use super::{pending_admission::RecoveredDraftSelection, *};
use crate::model::{UnconfirmedMessage, UpdateHeldPrompt, WorkspaceState};
use std::hash::{DefaultHasher, Hash, Hasher};

/// Each part as [`WorkspaceState`] has it under its own name for every pane.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub(in crate::app) struct UnsentInPane {
    pub(in crate::app) text: String,
    pub(in crate::app) attachments: Vec<Attachment>,
    pub(in crate::app) delivery: Option<ChatDraftDelivery>,
    pub(in crate::app) sending: Option<SentAfter>,
    pub(in crate::app) model: Option<ChatDraftModel>,
    /// What is chosen for the next message, as an account the chat has yet to
    /// move to or a model its agent wasn't there to take.
    pub(in crate::app) next_choices: Option<ChatNextChoices>,
    pub(in crate::app) update_held: Vec<UpdateHeldPrompt>,
    pub(in crate::app) unconfirmed: Vec<UnconfirmedMessage>,
    pub(in crate::app) waiting: SavedQueue,
}

impl UnsentInPane {
    /// What `saved` has of `card`.
    pub(in crate::app) fn saved(saved: &WorkspaceState, card: CardId) -> Self {
        fn of<T: Clone + Default>(saved: &HashMap<CardId, T>, card: CardId) -> T {
            saved.get(&card).cloned().unwrap_or_default()
        }
        Self {
            text: of(&saved.chat_drafts, card),
            attachments: of(&saved.chat_draft_attachments, card),
            delivery: saved.chat_draft_deliveries.get(&card).cloned(),
            sending: saved.chat_drafts_sending.get(&card).cloned(),
            model: saved.chat_draft_models.get(&card).cloned(),
            next_choices: saved.chat_next_choices.get(&card).cloned(),
            update_held: of(&saved.chat_update_held, card),
            unconfirmed: of(&saved.chat_unconfirmed, card),
            waiting: of(&saved.chat_waiting_messages, card),
        }
    }

    /// Has `saved` say just this of `card`.
    pub(in crate::app) fn save(self, saved: &mut WorkspaceState, card: CardId) {
        fn put<T>(saved: &mut HashMap<CardId, T>, card: CardId, value: Option<T>) {
            match value {
                Some(value) => saved.insert(card, value),
                None => saved.remove(&card),
            };
        }
        fn list<T>(list: Vec<T>) -> Option<Vec<T>> {
            (!list.is_empty()).then_some(list)
        }
        put(
            &mut saved.chat_drafts,
            card,
            (!self.text.is_empty()).then_some(self.text),
        );
        put(
            &mut saved.chat_draft_attachments,
            card,
            list(self.attachments),
        );
        put(&mut saved.chat_draft_deliveries, card, self.delivery);
        put(&mut saved.chat_drafts_sending, card, self.sending);
        put(&mut saved.chat_draft_models, card, self.model);
        put(&mut saved.chat_next_choices, card, self.next_choices);
        put(&mut saved.chat_update_held, card, list(self.update_held));
        put(&mut saved.chat_unconfirmed, card, list(self.unconfirmed));
        put(
            &mut saved.chat_waiting_messages,
            card,
            (!self.waiting.is_empty()).then_some(self.waiting),
        );
    }

    /// Whether there is anything in it that a person wrote or put in.
    pub(in crate::app) fn holds_work(&self) -> bool {
        !self.text.is_empty()
            || !self.attachments.is_empty()
            || !self.update_held.is_empty()
            || !self.unconfirmed.is_empty()
            || !self.waiting.messages.is_empty()
    }
}

impl State {
    /// The panes something is held for here until their chat opens.
    fn holding(&self) -> impl Iterator<Item = CardId> {
        self.drafts
            .keys()
            .chain(self.draft_attachments.keys())
            .chain(self.draft_deliveries.keys())
            .chain(self.sending_on_close.keys())
            .chain(self.draft_models.keys())
            .chain(self.next_choices.keys())
            .chain(self.held_for_start.keys())
            .chain(self.held_for_update.keys())
            .chain(self.unconfirmed.keys())
            .chain(self.waiting.keys())
            .chain(self.restored_queues.keys())
            .chain(self.unsent_attachments.keys())
            .copied()
    }

    /// Tells `mark` what is held here for `card`.
    fn mark_held(&self, card: CardId, mark: &mut DefaultHasher) {
        self.drafts.get(&card).map(String::len).hash(mark);
        self.draft_attachments.get(&card).map(Vec::len).hash(mark);
        self.draft_models.contains_key(&card).hash(mark);
        self.next_choices.contains_key(&card).hash(mark);
        self.draft_deliveries.contains_key(&card).hash(mark);
        self.sending_on_close.contains_key(&card).hash(mark);
        self.held_for_start
            .get(&card)
            .map(|held| held.text.len())
            .hash(mark);
        self.held_for_update.get(&card).map(Vec::len).hash(mark);
        self.unconfirmed.get(&card).map(Vec::len).hash(mark);
        self.waiting
            .get(&card)
            .map(|queue| (queue.messages.len(), queue.returning.len(), queue.stopped))
            .hash(mark);
        self.restored_queues.contains_key(&card).hash(mark);
        self.unsent_attachments.contains_key(&card).hash(mark);
    }

    /// Has the chat that opens in `card` with `draft` put its caret back where
    /// an earlier window had it.
    pub(in crate::app) fn restore_caret(
        &mut self,
        card: CardId,
        draft: &str,
        offsets: DraftOffsets,
    ) {
        self.recovered_draft_selections
            .insert(card, RecoveredDraftSelection::saved(draft, offsets));
    }

    /// Offers an older draft in the prompt history of the chat that opens in
    /// `card`.
    pub(in crate::app) fn restore_aside(
        &mut self,
        card: CardId,
        prompt: cagents_ui_composer::history::Prompt,
    ) {
        if prompt.text.trim().is_empty() && prompt.attachments.is_empty() {
            return;
        }
        let offered = self.aside_drafts.entry(card).or_default();
        if !offered.iter().any(|known| {
            known.text.trim_end_matches('\n') == prompt.text.trim_end_matches('\n')
                && known.attachments == prompt.attachments
        }) {
            offered.push(prompt);
        }
    }

    pub(in crate::app) fn take_parked_consumed_aside(
        &mut self,
    ) -> Vec<(
        CardId,
        crate::chat::Session,
        Vec<cagents_ui_composer::history::Prompt>,
    )> {
        let mut consumed = Vec::new();
        for (&card, runtime) in &mut self.parked {
            let prompts = runtime.take_consumed_aside();
            if !prompts.is_empty() {
                consumed.push((card, runtime.session.clone(), prompts));
            }
        }
        consumed
    }
}

impl Cagents {
    /// What is unsent in `card`, whether its chat is open here, parked behind
    /// its terminal, or yet to open.
    pub(in crate::app) fn unsent_in_pane(&self, card: CardId) -> UnsentInPane {
        let chats = &self.chat_ui;
        let session = self.card_state(card).and_then(|state| match &state.kind {
            CardKind::Chat(session) => Some(session),
            _ => None,
        });
        let mut unsent = UnsentInPane {
            text: chats.drafts.get(&card).cloned().unwrap_or_default(),
            attachments: chats
                .draft_attachments
                .get(&card)
                .cloned()
                .unwrap_or_default(),
            delivery: chats.draft_deliveries.get(&card).cloned(),
            sending: chats.sending_on_close.get(&card).cloned(),
            // Pending admission has no draft snapshot yet. Its saved choice
            // stays authoritative until open_chat_draft restores it, including
            // if a save happens while the shared scope is still loading.
            model: chats
                .draft_models
                .get(&card)
                .filter(|model| session.is_some_and(|session| model.applies_to(session)))
                .cloned(),
            next_choices: chats
                .next_choices
                .get(&card)
                .filter(|next| session.is_some_and(|session| next.applies_to(session)))
                .cloned(),
            // What an earlier window saved and no chat has taken yet stays
            // saved.
            update_held: chats
                .held_for_update
                .get(&card)
                .cloned()
                .unwrap_or_default(),
            unconfirmed: chats.unconfirmed.get(&card).cloned().unwrap_or_default(),
            waiting: SavedQueue::default(),
        };
        for runtime in self.chats_of(card) {
            if session.is_none() {
                // A chat parked behind its terminal keeps what it sent, waited
                // for or held for an update with the closed chat made for that
                // terminal, not on the terminal pane itself.
                let holds = self.update_holds_turns(runtime.session.id);
                let (text, attachments) = runtime.persistent_draft_without_update_held(holds);
                if runtime
                    .pending_draft_delivery(&text, &attachments)
                    .is_none()
                    && runtime.draft_in_doubt().is_none()
                {
                    unsent.text = text;
                    unsent.attachments = attachments;
                }
                continue;
            }
            if let Some(model) = runtime.draft_model() {
                unsent.model = Some(model);
            } else if !runtime.session.is_unstarted() {
                unsent.model = None;
            }
            unsent.next_choices = runtime.next_choices_to_save();
            // Prompts waiting for the conversation's next turn are saved to
            // wait there again once it reopens, not folded into its draft.
            let holds = self.update_holds_turns(runtime.session.id);
            unsent
                .update_held
                .extend(runtime.update_held_prompts(holds));
            let unconfirmed = runtime
                .commands
                .unconfirmed_to_save(commands::Leaving::Window);
            if !unconfirmed.is_empty() {
                unsent.unconfirmed = unconfirmed;
            }
            (unsent.text, unsent.attachments) = runtime.persistent_draft_without_update_held(holds);
            unsent.delivery = runtime
                .pending_draft_delivery(&unsent.text, &unsent.attachments)
                .cloned();
            unsent.sending = runtime
                .draft_in_doubt()
                .filter(|_| !unsent.text.is_empty() || !unsent.attachments.is_empty());
        }
        // A message to resume stopped work, held until the conversation
        // attaches, is kept like a held follow-up: ahead of the draft, and
        // never sent automatically once restored.
        if let Some(held) = chats.held_for_start.get(&card) {
            unsent.delivery = None;
            unsent.text = if unsent.text.is_empty() {
                held.text.clone()
            } else {
                format!("{}\n{}", held.text, unsent.text)
            };
        }
        if session.is_some() {
            unsent.waiting = self.chat_waiting_to_save(card);
            for runtime in self.chats_of(card) {
                runtime.save_returning(&mut unsent.waiting);
            }
        } else if !self.chat_has_parked_runtime(card) {
            // A chat that came back from its terminal just before a kill opens
            // as that terminal until the store hears otherwise; keep the queue
            // carried for it until the pane settles as a terminal or a chat.
            unsent.waiting = chats.waiting.get(&card).cloned().unwrap_or_default();
            if unsent.waiting.restored.is_none() {
                unsent.waiting.restored = chats.restored_queues.get(&card).cloned();
            }
        }
        unsent
    }

    /// Where the caret is in `draft`, which [`Self::unsent_in_pane`] says of
    /// `card`. `None` where it is in nothing written there.
    pub(in crate::app) fn caret_in_pane(&self, card: CardId, draft: &str) -> Option<DraftOffsets> {
        self.chats_of(card)
            .last()
            .and_then(|runtime| DraftOffsets::of(runtime, draft))
            .or_else(|| {
                self.chat_ui
                    .recovered_draft_selections
                    .get(&card)?
                    .offsets_in(draft)
            })
    }

    /// The chats `card` has: one parked behind its terminal, then the one it
    /// shows.
    fn chats_of(&self, card: CardId) -> impl Iterator<Item = &Runtime> {
        let shown = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
            _ => None,
        };
        self.chat_ui
            .parked
            .get(&card)
            .map(Box::as_ref)
            .into_iter()
            .chain(shown)
    }

    /// Whether `card` has something that its chat's device hasn't received.
    pub(in crate::app) fn pane_owes_device(&self, card: CardId) -> bool {
        !self.kept_attachments_for_terminal(card)
            && (self.chat_ui.unsent_attachments.contains_key(&card)
                || self
                    .chats_of(card)
                    .any(|runtime| runtime.attachment_inserts.owes_device()))
    }

    /// Every pane with a chat open or parked, or with something held for the
    /// one that opens there, and a number that moves whenever the pane closes
    /// or what [`Self::unsent_in_pane`] or [`Self::caret_in_pane`] says of it
    /// may have changed, without reading any of its text.
    pub(in crate::app) fn unsent_marks(&self) -> impl Iterator<Item = (CardId, u64)> {
        let is_chat = |runtime: &CardRuntime| matches!(runtime, CardRuntime::Chat(_));
        let shown = self
            .cards
            .iter()
            .filter(move |(_, runtime)| is_chat(runtime))
            .map(|(card, _)| *card);
        let parked = self
            .chat_ui
            .parked
            .keys()
            .copied()
            .filter(move |card| !self.cards.get(card).is_some_and(is_chat));
        let held: HashSet<CardId> = self
            .chat_ui
            .holding()
            .filter(|card| self.chats_of(*card).next().is_none())
            .collect();
        shown.chain(parked).chain(held).map(|card| {
            let mut mark = DefaultHasher::new();
            self.card_state(card)
                .map(|state| {
                    (
                        state.existence.is_open(),
                        matches!(state.kind, CardKind::Chat(_)),
                    )
                })
                .hash(&mut mark);
            self.chat_ui.mark_held(card, &mut mark);
            for runtime in self.chats_of(card) {
                self.update_holds_turns(runtime.session.id).hash(&mut mark);
                runtime.mark_unsent(&mut mark);
            }
            (card, mark.finish())
        })
    }
}

impl Runtime {
    /// Adds to `saved` the messages asked back whose text has not returned,
    /// and which they are. The provider can have let go of one already, and
    /// its text is nowhere else until it is in the composer.
    fn save_returning(&self, saved: &mut SavedQueue) {
        for recall in &self.recalling {
            let id = &recall.message.id;
            if !recall.returns || self.queue_taken_back(id) || saved.returning.contains(id) {
                continue;
            }
            if !saved.messages.iter().any(|message| &message.id == id) {
                if saved.messages.is_empty() {
                    saved.host.clone_from(&self.session.proof);
                }
                saved.messages.push(recall.message.clone());
            }
            saved.returning.push(id.clone());
        }
    }

    /// Goes on waiting for `messages`, which an earlier window asked back
    /// from the provider that `snapshot` shows. The daemon remembers what came
    /// of asking, and nothing but that window's save has their text.
    pub(super) fn go_on_returning(
        &mut self,
        messages: Vec<chat::QueuedMessage>,
        snapshot: &Snapshot,
    ) {
        for message in messages {
            if self.queue_taken_back(&message.id) {
                continue;
            }
            // One still waiting was not let go of yet, whatever the provider
            // said of another that had its ID before.
            let waits = |id: &str| {
                snapshot
                    .queued_messages
                    .iter()
                    .any(|queued| queued.id == id)
            };
            let answered = if waits(&message.id) {
                snapshot
                    .queue_removals
                    .iter()
                    .filter(|removal| removal.id == message.id)
                    .count()
            } else {
                0
            };
            let now = Instant::now();
            self.recalling.push(Recall {
                message,
                answered,
                returns: true,
                batch: None,
                // It comes back to the composer, which sends to the account
                // picked for the chat as it does for any other.
                moves: None,
                doubtful: true,
                again: false,
                // Whoever asked is gone, so closing waits for none of them.
                asked: now.checked_sub(RECALL_WAIT).unwrap_or(now),
            });
        }
        self.settle_recalls(snapshot);
    }

    /// Tells `mark` where all stands that [`Cagents::unsent_in_pane`] reads of
    /// this chat. What the provider holds is as this window last showed it: a
    /// chat out of sight is read again as the window is saved.
    fn mark_unsent(&self, mark: &mut DefaultHasher) {
        self.target.hash(mark);
        self.session.id.hash(mark);
        self.session.is_unstarted().hash(mark);
        self.revision.hash(mark);
        self.next_account
            .as_ref()
            .map(next_account::NextAccount::mark)
            .hash(mark);
        let composer = self.unsent_composer();
        let cursor = composer.selection_span();
        for position in [Some(cursor.position), cursor.selection] {
            position
                .map(|position| (position.line, position.column))
                .hash(mark);
        }
        composer.quotes().len().hash(mark);
        composer.line_count().hash(mark);
        self.unsent_attachments().len().hash(mark);
        self.attachment_inserts.has_jobs().hash(mark);
        self.attachment_inserts.owes_device().hash(mark);
        self.history.is_browsing().hash(mark);
        let prompt = |prompt: &cagents_ui_composer::history::Prompt| {
            (prompt.text.len(), prompt.attachments.len())
        };
        for waiting in self.history.set_aside() {
            prompt(&waiting.prompt).hash(mark);
            waiting
                .mark
                .as_ref()
                .map(composer_note::MaybeSent::mark)
                .hash(mark);
        }
        self.history.last_recoverable().map(prompt).hash(mark);
        if self.is_draft() {
            self.draft_model_chosen.hash(mark);
            self.snapshot.selected_model.hash(mark);
            self.snapshot.reasoning.hash(mark);
        }
        self.draft_echo
            .as_ref()
            .map(|(revision, echo)| (revision, std::mem::discriminant(echo)))
            .hash(mark);
        self.maybe_sent_mark().hash(mark);
        self.queued
            .as_ref()
            .map(|queued| (queued.prompt.text().len(), queued.prompt.attachments.len()))
            .hash(mark);
        self.followups_stopped.hash(mark);
        self.held_choices.mark(mark);
        for followup in &self.followups {
            (
                followup.id,
                followup.text.len(),
                followup.attachments.len(),
                followup.restored.as_ref().map(std::mem::discriminant),
                followup.unsent,
                followup.held_for_update,
            )
                .hash(mark);
        }
        if !self.followups.is_empty() {
            // Each says where the conversation stands.
            self.snapshot.generation.hash(mark);
        }
        self.commands.mark_unsent(mark);
        for recall in &self.recalling {
            (&recall.message.id, recall.returns).hash(mark);
        }
        self.taken_back.len().hash(mark);
        self.complete_exit_queue.hash(mark);
        self.restored_queue
            .as_ref()
            .map(|queue| queue.ids.len())
            .hash(mark);
        for message in &self.snapshot.queued_messages {
            (&message.id, message.text.len()).hash(mark);
        }
    }
}
