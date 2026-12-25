//! Changing a message sent earlier: a new chat holds what came before it, with
//! the message in its composer. The conversation it was sent in stays as it is.

use super::*;
use cagents_ui_composer::history::{self, Prompt};
use std::time::{Duration, Instant};

const NOT_WHOLE: &str = "This chat no longer has all of that message, so it can't be edited. Copy it into a new chat instead.";
const UNREADY: &str = "This chat isn't ready yet. Edit this message once it is.";
const COPYING: &str = "Starting a new chat from before this message…";
const NO_CHAT: &str = "A new chat can't start from this one, so this message can't be edited.";
/// What the copy's name ends with, once however often it is copied.
const EDITED: &str = " (edited)";
/// Longer than the provider is given to make the copy.
const PATIENCE: Duration = Duration::from_secs(70);

/// The copy a conversation was asked for.
#[derive(Debug, Default)]
pub(super) struct Copying {
    asked: Option<Instant>,
    /// Whether it takes an edited message.
    edits: bool,
    /// The failure the conversation told of before, which isn't this one's.
    failed_before: Option<chat::Unbranched>,
}

impl Runtime {
    /// The provider is asked for a copy of this chat. One from before an
    /// edited message, as `edits` says, the composer tells of until the chat
    /// opens or fails.
    pub(super) fn copy_asked(&mut self, edits: bool) {
        self.copying = Copying {
            asked: Some(Instant::now()),
            edits,
            failed_before: self.snapshot.unbranched.clone(),
        };
        if edits {
            self.note_while(composer_note::Cause::StartingEdited, COPYING);
        }
    }

    /// Whether the conversation is waking to be asked for that chat.
    pub(super) fn wakes_to_edit(&self) -> bool {
        matches!(
            &self.idle_resume,
            Some((_, IdleResumeAction::Command(Command::BranchBefore { .. })))
        )
    }

    /// What to wait for before a message can be edited in a new chat.
    fn edit_waits_for(&self) -> String {
        if self.turn_under_way()
            || !self.commands.is_idle()
            || !self.snapshot.queued_messages.is_empty()
        {
            format!(
                "Wait for {} to finish and for queued messages to send, then edit this message.",
                self.session.launch.provider.label()
            )
        } else {
            UNREADY.into()
        }
    }

    /// Whether the chat for an edited message is still being started.
    pub(super) fn starting_edited(&self) -> bool {
        self.copying.edits && self.copy_under_way()
    }

    /// Whether a chat started from this one, edited or not, is still to open.
    /// The conversation names only the copy it made last, so another asked
    /// for meanwhile could be taken for it.
    pub(super) fn copy_under_way(&self) -> bool {
        self.fork_requested
            && self.connected()
            && self
                .copying
                .asked
                .is_some_and(|asked| asked.elapsed() < PATIENCE)
    }

    /// Stops waiting for a copy once it is known to have failed. For an edited
    /// message this says why, and whether that is now. The conversation's own
    /// error says it of any other.
    pub(super) fn settle_failed_copy(&mut self) -> bool {
        if !self.fork_requested || self.copying.asked.is_none() {
            return false;
        }
        let Some(failed) = &self.snapshot.unbranched else {
            return false;
        };
        if self.copying.failed_before.as_ref() == Some(failed) {
            return false;
        }
        let reason = failed.reason.clone();
        self.fork_requested = false;
        if self.copying.edits {
            self.note_attempt(reason);
        }
        self.copying.edits
    }

    /// Starts `copy`, made from this conversation, on the model, effort and
    /// permissions chosen here since this one was launched.
    pub(super) fn keep_choices(&self, copy: &mut chat::Session) {
        if copy.launch.provider == Provider::Claude
            && let Some(model) = &self.snapshot.selected_model
        {
            let effort = self.snapshot.reasoning.as_deref();
            chat::apply_claude_model(&mut copy.launch.recipe, model, effort);
        }
        self.keep_permissions(copy);
    }

    fn keep_permissions(&self, copy: &mut chat::Session) {
        if copy.launch.provider == Provider::Claude
            && let Some(mode) = self.latest_permission_mode()
        {
            chat::apply_claude_permission_mode(&mut copy.launch.recipe, mode);
        }
    }

