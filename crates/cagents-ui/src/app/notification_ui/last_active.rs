//! When each chat was last at work, as the daemon recorded it: it saw what
//! happened before this window opened, and in chats the window has not loaded.
use super::*;
use crate::{
    chat::latest::{Mark, Request},
    control::ControlError,
};

/// Sends the window when the chats that worked since `read` last did. A
/// daemon that can't say so is asked again with the next change.
pub(super) fn observe(
    client: &mut ControlClient,
    sender: &async_channel::Sender<Action>,
    read: &mut Option<Mark>,
) -> Result<(), String> {
    let reply = match client.chat_latest(Request { since: *read }) {
        Ok(Some(reply)) => reply,
        Ok(None) => return Ok(()),
        Err(error @ ControlError::Remote { .. }) => {
            tracing::debug!(%error, "the background service did not say when chats were active");
            return Ok(());
        }
        Err(error) => return Err(error.to_string()),
    };
    *read = Some(reply.mark);
    // The words that come with them are not for this.
    let times: Vec<_> = reply
        .chats
        .into_iter()
        .filter_map(|chat| Some((chat.session, chat.latest.active_at()?)))
        .collect();
    if times.is_empty() {
        return Ok(());
    }
    sender
        .send_blocking(Action::LastActive(times))
        .map_err(|error| error.to_string())
}

impl Cagents {
    pub(super) fn chats_last_active(&mut self, times: Vec<(TerminalId, u64)>) {
        self.notification_ui.last_active.extend(times);
        self.refresh_sidebar_channels();
    }

    /// The agent in `card` came to rest just now, which the daemon tells only
    /// with its next news.
    pub(in crate::app) fn came_to_rest(&mut self, card: CardId) {
        if let Some(session) = self.card_state(card).and_then(card_session)
            && let Some(now) = crate::chat::now_ms()
        {
            self.notification_ui.last_active.insert(session, now);
        }
    }

    /// Whether any session has a recorded last-active timestamp.
    pub(in crate::app) fn has_last_active(&self) -> bool {
        !self.notification_ui.last_active.is_empty()
    }

    /// When the agent in `card` was last at work. `Some(None)` while it still
    /// is, or waits for an answer.
    pub(in crate::app) fn last_active(&self, card: &CardState) -> Option<Option<u64>> {
        if self
            .sidebar_state
            .card_activity(card.id)
            .is_some_and(|activity| !activity.state.at_rest())
        {
            return Some(None);
        }
        let at = self.notification_ui.last_active.get(&card_session(card)?)?;
        Some(Some(*at))
    }
}
