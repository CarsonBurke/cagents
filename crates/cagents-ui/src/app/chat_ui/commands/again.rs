//! What was on its way to a chat as cagents' service gave way to another, and
//! goes again once the chat is back.
//!
//! A service that leaves says so as its last word, and what it hasn't answered
//! by then it hasn't taken. The next one is there within a moment. So a command
//! caught between the two is put off rather than failed: it stays on its way,
//! and what shows it stays as it is, for as long as the chat reconnects
//! quietly.
//!
//! Once the chat is back, each goes again, once, in the order they were given
//! and ahead of what was given since. A message goes under the key it had, by
//! which the service knows one it delivered before. What no longer applies is
//! let go of without a word, but for "Allow edits" in a chat whose permissions
//! were changed meanwhile. What may have been carried out all the same, and
//! would be carried out twice, is not repeated: the reader is told instead.
//! Messages written after one of those are the reader's again: they may rest
//! on what it said.
//!
//! A chat that doesn't come back in that time ends them as it does any command
//! that fails.

use super::*;
use crate::daemon_health::UNMENTIONED;
use chat::client::{CommandFailure, Fate};

/// How soon a command goes again that a connected chat turned away, as it does
/// while the process that keeps it moves from one service to the next.
const TURNED_AWAY_WAIT: Duration = Duration::from_millis(250);

/// Said at the composer of messages written after a [`Verdict::Lost`] one.
const EARLIER_UNCONFIRMED: &str = "An earlier message may not have arrived, so what you wrote after it wasn't sent. Check the chat, then send it.";

/// How a command went before it goes again.
#[derive(Default)]
pub(super) struct Attempts {
    /// What the last attempt came to, while the next is waited for.
    put_off: Option<CommandFailure>,
    /// Whether one of them may have been taken, whatever the last came to.
    doubted: bool,
    /// Since when a connected chat has turned it away.
    turned_away: Option<Instant>,
    /// Whether this is not the first.
    repeated: bool,
    /// Whether it is the last, whatever it came to.
    given_up: bool,
}

impl Attempts {
    fn put_off(&mut self, failure: CommandFailure) {
        self.doubted |= failure.fate == Fate::Unknown;
        self.put_off = Some(failure);
    }
}

/// How a chat that lost its connection came back.
#[derive(Clone, Copy)]
pub(super) struct Back {
    /// Whether its provider ran on meanwhile, with its turn, its queue and the
    /// count of its turns.
    provider_ran_on: bool,
}

/// What becomes of a command caught by a lost connection.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Again,
    /// The conversation has it.
    Done,
    /// There is nothing left for it to act on.
    Moot,
    /// "Allow edits", which would change more than edits by now.
    Unfit,
    /// It may have been carried out, and would be carried out twice.
    Untold,
    /// A message that a provider which has ended since may have taken. The
    /// service would know it by its key and not deliver it to the next one.
    Lost,
}

/// A command that doesn't go again.
#[allow(clippy::large_enum_variant)] // Only a few exist at a time.
enum LetGo {
    /// The conversation has the command of this ID, which is still in place.
    Done(u64),
    Moot(PendingCommand),
    /// See [`Verdict::Unfit`].
    Unfit,
    Untold(Command),
    /// See [`Verdict::Lost`].
    Lost(PendingCommand),
}

impl PendingCommand {
    pub(super) fn is_put_off(&self) -> bool {
        self.attempts.put_off.is_some()
    }

    /// Whether this was put off with nothing having taken it.
    pub(super) fn is_not_taken(&self) -> bool {
        self.is_put_off() && !self.attempts.doubted
    }

    /// Whether an attempt before the last may have been taken.
    pub(in crate::app::chat_ui) fn is_doubted(&self) -> bool {
        self.attempts.doubted
    }

    /// What this ends with where its last attempt came to `failure`. That one
    /// says nothing of those before it, so a message can have arrived even if
    /// the last wasn't taken, or was refused before anybody looked at its key.
    fn ends_with(&self, failure: CommandFailure) -> CommandFailure {
        if !self.attempts.doubted || failure.fate == Fate::Unknown {
            failure
        } else if self.message().is_some() {
            CommandFailure {
                failure: chat::failure::delivery::LOST_DELIVERY_OUTCOME.into(),
                fate: Fate::Unknown,
            }
        } else if failure.fate == Fate::NotTaken {
            CommandFailure {
                fate: Fate::Unknown,
                ..failure
            }
        } else {
            failure
        }
    }

