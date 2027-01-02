//! A model, fast mode or permission mode chosen while a chat's agent isn't
//! here to take it.
//!
//! Choosing one starts nothing. The composer shows it at once, and it is set
//! before anything written here goes, once a message (or anything else) has
//! brought the chat back: [`Cagents::next_chat_command`], which every command
//! passes, sends no message while one is held. Where the agent refuses it, the
//! message stays unsent, as it was written to be answered with that choice.
//!
//! It is saved with the window, as the composer shows it. A window that opens
//! with one gives it up where the chat went on meanwhile, from the phone or
//! another window, or has other permissions: see
//! [`Runtime::leave_outrun_choices`].
use super::*;
use crate::model::ChatNextSetting;
pub(super) use crate::model::ChatSettingTerms as Terms;
use std::hash::{Hash, Hasher};

/// What was chosen, in the order it is set.
#[derive(Debug, Default)]
pub(super) struct HeldChoices {
    choices: Vec<HeldChoice>,
    /// The command that sets one of them now.
    going: Option<(u64, Command)>,
    /// Where the chat stood when an earlier window saved these, until this one
    /// has seen whether it went on since.
    saved_at: Option<SavedAt>,
}

/// What a window saves of a chat beside the settings held for it.
#[derive(Debug)]
pub(super) struct SavedAt {
    /// The person's last message there. `None` where that wasn't in view.
    pub(super) message: Option<String>,
    /// The permission mode it had.
    pub(super) mode: Option<String>,
}

#[derive(Debug)]
struct HeldChoice {
    command: Command,
    terms: Terms,
}

impl HeldChoice {
    /// Fills in what was left as the chat has it, which `snapshot` now tells.
    fn complete(&mut self, snapshot: &Snapshot) {
        let Command::SetModel { model, reasoning } = &mut self.command else {
            return;
        };
        match self.terms {
            Terms::KeepsEffort => {
                let chosen = snapshot.models.iter().find(|listed| listed.id == *model);
                reasoning.clone_from(&snapshot.reasoning);
                reasoning.take_if(|effort| {
                    chosen.is_none_or(|chosen| !chosen.reasoning.contains(effort))
                });
            }
            Terms::KeepsModel => {
                let has = ChosenModel::reported(snapshot).model(snapshot);
                let offers = |has: &&chat::Model| {
                    (reasoning.as_ref()).is_none_or(|effort| has.reasoning.contains(effort))
                };
                if let Some(has) = has.filter(offers) {
                    model.clone_from(&has.id);
                }
            }
            Terms::Plain | Terms::Remember | Terms::OnlyEdits => return,
        }
        self.terms = Terms::Plain;
    }
}

impl HeldChoices {
    pub(super) fn is_empty(&self) -> bool {
        self.choices.is_empty()
    }

    pub(super) fn to_save(&self) -> Vec<ChatNextSetting> {
        self.choices
            .iter()
            .map(|held| ChatNextSetting {
                command: held.command.clone(),
                terms: held.terms,
            })
            .collect()
    }

    pub(super) fn saved_at(&self) -> Option<&SavedAt> {
        self.saved_at.as_ref()
    }

    /// Holds what an earlier window, or the chat's last runtime, saved with
    /// the chat `at` that point. What new chats start in can have been chosen
    /// anew since, so that stays.
    pub(super) fn restore(&mut self, saved: Vec<ChatNextSetting>, at: SavedAt) {
        for ChatNextSetting { command, terms } in saved {
            if matches!(
                command,
                Command::SetModel { .. }
                    | Command::SetFastMode { .. }
                    | Command::SetPermissionMode { .. }
            ) {
                let terms = match terms {
                    Terms::Remember => Terms::Plain,
                    terms => terms,
                };
                self.hold(command, terms);
            }
        }
        let looks = at.message.is_some() || self.permission_mode().is_some();
        self.saved_at = Some(at).filter(|_| looks && !self.is_empty());
    }

    /// Tells `mark` what [`Self::to_save`] says.
    pub(super) fn mark(&self, mark: &mut impl Hasher) {
        self.model().hash(mark);
        self.permission_mode().hash(mark);
        self.fast_mode().hash(mark);
        for held in &self.choices {
            (std::mem::discriminant(&held.command), held.terms).hash(mark);
        }
    }

    /// The setting being changed now.
    #[cfg(test)]
    pub(super) fn being_set(&self) -> Option<&Command> {
        self.going.as_ref().map(|(_, command)| command)
    }

    fn model(&self) -> Option<(&str, Option<&str>)> {
        self.choices.iter().find_map(|held| match &held.command {
            Command::SetModel { model, reasoning } => Some((model.as_str(), reasoning.as_deref())),
            _ => None,
        })
    }

