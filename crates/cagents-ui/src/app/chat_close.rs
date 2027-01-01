//! Closing a pane closes it in every window and stops what it runs, so a chat
//! that is still working, or that left a command running, asks first, as a
//! terminal running a process does. The window may not be the one that started
//! it, or know how far it has got.
//! The conversation stays in history, and this window keeps anything it had
//! not sent for when it reopens (see `chat_ui::kept_draft`), so this is a
//! routine question: Enter answers it, and the person may choose not to be
//! asked again. Closing a chat whose first message hasn't arrived discards
//! that message, which nothing brings back, so those questions are always
//! asked and open on their dismissal: one whose message is still on its way,
//! and one whose message couldn't start and is kept unsent in the composer.
//! Switching a chat to its terminal stops it too, and so does switching an
//! agent's terminal to chat, so those ask here as well.

use super::*;
use crate::{agent::Provider, chat};

mod retry;
pub(super) use retry::HeldClose;

const CANCEL: &str = "dialog.chat-close.cancel";
const CONFIRM: &str = "dialog.chat-close.confirm";
const QUESTION: settings::Confirmation = settings::Confirmation::StopWorkingChat;

/// What a question before ending an agent says of the chat that started it.
pub(super) const HANDED_OUT: &str =
    "Another chat gave it this work and may be waiting for the result.";
const _: () = assert!(matches!(
    dialog_ui::Question::StopWorkingChat.skippable(),
    Some(QUESTION)
));
/// How much of a first message can stand in for a conversation's name.
const FIRST_MESSAGE_NAME_CHARS: usize = 60;

#[derive(Debug, Clone)]
pub(super) struct ChatCloseConfirm {
    card: CardId,
    session: TerminalId,
    /// Decided when the question opens, so the answer it starts on doesn't
    /// change under the person reading it.
    question: dialog_ui::Question,
    /// Whether closing keeps anything unsent for a reopened conversation,
    /// which the question then says.
    keeps_unsent: bool,
    restore_card: Option<CardId>,
    restore_keyboard_nav: bool,
}

impl Cagents {
    /// Where the open question takes the keyboard back.
    pub(super) fn chat_close_focus(&self) -> widget::Id {
        self.dialogs
            .chat_close_confirm
            .as_ref()
            .map_or(dialog_ui::Question::StopWorkingChat, |intent| {
                intent.question
            })
            .initial_focus(widget::Id::new(CANCEL), widget::Id::new(CONFIRM))
    }

    /// The chat the open question is about.
    pub(super) fn chat_close_asking(&self) -> Option<CardId> {
        self.dialogs
            .chat_close_confirm
            .as_ref()
            .map(|intent| intent.card)
    }

    /// What the open question asks, of which a close can ask several in turn.
    pub(super) fn chat_close_asks(&self) -> Option<dialog_ui::Question> {
        self.dialogs
            .chat_close_confirm
            .as_ref()
            .map(|intent| intent.question)
    }

    /// A close the reader asked for, from anywhere a chat pane can be closed.
    pub(super) fn request_chat_close(&mut self, card: CardId) -> Task<Message> {
        if self.chat_close_held(card) {
            return Task::none();
        }
        self.reset_shared_removal_for_new_close(card);
        // A discard confirmed for an earlier close that didn't go ahead
        // answers nothing about this one.
        self.forget_close_loss(card);
        self.forget_held_chat_close(card);
        self.continue_chat_close(card)
    }

    pub(super) fn continue_chat_close(&mut self, card: CardId) -> Task<Message> {
        // Closing a fenced pane stops nothing, so there is nothing to ask.
        if let Some(closed) = self.close_fenced_card(card) {
            return closed;
        }
        if !self.prepare_shared_removal(card) {
            return self.close_chat_again_later(card, false);
        }
        self.chat_close_question(card)
            .unwrap_or_else(|| self.begin_chat_close(card))
    }

    /// The task holding this close behind the question, if it must wait for an
    /// answer. Another close arriving during a question waits its turn.
    pub(super) fn chat_close_question(&mut self, card: CardId) -> Option<Task<Message>> {
        if self.chat_close_asked(card) {
            return Some(Task::none());
        }
        // A question asked beside a close under way could end up under that
        // close's own dialog. A chat with nothing to ask doesn't have to wait.
        if self.chat_close_dialog_visible() {
            self.queue_card_close_behind_question(card, false);
            return Some(Task::none());
        }
        if self.chat_close_would_ask(card).is_some()
            && let Some(blocker) = self.close_to_wait_for(card)
        {
            self.queue_card_close_behind(card, blocker, false);
            return Some(Task::none());
        }
        // Asked again, it may have stopped waiting for a stranded removal.
        self.stop_waiting_to_close(card);
        self.ask_before_chat_close(card)
    }