    /// Whether this went before, over a connection that was lost or to a chat
    /// that turned it away.
    pub(in crate::app::chat_ui) fn is_repeated(&self) -> bool {
        self.attempts.repeated
    }

    /// Whether this forks the conversation.
    fn forks(&self) -> bool {
        matches!(self.repeat, Some(Command::Branch { .. }))
    }

    /// Whether this only moves the reader through the conversation, which the
    /// pane asks for anew by itself.
    fn reads_history(&self) -> bool {
        self.page.is_some() || self.seeks()
    }

    /// What becomes of this, given as `command`, now that `snapshot` is what
    /// the chat says. `opener` is what becomes of a message ahead of it whose
    /// turn had yet to begin when this was given.
    fn verdict(
        &mut self,
        command: &Command,
        snapshot: &Snapshot,
        items: bool,
        provider_ran_on: bool,
        opener: Option<Verdict>,
    ) -> Verdict {
        let unknown = self.attempts.doubted;
        let queued = |id: &str| {
            snapshot
                .queued_messages
                .iter()
                .any(|message| message.id == id)
        };
        let applies = match command {
            Command::Interrupt => self.still_stops(snapshot, provider_ran_on, opener),
            Command::Answer { request_id, .. } | Command::RevisePlan { request_id, .. } => {
                let mut open = snapshot.requests.iter();
                let asked = open
                    .find(|open| open.id == *request_id)
                    .is_some_and(|open| {
                        self.answered
                            .as_deref()
                            .is_none_or(|read| unsent_answers::takes_answer(read, open, command))
                    });
                if !asked && unknown {
                    return Verdict::Done;
                }
                asked
            }
            Command::RemoveQueued { id } | Command::StartQueued { id } => queued(id),
            Command::SendQueuedNow => !snapshot.queued_messages.is_empty(),
            Command::StopSubagent { id } => {
                let mut live = snapshot.subagents.iter().filter(|child| child.is_live());
                live.any(|child| child.id == *id)
            }
            Command::StopScheduled(stop) => {
                stop.scheduled(&snapshot.schedule, chat::now_ms().unwrap_or_default())
            }
            // The sign-in it was for says itself whether it still stands.
            Command::ResumeAfterLogin { .. } => !unknown,
            _ => true,
        };
        if !applies {
            return Verdict::Moot;
        }
        let keyed = self.message().is_some();
        if keyed && let Some(message) = self.outgoing.as_mut().or(self.carried.as_mut()) {
            let shown = message.shown_in(snapshot, items);
            // Only a provider that ran on numbers its messages as before. Any
            // other can show an older one that reads the same.
            let has_it = unknown
                && (message.arrived
                    || (shown && provider_ran_on)
                    || message.found_in(snapshot, items));
            message.arrived = has_it;
            let lost = unknown && !has_it && !provider_ran_on;
            message.echoed = has_it || (unknown && shown && !lost);
            return if has_it {
                Verdict::Done
            } else if lost {
                Verdict::Lost
            } else {
                Verdict::Again
            };
        }
        match command {
            Command::Prompt { .. }
            | Command::Slash { .. }
            | Command::Compact
            | Command::StartQueued { .. }
            | Command::SendQueuedNow
            | Command::Branch { .. }
            | Command::RunScheduled { .. }
            | Command::RunMissed(_)
                if unknown =>
            {
                Verdict::Untold
            }
            _ => Verdict::Again,
        }
    }

    /// What becomes of a change to the permissions in a chat that is in `mode`
    /// by the time it goes again. Another window can have changed them.
    fn change_verdict(&self, mode: Option<&str>) -> Verdict {
        match mode {
            _ if !self.only_edits => Verdict::Again,
            Some(EDITING_MODE) => Verdict::Moot,
            Some(mode) if chat::permission_mode::codex_only_adds_edits(mode, EDITING_MODE) => {
                Verdict::Again
            }
            _ => Verdict::Unfit,
        }
    }

