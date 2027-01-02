//! What a person sees: places in conversations, what is unfolded, open menus
//! and dialogs, and the window itself.

use super::*;
use chat_ui::carried_look::{Owed, Told};

/// A chat's `Places`, handed over as its transcript is drawn.
pub(super) const PLACES: &str = "chat.places";
/// A chat's `Look`.
pub(super) const LOOK: &str = "chat.look";
/// The messages a chat's reader has before them: its `Rows`.
pub(super) const ROWS: &str = "chat.rows";

#[derive(Default)]
pub(super) struct Looks {
    /// What chats have still to take up, each once it is shown.
    owed: HashMap<CardId, Owed>,
    /// The stamp each chat's look was last handed over at.
    chats: HashMap<CardId, u64>,
    rows: HashMap<CardId, Told>,
    /// How many panes there were when `chats` was last gone through.
    cards: usize,
}

impl Looks {
    pub(super) fn has_owed(&self) -> bool {
        !self.owed.is_empty()
    }
}

impl Cagents {
    pub(super) fn carry_looks(&mut self) {
        self.forget_closed_chats();
        let State { store, looks, .. } = &mut self.carried;
        let Some(store) = store else {
            return;
        };
        for (&card, runtime) in &self.cards {
            let CardRuntime::Chat(runtime) = runtime else {
                continue;
            };
            if !runtime.has_a_look() || looks.owed.contains_key(&card) {
                continue;
            }
            let key = CarriedKey::Card(card);
            runtime.tell_rows(looks.rows.entry(card).or_default(), |rows| match rows {
                Some(rows) => store.keep(key, ROWS, rows),
                None => store.forget(key, ROWS),
            });
            let stamp = runtime.look_stamp();
            if looks.chats.insert(card, stamp) == Some(stamp) {
                continue;
            }
            match runtime.look() {
                Some(look) => store.keep(key, LOOK, &look),
                None => store.forget(key, LOOK),
            }
            // Whose places they are is part of what the stamp says.
            let store = Rc::downgrade(store);
            runtime.watch_places(move |places| {
                let Some(store) = store.upgrade() else {
                    return;
                };
                match places {
                    Some(places) => store.keep(key, PLACES, &places),
                    None => store.forget(key, PLACES),
                }
            });
        }
    }

    /// Carries nothing for the chats that were closed since.
    fn forget_closed_chats(&mut self) {
        let cards = self.durable.cards.len();
        if std::mem::replace(&mut self.carried.looks.cards, cards) == cards {
            return;
        }
        let looks = &self.carried.looks;
        let closed: Vec<_> = (looks.chats.keys())
            .chain(looks.owed.keys())
            .filter(|card| self.card_state(**card).is_none())
            .copied()
            .collect();
        for card in closed {
            self.carried.looks.chats.remove(&card);
            self.carried.looks.rows.remove(&card);
            self.carried.looks.owed.remove(&card);
            self.carried.forget_look(card);
        }
    }

    /// Takes over how the chats looked as the process before this one ended.
    pub(super) fn restore_looks(&mut self) {
        let found = &self.carried.found;
        let chats: HashSet<_> = [PLACES, LOOK, ROWS]
            .into_iter()
            .flat_map(|facet| found.cards(facet))
            .collect();
        for card in chats {
            let key = CarriedKey::Card(card);
            // One that a version without this had open since isn't how the
            // reader left it.
            let places = self.carried.found.take(key, PLACES);
            let look = self.carried.found.take(key, LOOK);
            let rows = self.carried.found.take(key, ROWS);
            let owed = Owed::new(
                places.and_then(|(places, missed)| (!missed).then_some(places)),
                look.and_then(|(look, missed)| (!missed).then_some(look)),
                rows.and_then(|(rows, missed)| (!missed).then_some(rows)),
            );
            match owed.filter(|_| self.card_state(card).is_some()) {
                Some(owed) => {
                    self.carried.looks.owed.insert(card, owed);
                }
                None => self.carried.forget_look(card),
            }
        }
    }

    /// Has the chat that takes the place of `card`'s in the same conversation,
    /// as when a message from elsewhere resumed it, look as this one does.
    pub(in crate::app) fn leave_look_to_successor(&mut self, card: CardId) {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return;
        };
        // One that never took up what it is owed leaves that as it is.
        if !self.carried.looks.owed.contains_key(&card)
            && let Some(owed) = runtime.left_to_successor()
        {
            self.carried.looks.owed.insert(card, owed);
        }
    }

    /// Has each chat that is shown for the first time look as the process
    /// before this one left it. Runs in the update that gives it its messages,
    /// so that no frame shows it otherwise.
    pub(in crate::app) fn take_up_looks(&mut self) -> Option<Task<Message>> {
        let ready: Vec<_> = (self.carried.looks.owed.keys())
            .filter_map(|card| match self.cards.get(card) {
                Some(CardRuntime::Chat(runtime)) if runtime.has_a_look() => Some(runtime.target),
                _ => None,
            })
            .collect();
        let mut tasks = Vec::new();
        for target in ready {
            let Some(mut owed) = self.carried.looks.owed.remove(&target.card) else {
                continue;
            };
            let (settled, task) = self.take_up_look(target, &mut owed);
            if !settled {
                self.carried.looks.owed.insert(target.card, owed);
            }
            tasks.push(task);
        }
        (!tasks.is_empty()).then(|| Task::batch(tasks))
    }
}

impl State {
    fn forget_look(&self, card: CardId) {
        for facet in [PLACES, LOOK, ROWS] {
            self.set::<()>(CarriedKey::Card(card), facet, None);
        }
    }
}
