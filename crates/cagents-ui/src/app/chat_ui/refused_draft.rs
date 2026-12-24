//! Carrying a draft out of a pane whose saved identity no longer matches.
//!
//! Storage refuses to start such a pane's chat every time, so the draft can
//! only be sent from another one.

use super::*;

impl Runtime {
    /// Whether the draft storage refused here can move to a new chat now:
    /// there is one, and all of it is in the composer.
    pub(super) fn can_move_draft(&self) -> bool {
        self.identity_refused()
            && self.is_draft()
            && self.draft_is_settled()
            // On its way to another device's window, it would open twice.
            && self.placing.is_none()
            && !self
                .dictation
                .as_ref()
                .is_some_and(dictation::Pane::is_session)
            && self.has_unsent_words_or_attachments()
    }
}

impl Cagents {
    /// Opens a chat like `target`'s beside it and moves the draft there,
    /// unsent. The old pane keeps the draft until the new one holds it, then
    /// closes: nothing written there could ever be sent.
    pub(super) fn move_draft_to_new_chat(&mut self, target: Target) -> Task<Message> {
        let source = target.card;
        if !self
            .chat_runtime(target)
            .is_some_and(Runtime::can_move_draft)
            || self.chat_start_pending(source)
            || self.chat_closed_elsewhere(source)
            || !self.workspace.order().any(|card| card == source)
            || self.refuse_chat_workspace_write(source)
        {
            return Task::none();
        }
        if let Some(reason) = self.deleting_card_reason(source) {
            self.say_in_chat(source, format!("{reason} A new chat can't start there."));
            return Task::none();
        }
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        runtime.restore_unsent_after_recall();
        let text = runtime.composer.text();
        let attachments = runtime.attachments.clone();
        let unsent = runtime.attachment_inserts.unsent.clone();
        let mode_chosen = runtime.draft_mode_chosen;
        let mode_before_plan = runtime.mode_before_plan.clone();
        let may_have_arrived = runtime.may_have_arrived();
        // A new identity is what storage takes; everything else the chat
        // would have started with stays as it was chosen.
        let mut session = runtime.session.clone();
        session.id = TerminalId::new();
        match runtime.draft_model() {
            Some(chosen) => draft_choice::set(&mut session, &(chosen.model, chosen.reasoning)),
            None => draft_choice::carry(&runtime.session, &mut session),
        }

        let title = self.chrome_ui.user_titles.get(&source).cloned();
        let (card, opened) =
            self.insert_chat_card_as(session, Some(source), false, None, title, None, false);
        let Some(CardRuntime::Chat(moved)) = self.cards.get_mut(&card) else {
            return opened;
        };
        let mut composer = text_editor::Content::with_text(&text);
        composer.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
        moved.replace_draft(composer);
        moved.replace_attachments(attachments);
        moved.attachment_inserts.unsent = unsent;
        moved.draft_mode_chosen = mode_chosen;
        moved.mode_before_plan = mode_before_plan;
        if may_have_arrived {
            moved.note_may_have_arrived(false);
        }

        if let Some(runtime) = self.chat_card_runtime_mut(target) {
            runtime.replace_edited_draft(text_editor::Content::new());
            runtime.replace_attachments(Vec::new());
            runtime.attachment_inserts.unsent = None;
            runtime.error = None;
            runtime.identity_refusal = None;
        }
        let closed = self.let_moved_chat_go(source);
        self.persist();
        Task::batch([closed, opened])
    }
}