    /// Whether the turn this Stop was given for still runs, or is still to
    /// come. Has it name what the chat shows now, so that it stops no later
    /// turn.
    fn still_stops(
        &mut self,
        snapshot: &Snapshot,
        provider_ran_on: bool,
        opener: Option<Verdict>,
    ) -> bool {
        self.saw = None;
        if !provider_ran_on {
            // The turn ended with its provider, unless it is still to start.
            return opener == Some(Verdict::Again);
        }
        let awaited = self.held || opener.is_some();
        match snapshot.turn_generation.checked_sub(self.turns) {
            Some(0) if awaited => opener.is_some() || snapshot.busy,
            Some(begun) if snapshot.busy && begun == u64::from(awaited) => {
                self.saw = Some(snapshot.generation);
                true
            }
            _ => false,
        }
    }
}

impl Commands {
    fn sent(&self) -> impl Iterator<Item = &PendingCommand> {
        self.in_flight.iter().chain(&self.ahead)
    }

    /// Whether something that went is waiting to go again.
    pub(in crate::app::chat_ui) fn has_put_off(&self) -> bool {
        self.sent().any(PendingCommand::is_put_off)
    }

    /// Whether something that went has yet to be answered, or to be put off.
    pub(in crate::app::chat_ui) fn awaits_outcome(&self) -> bool {
        self.sent().any(|pending| !pending.is_put_off())
    }

    /// Whether everything here waits for the provider of a chat attached again
    /// to take commands.
    pub(in crate::app::chat_ui) fn awaits_chat(&self) -> bool {
        self.back.is_some()
    }

    /// The chat is attached again, over another connection. What went over the
    /// last one goes again, with what waited behind it, once the chat takes it.
    pub(in crate::app::chat_ui) fn chat_is_back(&mut self, provider_ran_on: bool) {
        // The conversation as it now is shows what it accepted.
        self.settling.clear();
        self.turn_after = None;
        self.waiting.retain(|(pending, _)| !pending.reads_history());
        for sent in [&mut self.in_flight, &mut self.ahead] {
            if sent.as_ref().is_some_and(PendingCommand::reads_history) {
                *sent = None;
            }
            let Some(pending) = sent else { continue };
            pending.attempts.turned_away = None;
            // Its answer, still on its way here, goes by the chat's last target.
            if !pending.is_put_off() {
                pending.attempts.put_off(CommandFailure {
                    failure: chat::failure::delivery::LOST_DELIVERY_OUTCOME.into(),
                    fate: Fate::Unknown,
                });
            }
            for message in pending.outgoing.iter_mut().chain(&mut pending.carried) {
                message.sent = SentFrom::EarlierConnection;
            }
        }
        let provider_ran_on =
            provider_ran_on && self.back.is_none_or(|before| before.provider_ran_on);
        self.back = (!self.is_idle()).then_some(Back { provider_ran_on });
    }