    /// What a close of this card would ask, and about which conversation. A
    /// close that loses a first message is asked about whatever the
    /// stop-question setting says: that setting governs stopping work, not
    /// losing text.
    fn chat_close_would_ask(&self, card: CardId) -> Option<(dialog_ui::Question, TerminalId)> {
        if let Some(session) = self.blocked_draft_discard(card) {
            return Some((dialog_ui::Question::DiscardUnsentMessage, session));
        }
        let (session, _) = self.chat_working_session(card)?;
        if self.chat_first_message_on_its_way(card).is_some() {
            Some((dialog_ui::Question::StopSendingFirstMessage, session))
        } else {
            self.asks(QUESTION)
                .then_some((dialog_ui::Question::StopWorkingChat, session))
        }
    }

    pub(super) fn ask_before_chat_close(&mut self, card: CardId) -> Option<Task<Message>> {
        let (question, session) = self.chat_close_would_ask(card)?;
        if !self.prepare_shared_removal(card) {
            return Some(self.close_chat_again_later(card, false));
        }
        let restore_keyboard_nav = self.core.keyboard_nav();
        let keeps_unsent = self.close_keeps_unsent(card, question);
        self.dialogs.chat_close_confirm = Some(ChatCloseConfirm {
            card,
            session,
            question,
            keeps_unsent,
            restore_card: self.workspace.focused(),
            restore_keyboard_nav,
        });
        self.core.set_keyboard_nav(false);
        Some(self.open_question(question, widget::Id::new(CANCEL), widget::Id::new(CONFIRM)))
    }

