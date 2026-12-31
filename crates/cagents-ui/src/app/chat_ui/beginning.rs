//! How the start of a chat reads as its start, so that whoever scrolls there
//! doesn't take it for history that failed to load.

use super::*;

/// How much of the name of the chat that started this one its row draws. The
/// rest of the line is for the task.
const STARTER_CHARS: usize = 32;
const STARTED_BY: &str = "Started by";

/// `heading`, a message's, as it reads where the message started the chat.
pub(super) fn opening_heading(heading: String) -> String {
    match heading.strip_prefix(chat::DeliveryKind::Message.verb()) {
        Some(starter) => format!("{STARTED_BY}{starter}"),
        None => heading,
    }
}

/// [`opening_heading`] as the row draws it before the start of the task.
pub(super) fn short_opening(heading: &str) -> String {
    let starter = heading.strip_prefix(STARTED_BY).unwrap_or(heading).trim();
    format!(
        "{STARTED_BY} {}",
        Runtime::short_description(starter, STARTER_CHARS)
    )
}

impl Runtime {
    /// The chat's first message, once it is loaded. `None` as well where the
    /// provider's own words stand first: it may have left earlier messages
    /// out, and says so there.
    pub(super) fn first_message(&self) -> Option<&chat::Item> {
        let before = self.snapshot.has_earlier || self.snapshot.history.earlier() > 0;
        self.snapshot
            .items
            .first()
            .filter(|_| !before)
            .map(|item| &**item)
            .filter(|item| {
                matches!(
                    item.content,
                    ItemContent::Delivery {
                        kind: chat::DeliveryKind::Message,
                        ..
                    }
                ) || item.role == chat::Role::User
            })
    }

    /// Whether `item` is the task another chat started this one with. One with
    /// words of its own to head it, such as a question, is not a task.
    pub(super) fn starts_chat(&self, item: &chat::Item) -> bool {
        let ItemContent::Delivery {
            kind: chat::DeliveryKind::Message,
            sender,
            summary,
            body,
            ..
        } = &item.content
        else {
            return false;
        };
        !sender.is_empty()
            && (summary.is_empty() || summary.trim() == body.trim())
            && self
                .first_message()
                .is_some_and(|first| first.id == item.id)
    }

    /// What stands above the chat's first message. A chat that is only a
    /// message the person wrote and the answer to it needs nothing there.
    pub(super) fn beginning(&self) -> Option<String> {
        let first = self.first_message()?;
        if let Some(bot) = self.started_by_bot.borrow().as_deref() {
            return Some(format!("{STARTED_BY} {bot}"));
        }
        (self.turns.len() > 1 || self.starts_chat(first)).then(|| "Beginning of chat".to_owned())
    }

    /// Whether the row above the first message offers the earlier ones, whose
    /// number the provider doesn't say.
    pub(super) fn offers_earlier(&self) -> bool {
        self.snapshot.has_earlier
            && self.snapshot.history.earlier() == 0
            && self.parent_scroll().unloaded.before <= 0.0
    }

    /// Whether that row says that they couldn't be read.
    pub(super) fn earlier_failed(&self) -> bool {
        self.offers_earlier()
            && (self.page_failure()).is_some_and(|failure| failure.page == view::Page::Earlier)
    }
}

impl Cagents {
    /// The bot whose run `runtime`'s chat is, by name, where its start shows.
    pub(super) fn starting_bot(&self, runtime: &Runtime) -> Option<String> {
        runtime.first_message()?;
        let id = runtime.target.card.as_uuid();
        let agent = (self.workspace_model.agents.iter()).find(|agent| agent.id.as_uuid() == id)?;
        let crate::agent_execution::Origin::Automation { id } = agent.origin else {
            return None;
        };
        self.bot_summary(id).map(|bot| bot.name.clone())
    }
}

#[cfg(test)]
#[path = "beginning_tests.rs"]
mod tests;