    /// Takes out what doesn't go again by what `snapshot`, of the chat that is
    /// back, shows. `items` says whether it carries its transcript.
    fn sort_out(&mut self, snapshot: &Snapshot, items: bool) -> Vec<LetGo> {
        let provider_ran_on = self.back.is_none_or(|back| back.provider_ran_on);
        let mut let_go = Vec::new();
        let mut opener = None;
        // With what goes again before the one looked at.
        let mut mode = snapshot.permission_mode_ahead().map(str::to_owned);
        let mut verdict = |pending: &mut PendingCommand, command: &Command| {
            let awaited =
                opener.and_then(|(verdict, turns)| (turns == pending.turns).then_some(verdict));
            let mut verdict = pending.verdict(command, snapshot, items, provider_ran_on, awaited);
            if let Command::SetPermissionMode { mode: chosen } = command {
                verdict = pending.change_verdict(mode.as_deref());
                if verdict == Verdict::Again {
                    mode = Some(chosen.clone());
                }
            }
            if let Some(message) = pending.message().filter(|sent| sent.in_transcript()) {
                opener = Some((verdict, message.turns));
            }
            verdict
        };
        for sent in [&mut self.in_flight, &mut self.ahead] {
            let Some(pending) = sent.as_mut().filter(|pending| pending.is_put_off()) else {
                continue;
            };
            let Some(command) = pending.went.clone() else {
                continue;
            };
            match verdict(pending, &command) {
                Verdict::Again => {}
                Verdict::Done => {
                    pending.attempts.put_off = None;
                    let_go.push(LetGo::Done(pending.id));
                }
                Verdict::Moot => let_go.extend(sent.take().map(LetGo::Moot)),
                Verdict::Unfit => {
                    *sent = None;
                    let_go.push(LetGo::Unfit);
                }
                Verdict::Lost => let_go.extend(sent.take().map(LetGo::Lost)),
                Verdict::Untold => {
                    *sent = None;
                    let_go.push(LetGo::Untold(command));
                }
            }
        }
        if self.back.is_some() {
            for (mut pending, command) in std::mem::take(&mut self.waiting) {
                match verdict(&mut pending, &command) {
                    Verdict::Moot => {
                        let_go.push(LetGo::Moot(pending));
                        continue;
                    }
                    Verdict::Unfit => {
                        let_go.push(LetGo::Unfit);
                        continue;
                    }
                    Verdict::Lost => {
                        let_go.push(LetGo::Lost(pending));
                        continue;
                    }
                    // It went before, and was in line to go again.
                    Verdict::Done => let_go.push(LetGo::Done(pending.id)),
                    Verdict::Untold => {
                        let_go.push(LetGo::Untold(command));
                        continue;
                    }
                    Verdict::Again => {}
                }
                self.waiting.push_back((pending, command));
            }
        }
        let_go
    }

    /// Puts what went back in line, where it was before it went.
    fn line_up_again(&mut self) {
        self.back = None;
        for sent in [&mut self.in_flight, &mut self.ahead] {
            let Some(mut pending) = sent.take_if(|pending| pending.is_put_off()) else {
                continue;
            };
            let Some(command) = pending.went.take() else {
                continue;
            };
            pending.attempts.put_off = None;
            pending.attempts.repeated = true;
            self.waiting.push_back((pending, command));
        }
        self.waiting
            .make_contiguous()
            .sort_by_key(|(pending, _)| pending.id);
    }

    /// Nothing goes again any more. Returns what was put off, still in place,
    /// by ID, with what went and what it came to.
    fn give_up(&mut self) -> Vec<(u64, Command, CommandFailure)> {
        self.back = None;
        [&mut self.in_flight, &mut self.ahead]
            .into_iter()
            .flatten()
            .filter_map(|pending| {
                let failure = pending.attempts.put_off.take()?;
                pending.attempts.given_up = true;
                let failure = pending.ends_with(failure);
                Some((pending.id, pending.went.clone()?, failure))
            })
            .collect()
    }
}