    /// Whether an effort was chosen, rather than only a model.
    pub(super) fn names_effort(&self) -> bool {
        self.sets_model_unless(Terms::KeepsEffort)
    }

    /// Whether a model was chosen, rather than only an effort.
    pub(super) fn names_model(&self) -> bool {
        self.sets_model_unless(Terms::KeepsModel)
    }

    fn sets_model_unless(&self, terms: Terms) -> bool {
        self.choices
            .iter()
            .any(|held| matches!(held.command, Command::SetModel { .. }) && held.terms != terms)
    }

    fn permission_mode(&self) -> Option<&str> {
        self.choices.iter().find_map(|held| match &held.command {
            Command::SetPermissionMode { mode } => Some(mode.as_str()),
            _ => None,
        })
    }

    fn fast_mode(&self) -> Option<bool> {
        self.choices.iter().find_map(|held| match &held.command {
            Command::SetFastMode { enabled } => Some(*enabled),
            _ => None,
        })
    }

    /// Holds `command`, in place of another choice of the same setting.
    fn hold(&mut self, command: Command, terms: Terms) {
        let setting = std::mem::discriminant(&command);
        self.choices
            .retain(|held| std::mem::discriminant(&held.command) != setting);
        self.choices.push(HeldChoice { command, terms });
    }

    /// Lets go of `command`. Whether it was still chosen, rather than another
    /// in its place.
    fn drop_choice(&mut self, command: &Command) -> bool {
        let before = self.choices.len();
        self.choices.retain(|held| held.command != *command);
        self.choices.len() != before
    }
}

impl Runtime {
    /// The model and effort held here for the chat's return.
    pub(super) fn held_model(&self) -> Option<(&str, Option<&str>)> {
        self.held_choices.model()
    }

    /// The permission mode held here for the chat's return.
    pub(super) fn held_permission_mode(&self) -> Option<&str> {
        self.held_choices.permission_mode()
    }

    /// Whether fast mode is on, as the reader last set it.
    pub(super) fn fast_mode_on(&self) -> bool {
        self.held_choices.fast_mode().unwrap_or_else(|| {
            self.snapshot
                .fast_mode
                .as_ref()
                .is_some_and(chat::FastMode::enabled)
        })
    }

    /// Whether a setting chosen now waits for the chat to come back.
    pub(super) fn holds_choices(&self) -> bool {
        !self.is_draft()
            && !self.closed_elsewhere
            && self.queued.is_none()
            && (!self.held_choices.choices.is_empty()
                || ((self.disconnected || self.provider_stopped()) && self.returns_on_send()))
    }

    /// Whether the chat already has what `command` sets, and nothing on its
    /// way there changes that.
    fn has_choice(&self, command: &Command) -> bool {
        // What is saved of its settings can be older than they are.
        if self.commands.sets_as(command) || self.settings_unheard() {
            return false;
        }
        let snapshot = &self.snapshot;
        match command {
            Command::SetModel { model, reasoning } => {
                snapshot.selected_model.as_ref() == Some(model) && &snapshot.reasoning == reasoning
            }
            Command::SetPermissionMode { mode } => {
                snapshot.permission_mode_ahead() == Some(mode.as_str())
            }
            Command::SetFastMode { enabled } => snapshot
                .fast_mode
                .as_ref()
                .is_some_and(|mode| mode.enabled() == *enabled),
            _ => false,
        }
    }

    /// Gives up the settings an earlier window saved for the next message once
    /// `snapshot` shows that one went without them, from the phone or another
    /// window. The person may have chosen others there, and where the agent
    /// still runs these would be set at once, with nothing sent from here.
    /// Permissions that allow more are given up as well unless the chat still
    /// has those they were chosen over, as they can be changed elsewhere
    /// without a message. What is already on its way here was sent with these
    /// in view.
    pub(super) fn leave_outrun_choices(&mut self, snapshot: &Snapshot) {
        let Some(saved) = self.held_choices.saved_at() else {
            return;
        };
        let sent_here = self.idle_resume.is_some()
            || self.commands.outgoing().next().is_some()
            || (!self.followups_stopped && self.going_followups().next().is_some());
        let gives_up = if sent_here {
            None
        } else {
            match self.outran_choices(saved, snapshot) {
                Some(Ok(())) => None,
                Some(Err(why)) => Some(why),
                None => return,
            }
        };
        self.held_choices.saved_at = None;
        if let Some(why) = gives_up
            && !self.held_choices.is_empty()
            && self.held_choices.going.is_none()
        {
            self.held_choices = HeldChoices::default();
            self.note_waiting_message(why);
        }
    }

