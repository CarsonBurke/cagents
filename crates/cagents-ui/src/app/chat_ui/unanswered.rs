//! A message its sign-in kept from being answered, once that works again.
//!
//! Nothing is sent again by itself. A turn the provider refused before any
//! work can be repeated as it was; one that had begun is asked to look at
//! what it did first, as a turn without an outcome is.
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Unanswered {
    /// The provider did nothing for it.
    Untouched,
    /// Work came before the refusal.
    Unfinished,
}

impl Unanswered {
    pub(super) fn heading(self) -> &'static str {
        match self {
            Self::Untouched => "Your last message wasn't answered.",
            Self::Unfinished => "The agent stopped partway through your last message.",
        }
    }
}

impl Runtime {
    /// What became of the reader's last message, when a refused sign-in is
    /// what ended its turn and no longer stands in the way.
    pub(super) fn unanswered(&self) -> Option<Unanswered> {
        self.settled().then(|| self.unanswered_at_rest()).flatten()
    }

    /// [`Self::unanswered`], also where another message is about to follow.
    pub(super) fn unanswered_at_rest(&self) -> Option<Unanswered> {
        if self.is_draft()
            || self.selected_subagent.is_some()
            || !self.rested()
            || self.auth_error().is_some()
            || self.provider_error().is_some()
        {
            return None;
        }
        let provider = self.session.launch.provider;
        // The refusal has to be there to read: a message can be refused before
        // it reaches the conversation, whose last turn is then an older one.
        // A sign-in that was just mended says which failure that was, however
        // the provider worded it.
        let mended = self.signed_in_turn == Some(self.snapshot.turn_generation);
        let mut refused = false;
        let mut worked = false;
        for (index, item) in self.snapshot.items.iter().enumerate().rev() {
            if item.role == chat::Role::User
                && !matches!(item.content, ItemContent::Delivery { .. })
            {
                // Sent into a turn that was already at work.
                if self.steered(index) {
                    worked = true;
                    if refused {
                        continue;
                    }
                    return None;
                }
                return refused.then_some(if worked {
                    Unanswered::Unfinished
                } else {
                    Unanswered::Untouched
                });
            }
            if !turn::renders(&item.content) {
                continue;
            }
            match chat::failure::provider_error_text(provider, item) {
                Some(text)
                    if !worked && (refused || mended || chat::requires_sign_in(provider, text)) =>
                {
                    refused = true
                }
                _ => worked = true,
            }
            if !refused {
                return None;
            }
        }
        // The message is further back than what is loaded.
        None
    }

    /// Whether the message that the user item at `index` is part of joined a
    /// turn already at work. Its words say so where an image, as one from an
    /// older daemon, does not.
    pub(super) fn steered(&self, index: usize) -> bool {
        let provider = self.session.launch.provider;
        let key = |item: &chat::Item| {
            cagents_ui_composer::history::message_key(provider, &item.id).map(str::to_owned)
        };
        let item = &self.snapshot.items[index];
        item.steered()
            || key(item).is_some_and(|message| {
                self.snapshot.items[..index]
                    .iter()
                    .rev()
                    .take_while(|part| {
                        part.role == chat::Role::User && key(part).as_ref() == Some(&message)
                    })
                    .any(|part| part.steered())
            })
    }

    /// Whether the reader's last message can be sent again from its notice:
    /// it would set no draft aside, and the conversation isn't about to go on
    /// with it on another account.
    pub(super) fn can_repeat_unanswered(&self) -> bool {
        self.composer_is_untouched() && !self.continuing.get()
    }

    /// The reader's last message as the composer would send it again.
    pub(super) fn last_message(&self) -> Option<cagents_ui_composer::history::Prompt> {
        cagents_ui_composer::history::last_sent(self.session.launch.provider, &self.snapshot.items)
    }

    /// Whether the sign-in that ended the last turn was mended here since.
    pub(super) fn signed_in(&self) -> bool {
        self.signed_in_turn == Some(self.snapshot.turn_generation)
    }

