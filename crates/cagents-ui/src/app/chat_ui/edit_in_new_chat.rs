//! Changing a message sent earlier: a new chat holds what came before it, with
//! the message in its composer. The conversation it was sent in stays as it is.

use super::*;
use cagents_ui_composer::history::{self, Prompt};
use std::time::{Duration, Instant};

const NOT_WHOLE: &str = "This chat no longer has all of that message, so it can't be edited. Copy it into a new chat instead.";
const UNSETTLED: &str =
    "Wait for Claude Code to finish and for queued messages to send, then edit this message.";
const UNREADY: &str = "This chat isn't ready yet. Edit this message once it is.";
const COPYING: &str = "Starting a new chat from before this message…";
const STARTING: &str = "A new chat is already starting from this one.";
const NO_CHAT: &str = "A new chat can't start from this one, so this message can't be edited.";
/// What the copy's name ends with, once however often it is copied.
const EDITED: &str = " (edited)";
/// Said when the daemon went before it could tell.
const UNANSWERED: &str =
    "cagents couldn't tell whether the new chat started. If it did, it is under Resume chat.";
/// The same for a first message, which nothing is copied for.
const FIRST_UNANSWERED: &str =
    "cagents couldn't check this chat's permission mode, so no new chat was started. Try again.";
/// Longer than the daemon is given to answer.
const PATIENCE: Duration = Duration::from_secs(80);

/// The message that a new chat takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum Edited {
    /// The one that began the conversation. Nothing came before it, so the
    /// chat that takes it is a new one.
    First,
    /// The one that begins with `item`. Its chat, called `name`, holds what
    /// came before.
    Before { item: String, name: String },
}

impl Runtime {
    /// The provider is asked for a chat from before an edited message, which
    /// the composer says until the chat opens or fails.
    fn note_copy_asked(&mut self) {
        self.branch_picker = false;
        self.going_back = None;
        self.copy_asked = Some(Instant::now());
        self.note_while(composer_note::Cause::StartingEdited, COPYING);
    }

    /// Gives up on the chat for an edited message, whose answer is addressed to
    /// a connection that is gone.
    pub(super) fn lose_edit(&mut self) {
        if self.awaits_edited() {
            self.copy_asked = None;
            self.note_attempt(UNANSWERED);
        }
    }

    /// Whether a chat was asked for that takes an edited message, and the
    /// answer has yet to be taken.
    pub(super) fn awaits_edited(&self) -> bool {
        self.copy_asked.is_some()
    }

    /// Whether the conversation is waking to be asked for that chat.
    pub(super) fn wakes_to_edit(&self) -> bool {
        matches!(&self.idle_resume, Some((_, IdleResumeAction::Edit(_))))
    }

    /// What to wait for before a message can be edited in a new chat.
    fn edit_waits_for(&self) -> &'static str {
        if self.turn_under_way() || !self.commands.is_idle() {
            UNSETTLED
        } else {
            UNREADY
        }
    }

    /// Whether the chat for an edited message is still being started. Only the
    /// daemon's answer opens it, since that alone says in which permission
    /// mode. The conversation can name the copy before, which opens nothing.
    pub(super) fn starting_edited(&self) -> bool {
        self.connected()
            && self
                .copy_asked
                .is_some_and(|asked| asked.elapsed() < PATIENCE)
    }

    /// The chat that opens the conversation `id`, a copy of this one, as this
    /// one was launched.
    pub(super) fn copy_named(&self, id: &str) -> Option<chat::Session> {
        let mut copy = self.session.clone();
        copy.reset_owned_codex_listener();
        copy.id = TerminalId::new();
        copy.proof = None;
        copy.terminal = None;
        copy.launch.session_id = Some(id.into());
        copy.launch.recipe = copy.launch.terminal_recipe()?;
        Some(copy)
    }

    /// The same for one that takes an edited message, on the model and effort
    /// chosen here since the launch and in the permission `mode` that the
    /// daemon answered. `None` where it can't be launched in that.
    fn edited_copy(&self, id: &str, mode: &str) -> Option<chat::Session> {
        let mut copy = self.copy_named(id)?;
        let recipe = &mut copy.launch.recipe;
        if let Some(model) = &self.snapshot.selected_model {
            let effort = self.snapshot.reasoning.as_deref();
            chat::apply_claude_model(recipe, model, effort);
        }
        chat::apply_claude_permission_mode(recipe, mode).then_some(copy)
    }

    /// Whether the reader's message `item` offers to be edited in a new chat.
    /// It stays offered while the conversation is at work: a press then says
    /// what to wait for.
    pub(super) fn offers_edit(&self, item: &chat::Item) -> bool {
        self.edits_messages()
            && item.reader_message()
            && matches!(item.content, ItemContent::Text { .. })
            // One that joined a turn already at work has no point before it
            // to go back to.
            && !item.steered()
    }

    /// Whether this conversation's messages offer that at all.
    pub(super) fn edits_messages(&self) -> bool {
        self.session.launch.provider == Provider::Claude
            && self.handle().is_some_and(|handle| handle.branches_before())
            && self.selected_subagent.is_none()
            && self.snapshot.read_only_reason.is_none()
            && (!self.snapshot.exited || self.can_send_after_idle_resume())
    }

    /// The whole of the reader's message that `row` shows, with the ID of its
    /// first item and whether it began the conversation. `None` when the
    /// conversation no longer has all of it.
    fn message_at(&self, row: &RowTarget) -> Option<(String, Prompt, bool)> {
        let items = &self.snapshot.items;
        let provider = self.session.launch.provider;
        let shown = self.action_item(row)?;
        let at = items.iter().position(|item| Arc::ptr_eq(item, shown))?;
        let together = |earlier: usize| {
            items.get(earlier + 1).is_some_and(|later| {
                items[earlier].reader_message()
                    && later.reader_message()
                    && history::one_message(provider, &items[earlier], later)
            })
        };
        let first = (0..at)
            .rev()
            .take_while(|&earlier| together(earlier))
            .last();
        let first = first.unwrap_or(at);
        let last = (at..items.len()).find(|&index| !together(index))?;
        let prompt = history::last_sent(provider, &items[first..=last])?;
        // The provider's own copy of an image goes with this chat.
        if prompt
            .attachments
            .iter()
            .any(|attachment| chat::is_cached_inline_image(&attachment.path))
        {
            return None;
        }
        let began = !self.snapshot.has_earlier
            && !items[..first]
                .iter()
                .any(|item| matches!(item.role, chat::Role::User | chat::Role::Assistant));
        Some((items[first].id.clone(), prompt, began))
    }
}

