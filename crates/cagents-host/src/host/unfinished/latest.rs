//! What each chat was last asked and answered, and how far each client has
//! read of it.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    agent::ActivityState,
    chat::latest::{Chat, Latest, Mark, Reply},
    model::TerminalId,
};

#[derive(Debug)]
pub(super) struct Exchanges {
    /// Each with the change that brought it, by this daemon's count.
    entries: BTreeMap<TerminalId, (u64, Latest)>,
    /// The sessions the daemon lists. Those of an earlier daemon are kept for
    /// when they are, and told to nobody until then.
    listed: BTreeSet<TerminalId>,
    unwritten: BTreeSet<TerminalId>,
    mark: Mark,
}

impl Default for Exchanges {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            listed: BTreeSet::new(),
            unwritten: BTreeSet::new(),
            mark: Mark {
                daemon: uuid::Uuid::new_v4(),
                change: 0,
            },
        }
    }
}

impl Exchanges {
    pub(super) fn restored(saved: Vec<(TerminalId, Latest)>) -> Self {
        Self {
            entries: saved
                .into_iter()
                .map(|(id, latest)| (id, (0, latest)))
                .collect(),
            ..Self::default()
        }
    }

    /// The next change, by which a client that has read up to the last one
    /// is told.
    fn change(&mut self) -> u64 {
        self.mark.change += 1;
        self.mark.change
    }

    fn put(&mut self, id: TerminalId, latest: Latest) {
        self.listed.insert(id);
        if self
            .entries
            .get(&id)
            .is_none_or(|(_, before)| *before != latest)
        {
            let change = self.change();
            self.entries.insert(id, (change, latest));
            self.unwritten.insert(id);
        }
    }

    /// What `id`'s provider process says. What one read back from its history
    /// stands in for an exchange nobody saw, and leaves one that was saved.
    pub(super) fn observe(&mut self, id: TerminalId, latest: &Latest) {
        let seen = latest.started_at.is_some();
        if seen || !(latest.is_empty() || self.entries.contains_key(&id)) {
            self.put(id, latest.clone());
        }
    }

    /// An agent in a terminal, of which only its state is known.
    pub(super) fn terminal(&mut self, id: TerminalId, state: ActivityState, now: u64) {
        let before = self.entries.get(&id).map(|(_, latest)| latest);
        let under_way = before
            .is_some_and(|latest| latest.started_at.is_some() && latest.finished_at.is_none());
        let latest = match state {
            ActivityState::Working if !under_way => Latest {
                started_at: Some(now),
                ..Latest::default()
            },
            ActivityState::Idle if under_way => Latest {
                started_at: before.and_then(|latest| latest.started_at),
                finished_at: Some(now),
                ..Latest::default()
            },
            _ => {
                self.listed(id);
                return;
            }
        };
        self.put(id, latest);
    }

    /// The daemon lists `id` from now on, with what was saved of it.
    pub(super) fn listed(&mut self, id: TerminalId) {
        if self.listed.insert(id) && self.entries.contains_key(&id) {
            let change = self.change();
            if let Some((at, _)) = self.entries.get_mut(&id) {
                *at = change;
            }
        }
    }

    pub(super) fn left(&mut self, id: TerminalId) {
        self.listed.remove(&id);
    }

    /// The exchanges changed since `mark`, which cost a look at each entry's
    /// count when none have.
    pub(super) fn since(&self, mark: Option<Mark>) -> Reply {
        let known = mark
            .filter(|mark| mark.daemon == self.mark.daemon)
            .map(|mark| mark.change);
        let chats = if known == Some(self.mark.change) {
            Vec::new()
        } else {
            self.entries
                .iter()
                .filter(|(id, (change, _))| {
                    known.is_none_or(|known| *change > known) && self.listed.contains(id)
                })
                .map(|(&session, (_, latest))| Chat {
                    session,
                    latest: latest.clone(),
                })
                .collect()
        };
        Reply {
            mark: self.mark,
            all: known.is_none(),
            chats,
        }
    }

    pub(super) fn has_unwritten(&self) -> bool {
        !self.unwritten.is_empty()
    }