    /// `Err` says why the settings held here, [`saved`](SavedAt) by an earlier
    /// window, are given up, by what `snapshot` shows. `None` until it tells.
    fn outran_choices(
        &self,
        saved: &SavedAt,
        snapshot: &Snapshot,
    ) -> Option<Result<(), &'static str>> {
        use crate::agent_execution::permission::allows_no_more;
        let wrote = match saved.message.as_deref() {
            Some(last) => went_on_since(snapshot, last),
            None => Some(false),
        };
        if wrote == Some(true) {
            return Some(Err(OUTRUN));
        }
        if let Some(chosen) = self.held_choices.permission_mode() {
            // Before that, it can show the mode it was launched with.
            if !snapshot.ready {
                return None;
            }
            let provider = self.session.launch.provider;
            let now = snapshot.permission_mode_ahead();
            let widens = now.is_none_or(|now| !allows_no_more(provider, now, chosen));
            let chosen_over_it = saved.message.is_some()
                && now.zip(saved.mode.as_deref()).is_some_and(|(now, then)| {
                    chat::permission_mode::same_mode(provider, now, then)
                });
            if widens && !chosen_over_it {
                return Some(Err(OTHER_PERMISSIONS));
            }
        }
        wrote.map(|_| Ok(()))
    }
}

const OUTRUN: &str = "This chat went on without the settings you chose for your next message, so it keeps those it has. Choose again if you still want them.";
/// The same where only the permissions tell, or nothing does.
const OTHER_PERMISSIONS: &str = "This chat's permissions may have changed since you chose settings for your next message, so it keeps those it has. Choose again if you still want them.";

/// Whether the person wrote in the conversation `snapshot` shows after their
/// message `last`. `None` while its latest messages aren't in view.
fn went_on_since(snapshot: &Snapshot, last: &str) -> Option<bool> {
    if snapshot.history_loading || snapshot.has_later {
        return None;
    }
    let last = own_messages::stored_id(last);
    let mut messages = user_messages(snapshot).map(|(id, _)| own_messages::stored_id(id));
    if messages.next_back()? == last {
        return Some(false);
    }
    // With all of it in view and `last` nowhere, its provider names messages
    // anew, which says nothing.
    Some(snapshot.has_earlier || messages.any(|id| id == last))
}

impl Cagents {
    /// Keeps the setting `command` chooses until the chat is back, or sets it
    /// now where it is.
    pub(super) fn hold_choice(
        &mut self,
        target: Target,
        command: Command,
        terms: Terms,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        // What an earlier window saved shows beside what is chosen now.
        runtime.held_choices.saved_at = None;
        if runtime.has_choice(&command) && runtime.held_choices.going.is_none() {
            // Chosen back to what the chat has.
            let setting = std::mem::discriminant(&command);
            runtime
                .held_choices
                .choices
                .retain(|held| std::mem::discriminant(&held.command) != setting);
        } else {
            runtime.held_choices.hold(command, terms);
        }
        let set = self.apply_held_choice(target).unwrap_or_else(Task::none);
        Task::batch([set, self.save_durable_snapshot_soon()])
    }

    /// Whether what waits to go to `target` has to wait on for a choice held
    /// there, and what sets that one meanwhile. Nothing the agent would work
    /// on goes under another choice than the reader sees.
    pub(super) fn held_choice_gates(&mut self, target: Target) -> Option<Task<Message>> {
        let runtime = self.chat_runtime_mut(target)?;
        if runtime.held_choices.is_empty() || !runtime.commands.works_next() {
            return None;
        }
        if let Some((id, _)) = &runtime.held_choices.going
            && runtime.commands.iter().any(|pending| pending.id == *id)
        {
            // It goes next, or is there already.
            runtime.commands.put_before_work(*id);
            return None;
        }
        if !runtime.connected() {
            // They go together once the chat is back.
            return Some(Task::none());
        }
        if runtime.provider_stopped() {
            let provider = runtime.session.launch.provider.label();
            self.held_choice_refused(target, format!("{provider} stopped."));
            return None;
        }
        self.apply_held_choice(target)
    }