impl Cagents {
    pub(super) fn edit_in_new_chat(&mut self, target: Target, row: &RowTarget) -> Task<Message> {
        let card = target.card;
        let Some(runtime) = self
            .chat_runtime(target)
            .filter(|runtime| runtime.edits_messages())
        else {
            return Task::none();
        };
        let Some((item, prompt, began)) = runtime.message_at(row) else {
            self.say_in_chat(card, NOT_WHOLE);
            return Task::none();
        };
        if self.edit_under_way(target) {
            return Task::none();
        }
        if self.chat_edit_target(card) != Some(target) {
            return self.refuse_edit(target);
        }
        let edited = if began {
            Edited::First
        } else {
            Edited::Before {
                item,
                name: self.edited_name(card, &prompt),
            }
        };
        self.chat_ui.editing.insert(card, prompt);
        self.ask_edited(target, edited)
    }

    /// Says so while a chat is being started for an edited message, or waits
    /// for this one to wake: there is one at a time.
    pub(super) fn edit_under_way(&mut self, target: Target) -> bool {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return false;
        };
        if runtime.starting_edited() {
            runtime.note_while(composer_note::Cause::StartingEdited, STARTING);
            return true;
        }
        let wakes = runtime.wakes_to_edit();
        if wakes {
            self.say_in_chat(target.card, STARTING);
        }
        wakes
    }

    /// Asks for the chat that takes the `edited` message, waking this one first
    /// where that is needed. The daemon is asked about the first message too:
    /// only it knows whether this chat has the permission mode it is to have.
    pub(super) fn ask_edited(&mut self, target: Target, edited: Edited) -> Task<Message> {
        // A chat woken for it may have started work at once.
        if self.chat_edit_target(target.card) != Some(target) {
            return self.refuse_edit(target);
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.close_footer_menus();
        if runtime.can_send_after_idle_resume() {
            return self.wake_parked_chat(target, IdleResumeAction::Edit(edited));
        }
        let Some(handle) = runtime
            .handle()
            .filter(|handle| handle.branches_before())
            .cloned()
        else {
            self.chat_ui.editing.remove(&target.card);
            self.say_in_chat(target.card, NO_CHAT);
            return Task::none();
        };
        runtime.note_copy_asked();
        cosmic::task::future(async move {
            let outcome = tokio::task::spawn_blocking(move || match edited {
                Edited::First => match handle.branch_first() {
                    chat::BranchedBefore::Unanswered => {
                        chat::BranchedBefore::Refused(FIRST_UNANSWERED.into())
                    }
                    outcome => outcome,
                },
                Edited::Before { item, name } => handle.branch_before(item, name),
            })
            .await
            .unwrap_or(chat::BranchedBefore::Unanswered);
            Message::ChatUi(Action::EditedAnswered(target, outcome))
        })
    }

    /// Opens the chat for an edited message in the permission mode the daemon
    /// answered, or says why none opens.
    pub(super) fn edited_answered(
        &mut self,
        target: Target,
        outcome: chat::BranchedBefore,
    ) -> Task<Message> {
        let answer = match outcome {
            chat::BranchedBefore::Made { chat, mode } => Ok((Some(chat), mode)),
            chat::BranchedBefore::New(mode) => Ok((None, mode)),
            chat::BranchedBefore::Refused(reason) => Err(reason),
            chat::BranchedBefore::Unanswered => Err(UNANSWERED.into()),
        };
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.copy_asked.take().is_none() {
            return Task::none();
        }
        // One chosen here since the daemon looked may yet be refused.
        let changing = runtime.commands.chosen_permission_mode();
        let answer = answer.and_then(|(copy, mode)| match changing {
            Some(chosen) if chosen != mode => Err(UNREADY.into()),
            _ => Ok((copy, mode)),
        });
        let opens = match answer {
            Ok((None, mode)) => {
                let prompt = self.chat_ui.editing.remove(&target.card);
                return prompt.map_or_else(Task::none, |prompt| {
                    self.edit_first_message(target, prompt, &mode)
                });
            }
            Ok((Some(copy), mode)) => runtime.edited_copy(&copy, &mode).ok_or(NO_CHAT.into()),
            Err(reason) => Err(reason),
        };
        match opens {
            Ok(copy) => self.place_chat_fork(target, copy),
            Err(reason) => {
                runtime.note_attempt(reason);
                self.chat_ui.editing.remove(&target.card);
                Task::none()
            }
        }
    }

    /// Finds out whether messages of `target` can be edited in a new chat,
    /// once there is one to edit.
    pub(super) fn ask_edits(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        let Some(handle) = runtime.handle().cloned() else {
            return Task::none();
        };
        if runtime.session.launch.provider != Provider::Claude
            || !runtime
                .snapshot
                .items
                .iter()
                .any(|item| item.reader_message())
            || !handle.should_ask_branches_before()
        {
            return Task::none();
        }
        cosmic::task::future(async move {
            let _ = tokio::task::spawn_blocking(move || handle.ask_branches_before()).await;
            Message::ChatUi(Action::EditsKnown(target))
        })
    }

    /// Says what to wait for before a message can be edited in a new chat.
    pub(super) fn refuse_edit(&mut self, target: Target) -> Task<Message> {
        self.chat_ui.editing.remove(&target.card);
        if let Some(runtime) = self.chat_runtime(target) {
            let waits = runtime.edit_waits_for();
            self.say_in_chat(target.card, waits);
        }
        Task::none()
    }

    /// What the new chat is called: after the one it comes from, or where
    /// that has no name yet, after the message.
    fn edited_name(&self, card: CardId, prompt: &Prompt) -> String {
        let title = self
            .card_state(card)
            .map(|state| (self.card_display_title(state), &state.kind))
            .filter(|(title, kind)| {
                !matches!(kind, CardKind::Chat(session)
                    if *title == session.launch.provider.chat_title())
            })
            .map_or_else(
                || prompt.text.lines().next().unwrap_or_default(),
                |(title, _)| title,
            );
        let title: String = title
            .trim_end_matches(EDITED)
            .trim()
            .chars()
            .take(80)
            .collect();
        format!("{title}{EDITED}")
    }

    /// Nothing came before the first message, so the chat that takes it is a
    /// new one, started as this one would be now, in the permission `mode` that
    /// the daemon says this one has.
    fn edit_first_message(&mut self, target: Target, prompt: Prompt, mode: &str) -> Task<Message> {
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        // One left with what this chat was launched with could do more.
        let fresh = runtime.session.fresh_start().and_then(|mut fresh| {
            chat::apply_claude_permission_mode(&mut fresh.launch.recipe, mode).then_some(fresh)
        });
        let Some(mut session) = fresh else {
            self.say_in_chat(target.card, NO_CHAT);
            return Task::none();
        };
        session.id = TerminalId::new();
        if let Some(model) = &runtime.snapshot.selected_model {
            draft_choice::set(
                &mut session,
                &(Some(model.clone()), runtime.snapshot.reasoning.clone()),
            );
        }
        if self.refuse_chat_workspace_write(target.card)
            || self.refuse_chat_for_deleting_card(target.card)
        {
            return Task::none();
        }
        self.insert_chat_with_draft(session, target.card, prompt)
    }

    /// Opens `session` beside `source` with `prompt` in its composer, unsent.
    pub(super) fn insert_chat_with_draft(
        &mut self,
        session: chat::Session,
        source: CardId,
        prompt: Prompt,
    ) -> Task<Message> {
        let (card, opened) =
            self.insert_chat_card_as(session, Some(source), false, None, None, None, false);
        let Prompt { text, attachments } = prompt;
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            let mut composer = text_editor::Content::with_text(&text);
            composer.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            runtime.replace_draft(composer);
            runtime.replace_attachments(attachments);
        } else {
            // Its composer takes these once the conversation is connected.
            self.chat_ui.drafts.insert(card, text);
            if !attachments.is_empty() {
                self.chat_ui.draft_attachments.insert(card, attachments);
            }
        }
        self.persist();
        opened
    }
}
