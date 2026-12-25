//! Switching a Codex a person runs by hand in a terminal to chat.
//!
//! Such a Codex runs its conversation in its own process, which chat can't
//! join. The daemon ends it at rest, and the conversation then goes on in
//! chat as that of any ended agent terminal does.

use super::*;
use crate::{
    app::{device_keys::PaneEndpoint, request_failure},
    control::{ControlClient, ControlError},
    model::agent_recovery::recipe_from_hint,
    terminal_ipc::ProtocolErrorCode,
};

impl State {
    /// Whether a Codex is being ended for its conversation to open in chat.
    pub(in crate::app) fn awaits_ended_codex(&self) -> bool {
        !self.ending_codex.is_empty()
    }
}

impl Cagents {
    /// Has the daemon end the Codex in `card`'s terminal, for its conversation
    /// to go on in chat. It refuses while Codex works, unless the person
    /// agreed that its turn ends.
    pub(super) fn end_codex_for_chat(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        end_turn: bool,
    ) -> Task<Message> {
        // Its conversation couldn't open while another does, and Codex would
        // have ended for nothing.
        if self.refuse_busy_resume() {
            return Task::none();
        }
        self.resolve_notice(NoticeKey::ChatAttach(card));
        self.chat_ui.ending_codex.insert(card, terminal);
        let endpoint = self.card_endpoint(card);
        cosmic::task::future(async move {
            let result =
                tokio::task::spawn_blocking(move || end_codex(endpoint, terminal, end_turn))
                    .await
                    .unwrap_or_else(|error| Err(error.to_string().into()));
            Message::ChatUi(Action::CodexEnded(card, terminal, result))
        })
    }

    /// Opens the conversation of the Codex that ended for it, or says why
    /// Codex is still in its terminal.
    pub(super) fn codex_ended_for_chat(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        result: Result<String, chat::StartFailure>,
    ) -> Task<Message> {
        if self.chat_ui.ending_codex.get(&card) != Some(&terminal) {
            return Task::none();
        }
        self.chat_ui.ending_codex.remove(&card);
        let hint = match result {
            Ok(hint) => hint,
            Err(failure) => {
                return self.report_switch_failed(card, failure.message, failure.recovery);
            }
        };
        let Some(CardKind::Terminal(session)) =
            self.card_state_mut(card).map(|state| &mut state.kind)
        else {
            return Task::none();
        };
        if session.id != terminal {
            return Task::none();
        }
        session.resume_hint = Some(hint);
        // The daemon answers once the terminal has ended, which its own
        // report may tell only after this.
        self.retire_ended_terminal(card, 0, None, true);
        self.persist();
        if self.terminal_close_pending(card) {
            return Task::none();
        }
        if !self.person_stayed_at(card) {
            let pane = self.notice_pane_subject(card);
            self.report_notice(
                TransientNotice::success(
                    Raised::Asked,
                    format!("{pane} is ready to open in chat."),
                )
                .with_details("Codex has ended. Choose Switch to chat in its pane to go on.")
                .with_key(NoticeKey::ChatAttach(card)),
            );
            return Task::none();
        }
        // Codex takes a while to end. Whatever the person types in by now,
        // such as the sidebar's search, keeps the keyboard.
        self.follow_unasked(card, |app| app.handle_chat_switch(card))
    }

    /// Whether `card` can give its place to its chat without taking the person
    /// from what they went on to: another pane or channel, a name they are
    /// giving this one, or the chats they are choosing from.
    fn person_stayed_at(&self, card: CardId) -> bool {
        self.workspace.focused() == Some(card)
            && (!self.chrome_ui.is_renaming() || self.chrome_ui.renaming_other_than(card))
            && !self.resume_ui.open
    }

    /// Whether the Codex in `card`'s terminal is being ended for chat.
    pub(in crate::app) fn codex_ending_for_chat(&self, card: CardId) -> bool {
        self.chat_ui.ending_codex.contains_key(&card)
    }
}

fn end_codex(
    endpoint: PaneEndpoint,
    terminal: TerminalId,
    end_turn: bool,
) -> Result<String, chat::StartFailure> {
    let blocked = |message: &str| chat::StartFailure {
        message: message.into(),
        recovery: chat::Recovery::Blocked,
    };
    let socket = endpoint?
        .existing_socket_path()
        .map_err(|error| failure(ControlError::Connect(error)))?;
    let reply = ControlClient::connect(&socket)
        .and_then(|mut client| client.end_codex_for_chat(terminal, end_turn))
        .map_err(failure)?
        // The daemon is older than this window.
        .ok_or_else(|| blocked(CODEX_TERMINAL_KEEPS_CONVERSATION))?;
    // Its terminal has ended, and offers what it can to resume.
    if recipe_from_hint(&reply.resume_hint).is_none() {
        return Err(blocked(
            "Codex ended, but its chat can't be opened here. Open it from Resume chat.",
        ));
    }
    Ok(reply.resume_hint)
}

fn failure(error: ControlError) -> chat::StartFailure {
    match error {
        ControlError::Remote {
            code,
            message,
            retryable,
        } if code != ProtocolErrorCode::PermissionDenied => chat::StartFailure {
            message,
            recovery: if retryable {
                chat::Recovery::Retry
            } else {
                chat::Recovery::Blocked
            },
        },
        error => {
            request_failure::message(error, request_failure::Activity::SwitchToChat, false).into()
        }
    }
}