    /// Sets the next of `target`'s held choices, which go before anything
    /// written here does. `None` where there is none to wait for.
    pub(super) fn apply_held_choice(&mut self, target: Target) -> Option<Task<Message>> {
        loop {
            let runtime = self.chat_runtime_mut(target)?;
            if !runtime.connected() || runtime.provider_stopped() {
                return None;
            }
            if let Some((id, _)) = &runtime.held_choices.going
                && runtime.commands.iter().any(|pending| pending.id == *id)
            {
                return Some(Task::none());
            }
            runtime.held_choices.going = None;
            let held = runtime.held_choices.choices.first_mut()?;
            if !runtime.snapshot.ready {
                // The agent's first report that it is ready comes back here.
                return Some(Task::none());
            }
            held.complete(&runtime.snapshot);
            let (command, terms) = (held.command.clone(), held.terms);
            runtime.commands.supersede(&command);
            if runtime.has_choice(&command) {
                runtime.held_choices.drop_choice(&command);
                continue;
            }
            if terms == Terms::OnlyEdits {
                let held = std::mem::take(&mut runtime.held_choices.choices);
                let offered = runtime.offers_edits();
                runtime.held_choices.choices = held;
                if !offered {
                    runtime.held_choices.drop_choice(&command);
                    self.held_choice_refused(
                        target,
                        "Allow edits no longer fits this chat's permissions.".into(),
                    );
                    continue;
                }
            }
            if let Command::SetPermissionMode { mode } = &command {
                runtime.mode_to_remember = (terms == Terms::Remember).then(|| mode.clone());
            }
            // Named before it is lined up, which may send it.
            runtime.held_choices.going =
                Some((runtime.next_command.wrapping_add(1), command.clone()));
            let sent = self.enqueue_chat_command(
                target,
                command.clone(),
                Carrying::Nothing,
                None,
                LatestReader::Follow,
            );
            if sent.is_some() {
                return sent;
            }
            let runtime = self.chat_runtime_mut(target)?;
            runtime.held_choices.going = None;
            runtime.mode_to_remember = None;
            runtime.held_choices.drop_choice(&command);
            let what = setting_name(&command);
            self.held_choice_refused(target, format!("Couldn't change {what}."));
        }
    }

    /// Carries on once the agent has answered the command `id`, where that set
    /// a held choice. `Err` gives the answer back where it didn't.
    pub(super) fn held_choice_finished(
        &mut self,
        target: Target,
        id: u64,
        result: Result<(), String>,
    ) -> Result<Task<Message>, Result<(), String>> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Err(result);
        };
        let Some((_, command)) = runtime
            .held_choices
            .going
            .take_if(|(going, _)| *going == id)
        else {
            return Err(result);
        };
        let Err(error) = result else {
            runtime.held_choices.drop_choice(&command);
            // Those waiting go after the last of them.
            if runtime.held_choices.choices.is_empty() {
                runtime.followups_connected();
            }
            let settled = self.handle_chat_ui_inner(Action::CommandFinished(target, id, Ok(())));
            return Ok(Task::batch([settled, self.run_waiting_action(target)]));
        };
        let _ = runtime.commands.finish(id);
        runtime.mode_to_remember = None;
        // Otherwise it goes when the chat is back again.
        if runtime.connected() && runtime.held_choices.drop_choice(&command) {
            let refused = runtime.setting_refused(setting_name(&command), &error);
            self.held_choice_refused(target, refused);
        }
        let next = self.apply_held_choice(target);
        Ok(Task::batch([
            next.unwrap_or_else(|| self.run_waiting_action(target)),
            self.next_chat_command(target),
        ]))
    }

    /// Leaves what was written for the chat unsent, as `why` says of a choice
    /// it was to be answered with.
    fn held_choice_refused(&mut self, target: Target, why: String) {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return;
        };
        let mut unsent = runtime.take_back_waiting();
        unsent |= runtime.return_unconnected_followups();
        if runtime.going_followups().next().is_some() {
            runtime.followups_stopped = true;
            unsent = true;
        }
        let waited = runtime.idle_resume.take_if(|(_, pending)| {
            !matches!(pending, IdleResumeAction::Command(command) if !commands::works(command))
        });
        let undone = match waited {
            Some((_, IdleResumeAction::Submit { .. })) => {
                unsent = true;
                None
            }
            Some((_, pending)) => pending.undone(),
            None => None,
        };
        runtime.note_attempt(match undone {
            _ if unsent => format!("{why} Your message wasn't sent."),
            Some(undone) => format!("{}, so {undone}.", why.trim_end_matches('.')),
            None => why,
        });
        runtime.composer_notes.declined = unsent;
        let _ = runtime.present();
    }

    /// Runs what waited for the chat to come back, now that its settings are
    /// what the reader chose.
    fn run_waiting_action(&mut self, target: Target) -> Task<Message> {
        self.chat_runtime_mut(target)
            .filter(|runtime| {
                runtime.connected() && runtime.snapshot.ready && !runtime.provider_stopped()
            })
            .and_then(|runtime| runtime.take_idle_resume(target))
            .map_or_else(Task::none, |pending| {
                self.dispatch_idle_resume(target, pending)
            })
    }
}

/// What `command` changes, as a note about it says.
fn setting_name(command: &Command) -> &'static str {
    match command {
        Command::SetPermissionMode { .. } => "the permissions",
        Command::SetFastMode { .. } => "fast mode",
        _ => "the model",
    }
}
