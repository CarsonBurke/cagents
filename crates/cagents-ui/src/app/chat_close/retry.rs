//! A chat's close that its shared views hold up is made again by itself.
//!
//! A close takes the pane out of the view that shows it, as this window knows
//! that view. For a moment the two can differ: another window changed the pane,
//! a bot gave its chat the next run, or an edit of this window's is still on
//! its way. The person closed the chat all the same, so the close waits for
//! the views to catch up rather than ask for another press. Only one that
//! still can't go ahead after that is reported, with what holds it up.
use super::*;

/// How long a held-up close waits before each time it is made again: about
/// three seconds in all.
const WAITS: [Duration; 5] = [
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
    Duration::from_millis(800),
    Duration::from_millis(1_600),
];

/// A chat's close that waits to be made again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldClose {
    /// The conversation the person closed. The pane may hold another by then,
    /// which they haven't.
    session: TerminalId,
    /// Whether the question its close asks, if any, was answered.
    answered: bool,
    /// How often it has been held up.
    tries: usize,
}

impl Cagents {
    fn closing_conversation(&self, card: CardId) -> Option<TerminalId> {
        let state = self.card_state(card)?;
        match &state.kind {
            CardKind::Chat(session) if state.existence.is_open() => Some(session.id),
            _ => None,
        }
    }

    /// `card`'s close goes ahead, or starts anew.
    pub(in crate::app) fn forget_held_chat_close(&mut self, card: CardId) {
        self.terminal_close_state.held_chats.remove(&card);
    }

    /// The task that makes `card`'s close again after its shared removal was
    /// refused, without asking about it again when that is `answered`. Once
    /// that has been tried for long enough, says why the chat stays instead.
    pub(in crate::app) fn close_chat_again_later(
        &mut self,
        card: CardId,
        answered: bool,
    ) -> Task<Message> {
        // A fenced pane waits for nothing this window can settle.
        let session = self
            .closing_conversation(card)
            .filter(|_| !self.shared_views.quarantined.contains(&card));
        let Some(session) = session else {
            self.forget_held_chat_close(card);
            return Task::none();
        };
        let held = self
            .terminal_close_state
            .held_chats
            .entry(card)
            .or_insert(HeldClose {
                session,
                answered,
                tries: 0,
            });
        held.answered |= answered;
        let Some(wait) = WAITS.get(held.tries).copied() else {
            self.forget_held_chat_close(card);
            self.report_held_chat_close(card);
            return Task::none();
        };
        held.tries += 1;
        let held = *held;
        tracing::debug!(%card, tries = held.tries, "a chat's close waits for its views");
        // What was captured may be what no longer holds. Nothing is said yet.
        self.shared_views.removals.remove(&card);
        self.resolve_notice(NoticeKey::CloseKept(card));
        cosmic::task::future(async move {
            tokio::time::sleep(wait).await;
            Message::CloseChatAgain(card, held)
        })
    }

    /// Makes the close `held` again, unless another took its place.
    pub(in crate::app) fn close_chat_again(
        &mut self,
        card: CardId,
        held: HeldClose,
    ) -> Task<Message> {
        if self.terminal_close_state.held_chats.get(&card) != Some(&held) {
            return Task::none();
        }
        if self.pane_close_owned(card) {
            self.forget_held_chat_close(card);
            return Task::none();
        }
        match self.closing_conversation(card) {
            Some(session) if session == held.session => {}
            Some(_) => {
                self.forget_held_chat_close(card);
                let message = format!(
                    "{} moved on to another conversation as you closed it, so it was kept open. Close it again if you don't need that one either.",
                    self.notice_pane_subject(card)
                );
                self.report_close_kept(card, TransientNotice::warning(Raised::Asked, message));
                return Task::none();
            }
            None => {
                self.forget_held_chat_close(card);
                return Task::none();
            }
        }
        if held.answered {
            self.begin_chat_close(card)
        } else {
            self.continue_chat_close(card)
        }
    }

    /// Says why `card` is still open and what to do about it.
    fn report_held_chat_close(&mut self, card: CardId) {
        let subject = self.notice_pane_subject(card);
        if self.shared_views_unanswered() {
            let message = format!(
                "Cagents is still finding out whether other windows show {}, so it was kept open. Close it again once Cagents has finished connecting.",
                self.notice_pane_name(card)
                    .unwrap_or_else(|| "this chat".to_owned())
            );
            return self.report_close_kept_while(
                card,
                CloseKeptCondition::ViewsConnecting,
                TransientNotice::warning(Raised::Asked, message),
            );
        }
        let message = if self.registry_may_list(card) {
            format!(
                "{subject} is still being shared with your other windows, so it was kept open. Close it again in a moment."
            )
        } else {
            format!(
                "{subject} keeps changing in another window, so it was kept open. Close it there, or restart this window and close it again."
            )
        };
        self.report_close_kept(card, TransientNotice::warning(Raised::Asked, message));
    }
}
