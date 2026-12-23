//! Messages whose delivery was never confirmed, once the conversation they
//! went to runs again.
//!
//! The daemon given such a message remembers the key it went under, so while
//! the window can reach that daemon the reader may send it again safely. A
//! daemon that stopped can no longer be asked. What it left behind is the
//! provider's own saved history: once the conversation runs again and is
//! idle, the message is in it, and nothing more is shown of it, or it is not
//! and goes back to the composer. Where the history can't say, the message
//! stays shown as not confirmed. It is never sent again from here.
use super::*;
use crate::model::UnconfirmedPrompt;
use crate::update::held_prompt_history::{self, Delivery};

impl Runtime {
    pub(super) fn restore_unconfirmed(&mut self, prompts: Vec<UnconfirmedPrompt>) {
        let snapshot = self.snapshot.clone();
        self.commands.restore_unconfirmed(prompts, &snapshot);
        let items = self.presents();
        self.settle_commands(&snapshot, items);
        self.prepare_local_prompt();
    }

    /// The next message to look for in the provider's saved history: one no
    /// running daemon can speak for. Looked for once each time the window
    /// connects.
    fn unconfirmed_to_look_for(&mut self) -> Option<Search> {
        if self.commands.unconfirmed().is_empty()
            || self.disconnected
            || self.resume_failed
            || !self.commands.is_idle()
            || self.commands.outgoing().next().is_some()
        {
            return None;
        }
        let latest = self.handle()?.snapshot();
        if !latest.ready || latest.busy || latest.exited || latest.history_loading {
            return None;
        }
        let provider = self.session.launch.provider;
        let index = (0..self.commands.unconfirmed().len()).find(|index| {
            let unconfirmed = &self.commands.unconfirmed()[*index];
            let text = unconfirmed.outgoing.prompt.text().trim();
            unconfirmed.outgoing.reattached
                && !unconfirmed.looked_for
                && !self.remembers_delivery(unconfirmed)
                && unconfirmed.anchor.as_ref().is_some_and(|anchor| {
                    anchor.matches_session(&self.session)
                        && held_prompt_history::supports(provider, std::slice::from_ref(anchor))
                })
                // One copy in the history could be either's.
                && self
                    .commands
                    .unconfirmed()
                    .iter()
                    .filter(|other| other.outgoing.prompt.text().trim() == text)
                    .count()
                    == 1
        })?;
        let unconfirmed = &mut self.commands.unconfirmed_mut()[index];
        unconfirmed.looked_for = true;
        Some(Search {
            key: unconfirmed.outgoing.delivery,
            turn: latest.turn_generation,
            anchor: unconfirmed.anchor.clone()?,
            text: unconfirmed.outgoing.prompt.text().trim_matches('\n').into(),
            attachments: !unconfirmed.outgoing.prompt.attachments.is_empty(),
        })
    }

    /// Settles the message sent under `key` by what the saved history, read
    /// at `turn`, says of it. Whether it is no longer shown as unconfirmed.
    fn settle_unconfirmed_history(
        &mut self,
        key: chat::DeliveryKey,
        turn: u64,
        delivery: Delivery,
    ) -> bool {
        let Some(latest) = self.handle().map(|handle| handle.snapshot()) else {
            return false;
        };
        if self.disconnected || latest.busy || latest.exited || latest.turn_generation != turn {
            // The conversation went on while its history was read.
            if let Some(unconfirmed) = self
                .commands
                .unconfirmed_mut()
                .iter_mut()
                .find(|unconfirmed| unconfirmed.outgoing.delivery == key)
            {
                unconfirmed.looked_for = false;
            }
            return false;
        }
        if matches!(delivery, Delivery::Unclear | Delivery::Unknown) {
            return false;
        }
        let Some((outgoing, _)) = self.commands.take_unconfirmed(key) else {
            return false;
        };
        if delivery == Delivery::NotSent {
            let text = outgoing.prompt.text().trim_end().to_owned();
            self.prepend_to_draft_with_selection(&text, outgoing.prompt.attachments, true);
            self.restored_waiting = Some(
                RestoredWaiting {
                    count: 1,
                    whole: true,
                    delivery: RecoveredDelivery::NeverArrived,
                }
                .including(self.restored_waiting),
            );
        }
        self.prepare_local_prompt();
        true
    }
}

struct Search {
    key: chat::DeliveryKey,
    turn: u64,
    anchor: crate::model::HeldPromptAnchor,
    text: String,
    attachments: bool,
}

impl Cagents {
    pub(super) fn look_for_unconfirmed(&mut self, target: Target) -> Option<Task<Message>> {
        let runtime = self.chat_card_runtime_mut(target)?;
        let search = runtime.unconfirmed_to_look_for()?;
        let delivery = update_held::saved_delivery(
            runtime.session.clone(),
            vec![search.anchor],
            search.text,
            search.attachments,
        );
        Some(cosmic::task::future(async move {
            Message::ChatUi(Action::UnconfirmedHistory(
                target,
                search.key,
                search.turn,
                delivery.await,
            ))
        }))
    }

    pub(super) fn unconfirmed_history(
        &mut self,
        target: Target,
        key: chat::DeliveryKey,
        turn: u64,
        delivery: Delivery,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.settle_unconfirmed_history(key, turn, delivery) {
            self.persist();
        }
        // Another may be waiting for its turn to be looked for.
        self.look_for_unconfirmed(target).unwrap_or_else(Task::none)
    }
}
