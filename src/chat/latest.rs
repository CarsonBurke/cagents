//! What a chat was last asked and what it last said, in a line each, and when,
//! without opening it. This version's window reads only the times; the daemon
//! still gives the words to one from before its Agents page was removed.
//!
//! The words are the conversation's, so they are as private as it is: they
//! are bounded where they are made, saved only beside the daemon's other
//! records of the chat, and never logged.
use super::{Deserialize, Serialize};
use crate::model::TerminalId;

/// A chat's latest exchange. Empty text is text nobody knows, as for a chat
/// in a terminal, and one read back from history has no start.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Latest {
    /// What it was asked. What another agent or cagents itself sent is named
    /// by who sent it, as the transcript names it, never as the person's.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub asked: String,
    /// What it said last since then, in its own words: while it works, what
    /// it is doing, and at rest, how its answer opens. Empty until it says
    /// something.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub said: String,
    /// When it set to work, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    /// When it and the work it delegated came to rest. Absent while either
    /// is at work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
}

/// Leaves out the words, which a log must not hold.
impl std::fmt::Debug for Latest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Latest")
            .field("started_at", &self.started_at)
            .field("finished_at", &self.finished_at)
            .finish_non_exhaustive()
    }
}

/// Asks for the exchanges that changed since the reply with this mark, or
/// for all of them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    #[serde(default)]
    pub since: Option<Mark>,
}

/// How far a client has read, by one daemon's count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    pub daemon: uuid::Uuid,
    pub change: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chat {
    pub session: TerminalId,
    pub latest: Latest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub mark: Mark,
    /// Every exchange the daemon has, rather than the changed ones: it did
    /// not give out the mark it was asked from.
    pub all: bool,
    pub chats: Vec<Chat>,
}