    pub(super) fn unanswered_heading(&self, unanswered: Unanswered) -> String {
        let heading = unanswered.heading();
        if self.signed_in() {
            format!("Signed in. {heading}")
        } else {
            heading.to_owned()
        }
    }

    /// Says that the message waits for the reader, with what sends it on.
    /// The control is offered only while there is no draft it would set
    /// aside; sending that draft is the other way on.
    pub(super) fn unanswered_notice(&self) -> Option<Element<'static, Message>> {
        let unanswered = self.unanswered()?;
        let mark = if self.signed_in() {
            crate::ui_controls::tinted_icon(
                Icon::Check,
                design::LEADING_ICON_SIZE,
                design::success_color,
            )
        } else {
            crate::ui_controls::tinted_icon(
                Icon::Warning,
                design::LEADING_ICON_SIZE,
                design::warning_color,
            )
        };
        let (guidance, label, explanation, message) = match unanswered {
            Unanswered::Untouched => {
                let whole = self.last_message().is_some();
                (
                    (!whole).then_some("Write it again to continue; its attachments aren't kept."),
                    "Send again",
                    "Send your last message again",
                    whole.then_some(Action::SendUnanswered(self.target)),
                )
            }
            Unanswered::Unfinished => (
                None,
                view::CHECK_AND_CONTINUE_LABEL,
                "Ask the agent to check its work, then carry on",
                Some(Action::CheckAndContinue(self.target)),
            ),
        };
        let control = message
            .filter(|_| self.can_repeat_unanswered())
            .map(|message| {
                crate::ui_controls::button::primary(label)
                    .description(explanation)
                    .id(send_again_id(self.target.card))
                    .on_press(action(message))
                    .into()
            });
        Some(
            self.failure_card(
                mark,
                self.unanswered_heading(unanswered),
                guidance
                    .into_iter()
                    .map(|text| failure::card_text(text.to_owned()))
                    .collect(),
                control.into_iter().collect(),
                None,
            ),
        )
    }

    /// The turn the conversation is at.
    pub(in crate::app) fn turn(&self) -> u64 {
        self.snapshot.turn_generation
    }

    /// What there is to wait for in a chat whose sign-in was just mended, so
    /// that the reader's keyboard can start on the way on.
    pub(in crate::app) fn after_sign_in(&self) -> AfterSignIn {
        // The transcript, the provider's answer about the sign-in, or the
        // turn it ended is still on its way.
        if self.auth_error().is_some() || !self.settled() {
            return AfterSignIn::Waiting;
        }
        if self.can_repeat_unanswered()
            && match self.unanswered() {
                Some(Unanswered::Untouched) => self.last_message().is_some(),
                Some(Unanswered::Unfinished) => true,
                None => false,
            }
        {
            AfterSignIn::Offers(send_again_id(self.target.card))
        } else {
            AfterSignIn::Nothing
        }
    }
}

/// See [`Runtime::after_sign_in`].
pub(in crate::app) enum AfterSignIn {
    Waiting,
    /// To send the message again, with this control.
    Offers(widget::Id),
    Nothing,
}

/// The control that sends `card`'s last message again.
pub(in crate::app) fn send_again_id(card: CardId) -> widget::Id {
    card_control_id(card, "send-again")
}

impl Cagents {
    /// Sends the reader's last message again as they would, so it is routed,
    /// queued or refused the same way, and a refusal leaves it in the
    /// composer.
    pub(super) fn send_unanswered_again(&mut self, target: Target) -> Task<Message> {
        if self.chat_ui.continuing_on.contains_key(&target.card) {
            return Task::none();
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime.composer_is_untouched() || runtime.unanswered() != Some(Unanswered::Untouched) {
            return Task::none();
        }
        let Some(prompt) = runtime.last_message() else {
            return Task::none();
        };
        runtime.replace_attachments(prompt.attachments);
        runtime.replace_edited_draft(text_editor::Content::with_text(&prompt.text));
        // On its way again, so not to be given back as well.
        self.chat_ui.kept_messages.remove(&target.card);
        let sent = self.handle_chat_ui_inner(Action::Submit(target, PromptMode::Send));
        Task::batch([sent, self.key_goes_to_composer(target.card)])
    }
}