    /// Starts the Codex chat `fresh` with the permissions chosen here. Codex
    /// keeps them itself in a copy it makes.
    fn keep_codex_permissions(&self, fresh: &mut chat::Session) {
        if fresh.launch.provider != Provider::Codex {
            return;
        }
        let Some(mode) = self.latest_permission_mode() else {
            return;
        };
        let recipe = &mut fresh.launch.recipe;
        if chat::permission_mode::is_codex_pair(mode)
            && let Some((approval, sandbox)) = mode.split_once('/')
        {
            crate::agent::codex::clear_permission_mode(&mut recipe.arguments);
            recipe
                .arguments
                .extend(["--ask-for-approval", approval, "--sandbox", sandbox].map(String::from));
        } else {
            set_draft_permission_mode(recipe, Provider::Codex, mode);
        }
    }

    /// The mode chosen last counts, also while it is still on its way.
    fn latest_permission_mode(&self) -> Option<&str> {
        match &self.idle_resume {
            Some((_, IdleResumeAction::PermissionMode { mode, .. })) => Some(mode.as_str()),
            _ => self.chosen_permission_mode(),
        }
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
            && self
                .snapshot
                .items
                .iter()
                .rposition(|held| held.id == item.id)
                .is_some_and(|index| self.opens_turn(index))
    }

    /// Whether nothing came ahead of the reader's message at `index` in its
    /// turn. Codex copies a chat up to a whole turn, so whatever did, as an
    /// earlier message or a delivery, would be missing from the copy without
    /// a word. A message is no steer yet while the agent has said nothing.
    pub(super) fn opens_turn(&self, index: usize) -> bool {
        if self.session.launch.provider != Provider::Codex {
            return true;
        }
        let items = &self.snapshot.items;
        let message = codex_message(&items[index].id);
        let Some((turn, _)) = message.and_then(|message| message.split_once('/')) else {
            return false;
        };
        // Whether what is loaded reaches back to another turn.
        let mut reaches = false;
        for earlier in items[..index].iter().rev() {
            let key = codex_message(&earlier.id);
            // Another part of this message.
            if key == message {
                continue;
            }
            // A notice of cagents' own is in no turn.
            let Some(other) = codex_turn(&earlier.id) else {
                continue;
            };
            if other != turn {
                // What an earlier turn left can come late, but its messages
                // can't.
                if key.is_some() {
                    return true;
                }
                reaches = true;
            } else if !earlier.prepares_context() {
                return false;
            }
        }
        reaches || !self.snapshot.has_earlier
    }

    /// Whether this conversation's messages offer that at all.
    pub(super) fn edits_messages(&self) -> bool {
        self.snapshot.capabilities.branches_before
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
            && !items[..first].iter().any(|item| {
                matches!(item.role, chat::Role::User | chat::Role::Assistant)
                    && !(provider == Provider::Codex
                        && item.prepares_context()
                        && codex_turn(&item.id) == codex_turn(&items[first].id))
            });
        Some((items[first].id.clone(), prompt, began))
    }
}

/// The provider's ID of the item `id` shows, which a long one shows in parts.
fn whole(id: &str) -> &str {
    chat::TranscriptPart::parse(id).map_or(id, |part| part.item)
}

/// The Codex turn that the item `id` is part of.
fn codex_turn(id: &str) -> Option<&str> {
    whole(id).split_once('/').map(|(turn, _)| turn)
}

/// The message that `id` is part of, which begins with its turn.
fn codex_message(id: &str) -> Option<&str> {
    message_key(Provider::Codex, whole(id))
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
        if began {
            return self.edit_first_message(target, prompt);
        }
        // An edit is asked for once the chat has woken.
        if runtime.wakes_to_edit() || runtime.copy_under_way() {
            return self.refuse_another_copy(target);
        }
        if self.chat_edit_target(card) != Some(target) {
            return self.refuse_edit(target);
        }
        let command = Command::BranchBefore {
            item,
            name: self.edited_name(card, &prompt),
        };
        self.chat_ui.editing.insert(card, prompt);
        self.handle_chat_ui(Action::Command(target, command))
    }

    /// Leaves the chat being started from this one as it is, and says to wait
    /// for it.
    pub(super) fn refuse_another_copy(&mut self, target: Target) -> Task<Message> {
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.close_footer_menus();
            runtime.note_while(
                composer_note::Cause::StartingAnother,
                chat::BRANCH_UNDER_WAY,
            );
        }
        Task::none()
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
    /// new one, started as this one would be now.
    fn edit_first_message(&mut self, target: Target, prompt: Prompt) -> Task<Message> {
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        let Some(mut session) = runtime.session.fresh_start() else {
            self.say_in_chat(target.card, NO_CHAT);
            return Task::none();
        };
        session.id = TerminalId::new();
        runtime.keep_permissions(&mut session);
        runtime.keep_codex_permissions(&mut session);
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