impl Latest {
    /// When the chat was last known to work, unless it still does.
    pub fn active_at(&self) -> Option<u64> {
        self.finished_at.or(self.started_at)
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[cfg(feature = "host")]
impl super::Snapshot {
    /// Takes note, after a provider's whole frame, of what the chat is now
    /// asked or has just said. Whether that changed. Runs for every frame of
    /// a streamed answer, so it words nothing while nothing did.
    pub fn observe_latest(&mut self, now: Option<u64>) -> bool {
        use crate::agent::ActivityState;
        let latest = &self.latest;
        let activity = self.activity();
        // Done with what it was asked, whatever it left running or scheduled.
        let finished = self.has_finished();
        let next = match activity {
            ActivityState::Unknown => return false,
            // A chat this process has seen no exchange of says the last one in
            // the history it read back.
            _ if finished && latest.is_empty() => match self.read_back() {
                Some(latest) => latest,
                None => return false,
            },
            _ if finished => {
                if latest.started_at.is_none()
                    || latest.finished_at.is_some()
                    || self.finished_at.is_none()
                {
                    return false;
                }
                Latest {
                    asked: self.notification_preview.asked().to_owned(),
                    // However the turn ended: why it failed is the failure's
                    // to say.
                    said: self.notification_preview.words(),
                    started_at: latest.started_at,
                    finished_at: self.finished_at,
                }
            }
            // Working, or waiting in the middle of it, for the person or for
            // what it left running.
            _ => {
                let asked = self.notification_preview.asked();
                let said = self.notification_preview.said();
                let under_way = latest.started_at.is_some() && latest.finished_at.is_none();
                let same_task = under_way && (asked.is_empty() || asked == latest.asked);
                if same_task && (said.is_empty() || said == latest.said) {
                    return false;
                }
                Latest {
                    asked: if same_task { &latest.asked } else { asked }.to_owned(),
                    said: said.to_owned(),
                    started_at: if under_way { latest.started_at } else { now },
                    finished_at: None,
                }
            }
        };
        self.latest = std::sync::Arc::new(next);
        true
    }

    fn read_back(&self) -> Option<Latest> {
        use super::{ItemContent, Role};
        let begun = self.items.iter().rposition(|item| {
            item.role == Role::User
                && !item.steered()
                && matches!(
                    item.content,
                    ItemContent::Text { .. } | ItemContent::Delivery { .. }
                )
        })?;
        let answer = self.items[begun..].iter().rev().find(|item| {
            item.role == Role::Assistant
                && matches!(
                    item.content,
                    ItemContent::Text {
                        thinking: false,
                        ..
                    }
                )
        });
        let said =
            super::notification::Preview::read_back(&self.items[begun], answer.map(AsRef::as_ref));
        let latest = Latest {
            asked: said.asked().to_owned(),
            said: said.words(),
            started_at: None,
            finished_at: answer.and_then(|answer| answer.at),
        };
        (!latest.is_empty()).then_some(latest)
    }
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::*;
    use crate::chat::{Event, Item, ItemContent, Phase, Role, Snapshot};
    use std::sync::Arc;

    fn say(state: &mut Snapshot, role: Role, text: &str) {
        Arc::make_mut(&mut state.notification_preview).observe(&Event::Item(Item {
            started_at: None,
            id: text.to_owned(),
            role,
            content: ItemContent::Text {
                text: text.to_owned(),
                thinking: false,
                phase: Phase::Final,
            },
            at: None,
        }));
    }

    #[test]
    fn an_exchange_is_what_was_asked_then_how_the_answer_opens() {
        let mut state = Snapshot::default();
        assert!(!state.observe_latest(Some(1)), "nothing was asked");
        say(&mut state, Role::User, "Rank results by **recency**");
        state.busy = true;
        state.ready = true;
        assert!(state.observe_latest(Some(10)));
        assert_eq!(state.latest.asked, "Rank results by recency");
        assert_eq!(state.latest.started_at, Some(10));
        assert_eq!(state.latest.finished_at, None);

        // Streaming changes nothing until the chat comes to rest.
        say(&mut state, Role::Assistant, "Recency wins, with a cap.");
        assert!(!state.observe_latest(Some(20)));
        state.busy = false;
        assert!(!state.observe_latest(Some(30)), "its work goes on");
        state.finished_at = Some(40);
        assert!(state.observe_latest(Some(50)));
        assert_eq!(state.latest.said, "Recency wins, with a cap.");
        assert_eq!(state.latest.started_at, Some(10));
        assert_eq!(state.latest.finished_at, Some(40));
        assert!(!state.observe_latest(Some(60)));

        // A later turn starts over, and is over once it has answered, though a
        // server it started runs on.
        say(&mut state, Role::User, "Now cap it at a week");
        state.busy = true;
        state.finished_at = None;
        assert!(state.observe_latest(Some(70)));
        assert_eq!(state.latest.asked, "Now cap it at a week");
        assert_eq!(state.latest.said, "");
        assert_eq!(state.latest.started_at, Some(70));
        say(&mut state, Role::Assistant, "Capped at a week.");
        state.left_running =
            crate::agent::background::Tasks::new([crate::agent::background::Task::new(
                None,
                "npm run dev",
                true,
            )]);
        state.busy = false;
        state.finished_at = Some(80);
        assert!(state.observe_latest(Some(90)));
        assert_eq!(state.latest.said, "Capped at a week.");
        assert_eq!(state.latest.finished_at, Some(80));
    }

    #[test]
    fn at_work_it_says_each_thing_the_agent_said_once_it_is_whole() {
        let mut state = Snapshot::default();
        let delta = |state: &mut Snapshot, id: &str, text: &str| {
            Arc::make_mut(&mut state.notification_preview).observe(&Event::TextDelta {
                id: id.into(),
                role: Role::Assistant,
                thinking: false,
                delta: text.into(),
            });
        };
        let search = |state: &mut Snapshot| {
            Arc::make_mut(&mut state.notification_preview).observe(&Event::Item(Item {
                started_at: None,
                id: "search".into(),
                role: Role::Assistant,
                content: ItemContent::WebSearch {
                    query: "ranking".into(),
                    results: Vec::new(),
                },
                at: None,
            }));
        };
        say(&mut state, Role::User, "Cap recency");
        state.busy = true;
        state.ready = true;
        assert!(state.observe_latest(Some(10)));
        // Half a sentence is not worth a line, and each word of it less so.
        delta(&mut state, "a", "Reading the ");
        assert!(!state.observe_latest(Some(11)));
        delta(&mut state, "a", "ranker first.");
        assert!(!state.observe_latest(Some(12)));
        search(&mut state);
        assert!(state.observe_latest(Some(13)));
        assert_eq!(state.latest.said, "Reading the ranker first.");
        assert_eq!(state.latest.asked, "Cap recency");
        assert_eq!(state.latest.started_at, Some(10));
        search(&mut state);
        assert!(!state.observe_latest(Some(14)), "it said nothing more");
        // The next message stands once it is followed by another.
        delta(&mut state, "b", "Now the cap.");
        assert!(!state.observe_latest(Some(15)));
        delta(&mut state, "c", "Tests ");
        assert!(state.observe_latest(Some(16)));
        assert_eq!(state.latest.said, "Now the cap.");
        // A provider that sends a message again when it is whole need not go
        // on from it first.
        delta(&mut state, "d", "Now by region.");
        assert!(state.observe_latest(Some(17)));
        assert_eq!(state.latest.said, "Tests");
        let whole = Event::Item(Item {
            started_at: None,
            id: "d".into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: "Now by region.".into(),
                thinking: false,
                phase: Phase::Commentary,
            },
            at: None,
        });
        Arc::make_mut(&mut state.notification_preview).observe(&whole);
        assert!(state.observe_latest(Some(18)));
        assert_eq!(state.latest.said, "Now by region.");
        // At rest it is the last message, though a search came after it.
        delta(&mut state, "e", "Tests pass.");
        search(&mut state);
        state.busy = false;
        state.finished_at = Some(20);
        assert!(state.observe_latest(Some(20)));
        assert_eq!(state.latest.said, "Tests pass.");
        // A new turn says nothing of the one before it.
        Arc::make_mut(&mut state.notification_preview).observe(&Event::TurnStarted);
        state.busy = true;
        state.finished_at = None;
        say(&mut state, Role::User, "And by region");
        assert!(state.observe_latest(Some(30)));
        assert_eq!(state.latest.said, "");
    }

    #[test]
    fn history_read_back_says_its_last_exchange_once() {
        let item = |role, text: &str, at| {
            Arc::new(Item {
                started_at: None,
                id: text.to_owned(),
                role,
                content: ItemContent::Text {
                    text: text.to_owned(),
                    thinking: false,
                    phase: Phase::Final,
                },
                at: Some(at),
            })
        };
        let mut state = Snapshot {
            ready: true,
            ..Snapshot::default()
        };
        assert!(!state.observe_latest(Some(5)), "nothing was read back");
        state.items = vec![
            item(Role::User, "Rank results", 1),
            item(Role::Assistant, "Ranked.", 2),
            item(Role::User, "Now cap it at a week", 3),
            item(Role::Assistant, "Looking.", 4),
            item(Role::Assistant, "Capped at a week.", 5),
        ];
        assert!(state.observe_latest(Some(90)));
        assert_eq!(state.latest.asked, "Now cap it at a week");
        assert_eq!(state.latest.said, "Capped at a week.");
        assert_eq!(state.latest.started_at, None);
        assert_eq!(state.latest.finished_at, Some(5));
        assert!(!state.observe_latest(Some(91)));

        // Its next turn is one it sees.
        say(&mut state, Role::User, "And by region");
        state.busy = true;
        assert!(state.observe_latest(Some(100)));
        assert_eq!(state.latest.asked, "And by region");
        assert_eq!(state.latest.said, "");
        assert_eq!(state.latest.started_at, Some(100));
    }

    #[test]
    fn the_words_stay_out_of_logs() {
        let latest = Latest {
            asked: "secret question".into(),
            said: "secret answer".into(),
            started_at: Some(1),
            finished_at: None,
        };
        assert!(!format!("{latest:?}").contains("secret"));
    }
}
