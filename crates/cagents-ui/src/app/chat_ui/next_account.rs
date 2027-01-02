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
    /// What the person calls that account.
    label: String,
    /// The chat as that account would launch it.
    session: chat::Session,
    /// The person picked it, so the chat keeps it.
    chosen: bool,
    /// The commands the person was told the move ends, and went on.
    ends: Option<crate::agent::background::Tasks>,
    /// Why the messages that wait here don't go there by themselves.
    hold: Option<QueueHold>,
    /// The chat's turn when that began.
    held_since: u64,
    /// The provider's own queued messages that were asked back, or can't be.
    seen: Vec<String>,
}

/// What keeps the queue from going to the account picked for it. The composer
/// says it in full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueHold {
    /// Something of the chat the move would end. They go once it is over.
    UntilClear,
    /// Messages the provider keeps, which go first. They go after those.
    ProviderKeeps,
    /// The move was refused, and would be again.
    Refused,
}

/// Where a message the provider held goes on, and where it would have gone.
#[derive(Debug, Clone)]
pub(super) struct QueueMove {
    to: String,
    from: String,
}

impl QueueMove {
    /// What the composer says of `count` messages that stay with the provider.
    pub(super) fn stays(&self, count: usize) -> String {
        let Self { to, from } = self;
        if count == 1 {
            format!("A queued message can't move to {to}, so it goes first, on {from}.")
        } else {
            format!("{count} queued messages can't move to {to}, so they go first, on {from}.")
        }
    }

    /// The same once the provider waits for the reader to send them.
    fn held(&self, count: usize) -> String {
        let Self { to, from } = self;
        let (what, them) = if count == 1 {
            ("A queued message".to_owned(), "it")
        } else {
            (format!("{count} queued messages"), "them")
        };
        format!(
            "{what} can't move to {to}. Press Send now to send {them} on {from}, or remove {them}."
        )
    }

    pub(super) fn already_started(&self, provider: &str) -> String {
        format!(
            "{provider} had already started on a queued message, on {}.",
            self.from
        )
    }

    pub(super) fn unanswered(&self, provider: &str) -> String {
        format!(
            "{provider} didn't answer, so a queued message may still go on {}.",
            self.from
        )
    }
}

