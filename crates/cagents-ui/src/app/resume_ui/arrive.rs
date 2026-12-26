//! Opening a chat at what it was found by.
//!
//! A chat found by something said in the middle of it would otherwise open at
//! its end, and leave the reader to look for the message once more. It opens
//! as if they had pressed Find, typed the words and pressed Enter, except that
//! the keyboard stays with the composer.
use super::*;
use std::time::{Duration, Instant};

/// How long a chat may take to open. One that shows later than this was more
/// likely opened for another reason.
const ARRIVES_WITHIN: Duration = Duration::from_secs(120);

/// The words to go to in a chat picked in Resume, once it shows.
pub(super) struct Destination {
    conversation: String,
    words: String,
    picked: Instant,
}

impl Destination {
    /// Where `row` opens: none when its title or place already say why it was
    /// found.
    pub(super) fn of(state: &State, row: &Row) -> Option<Self> {
        Some(Self {
            conversation: row.conversation()?.to_owned(),
            words: view::Search::of(state)?.words_said(row)?,
            picked: Instant::now(),
        })
    }
}

impl Cagents {
    /// Goes to the words the chat last picked in Resume was found by, once
    /// that chat is on screen with its messages.
    pub(in crate::app) fn arrive_from_resume(&mut self) -> Task<Message> {
        let Some(destination) = &self.resume_ui.destination else {
            return Task::none();
        };
        if destination.picked.elapsed() > ARRIVES_WITHIN {
            self.resume_ui.destination = None;
            return Task::none();
        }
        if self.resume_ui.open {
            return Task::none();
        }
        let Some(target) = self.cards.values().find_map(|card| match card {
            CardRuntime::Chat(runtime) => runtime.shows_conversation(&destination.conversation),
            _ => None,
        }) else {
            return Task::none();
        };
        match self.resume_ui.destination.take() {
            Some(Destination { words, .. }) => self.find_first(target, words),
            None => Task::none(),
        }
    }
}