    /// The chat whose turn, or whatever it left running, switching `card` to
    /// its terminal ends, or may end where this window lost touch with it. A
    /// chat that is only coming up has nothing to end yet. A Codex thread the
    /// daemon hands to its own terminal goes on there; without the daemon it
    /// ends like any other.
    fn chat_switch_would_end(&self, card: CardId) -> Option<TerminalId> {
        let session = match &self.card_state(card)?.kind {
            CardKind::Chat(session) => session,
            CardKind::Terminal(terminal) => {
                return self
                    .terminal_switch_would_end(card)
                    .is_some()
                    .then_some(terminal.id);
            }
            _ => return None,
        };
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => None,
        };
        if chat_ui::retains_source_pty(session)
            && runtime.is_some_and(|runtime| runtime.connected_and_named())
        {
            return None;
        }
        let connected = runtime.is_some_and(|runtime| runtime.connected());
        self.chat_working_session(card)
            .and_then(|(session, certain)| (certain || !connected).then_some(session))
    }

    /// What the agent in `card`'s terminal does that switching to chat ends:
    /// its turn, or what it left running. The terminal stops for its chat,
    /// except one that is a view of a Codex thread the daemon serves.
    pub(super) fn terminal_switch_would_end(&self, card: CardId) -> Option<crate::agent::Activity> {
        let Some(CardKind::Terminal(terminal)) = self.card_state(card).map(|state| &state.kind)
        else {
            return None;
        };
        terminal.continuity.live_proof()?;
        let session = chat_ui::conversion(terminal).ok()?;
        if session.launch.provider == Provider::Codex && chat_ui::codex_cli_view(terminal, &session)
        {
            return None;
        }
        self.sidebar_state.card_activity(card).filter(|activity| {
            activity.provider == session.launch.provider
                && (activity.state.is_unfinished() || activity.state.runs_in_background())
        })
    }

    /// The task holding this switch behind the question, if it must wait for
    /// an answer.
    pub(super) fn ask_before_chat_switch(&mut self, card: CardId) -> Option<Task<Message>> {
        let session = self.chat_switch_would_end(card)?;
        if self.dialogs.chat_close_confirm.is_some() {
            return Some(Task::none());
        }
        let question = dialog_ui::Question::SwitchWorkingChat;
        self.dialogs.chat_close_confirm = Some(ChatCloseConfirm {
            card,
            session,
            question,
            keeps_unsent: false,
            restore_card: self.workspace.focused(),
            restore_keyboard_nav: self.core.keyboard_nav(),
        });
        self.core.set_keyboard_nav(false);
        Some(self.open_question(question, widget::Id::new(CANCEL), widget::Id::new(CONFIRM)))
    }

    /// Whether the conversation asked about is still the one on the card. One
    /// closed or replaced meanwhile leaves nothing to answer.
    fn chat_close_target_current(&self, intent: &ChatCloseConfirm) -> bool {
        self.card_state(intent.card).is_some_and(|state| {
            state.existence.is_open()
                && (intent.question != dialog_ui::Question::DiscardUnsentMessage
                    || self.blocked_draft_discard(intent.card) == Some(intent.session))
                && match &state.kind {
                    CardKind::Chat(session) => session.id == intent.session,
                    CardKind::Terminal(terminal) => {
                        intent.question == dialog_ui::Question::SwitchWorkingChat
                            && terminal.id == intent.session
                    }
                    _ => false,
                }
        })
    }

    pub(super) fn chat_close_asked(&self, card: CardId) -> bool {
        self.dialogs
            .chat_close_confirm
            .as_ref()
            .is_some_and(|intent| intent.card == card)
    }

    pub(super) fn chat_close_dialog_visible(&self) -> bool {
        self.dialogs
            .chat_close_confirm
            .as_ref()
            .is_some_and(|intent| self.chat_close_target_current(intent))
    }

    /// A popup that opened or closed around the question recorded its own
    /// keyboard state; the question restores the reader's.
    pub(super) fn adopt_chat_close_keyboard_nav(&mut self, restore: bool) -> bool {
        match self.dialogs.chat_close_confirm.as_mut() {
            Some(intent) => {
                intent.restore_keyboard_nav = restore;
                true
            }
            None => false,
        }
    }

    /// Ends the question once its conversation has gone, so no modal state
    /// outlives the dialog it belonged to, and lets closes waiting on it go on.
    pub(super) fn settle_chat_close_confirm(&mut self) -> Option<Task<Message>> {
        if self.dialogs.chat_close_confirm.is_none() || self.chat_close_dialog_visible() {
            return None;
        }
        self.finish_chat_close_question();
        self.dismiss_confirmation(QUESTION);
        Some(self.next_queued_card_close())
    }

    fn finish_chat_close_question(&mut self) -> Option<ChatCloseConfirm> {
        let intent = self.dialogs.chat_close_confirm.take()?;
        self.core.set_keyboard_nav(intent.restore_keyboard_nav);
        Some(intent)
    }

    pub(super) fn cancel_chat_close(&mut self) -> Task<Message> {
        let Some(intent) = self.finish_chat_close_question() else {
            return Task::none();
        };
        self.dismiss_confirmation(QUESTION);
        self.shared_views.removals.remove(&intent.card);
        self.forget_held_chat_close(intent.card);
        self.leave_chat_close_question(&intent)
    }

    /// Returns the keyboard to the pane it was in when `intent` was asked.
    fn leave_chat_close_question(&mut self, intent: &ChatCloseConfirm) -> Task<Message> {
        let card = intent
            .restore_card
            .filter(|card| self.workspace.order().any(|id| id == *card))
            .unwrap_or(intent.card);
        let _ = self.workspace.focus(card);
        if self.modal_is_open() {
            return self.focus_after_dialog();
        }
        self.focus_pane_keyboard(card)
    }

    pub(super) fn confirm_chat_close(&mut self) -> Task<Message> {
        let current = self.chat_close_dialog_visible();
        let Some(intent) = self.finish_chat_close_question() else {
            return Task::none();
        };
        if current && intent.question == dialog_ui::Question::SwitchWorkingChat {
            let back = self.leave_chat_close_question(&intent);
            let switched = self.switch_chat(intent.card, true);
            Task::batch([back, switched, self.next_queued_card_close()])
        } else if current {
            // Only a close that goes ahead keeps a tick in "Don't ask again";
            // one whose conversation changed meanwhile answered nothing.
            // A question about losing a message has no "Don't ask again".
            let remember = if let Some(confirmation) = intent.question.skippable() {
                self.commit_confirmation(confirmation)
            } else {
                self.dismiss_confirmation(QUESTION);
                Task::none()
            };
            // A message the reader chose to discard is not kept for a
            // reopened conversation; the rest of what it had not sent is.
            self.confirm_close_loss(intent.card, intent.session, intent.question);
            Task::batch([remember, self.begin_chat_close(intent.card)])
        } else {
            self.dismiss_confirmation(QUESTION);
            Task::none()
        }
    }

    pub(super) fn chat_close_dialog(&self) -> Element<'_, Message> {
        let intent = self.dialogs.chat_close_confirm.as_ref();
        if let Some(intent) =
            intent.filter(|intent| intent.question == dialog_ui::Question::SwitchWorkingChat)
        {
            return self.chat_switch_dialog(intent);
        }
        // Several closes can ask in turn, so each says which conversation it means.
        // A conversation still sending its first message has no name of its
        // own yet; that message is what the reader knows it by.
        let first_message =
            intent.and_then(|intent| self.chat_first_message_on_its_way(intent.card));
        let name = first_message
            .as_deref()
            .and_then(|message| message.lines().next())
            .map(
                |line| match line.char_indices().nth(FIRST_MESSAGE_NAME_CHARS) {
                    Some((end, _)) => format!("{}\u{2026}", &line[..end]),
                    None => line.to_owned(),
                },
            )
            .or_else(|| {
                intent
                    .and_then(|intent| self.card_chrome.get(&intent.card))
                    .map(|chrome| chrome.title.to_string())
            });
        let question = intent.map_or(dialog_ui::Question::StopWorkingChat, |intent| {
            intent.question
        });
        let discard_draft = question == dialog_ui::Question::DiscardUnsentMessage;
        // Read as the dialog is drawn, since the turn may end, or stop on a
        // question, while the person decides.
        let working = intent.and_then(|intent| self.chat_working_session(intent.card));
        let asks_person = intent.is_some_and(|intent| self.agent_waits_on_person(intent.card));
        let background = intent
            .filter(|_| question == dialog_ui::Question::StopWorkingChat)
            .and_then(|intent| self.chat_background_sentence(intent.card));
        let settled = question == dialog_ui::Question::StopWorkingChat && working.is_none();
        // A finished agent has nothing to stop but what it left running.
        let finished = settled || background.as_ref().is_some_and(|(_, finished)| *finished);
        let verb = if finished { "End" } else { "Stop" };
        let title = if discard_draft {
            "Discard this message?".to_owned()
        } else {
            name.map_or_else(
                || format!("{verb} this chat?"),
                |name| format!("{verb} \u{201c}{name}\u{201d}?"),
            )
        };
        let body: Cow<'static, str> = if discard_draft {
            "Closing this tab discards your unsent message.".into()
        } else if first_message.is_some() {
            "Its first message is still on its way. Closing it stops the chat, discards that message and closes it in every window.".into()
        } else if let Some((sentence, _)) = background {
            format!("{sentence}. Ending this chat stops that too, and closes it in every window.")
                .into()
        } else {
            match working {
                Some((_, true)) if asks_person => {
                    "It is waiting for your answer. Closing it stops it and closes it in every window."
                }
                // What it was last heard to do. It may have its answer since.
                Some((_, false)) if asks_person => {
                    "It was waiting for your answer when cagents last heard from it. Closing it stops it and closes it in every window."
                }
                Some((_, true)) => {
                    "It is still working. Closing it stops it and closes it in every window."
                }
                Some((_, false)) => {
                    "It may still be working. Closing it stops it and closes it in every window."
                }
                None => "Closing it closes it in every window.",
            }
            .into()
        };
        let handed_out = (question == dialog_ui::Question::StopWorkingChat && working.is_some())
            .then_some(intent)
            .flatten()
            .filter(|intent| self.agent_works_for_another(intent.card))
            .map(|_| HANDED_OUT);
        // What isn't lost, the reader should know where to find.
        let kept = intent
            .filter(|intent| intent.keeps_unsent)
            .and(match question {
                dialog_ui::Question::StopWorkingChat => {
                    Some("Unsent and queued messages come back when you reopen this chat in this window.")
                }
                dialog_ui::Question::StopSendingFirstMessage => Some(
                    "Anything else unsent comes back when you reopen this chat in this window.",
                ),
                _ => None,
            });
        dialog_ui::overlay(
            dialog_ui::confirmation_surface(
                question,
                widget::column::with_children(
                    [
                        Some(crate::design::title(title).into()),
                        Some(crate::design::body(body).into()),
                        handed_out.map(|handed_out| crate::design::body(handed_out).into()),
                        kept.map(|kept| crate::design::body(kept).into()),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>(),
                )
                .spacing(space::M),
                dialog_ui::confirmation_actions_beside(
                    question
                        .skippable()
                        .map(|confirmation| self.dont_ask_again_control(confirmation, true)),
                    crate::ui_controls::button::secondary(if discard_draft {
                        "Cancel"
                    } else if finished || asks_person {
                        "Keep open"
                    } else {
                        "Keep working"
                    })
                    .id(widget::Id::new(CANCEL))
                    .on_press(Message::CancelChatClose),
                    crate::ui_controls::button::destructive(if discard_draft {
                        "Discard"
                    } else if settled {
                        "Close"
                    } else {
                        "Stop and close"
                    })
                    .id(widget::Id::new(CONFIRM))
                    .on_press(Message::ConfirmChatClose),
                ),
                560.0,
            ),
            Some(Message::CancelChatClose),
            1.0,
        )
    }

    fn chat_switch_dialog(&self, intent: &ChatCloseConfirm) -> Element<'_, Message> {
        let kind = self.card_state(intent.card).map(|state| &state.kind);
        let to_chat = matches!(kind, Some(CardKind::Terminal(_)));
        // An agent that ended meanwhile may have left no conversation to go on.
        let ended = matches!(kind, Some(CardKind::Terminal(terminal))
            if terminal.continuity.live_proof().is_none());
        let agent = match kind {
            Some(CardKind::Chat(session)) => session.launch.provider.label(),
            Some(CardKind::Terminal(terminal)) => chat_ui::conversion(terminal)
                .map_or("The agent", |session| session.launch.provider.label()),
            _ => "The agent",
        };
        // Read as the dialog is drawn, as for a close.
        let (working, background, waits) = if to_chat {
            let ends = self.terminal_switch_would_end(intent.card);
            let state = ends.map(|activity| activity.state);
            (
                ends.map(|_| (intent.session, true)),
                state
                    .filter(|state| state.runs_in_background())
                    .map(|state| {
                        let sentence = self
                            .sidebar_state
                            .card_background(intent.card)
                            .map(|(_, background)| background.clone())
                            .unwrap_or_default()
                            .sentence(state, chat::now_ms().unwrap_or_default());
                        (sentence, !state.is_unfinished())
                    }),
                state.is_some_and(crate::agent::ActivityState::waits_on_user),
            )
        } else {
            (
                self.chat_working_session(intent.card),
                self.chat_background_sentence(intent.card),
                self.agent_waits_on_person(intent.card),
            )
        };
        let finished = background.as_ref().is_some_and(|(_, finished)| *finished);
        let body = if waits {
            format!("{agent} is waiting for your answer. Switching ends this turn.")
        } else if let Some((sentence, _)) = background {
            format!("{sentence}. Switching stops that.")
        } else {
            match working {
                Some((_, true)) => format!("{agent} is still working. Switching ends this turn."),
                Some((_, false)) => {
                    format!("{agent} may still be working. Switching ends its turn if it is.")
                }
                None => format!("{agent} has finished, so switching ends nothing."),
            }
        };
        dialog_ui::overlay(
            dialog_ui::confirmation_surface(
                intent.question,
                widget::column::with_children(
                    [
                        Some(
                            crate::design::title(if to_chat {
                                "Switch to chat?"
                            } else {
                                "Switch to the terminal?"
                            })
                            .into(),
                        ),
                        Some(crate::design::body(body).into()),
                        (!ended).then(|| {
                            crate::design::body(if to_chat {
                                "The conversation carries on in chat."
                            } else {
                                "The chat carries on in the terminal."
                            })
                            .into()
                        }),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>(),
                )
                .spacing(space::M),
                dialog_ui::confirmation_actions_beside(
                    None,
                    crate::ui_controls::button::secondary(if to_chat {
                        "Stay in terminal"
                    } else {
                        "Stay in chat"
                    })
                    .id(widget::Id::new(CANCEL))
                    .on_press(Message::CancelChatClose),
                    crate::ui_controls::button::destructive(if working.is_none() {
                        "Switch"
                    } else if finished {
                        "Stop it and switch"
                    } else {
                        "End turn and switch"
                    })
                    .id(widget::Id::new(CONFIRM))
                    .on_press(Message::ConfirmChatClose),
                ),
                560.0,
            ),
            Some(Message::CancelChatClose),
            1.0,
        )
    }
}