impl NextAccount {
    /// `runtime`'s chat as `account` would launch it.
    fn of(
        runtime: &Runtime,
        account: Account,
        label: Option<String>,
        chosen: bool,
    ) -> Result<Self, String> {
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
            label: label.unwrap_or_else(|| "the other account".into()),
            session,
            chosen,
            ends: None,
            hold: None,
            held_since: 0,
            seen: Vec::new(),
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

    pub(super) fn label(&self) -> &str {
        &self.label
    }

    /// What tells one pick from another.
    pub(super) fn mark(&self) -> (&Account, bool) {
        (&self.account, self.chosen)
    }

    /// The reader stopped `turn`, which leaves the queue to them, whatever the
    /// move held it for before. Whether it did.
    pub(super) fn yield_hold_to_stop(&mut self, turn: u64) -> bool {
        self.held_since != turn && self.hold.take().is_some()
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

/// What a chat's provider takes along when its process ends for a move.
enum LostOnMove {
    Schedule(String),
    Background(String, crate::agent::background::Tasks),
}

impl Runtime {
    /// The launch whose account the composer shows: the one the next message
    /// goes to.
    pub(super) fn next_recipe(&self) -> &LaunchRecipe {
        self.next_account
            .as_ref()
            .map_or(&self.session.launch.recipe, NextAccount::recipe)
    }

    /// What the person chose for the next message, for the window to keep. An
    /// account the chat goes on with because its own was removed is found
    /// again.
    pub(super) fn next_choices_to_save(&self) -> Option<ChatNextChoices> {
        let account = self
            .next_account
            .as_ref()
            .filter(|next| next.chosen)
            .map(|next| ChatNextAccount {
                account: next.account.clone(),
                label: next.label.clone(),
            });
        let settings = self.held_choices.to_save();
        if account.is_none() && settings.is_empty() {
            return None;
        }
        let (after, over) = if settings.is_empty() {
            (None, None)
        } else if let Some(saved) = self.held_choices.saved_at() {
            // Not looked at here yet.
            (saved.message.clone(), saved.mode.clone())
        } else {
            let anchor = self.held_prompt_anchor();
            let mode = self.snapshot.permission_mode_ahead();
            (
                anchor.and_then(|anchor| anchor.last_user),
                mode.map(str::to_owned),
            )
        };
        Some(ChatNextChoices {
            provider: self.session.launch.provider,
            conversation: self.session.launch.session_id.clone()?,
            after,
            over,
            account,
            settings,
        })
    }

    /// Takes up what was `saved` for the next message, unless another
    /// conversation took this one's place. The chat can be on the account by
    /// now. Whether that was removed meanwhile is looked up once the accounts
    /// are read.
    pub(super) fn restore_next_choices(&mut self, saved: ChatNextChoices) {
        if self.is_draft() || !saved.applies_to(&self.session) {
            return;
        }
        if let Some(ChatNextAccount { account, label }) = saved.account {
            self.next_account = NextAccount::of(self, account, Some(label), true)
                .ok()
                .filter(|next| next.is_ahead_of(&self.session));
        }
        let at = held_choice::SavedAt {
            message: saved.after,
            mode: saved.over,
        };
        self.held_choices.restore(saved.settings, at);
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

    /// What moving to `next` would end of this chat. `None` where nothing is
    /// lost, or the person was `told` and went on.
    fn lost_on_move(&self, next: &NextAccount, told: bool) -> Option<LostOnMove> {
        let label = &next.label;
        if self.would_lose_schedule() {
            return Some(LostOnMove::Schedule(format!(
                "Moving to {label} would end what this chat has scheduled. Cancel that, or choose its last account again."
            )));
        }
        let left = &self.snapshot.left_running;
        if left.is_empty() || told && next.ends.as_ref() == Some(left) {
            return None;
        }
        let noun = if left.listed.iter().all(|task| task.command) {
            "command"
        } else {
            "task"
        };
        let what = match left.len() {
            1 => format!("a background {noun}"),
            count => format!("{count} background {noun}s"),
        };
        Some(LostOnMove::Background(
            format!("Moving to {label} ends {what}."),
            left.clone(),
        ))
    }

    /// Holds what waits here back from the account picked for it until the
    /// person sends it, saying `why`.
    pub(super) fn hold_queue_from_move(&mut self, why: impl Into<String>) {
        self.hold_queue(QueueHold::Refused, why);
    }

    fn hold_queue(&mut self, hold: QueueHold, why: impl Into<String>) {
        if let Some(next) = &mut self.next_account {
            next.hold = Some(hold);
            next.held_since = self.snapshot.turn_generation;
        }
        self.followups_stopped = true;
        self.note_waiting_message(why);
        let _ = self.present();
    }

    /// Gives up the account picked for the next message. What waited for the
    /// move goes on by itself again.
    fn forget_next_account(&mut self) -> Option<NextAccount> {
        let next = self.next_account.take()?;
        if next.hold.is_some() && self.followups_stopped {
            self.followups_stopped = false;
            self.drop_waiting_message_note();
            let _ = self.present();
        }
        Some(next)
    }

    /// The provider's own queued messages, where it holds them for the reader
    /// and none is on its way here.
    fn kept_by_provider(&self) -> usize {
        if self.snapshot.busy
            || !self.snapshot.capabilities.queue_holds
            || self.awaits_recall()
            // Send now is taking them already.
            || self.snapshot.send_now.is_some_and(chat::SendNow::in_flight)
        {
            return 0;
        }
        self.snapshot
            .queued_messages
            .iter()
            .filter(|message| !self.queue_taken_back(&message.id))
            .count()
    }

    /// Queues here the message the provider let go of for the move, behind
    /// those that left it before and ahead of what was written here.
    pub(super) fn queue_from_provider(&mut self, recall: Recall) {
        let text = recall
            .message
            .persons_text()
            .map_or_else(|| recall.message.text.clone(), Cow::into_owned);
        let id = self.next_written;
        self.next_written += 1;
        let anchor = self.held_prompt_anchor();
        let mut followup = Followup::new(id, text, recall.message.attachments, anchor);
        followup.left_provider = true;
        let place = self
            .followups
            .iter()
            .take_while(|followup| followup.left_provider)
            .count();
        self.followups.insert(place, followup);
        self.taken_back.push(recall.message.id);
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
                runtime.forget_next_account();
                runtime.next_account = next;
                runtime.drop_attempt_note();
                // What waits here goes where the footer now says.
                let sent = self.dispatch_queued(target);
                return Task::batch([sent, self.save_durable_snapshot_soon()]);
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
            .listed_provider_account(launch.provider, id)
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
        NextAccount::of(runtime, account, self.account_label(id), true).map(Some)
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
            && !matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
                if runtime.would_lose_schedule())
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

    /// Whether the account `runtime`'s chat ran on is among those removed from
    /// this computer, which its daemon hasn't had to say yet.
    fn own_account_removed(&self, runtime: &Runtime) -> bool {
        let launch = &runtime.session.launch;
        self.card_device(runtime.target.card) == crate::device::DeviceKey::Primary
            && self
                .chat_account(launch.provider, &launch.recipe)
                .is_some_and(|_| !self.chat_account_is_listed(launch.provider, &launch.recipe))
    }

    /// Where `card`'s chat goes on, once its daemon said that its own account
    /// was removed.
    fn account_after_removal(&self, card: CardId) -> Option<(Account, bool)> {
        self.chat_ui
            .removed_accounts
            .contains(&card)
            .then(|| self.account_to_go_on_with(card))
            .flatten()
    }

    /// The account that `card`'s chat, whose own was removed, goes on with:
    /// the one picked for it, or the one a new chat there would start on.
    /// `None` where there is none, or where going there failed and the person
    /// decides.
    fn account_to_go_on_with(&self, card: CardId) -> Option<(Account, bool)> {
        if self.chat_ui.failed_moves.contains(&card) {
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
        let Some((account, chosen)) = self.account_to_go_on_with(card) else {
            return;
        };
        let label = self.account_label(&account.id());
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.next_account = NextAccount::of(runtime, account, label, chosen).ok();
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
        self.leave_removed_choice(target);
        let runtime = self.chat_runtime(target)?;
        let next = runtime.next_account.as_ref()?;
        // Nothing runs there to move from. Opened again, it goes on with
        // `next`.
        if self.own_account_removed(runtime) {
            return None;
        }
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
        if self.picked_account_unread(target) {
            return Some(self.decline_unread_account(target));
        }
        let account = next.account.clone();
        let revision = runtime.revision;
        let chosen = next.chosen;
        let refusal = match runtime.lost_on_move(next, true) {
            None => return Some(self.send_on_account(target, account, revision, mode, chosen)),
            Some(LostOnMove::Schedule(why)) => why,
            Some(LostOnMove::Background(why, left)) => {
                if let Some(next) = self
                    .chat_runtime_mut(target)
                    .and_then(|runtime| runtime.next_account.as_mut())
                {
                    next.ends = Some(left);
                }
                format!("{why} Send again to go ahead.")
            }
        };
        Some(self.decline_send(target, SendRefusal::AccountUnavailable, refusal))
    }

    /// Whether the account picked for `target` can't be told from one that was
    /// removed: a window that just opened has yet to read the added accounts.
    fn picked_account_unread(&self, target: Target) -> bool {
        !self.account_ui.registry_ready
            && self
                .chat_runtime(target)
                .and_then(|runtime| runtime.next_account.as_ref())
                .is_some_and(|next| self.known_account(&next.account.id()).is_none())
    }

    /// Keeps `target`'s message in its composer while the account picked for it
    /// is unread. Where that can't be read at all the chat stays on its own,
    /// which the next send goes ahead on.
    fn decline_unread_account(&mut self, target: Target) -> Task<Message> {
        let note = if self.account_ui.reading_registry() {
            "Your accounts are still being read. Send again in a moment."
        } else {
            if let Some(runtime) = self.chat_runtime_mut(target) {
                runtime.forget_next_account();
            }
            "Couldn't read your added accounts, so this chat stays on the account it has. Send again to go ahead."
        };
        self.decline_send(target, SendRefusal::AccountUnavailable, note)
    }

    /// What the composer calls the accounts `target`'s queue moves between.
    fn queue_move(&self, target: Target) -> Option<QueueMove> {
        let runtime = self.chat_runtime(target)?;
        let launch = &runtime.session.launch;
        Some(QueueMove {
            to: runtime.next_account.as_ref()?.label.clone(),
            from: self
                .chat_account(launch.provider, &launch.recipe)
                .and_then(|own| self.account_label(&own))
                .unwrap_or_else(|| "the last account".into()),
        })
    }

    /// Asks the provider for what it queued itself, so that it goes to the
    /// account picked for `target` from here. The provider would send it on
    /// the one the chat is leaving. What can't come is said.
    ///
    /// A message for the turn under way belongs to it, and stays.
    pub(super) fn take_provider_queue_along(&mut self, target: Target) -> Option<Task<Message>> {
        let names = self.queue_move(target)?;
        let runtime = self.chat_card_runtime_mut(target)?;
        runtime.refresh_if_published();
        if runtime.provider_stopped() {
            return None;
        }
        let busy = runtime.snapshot.busy;
        let seen = &runtime.next_account.as_ref()?.seen;
        let waiting: Vec<chat::QueuedMessage> = runtime
            .snapshot
            .queued_messages
            .iter()
            .filter(|message| match message.delivery {
                chat::QueueDelivery::WithAgent => false,
                chat::QueueDelivery::NextStep => !busy,
                chat::QueueDelivery::NextTurn => true,
            })
            .filter(|message| {
                !seen.contains(&message.id)
                    && !runtime.queue_taken_back(&message.id)
                    && !runtime.is_recalling(&message.id)
            })
            .cloned()
            .collect();
        if waiting.is_empty() {
            return None;
        }
        let (coming, staying): (Vec<_>, Vec<_>) = waiting
            .into_iter()
            .partition(|message| runtime.provider_take_back(message));
        let mut stays = staying.len();
        let seen = coming
            .iter()
            .chain(&staying)
            .map(|message| message.id.clone());
        runtime.next_account.as_mut()?.seen.extend(seen);
        let mut tasks = Vec::new();
        for message in coming {
            let id = message.id.clone();
            tasks.push(self.recall_queued(target, message, true, None));
            let asked = self.chat_card_runtime_mut(target).and_then(|runtime| {
                runtime
                    .recalling
                    .iter_mut()
                    .find(|recall| recall.message.id == id)
            });
            match asked {
                Some(recall) => recall.moves = Some(names.clone()),
                None => stays += 1,
            }
        }
        if stays > 0
            && let Some(runtime) = self.chat_card_runtime_mut(target)
        {
            let why = if runtime.kept_by_provider() > 0 {
                names.held(stays)
            } else {
                names.stays(stays)
            };
            runtime.note_waiting_message(why);
        }
        (!tasks.is_empty()).then(|| Task::batch(tasks))
    }

    /// Takes what waits in `target`'s window to the account picked for it.
    /// The chat moves first and they go once it has, so what is being written
    /// meanwhile stays as it is. What can't go there yet waits here and says
    /// why: it never goes to an account the footer doesn't show.
    ///
    /// `None` where no account is picked, or it has yet to be looked up
    /// whether what waits still has to go.
    pub(super) fn send_queue_on_next_account(
        &mut self,
        target: Target,
        starting: bool,
    ) -> Option<Task<Message>> {
        let starting = starting
            || self.shared_views.reopening.is_some()
            || self.chat_has_reopening_attachment(target.card);
        let names = self.queue_move(target)?;
        if self.own_account_removed(self.chat_runtime(target)?) {
            return None;
        }
        // Looked at again once the accounts are read.
        if self.picked_account_unread(target) && self.account_ui.reading_registry() {
            return Some(Task::none());
        }
        let runtime = self.chat_card_runtime_mut(target)?;
        let latest = runtime.handle()?.snapshot();
        let next = runtime.next_account.as_ref()?;
        let hold = next.hold.filter(|_| runtime.followups_stopped);
        let looks_again = matches!(hold, Some(QueueHold::UntilClear | QueueHold::ProviderKeeps));
        let holds = hold == Some(QueueHold::UntilClear);
        // Whether these still have to go is looked up first.
        if runtime
            .resume_guards
            .iter()
            .any(|guard| guard.checked != Some((target, latest.turn_generation, true)))
        {
            return None;
        }
        // The caller may have looked before a turn began, and would send
        // them on the old account.
        if latest.busy
            || latest.exited
            || !latest.ready
            || runtime.followups_stopped && !looks_again
            || runtime.going_followups().next().is_none()
        {
            return Some(Task::none());
        }
        // A chat out of sight may not have been read since its turn.
        runtime.refresh_if_published();
        let next = runtime.next_account.as_ref()?;
        // Its next snapshot, or the end of what is in the way, looks again.
        if starting || !runtime.rests_between_turns() {
            let left = runtime.kept_by_provider();
            if left > 0 && hold != Some(QueueHold::ProviderKeeps) {
                let why = names.held(left);
                runtime.hold_queue(QueueHold::ProviderKeeps, why);
            }
            return Some(Task::none());
        }
        let held = account_switch_subagents(&runtime.snapshot, &next.label);
        let lost = runtime.lost_on_move(next, !holds);
        if holds && (held.is_some() || lost.is_some()) {
            return Some(Task::none());
        }
        let (why, ends) = match (held, lost) {
            (Some(why), _) | (None, Some(LostOnMove::Schedule(why))) => (Some(why), None),
            (None, Some(LostOnMove::Background(why, left))) => (
                Some(format!("{why} Press Send now to go ahead.")),
                Some(left),
            ),
            (None, None) => (None, None),
        };
        let (account, chosen) = (next.account.id(), next.chosen);
        if let Some(next) = &mut runtime.next_account {
            next.hold = None;
            if ends.is_some() {
                next.ends = ends;
            }
        }
        if let Some(why) = why {
            runtime.hold_queue(QueueHold::UntilClear, why);
            return Some(Task::none());
        }
        runtime.followups_stopped = false;
        runtime.drop_waiting_message_note();
        runtime.clear_stop_on_return();
        let send = AutomaticSend {
            revision: runtime.revision,
            mode: PromptMode::Send,
            queue: true,
            settings: SendSettings::shown(runtime),
            cancel: SwitchCancel::default(),
            cancelled: None,
        };
        let moving = self.change_chat_account(target.card, account, chosen, Some(send));
        if !self.chat_start_pending(target.card)
            && let Some(runtime) = self.chat_card_runtime_mut(target)
        {
            // Asked again at every change, it would fail as often.
            let label = runtime
                .next_account
                .as_ref()
                .map_or("the other account", NextAccount::label)
                .to_owned();
            runtime.hold_queue_from_move(format!("This chat couldn't move to {label}."));
        }
        Some(moving)
    }

    /// The started chats whose daemon hasn't refused them their own account,
    /// each with whether that was removed.
    fn chats_by_own_account(&self) -> Vec<(Target, bool)> {
        self.cards
            .iter()
            .filter(|(card, _)| !self.chat_ui.removed_accounts.contains(card))
            .filter_map(|(_, card)| match card {
                CardRuntime::Chat(runtime) if self.can_pick_next_account(runtime) => {
                    Some((runtime.target, self.own_account_removed(runtime)))
                }
                _ => None,
            })
            .collect()
    }

    /// Gives up the account picked for `target`'s next message once it was
    /// removed. The chat goes on where it is, as the footer then shows.
    pub(super) fn leave_removed_choice(&mut self, target: Target) -> bool {
        let gone = self
            .chat_runtime(target)
            .and_then(|runtime| runtime.next_account.as_ref())
            .is_some_and(|next| {
                self.listed_provider_account(next.account.provider, &next.account.id())
                    .is_none()
            })
            && !self.picked_account_unread(target);
        if !gone {
            return false;
        }
        let own = self.chat_runtime(target).and_then(|runtime| {
            let launch = &runtime.session.launch;
            self.account_label(&self.chat_account(launch.provider, &launch.recipe)?)
        });
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return false;
        };
        let Some(next) = runtime.forget_next_account() else {
            return false;
        };
        // Its own is gone as well, and it goes on with another.
        if self.chat_ui.removed_accounts.contains(&target.card)
            || self
                .chat_runtime(target)
                .is_some_and(|runtime| self.own_account_removed(runtime))
        {
            self.show_account_after_removal(target.card);
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return true;
        };
        if runtime.next_account.is_some() {
            return true;
        }
        runtime.note_waiting_message(match own {
            Some(own) => format!("{} was removed, so this chat stays on {own}.", next.label),
            None => format!("{} was removed.", next.label),
        });
        true
    }

    /// Has the composer of every chat show the account its next message goes
    /// to now that the accounts changed: one picked for it may have been
    /// removed, here or in another window, or the chat's own. Chats that had
    /// nowhere to go on pick up a newly added account and drop their stale
    /// removal error.
    pub(in crate::app) fn leave_removed_choices(&mut self) -> Task<Message> {
        let picked: Vec<Target> = self
            .cards
            .values()
            .filter_map(|card| match card {
                CardRuntime::Chat(runtime) if runtime.next_account.is_some() => {
                    Some(runtime.target)
                }
                _ => None,
            })
            .collect();
        let mut tasks = Vec::new();
        for (target, removed) in self.chats_by_own_account() {
            let Some(runtime) = self.chat_runtime_mut(target) else {
                continue;
            };
            match &runtime.next_account {
                None if removed => self.show_account_after_removal(target.card),
                // Its own was restored before anything went elsewhere.
                Some(next) if !next.chosen && !removed => {
                    runtime.forget_next_account();
                }
                _ => {}
            }
        }
        for target in picked {
            self.leave_removed_choice(target);
            // What waits may have waited for the picked account to be read.
            tasks.push(self.dispatch_queued(target));
        }
        let waiting: Vec<CardId> = self.chat_ui.removed_accounts.iter().copied().collect();
        for card in waiting {
            let needs_account = matches!(
                self.cards.get(&card),
                Some(CardRuntime::Chat(runtime)) if runtime.next_account.is_none()
            );
            if needs_account && self.goes_on_after_removal(card) {
                self.show_account_after_removal(card);
                if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
                    && runtime.next_account.is_some()
                {
                    runtime.error = None;
                    runtime.connect = saved_view::Connect::default();
                }
            }
        }
        Task::batch(tasks)
    }
}

/// Why messages waiting for the chat in `snapshot` can't take it to the
/// account `label` yet: a background subagent holds it.
fn account_switch_subagents(snapshot: &Snapshot, label: &str) -> Option<String> {
    let hold = snapshot.work_hold();
    let held = hold.subagents();
    (!held.is_empty()).then(|| {
        format!(
            "Your message goes once this chat can move to {label}. {} To go sooner, stop {}.",
            held.detail(),
            held.where_to_stop()
        )
    })
}

#[cfg(test)]
#[path = "next_account_tests.rs"]
mod tests;
