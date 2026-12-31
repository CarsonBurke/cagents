//! The account a started chat goes on with. The person picks it in the
//! composer's footer, and the chat's next message takes it there. Until then
//! nothing has happened to the chat, so picking the account it runs on again
//! undoes the choice.

use super::*;

/// An account chosen for a chat's next message.
#[derive(Debug, Clone)]
pub(super) struct NextAccount {
    account: Account,
    /// The chat as that account would launch it.
    session: chat::Session,
    /// The commands the person was told the move ends, and went on.
    ends: Option<crate::agent::background::Tasks>,
}

impl NextAccount {
    pub(super) fn recipe(&self) -> &LaunchRecipe {
        &self.session.launch.recipe
    }

    /// Whether this is still a move for `session`: the same conversation, on
    /// another account.
    pub(super) fn is_ahead_of(&self, session: &chat::Session) -> bool {
        self.session.launch.session_id == session.launch.session_id
            && chat_account_home(&self.session) != chat_account_home(session)
    }
}

/// How long the provider keeps what it read of a conversation, so that its
/// next message costs little on the same account. Measured on this many
/// minutes of silence; neither provider promises it.
fn remembers_for_ms(provider: Provider) -> u64 {
    let minutes = if provider == Provider::Claude { 60 } else { 30 };
    minutes * 60 * 1000
}

/// A conversation shorter than this is read again without anyone noticing.
const WORTH_TELLING_TOKENS: u64 = 50_000;

impl Runtime {
    /// The launch whose account the composer shows: the one the next message
    /// goes to.
    pub(super) fn next_recipe(&self) -> &LaunchRecipe {
        self.next_account
            .as_ref()
            .map_or(&self.session.launch.recipe, NextAccount::recipe)
    }

    /// Whether nothing is under way, asked or waiting in this conversation,
    /// so that it can move before the message that comes next.
    pub(super) fn rests_between_turns(&self) -> bool {
        self.snapshot.ready
            && !self.snapshot.busy
            && !self.snapshot.waiting
            && self.snapshot.requests.is_empty()
            && self.snapshot.queued_messages.is_empty()
            && self.commands.is_idle()
            && !self.turn_under_way()
            && !self.disconnected
            && !self.snapshot.exited
    }

    /// Whether the provider itself holds something scheduled for this
    /// conversation, which ends with its process. What cagents keeps follows
    /// the conversation.
    fn would_lose_schedule(&self) -> bool {
        let now = self.source_now_ms().unwrap_or_default();
        !self.snapshot.capabilities.stops_schedule
            && self
                .snapshot
                .schedule
                .pending_until()
                .is_some_and(|until| until > now)
    }

    /// The tokens another account would have to read again that this one still
    /// remembers, where they are many.
    pub(super) fn reread_on_move(&self) -> Option<u64> {
        let tokens = self.snapshot.usage.context_tokens;
        let remembered = self.snapshot.busy
            || self.snapshot.finished_at.is_some_and(|at| {
                self.source_now_ms().unwrap_or_default().saturating_sub(at)
                    < remembers_for_ms(self.session.launch.provider)
            });
        (remembered && tokens >= WORTH_TELLING_TOKENS).then_some(tokens)
    }
}

impl Cagents {
    /// Whether the person can pick another account for `runtime`'s chat now
    /// that it has started.
    pub(super) fn can_pick_next_account(&self, runtime: &Runtime) -> bool {
        !runtime.is_draft()
            && !runtime.closed_elsewhere
            && matches!(
                runtime.session.launch.provider,
                Provider::Claude | Provider::Codex
            )
            // Without a saved conversation there is nothing to go on with.
            && runtime.session.launch.session_id.is_some()
            && self.card_device(runtime.target.card) == crate::device::DeviceKey::Primary
            && !self.chat_ui.phases.contains_key(&runtime.target.card)
            && !self
                .chat_ui
                .continuing_on
                .contains_key(&runtime.target.card)
    }

    /// Picks the account `target`'s next message goes to.
    pub(super) fn choose_next_account(&mut self, target: Target, id: AccountId) -> Task<Message> {
        let chosen = self
            .chat_runtime(target)
            .map(|runtime| self.next_account_for(runtime, &id));
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.close_account_picker();
        match chosen {
            Some(Ok(next)) => {
                runtime.next_account = next;
                runtime.drop_attempt_note();
            }
            Some(Err(refusal)) => runtime.note_attempt(refusal),
            None => {}
        }
        Task::none()
    }