    pub(super) fn take_unwritten(&mut self) -> Vec<(TerminalId, Latest)> {
        std::mem::take(&mut self.unwritten)
            .into_iter()
            .filter_map(|id| Some((id, self.entries.get(&id)?.1.clone())))
            .collect()
    }

    pub(super) fn write_again(&mut self, ids: impl Iterator<Item = TerminalId>) {
        self.unwritten.extend(ids);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(id: u128) -> TerminalId {
        TerminalId::from_uuid(uuid::Uuid::from_u128(id))
    }

    fn asked(text: &str, at: u64) -> Latest {
        Latest {
            asked: text.into(),
            started_at: Some(at),
            ..Latest::default()
        }
    }

    fn told(reply: &Reply) -> Vec<TerminalId> {
        reply.chats.iter().map(|chat| chat.session).collect()
    }

    #[test]
    fn a_client_is_told_only_what_changed_since_it_last_read() {
        let mut exchanges = Exchanges::default();
        exchanges.observe(id(1), &asked("One", 1));
        exchanges.observe(id(2), &asked("Two", 2));
        let first = exchanges.since(None);
        assert!(first.all);
        assert_eq!(told(&first), [id(1), id(2)]);
        // Nothing new, nor the same thing again.
        exchanges.observe(id(1), &asked("One", 1));
        let same = exchanges.since(Some(first.mark));
        assert!(!same.all && same.chats.is_empty());
        assert_eq!(same.mark, first.mark);

        exchanges.observe(id(2), &asked("Two again", 3));
        let next = exchanges.since(Some(first.mark));
        assert!(!next.all);
        assert_eq!(told(&next), [id(2)]);
        // A mark from another daemon counts something else.
        let mut other = Exchanges::default();
        other.observe(id(3), &asked("Three", 1));
        let fresh = other.since(Some(next.mark));
        assert!(fresh.all);
        assert_eq!(told(&fresh), [id(3)]);
    }

    #[test]
    fn what_was_saved_is_told_once_its_chat_is_listed_again() {
        let mut exchanges =
            Exchanges::restored(vec![(id(1), asked("One", 1)), (id(2), asked("Two", 1))]);
        let before = exchanges.since(None);
        assert!(before.chats.is_empty());
        exchanges.listed(id(1));
        // It has read nothing, and then its history, whose times are not all
        // known.
        let read_back = Latest {
            asked: "One, read back".into(),
            ..Latest::default()
        };
        exchanges.observe(id(1), &Latest::default());
        exchanges.observe(id(1), &read_back);
        let after = exchanges.since(Some(before.mark));
        assert_eq!(told(&after), [id(1)]);
        assert_eq!(after.chats[0].latest.asked, "One");
        assert!(!exchanges.has_unwritten());
        exchanges.left(id(1));
        assert!(exchanges.since(None).chats.is_empty());
        // Of a chat from before exchanges were kept, history is all there is.
        exchanges.observe(id(3), &read_back);
        assert_eq!(told(&exchanges.since(None)), [id(3)]);
        assert!(exchanges.has_unwritten());
    }

    #[test]
    fn an_agent_in_a_terminal_has_the_times_of_its_work() {
        let mut exchanges = Exchanges::default();
        let times = |exchanges: &Exchanges| {
            exchanges
                .entries
                .get(&id(1))
                .map(|(_, latest)| (latest.started_at, latest.finished_at))
        };
        // At rest when first seen: nobody knows since when.
        exchanges.terminal(id(1), ActivityState::Idle, 5);
        assert_eq!(times(&exchanges), None);
        exchanges.terminal(id(1), ActivityState::Working, 10);
        exchanges.terminal(id(1), ActivityState::Working, 20);
        exchanges.terminal(id(1), ActivityState::Approval, 30);
        assert_eq!(times(&exchanges), Some((Some(10), None)));
        exchanges.terminal(id(1), ActivityState::Idle, 40);
        exchanges.terminal(id(1), ActivityState::Idle, 50);
        assert_eq!(times(&exchanges), Some((Some(10), Some(40))));
        exchanges.terminal(id(1), ActivityState::Working, 60);
        assert_eq!(times(&exchanges), Some((Some(60), None)));
    }
}
