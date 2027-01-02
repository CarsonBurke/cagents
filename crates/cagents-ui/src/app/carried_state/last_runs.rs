//! What each chat's agent last ran with, for a window opened again before the
//! agent is, as after an update that leaves only the chat's saved history.

use super::*;
use chat_ui::LastRun;

/// A chat's [`LastRun`].
pub(super) const LAST_RUN: &str = "chat.last_run";

#[derive(Default)]
pub(super) struct LastRuns {
    /// What chats have still to take up, each once its pane opens.
    owed: HashMap<CardId, LastRun>,
    /// What was last handed over for each chat, after the publication it was
    /// read from.
    told: HashMap<CardId, ((chat_ui::Target, u64), LastRun)>,
    /// How many panes there were when these were last gone through.
    cards: usize,
}

impl Cagents {
    pub(super) fn carry_last_runs(&mut self) {
        self.forget_last_runs_of_closed_chats();
        let State {
            store, last_runs, ..
        } = &mut self.carried;
        let Some(store) = store else {
            return;
        };
        for (&card, runtime) in &self.cards {
            let CardRuntime::Chat(runtime) = runtime else {
                continue;
            };
            let shown = runtime.shown_publication();
            let told = last_runs.told.get(&card);
            if told.is_some_and(|(seen, _)| *seen == shown) {
                continue;
            }
            // Where nothing is known of it, what an earlier run left stays: it
            // says itself which conversation it is of.
            let Some(run) = runtime.known_run() else {
                continue;
            };
            if told.is_none_or(|(_, told)| *told != run) {
                store.keep(CarriedKey::Card(card), LAST_RUN, &run);
            }
            last_runs.told.insert(card, (shown, run));
        }
    }

    /// Carries nothing for the chats that were closed since.
    fn forget_last_runs_of_closed_chats(&mut self) {
        let cards = self.durable.cards.len();
        if std::mem::replace(&mut self.carried.last_runs.cards, cards) == cards {
            return;
        }
        let runs = &self.carried.last_runs;
        let closed: Vec<_> = (runs.told.keys())
            .chain(runs.owed.keys())
            .filter(|card| self.card_state(**card).is_none())
            .copied()
            .collect();
        for card in closed {
            self.carried.last_runs.told.remove(&card);
            self.carried.last_runs.owed.remove(&card);
            self.carried
                .set::<()>(CarriedKey::Card(card), LAST_RUN, None);
        }
    }

    pub(super) fn restore_last_runs(&mut self) {
        for card in self.carried.found.cards(LAST_RUN) {
            let key = CarriedKey::Card(card);
            let found = self.carried.found.take::<LastRun>(key, LAST_RUN);
            // The chat may have run with something else in a window of a
            // version without this.
            match found.filter(|(_, missed)| !missed && self.card_state(card).is_some()) {
                Some((run, _)) => {
                    self.carried.last_runs.owed.insert(card, run);
                }
                None => self.carried.set::<()>(key, LAST_RUN, None),
            }
        }
    }

    /// Hands each chat whose pane has opened what the process before this one
    /// knew of it.
    pub(super) fn take_up_last_runs(&mut self) {
        let owed = &mut self.carried.last_runs.owed;
        if owed.is_empty() {
            return;
        }
        for (card, runtime) in &mut self.cards {
            if let CardRuntime::Chat(runtime) = runtime
                && let Some(run) = owed.remove(card)
            {
                runtime.take_up_last_run(run);
            }
        }
    }
}
