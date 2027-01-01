//! How the start of a chat reads as its start, so that whoever scrolls there
//! doesn't take it for history that failed to load.

use super::*;
use unicode_segmentation::UnicodeSegmentation;

/// How much of the name of the chat that started this one its row draws. The
/// rest of the line is for the task.
const STARTER_CHARS: usize = 32;
const STARTED_BY: &str = "Started by";
/// How far above the view the chat's start is before a row is put there. The
/// first message has then left the view, or its upper edge has, so the row
/// comes in unseen.
const OUT_OF_SIGHT: f32 = 24.0;

/// Who started a chat, as its start says it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) enum Starter {
    /// The person, which needs no saying, or nobody the app knows of.
    #[default]
    Person,
    /// Another chat, whose task its first message is.
    Chat,
    /// The bot of this name.
    Bot(String),
}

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
    // By what reads as one character, so that no emoji is cut in two.
    match starter.grapheme_indices(true).nth(STARTER_CHARS) {
        Some((end, _)) => format!("{STARTED_BY} {}…", starter[..end].trim_end()),
        None => format!("{STARTED_BY} {starter}"),
    }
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
        *self.starter.borrow() == Starter::Chat
            && !sender.is_empty()
            && (summary.is_empty() || summary.trim() == body.trim())
            && self
                .first_message()
                .is_some_and(|first| first.id == item.id)
    }

    /// Whether the row of the chat's first message can say who started it.
    pub(super) fn starts_with_task(&self) -> bool {
        *self.starter.borrow() == Starter::Chat && self.first_message().is_some()
    }

    /// Notes that the chat's start has scrolled out of view, from when on
    /// [`Self::beginning`] marks it. In a chat that fits the view, whoever
    /// reads it sees that there is no more, and the mark would push every
    /// message down.
    pub(super) fn watch_beginning(&self) {
        let Some(first) = self.first_message() else {
            return;
        };
        if self.start_passed.borrow().as_ref() == Some(&first.id)
            || self.parent_scroll().offset_from_top() < OUT_OF_SIGHT
        {
            return;
        }
        // One laid out for other messages says nothing about these.
        if self.settled_history_scroll().is_some() {
            self.start_passed.replace(Some(first.id.clone()));
        }
    }

    /// What stands above the chat's first message.
    pub(super) fn beginning(&self) -> Option<String> {
        let first = self.first_message()?;
        if let Starter::Bot(bot) = &*self.starter.borrow() {
            return Some(format!("{STARTED_BY} {bot}"));
        }
        (self.start_passed.borrow().as_ref() == Some(&first.id))
            .then(|| "Beginning of chat".to_owned())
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
    /// Who started `runtime`'s chat, where its start shows.
    pub(super) fn starter(&self, runtime: &Runtime) -> Starter {
        if runtime.first_message().is_none() {
            return Starter::Person;
        }
        let id = runtime.target.card.as_uuid();
        let mut agents = self.workspace_model.agents.iter();
        match agents
            .find(|agent| agent.id.as_uuid() == id)
            .map(|agent| &agent.origin)
        {
            Some(crate::agent_execution::Origin::Child { .. }) => Starter::Chat,
            Some(crate::agent_execution::Origin::Automation { id }) => self
                .bot_summary(*id)
                .map_or(Starter::Person, |bot| Starter::Bot(bot.name.clone())),
            _ => Starter::Person,
        }
    }
}

#[cfg(test)]
#[path = "beginning_tests.rs"]
mod tests;
