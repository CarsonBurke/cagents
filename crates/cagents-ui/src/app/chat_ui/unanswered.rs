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

impl Runtime {
    /// What became of the reader's last message, when a refused sign-in is
    /// what ended its turn and no longer stands in the way.
    pub(super) fn unanswered(&self) -> Option<Unanswered> {
        if self.is_draft()
            || self.selected_subagent.is_some()
            || !self.settled()
            || self.auth_error().is_some()
            || self.snapshot.error.is_some()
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

    /// The reader's last message as the composer would send it again.
    pub(super) fn last_message(&self) -> Option<cagents_ui_composer::history::Prompt> {
        cagents_ui_composer::history::last_sent(self.session.launch.provider, &self.snapshot.items)
    }

    /// Says that the message waits for the reader, with what sends it on.
    /// The control is offered only while there is no draft it would set
    /// aside; sending that draft is the other way on.
    pub(super) fn unanswered_notice(&self) -> Option<Element<'static, Message>> {
        let signed_in = self.signed_in_turn == Some(self.snapshot.turn_generation);
        let severity = if signed_in {
            crate::app::NoticeSeverity::Success
        } else {
            crate::app::NoticeSeverity::Warning
        };
        let (text, label, name, message) = match self.unanswered()? {
            Unanswered::Untouched => {
                let whole = self.last_message().is_some();
                (
                    if whole {
                        "Your last message wasn't answered."
                    } else {
                        "Your last message wasn't answered. Write it again to continue; its attachments aren't kept."
                    },
                    "Send again",
                    "Send your last message again",
                    whole.then_some(Action::SendUnanswered(self.target)),
                )
            }
            Unanswered::Unfinished => (
                "The agent stopped partway through your last message.",
                view::CHECK_AND_CONTINUE_LABEL,
                "Ask the agent to check its work, then carry on",
                Some(Action::CheckAndContinue(self.target)),
            ),
        };
        let text = if signed_in {
            format!("Signed in. {text}")
        } else {
            text.to_owned()
        };
        let control = message
            .filter(|_| self.composer_is_untouched())
            .map(|message| {
                crate::app::notice_surface_action(
                    severity,
                    label,
                    name,
                    card_control_id(self.target.card, "send-again"),
                    action(message),
                )
            });
        Some(
            widget::container(crate::app::notice_surface(
                severity,
                crate::app::notice_body(text),
                control,
                false,
            ))
            .max_width(layout::READING_COLUMN)
            .into(),
        )
    }
}

impl Cagents {
    /// Sends the reader's last message again as they would, so it is routed,
    /// queued or refused the same way, and a refusal leaves it in the
    /// composer.
    pub(super) fn send_unanswered_again(&mut self, target: Target) -> Task<Message> {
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
        self.handle_chat_ui_inner(Action::Submit(target, PromptMode::Send))
    }
}