    /// What picking `id` makes of `runtime`'s next message: a move there, or
    /// none where the chat already runs on it.
    fn next_account_for(
        &self,
        runtime: &Runtime,
        id: &AccountId,
    ) -> Result<Option<NextAccount>, String> {
        if !self.can_pick_next_account(runtime) {
            return Err(refused::ACCOUNT_STAYS.into());
        }
        let launch = &runtime.session.launch;
        if self.chat_account(launch.provider, &launch.recipe).as_ref() == Some(id) {
            return Ok(None);
        }
        let account = self
            .known_account(id)
            .filter(|account| account.provider == launch.provider)
            .ok_or("That account is no longer available for this chat.")?;
        if runtime.would_lose_schedule() {
            return Err(
                "This chat has something scheduled that ends if it changes accounts. Cancel that first."
                    .into(),
            );
        }
        if let Some(model) = runtime.chosen_model().id
            && self.account_ui.account_offers(
                launch.provider,
                id,
                model,
                chat::now_ms().unwrap_or_default(),
            ) == Some(false)
        {
            return Err(format!(
                "{} doesn't have {}. Choose another model first.",
                self.account_label(id)
                    .unwrap_or_else(|| "That account".into()),
                self.account_ui.model_label(launch.provider, model)
            ));
        }
        let mut session = runtime.session.account_successor();
        bind_chat_account(&mut session.launch.recipe, &account)
            .map_err(|error| format!("Couldn’t move this chat to that account. {error}"))?;
        account::routing::Hold::Pinned.record(&mut session.launch.recipe);
        if !chat::is_account_recovery(&runtime.session, &session) {
            return Err(
                "This chat can’t move to that account while keeping its launch settings.".into(),
            );
        }
        Ok(Some(NextAccount {
            account,
            session,
            ends: None,
        }))
    }

    /// Sends what `target`'s composer holds on the account picked for it.
    /// `None` where none is, or where the message goes as any other: into the
    /// turn under way, or as a command that cagents or the agent answers
    /// without a turn of the conversation.
    pub(super) fn send_on_next_account(
        &mut self,
        target: Target,
        mode: PromptMode,
    ) -> Option<Task<Message>> {
        let runtime = self.chat_runtime(target)?;
        let next = runtime.next_account.as_ref()?;
        let text = runtime.composer.text();
        if mode != PromptMode::Send
            || self.chat_start_pending(target.card)
            || !runtime.rests_between_turns()
            || !runtime.followups.is_empty()
            || text.trim().is_empty() && runtime.attachments.is_empty()
            || resume_invocation(&text).is_some()
            || slash_invocation(&text, &runtime.snapshot)
                .is_some_and(|invocation| !matches!(invocation, SlashInvocation::Command(_)))
        {
            return None;
        }
        let account = next.account.clone();
        let label = self
            .account_label(&account.id())
            .unwrap_or_else(|| "the other account".into());
        if runtime.would_lose_schedule() {
            return Some(self.decline_send(
                target,
                SendRefusal::AccountUnavailable,
                format!("Moving to {label} would end what this chat has scheduled. Cancel that, or choose its last account again."),
            ));
        }
        let left = &runtime.snapshot.left_running;
        if !left.is_empty() && next.ends.as_ref() != Some(left) {
            let left = left.clone();
            let noun = if left.listed.iter().all(|task| task.command) {
                "command"
            } else {
                "task"
            };
            let what = match left.len() {
                1 => format!("a background {noun}"),
                count => format!("{count} background {noun}s"),
            };
            if let Some(next) = self
                .chat_runtime_mut(target)
                .and_then(|runtime| runtime.next_account.as_mut())
            {
                next.ends = Some(left);
            }
            return Some(self.decline_send(
                target,
                SendRefusal::AccountUnavailable,
                format!("Moving to {label} ends {what}. Send again to go ahead."),
            ));
        }
        let revision = runtime.revision;
        Some(self.send_on_account(target, account, revision, mode, true))
    }

    /// Whether what waits in `target`'s window for the turn to end goes on
    /// the account picked meanwhile. Where that would end other work, it goes
    /// where the chat is, and a later message moves it.
    pub(super) fn queue_goes_to_next_account(&self, target: Target) -> bool {
        self.chat_runtime(target).is_some_and(|runtime| {
            runtime.next_account.is_some()
                && !runtime.followups_stopped
                && runtime.rests_between_turns()
                && runtime.resume_guards.is_empty()
                && runtime.going_followups().next().is_some()
                && runtime.queue_submit_refusal().is_none()
                && runtime.snapshot.left_running.is_empty()
                && !runtime.would_lose_schedule()
                && account_switch_hold(&runtime.snapshot).is_none()
        })
    }
}

#[cfg(test)]
#[path = "next_account_tests.rs"]
mod tests;
