//! What each chat was last asked and last said, and how far each client has
//! read of it.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    agent::ActivityState,
    chat::latest::{Chat, Latest, Mark, Reply},
    model::TerminalId,
};

/// Whether `latest` is still the exchange `before` was, under way, with only
/// something else said on the way.
pub(in crate::host) fn goes_on(before: &Latest, latest: &Latest) -> bool {
    latest.finished_at.is_none()
        && (&before.asked, before.started_at, before.finished_at)
            == (&latest.asked, latest.started_at, None)
}

#[derive(Debug)]
pub(super) struct Exchanges {
    /// Each with the change that brought it, by this daemon's count.
    entries: BTreeMap<TerminalId, (u64, Latest)>,
    unwritten: BTreeSet<TerminalId>,
    mark: Mark,
}

impl Default for Exchanges {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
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
        let before = self.entries.get(&id).map(|(_, before)| before);
        if before == Some(&latest) {
            return;
        }
        // What an agent says on its way is only for whoever is looking: a
        // write for each of its messages would keep the disk busy, and the
        // daemon that restarts reads how the work ended.
        let on_its_way = before.is_some_and(|before| goes_on(before, &latest));
        let change = self.change();
        self.entries.insert(id, (change, latest));
        if !on_its_way {
            self.unwritten.insert(id);
        }
    }

    /// What `id`'s provider process says. What one read back from its history
    /// stands in for an exchange nobody saw. It leaves one that was saved,
    /// except that it gives the answer of one the daemon was lost in.
    pub(super) fn observe(&mut self, id: TerminalId, latest: &Latest) {
        if latest.started_at.is_some() {
            self.put(id, latest.clone());
            return;
        }
        if latest.is_empty() {
            return;
        }
        let Some((_, saved)) = self.entries.get(&id) else {
            self.put(id, latest.clone());
            return;
        };
        let unanswered = saved.said.is_empty() && saved.finished_at.is_none();
        let same = saved.asked == latest.asked
            && latest
                .finished_at
                .is_none_or(|finished| saved.started_at.is_none_or(|started| started <= finished));
        if unanswered && same && !latest.said.is_empty() {
            let answered = Latest {
                asked: saved.asked.clone(),
                started_at: saved.started_at,
                ..latest.clone()
            };
            self.put(id, answered);
            // Nothing says it again until its history is read again.
            self.unwritten.insert(id);
        }
    }

    pub(super) fn forget(&mut self, id: TerminalId) {
        if self.entries.remove(&id).is_some() {
            self.unwritten.insert(id);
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
            state if under_way && state.at_rest() && !state.is_unfinished() => Latest {
                started_at: before.and_then(|latest| latest.started_at),
                finished_at: Some(now),
                ..Latest::default()
            },
            _ => return,
        };
        self.put(id, latest);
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
                .filter(|(_, (change, _))| known.is_none_or(|known| *change > known))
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

    /// Each exchange to save, or `None` for one to delete.
    pub(super) fn take_unwritten(&mut self) -> Vec<(TerminalId, Option<Latest>)> {
        std::mem::take(&mut self.unwritten)
            .into_iter()
            .map(|id| (id, self.entries.get(&id).map(|(_, latest)| latest.clone())))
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

    /// The view reads this every few seconds, so a read that finds nothing new
    /// must stay as small however many agents there are.
    #[test]
    fn with_200_agents_a_read_carries_only_the_ones_that_changed() {
        let words = "word ".repeat(crate::notifications::presentation::PREVIEW_LIMIT / 5);
        let mut exchanges = Exchanges::default();
        for agent in 0..200 {
            let mut latest = asked(&words, agent);
            latest.said = words.clone();
            exchanges.observe(id(u128::from(agent)), &latest);
        }
        let size = |reply: &Reply| serde_json::to_vec(reply).unwrap().len();
        let first = exchanges.since(None);
        assert_eq!(first.chats.len(), 200);
        assert!(size(&first) < 200 * 1024, "{}", size(&first));
        let same = exchanges.since(Some(first.mark));
        assert!(size(&same) < 128, "{}", size(&same));
        let mut latest = asked("One", 1);
        latest.said = "Reading.".into();
        exchanges.observe(id(1), &latest);
        let one = exchanges.since(Some(first.mark));
        assert!(size(&one) < 512, "{}", size(&one));
    }

    #[test]
    fn what_an_agent_says_on_its_way_is_told_but_not_saved() {
        let mut exchanges = Exchanges::default();
        exchanges.observe(id(1), &asked("One", 1));
        assert_eq!(exchanges.take_unwritten().len(), 1);
        let mark = exchanges.since(None).mark;
        let mut latest = asked("One", 1);
        latest.said = "Reading.".into();
        exchanges.observe(id(1), &latest);
        assert_eq!(exchanges.since(Some(mark)).chats[0].latest.said, "Reading.");
        assert!(!exchanges.has_unwritten());
        latest.finished_at = Some(2);
        latest.said = "Read.".into();
        exchanges.observe(id(1), &latest);
        assert_eq!(exchanges.take_unwritten(), [(id(1), Some(latest))]);
    }

    #[test]
    fn history_gives_the_answer_of_an_exchange_the_daemon_was_lost_in() {
        let read_back = |asked: &str, finished_at| Latest {
            asked: asked.into(),
            said: "Reading.".into(),
            started_at: None,
            finished_at,
        };
        let restored = || Exchanges::restored(vec![(id(1), asked("One", 5))]);
        let said = |exchanges: &Exchanges| exchanges.since(None).chats[0].latest.clone();
        for finished_at in [None, Some(7)] {
            let mut exchanges = restored();
            exchanges.observe(id(1), &read_back("One", finished_at));
            let answered = Latest {
                said: "Reading.".into(),
                finished_at,
                ..asked("One", 5)
            };
            assert_eq!(said(&exchanges), answered);
            assert_eq!(exchanges.take_unwritten(), [(id(1), Some(answered))]);
        }
        // An earlier exchange answers nothing, even one asked the same.
        for earlier in [read_back("Zero", None), read_back("One", Some(4))] {
            let mut exchanges = restored();
            exchanges.observe(id(1), &earlier);
            assert_eq!(said(&exchanges), asked("One", 5));
            assert!(!exchanges.has_unwritten());
        }
    }

    #[test]
    fn a_closed_chats_exchange_is_deleted() {
        let mut exchanges = Exchanges::restored(vec![(id(1), asked("One", 1))]);
        exchanges.forget(id(2));
        assert!(!exchanges.has_unwritten());
        exchanges.forget(id(1));
        assert!(exchanges.since(None).chats.is_empty());
        assert_eq!(exchanges.take_unwritten(), [(id(1), None)]);
    }

    #[test]
    fn what_was_saved_outlasts_a_restart_and_what_history_says() {
        let mut exchanges = Exchanges::restored(vec![(id(1), asked("One", 1))]);
        assert_eq!(told(&exchanges.since(None)), [id(1)]);
        // Its process has read nothing, and then its history, whose times are
        // not all known.
        let read_back = Latest {
            asked: "One, read back".into(),
            ..Latest::default()
        };
        exchanges.observe(id(1), &Latest::default());
        exchanges.observe(id(1), &read_back);
        assert_eq!(exchanges.since(None).chats[0].latest.asked, "One");
        assert!(!exchanges.has_unwritten());
        // Of a chat from before exchanges were kept, history is all there is.
        exchanges.observe(id(2), &read_back);
        assert_eq!(told(&exchanges.since(None)), [id(1), id(2)]);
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
        // It waits for a command it started, then finishes and leaves one on.
        exchanges.terminal(id(1), ActivityState::Background, 70);
        assert_eq!(times(&exchanges), Some((Some(60), None)));
        exchanges.terminal(id(1), ActivityState::LeftRunning, 80);
        assert_eq!(times(&exchanges), Some((Some(60), Some(80))));
    }
}