impl Cagents {
    /// Puts off command `id` of `target`, which came to nothing with
    /// `failure`, where it is to go again. Otherwise says what it ends with.
    pub(in crate::app::chat_ui) fn put_off(
        &mut self,
        target: Target,
        id: u64,
        failure: CommandFailure,
    ) -> Result<Task<Message>, CommandFailure> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Err(failure);
        };
        let Some(connected) = runtime.handle().map(|handle| handle.is_connected()) else {
            return Err(failure);
        };
        // The end of the connection can be heard of only after this. It then
        // decides whether the chat is coming back.
        let coming_back =
            runtime.reconnects_quietly() || (!runtime.disconnected && runtime.reopening.is_none());
        let Some(pending) = [&mut runtime.commands.in_flight, &mut runtime.commands.ahead]
            .into_iter()
            .flatten()
            .find(|pending| pending.id == id)
        else {
            return Err(failure);
        };
        let mut goes_again = failure.fate != Fate::Settled
            && coming_back
            && !pending.attempts.given_up
            && !pending.reads_history();
        if goes_again && connected {
            let since = pending
                .attempts
                .turned_away
                .get_or_insert_with(Instant::now);
            goes_again = failure.fate == Fate::NotTaken && since.elapsed() < UNMENTIONED;
        }
        if !goes_again {
            return Err(pending.ends_with(failure));
        }
        pending.attempts.put_off(failure);
        // The window can go before the chat is back.
        if pending.message().is_some() {
            self.persist();
        }
        Ok(if connected {
            cosmic::task::future(async move {
                tokio::time::sleep(TURNED_AWAY_WAIT).await;
                Message::ChatUi(Action::CommandsDue(target))
            })
        } else {
            Task::none()
        })
    }

    /// Whether `target`'s chat, still connected, turned something away that is
    /// due to go again.
    pub(in crate::app::chat_ui) fn chat_turned_away(&self, target: Target) -> bool {
        !self.chat_start_pending(target.card)
            && self.chat_runtime(target).is_some_and(|runtime| {
                runtime.connected()
                    && runtime.commands.has_put_off()
                    && !runtime.commands.awaits_chat()
            })
    }

    /// Has what was put off go again, now that `target`'s chat takes commands,
    /// and `meanwhile`, given while it was away, after it.
    pub(in crate::app::chat_ui) fn go_again(
        &mut self,
        target: Target,
        mut meanwhile: Option<IdleResumeAction>,
    ) -> Task<Message> {
        let sorted = self.sort_out_put_off(target, &mut meanwhile);
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return sorted;
        };
        if !runtime.commands.is_idle() && runtime.silently_parked() {
            // Its provider rests. Started again, it takes them all.
            let wake = self.handle_chat_ui(Action::Reconnect(target));
            let given_up = if self.chat_start_pending(target.card) {
                Task::none()
            } else {
                self.give_up_put_off(target)
            };
            if let Some(pending) = meanwhile {
                self.run_once_started(target, pending, true);
            }
            return Task::batch([sorted, wake, given_up]);
        }
        if runtime.commands.iter().any(PendingCommand::forks) {
            runtime.fork_seen = runtime.snapshot.forked.clone();
            runtime.fork_requested = true;
            runtime.copy_is_asked(false);
        }
        runtime.commands.line_up_again();
        let _ = runtime.present();
        let again = self.next_chat_command(target);
        let meanwhile = meanwhile.map_or_else(Task::none, |pending| {
            self.dispatch_idle_resume(target, pending)
        });
        Task::batch([sorted, again, meanwhile])
    }

    /// Lets go of what doesn't go again. Where that is a message that is
    /// [`Verdict::Lost`], none written after it goes by itself. Nor does any
    /// behind one that is [`Verdict::Unfit`], what waits in `meanwhile` for
    /// the chat's return included.
    fn sort_out_put_off(
        &mut self,
        target: Target,
        meanwhile: &mut Option<IdleResumeAction>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let snapshot = runtime.snapshot.clone();
        let items = runtime.presents();
        let mut tasks = Vec::new();
        let mut lost = false;
        let mut unfit = false;
        for let_go in runtime.commands.sort_out(&snapshot, items) {
            let Some(runtime) = self.chat_runtime_mut(target) else {
                break;
            };
            match let_go {
                LetGo::Done(id) => {
                    tasks.push(self.handle_chat_ui_inner(Action::CommandFinished(
                        target,
                        id,
                        Ok(()),
                    )));
                }
                LetGo::Moot(pending) => runtime.let_go_of_moot(pending),
                // The reader chose other permissions since, or the choice is
                // held here and looked at anew before it goes.
                LetGo::Unfit
                    if runtime.chosen_permission_mode() != snapshot.permission_mode_ahead() => {}
                LetGo::Unfit => unfit = true,
                // Its row says that it isn't confirmed, and offers a copy.
                LetGo::Lost(mut pending) => {
                    let message = pending.take_unsent().or_else(|| pending.carried.take());
                    if let Some(message) = message {
                        runtime.commands.keep_lost(message);
                    }
                    runtime.let_go_as_unconfirmed(&mut pending);
                    lost = true;
                }
                // The chat names the fork, which opens or already has.
                LetGo::Untold(Command::Branch { .. })
                    if snapshot.forked.is_some()
                        && (!runtime.fork_requested || runtime.names_new_fork()) => {}
                LetGo::Untold(command) => {
                    runtime.fork_requested = false;
                    runtime.going_back = None;
                    runtime.note_attempt(refused::untold(&command));
                }
            }
        }
        if lost {
            if let Some(runtime) = self.chat_runtime_mut(target)
                && runtime.return_written_after_lost()
            {
                runtime.note_attempt(EARLIER_UNCONFIRMED);
            }
            self.persist();
        }
        if unfit && let Some(runtime) = self.chat_runtime_mut(target) {
            // What was written since was to be answered with edits allowed,
            // also where it waited for the chat to come back.
            let mut unsent = runtime.take_back_waiting();
            let held = runtime.followups.len();
            runtime.take_back_lined_up(Vec::new());
            unsent |= runtime.followups.len() < held;
            unsent |= meanwhile
                .take_if(|pending| matches!(pending, IdleResumeAction::Submit { .. }))
                .is_some();
            runtime.prepare_local_prompt();
            runtime.note_attempt(if unsent {
                format!("{EDITS_NO_LONGER_FIT} Your message wasn't sent.")
            } else {
                EDITS_NO_LONGER_FIT.to_owned()
            });
            runtime.composer_notes.declined = unsent;
            if unsent {
                self.persist();
            }
        }
        Task::batch(tasks)
    }

    /// Ends what was put off as any command that fails, now that `target`'s
    /// chat isn't back in time, or not as it was. A draft whose first message
    /// had yet to go is one again.
    pub(in crate::app::chat_ui) fn give_up_put_off(&mut self, target: Target) -> Task<Message> {
        let starting = self.chat_start_pending(target.card);
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.queued.is_some() {
            if starting {
                // That start's answer looks again.
                return Task::none();
            }
            let received = runtime
                .handle()
                .is_some_and(|handle| handle.has_accepted_user_input());
            if !received && !runtime.commands.first_prompt_awaits_receipt() {
                self.reattach_forget(target.card);
                self.chat_ui.fresh_offers.remove(&target.card);
                let error = draft_start::NOT_CONNECTED_NOT_SENT.to_owned();
                return self.revert_chat_draft(target, Some(error));
            }
        }
        // What only waited behind the others is the reader's again at once.
        if runtime.disconnected && runtime.abandon_waiting_commands() {
            self.persist();
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.commands.is_idle() {
            return Task::none();
        }
        let mut tasks = Vec::new();
        for (id, command, failure) in runtime.commands.give_up() {
            let CommandFailure { failure, fate } = failure;
            let said = match (fate, &command) {
                (Fate::NotTaken, _) => refused::not_taken(&command),
                // Its row says that it isn't confirmed.
                (_, Command::Prompt { .. } | Command::Slash { .. }) => None,
                _ => Some(refused::untold(&command)),
            };
            let failure = said.map_or(failure, Into::into);
            tasks.push(self.handle_chat_ui_inner(Action::CommandFinished(
                target,
                id,
                Err(CommandFailure { failure, fate }),
            )));
        }
        tasks.push(self.next_chat_command(target));
        Task::batch(tasks)
    }
}

impl Runtime {
    /// Returns to the composer, in order, the messages that wait behind one
    /// that is [`Verdict::Lost`]. Whether there were any.
    fn return_written_after_lost(&mut self) -> bool {
        let withdrawn = self.commands.withdraw_blocked_prompts();
        let returned = !withdrawn.outgoing.is_empty() || !self.followups.is_empty();
        self.take_back_lined_up(withdrawn.outgoing);
        self.prepare_local_prompt();
        returned
    }

    /// Lets go of `pending`, which has nothing left to act on, without a word.
    /// What the reader typed for it stays theirs.
    fn let_go_of_moot(&mut self, mut pending: PendingCommand) {
        if pending.stops_turn() {
            self.followups_go = None;
            self.stopped_turn = None;
        }
        if let Some(plan) = &pending.request {
            self.answer_failed(&pending.asked, false);
            if let Some(changes) = pending.outgoing.take() {
                self.return_plan_changes(plan, changes);
                self.prepare_local_prompt();
            }
        }
    }
}

#[cfg(test)]
mod tests;
