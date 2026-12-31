//! The account a started chat goes on with. The person picks it in the
//! composer's footer, and the chat's next message takes it there. Until then
//! nothing has happened to the chat, so picking the account it runs on again
//! undoes the choice.
//!
//! A chat whose account was removed goes on by itself, with its next message,
//! on the account a new chat in its folder would start on.

use super::*;

/// An account chosen for a chat's next message.
#[derive(Debug, Clone)]
pub(super) struct NextAccount {
    account: Account,
    /// The chat as that account would launch it.
    session: chat::Session,
    /// The person picked it, so the chat keeps it.
    chosen: bool,
    /// The commands the person was told the move ends, and went on.
    ends: Option<crate::agent::background::Tasks>,
}

impl NextAccount {
    /// `runtime`'s chat as `account` would launch it.
    fn of(runtime: &Runtime, account: Account, chosen: bool) -> Result<Self, String> {
        use account::routing::Hold;

        let mut session = runtime.session.account_successor();
        bind_chat_account(&mut session.launch.recipe, &account)
            .map_err(|error| format!("Couldn’t move this chat to that account. {error}"))?;
        if chosen {
            Hold::Pinned.record(&mut session.launch.recipe);
        } else if Hold::recorded(&session.launch.recipe).is_none() {
            Hold::Preferred.record(&mut session.launch.recipe);
        }
        if !chat::is_account_recovery(&runtime.session, &session) {
            return Err(
                "This chat can’t move to that account while keeping its launch settings.".into(),
            );
        }
        Ok(Self {
            account,
            session,
            chosen,
            ends: None,
        })
    }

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
        NextAccount::of(runtime, account, true).map(Some)
    }

    /// Whether `card` shows a chat that stays open while its account is
    /// removed, and goes on with another one at its next message. One that
    /// works, or left something running, would lose that.
    pub(in crate::app) fn chat_goes_on_elsewhere(&self, card: CardId) -> bool {
        let Some(CardKind::Chat(session)) = self.card_state(card).map(|state| &state.kind) else {
            return false;
        };
        matches!(session.launch.provider, Provider::Claude | Provider::Codex)
            && session.terminal.is_none()
            && (session.launch.session_id.is_some() || session.is_unstarted())
            && !self.chat_start_pending(card)
            && self.chat_working_session(card).is_none()
            // The daemon can stop an idle Codex and open its chat again only
            // on Linux.
            && (cfg!(target_os = "linux")
                || session.launch.provider != Provider::Codex
                || !matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
                    if runtime.handle().is_some_and(|handle| !handle.snapshot().exited)))
    }

    /// The account each draft shown here would start on.
    pub(in crate::app) fn chat_draft_accounts(&self) -> Vec<(Target, AccountId)> {
        self.cards
            .values()
            .filter_map(|runtime| match runtime {
                CardRuntime::Chat(runtime) if runtime.is_draft() => {
                    let launch = &runtime.session.launch;
                    let account = self.chat_account(launch.provider, &launch.recipe)?;
                    Some((runtime.target, account))
                }
                _ => None,
            })
            .collect()
    }

    /// Moves those of `drafts` whose account is no longer listed to the one a
    /// new chat in their folder would start on.
    pub(in crate::app) fn leave_removed_accounts(
        &mut self,
        drafts: Vec<(Target, AccountId)>,
    ) -> Task<Message> {
        let moves = drafts.into_iter().filter_map(|(target, account)| {
            if self
                .known_account(&account)
                .is_some_and(|account| self.routing_account_listed(&account))
            {
                return None;
            }
            let runtime = self.chat_runtime(target)?;
            let launch = &runtime.session.launch;
            if !matches!(launch.provider, Provider::Claude | Provider::Codex) {
                return None;
            }
            let next = self.account_for_work_in(
                launch.provider,
                &launch.recipe.working_directory,
                runtime.chosen_model().id,
            )?;
            match self.select_chat_draft_account(target, &next, true) {
                Ok(task) => Some(task),
                Err((_, reason)) => {
                    // Its first message says so, with the accounts to choose.
                    tracing::warn!(%reason, "a draft stays on a removed account");
                    None
                }
            }
        });
        Task::batch(moves.collect::<Vec<_>>())
    }

    /// The account that `card`'s chat, whose own was removed, goes on with:
    /// the one picked for it, or the one a new chat there would start on.
    /// `None` where there is none, or where going there failed and the person
    /// decides.
    fn account_after_removal(&self, card: CardId) -> Option<(Account, bool)> {
        if !self.chat_ui.removed_accounts.contains(&card)
            || self.chat_ui.failed_moves.contains(&card)
        {
            return None;
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let launch = &runtime.session.launch;
        if !matches!(launch.provider, Provider::Claude | Provider::Codex)
            || launch.session_id.is_none()
            || runtime.is_draft()
            || runtime.closed_elsewhere
        {
            return None;
        }
        if let Some(next) = &runtime.next_account
            && self.routing_account_listed(&next.account)
        {
            return Some((next.account.clone(), next.chosen));
        }
        let own = self.chat_account(launch.provider, &launch.recipe);
        self.account_for_work_in(
            launch.provider,
            &launch.recipe.working_directory,
            runtime.chosen_model().id,
        )
        // The list can be behind the daemon that just refused this one.
        .filter(|account| own != Some(account.id()))
        .map(|account| (account, false))
    }

    /// Whether `card`'s chat goes on by itself although its account was
    /// removed, so that there is nothing to tell or ask about it.
    pub(super) fn goes_on_after_removal(&self, card: CardId) -> bool {
        self.account_after_removal(card).is_some()
    }

    /// Has the composer of `card`'s chat, whose account was removed, show the
    /// account that its next message goes to.
    pub(super) fn show_account_after_removal(&mut self, card: CardId) {
        let Some((account, chosen)) = self.account_after_removal(card) else {
            return;
        };
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.next_account = NextAccount::of(runtime, account, chosen).ok();
        }
    }

    /// Starts `target`'s chat on another account where its own was removed,
    /// with its history. What waits for its agent goes there. `None` where the
    /// chat doesn't go on by itself.
    pub(super) fn go_on_after_removal(&mut self, target: Target) -> Option<Task<Message>> {
        let card = target.card;
        self.chat_runtime(target)?;
        let (account, chosen) = self.account_after_removal(card)?;
        // Its own account, should that still come back, comes too late.
        self.chat_ui.restorable_accounts.remove(&card);
        Some(self.change_chat_account(card, account.id(), chosen, None))
    }

    /// Takes what waited for the start `attempted`, refused because its
    /// account was removed, along to the account the chat goes on with.
    /// `None` where nothing waited or the chat doesn't go on by itself.
    pub(super) fn message_goes_on_after_removal(
        &mut self,
        attempted: Target,
    ) -> Option<Task<Message>> {
        if !self.goes_on_after_removal(attempted.card) {
            return None;
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&attempted.card) else {
            return None;
        };
        let target = runtime.target;
        let pending = runtime.take_idle_resume(attempted);
        if pending.is_none() && !runtime.holds_until_connected() {
            return None;
        }
        let moving = self.go_on_after_removal(target);
        if let Some(pending) = pending {
            // Says so where nothing started.
            self.run_once_started(target, pending, true);
        }
        moving.filter(|_| self.chat_start_pending(target.card))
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
