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
#[derive(Debug, Clone)]
pub(in crate::app) struct HeldClose {
    /// The conversation the person closed. The pane may hold another by then,
    /// which they haven't.
    conversation: chat::Session,
    /// Whether its first message was on its way as they did, so that it has
    /// started since is no news.
    starting: bool,
    /// Whether the question its close asks, if any, was answered.
    answered: bool,
    /// How often it has been held up, which tells its timers apart.
    pub(in crate::app) tries: usize,
}

/// Whether a pane that held `closed` and holds `current` now still holds the
/// same conversation, started meanwhile or not.
fn same_conversation(closed: &chat::Session, current: &chat::Session) -> bool {
    if closed.is_unstarted() {
        closed.id == current.id
    } else {
        chat_ui::returned_pane_source_matches(closed, current)
    }
}

impl HeldClose {
    /// Whether a pane that holds `current` still holds what the person closed.
    /// A chat that had nothing in it then, and has had its first message
    /// since, isn't that any more.
    fn is_of(&self, current: &chat::Session) -> bool {
        same_conversation(&self.conversation, current)
            && (self.starting || self.conversation.is_unstarted() == current.is_unstarted())
    }
}

fn close_again_after(card: CardId, tries: usize, wait: Duration) -> Task<Message> {
    cosmic::task::future(async move {
        tokio::time::sleep(wait).await;
        Message::CloseChatAgain(card, tries)
    })
}

impl Cagents {
    fn closing_conversation(&self, card: CardId) -> Option<&chat::Session> {
        let state = self.card_state(card)?;
        match &state.kind {
            CardKind::Chat(session) if state.existence.is_open() => Some(session),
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
        let earlier = self.terminal_close_state.held_chats.remove(&card);
        // What was captured may be what no longer holds. It also tells which
        // conversation the person closed, where the pane holds another by now.
        // One whose first message was sent meanwhile is asked about again,
        // unless that is what they were asked.
        let captured = self
            .shared_views
            .removals
            .remove(&card)
            .and_then(|source| source?.chat().cloned());
        // A fenced pane waits for nothing this window can settle.
        let current = self
            .closing_conversation(card)
            .filter(|_| !self.shared_views.quarantined.contains(&card))
            .cloned();
        let Some(current) = current else {
            return Task::none();
        };
        let same = match (&earlier, &captured) {
            (Some(held), _) => held.is_of(&current),
            (None, Some(captured)) => same_conversation(captured, &current),
            (None, None) => true,
        };
        if !same {
            self.report_chat_went_on(card);
            return Task::none();
        }
        let mut held = earlier.unwrap_or_else(|| HeldClose {
            starting: self.chat_first_message_on_its_way(card).is_some(),
            conversation: current,
            answered,
            tries: 0,
        });
        let Some(wait) = WAITS.get(held.tries).copied() else {
            self.report_held_chat_close(card);
            return Task::none();
        };
        held.answered |= answered;
        held.tries += 1;
        let tries = held.tries;
        tracing::debug!(%card, tries, "a chat's close waits for its views");
        self.terminal_close_state.held_chats.insert(card, held);
        // Nothing is said yet.
        self.resolve_notice(NoticeKey::CloseKept(card));
        close_again_after(card, tries, wait)
    }

    /// Whether the conversation `card` holds was closed already and waits to
    /// close again. Another press has nothing to add.
    pub(in crate::app) fn chat_close_held(&self, card: CardId) -> bool {
        self.terminal_close_state
            .held_chats
            .get(&card)
            .zip(self.closing_conversation(card))
            .is_some_and(|(held, current)| held.is_of(current))
    }

    /// Makes `card`'s close again after it was held up for the `tries`th time,
    /// unless another close took its place.
    pub(in crate::app) fn close_chat_again(&mut self, card: CardId, tries: usize) -> Task<Message> {
        let Some(held) = self
            .terminal_close_state
            .held_chats
            .get(&card)
            .filter(|held| held.tries == tries)
        else {
            return Task::none();
        };
        let answered = held.answered;
        let same = self
            .closing_conversation(card)
            .map(|current| held.is_of(current));
        let same = match same {
            Some(same) if !self.pane_close_owned(card) => same,
            _ => {
                self.forget_held_chat_close(card);
                return Task::none();
            }
        };
        if !same {
            self.forget_held_chat_close(card);
            self.report_chat_went_on(card);
            return Task::none();
        }
        // The person has gone on to something else, or an update is about to
        // take the window. What they answered before that may no longer be so.
        // Closes of other panes it waits for in the queue, like any other. The
        // update review waits for this one, so only a question waits for it.
        let covered = if answered || self.chat_close_would_ask(card).is_none() {
            self.other_modal_is_open()
        } else {
            self.modal_is_open()
        };
        if covered || self.window_exit.update_prepared || self.chrome_ui.is_open() {
            if let Some(held) = self.terminal_close_state.held_chats.get_mut(&card) {
                held.answered = false;
            }
            return close_again_after(card, tries, WAITS[WAITS.len() - 1]);
        }
        let task = if answered {
            self.begin_chat_close(card)
        } else {
            self.continue_chat_close(card)
        };
        // Not held up again, it went ahead or waits for something else.
        if self
            .terminal_close_state
            .held_chats
            .get(&card)
            .is_some_and(|held| held.tries == tries)
        {
            self.forget_held_chat_close(card);
        }
        task
    }

    fn report_chat_went_on(&mut self, card: CardId) {
        let message = format!(
            "{} went on to something new as you closed it, so it was kept open. Close it again if you don't need that either.",
            self.notice_pane_subject(card)
        );
        self.report_close_kept(card, TransientNotice::warning(Raised::Asked, message));
    }

    /// Says why `card` is still open and what to do about it.
    fn report_held_chat_close(&mut self, card: CardId) {
        let listed = self
            .workspace_model
            .views
            .iter()
            .any(|view| view.panes.iter().any(|pane| pane.id == card));
        if !listed && self.shared_views_unanswered() {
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
                "{} is still being shared with your other windows, so it was kept open. Close it again in a moment.",
                self.notice_pane_subject(card)
            )
        } else {
            format!(
                "This window couldn't catch up with the latest changes to {}, so it was kept open. Close it again, or restart cagents if that doesn't help.",
                self.notice_pane_name(card)
                    .unwrap_or_else(|| "this chat".to_owned())
            )
        };
        self.report_close_kept(card, TransientNotice::warning(Raised::Asked, message));
    }
}
