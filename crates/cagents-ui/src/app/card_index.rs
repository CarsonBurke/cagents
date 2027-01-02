use std::cell::Cell;
use std::collections::HashMap;

use crate::model::{CardId, CardKind, Cards, TerminalId};

use super::reconciliation_timing::{Stage, measure};

/// Cached open utility-pane IDs keyed on [`Cards::structural_revision`].
#[derive(Clone, Copy, Default)]
struct UtilityCache {
    revision: Option<u64>,
    cards: [Option<CardId>; 4],
    /// True only if more than one open card exists for any utility kind
    /// (prevented in production by `retire_duplicate_utility_cards`, possible
    /// in synthetic tests that push directly to `durable.cards`).
    has_duplicates: bool,
}

fn utility_slot(kind: &CardKind) -> Option<usize> {
    match kind {
        CardKind::Settings => Some(0),
        CardKind::Accounts => Some(1),
        CardKind::Automations => Some(2),
        CardKind::Work => Some(3),
        _ => None,
    }
}

/// Positions in the saved card list, open singleton utility panes, and closed
/// cards grouped by terminal. Workspace snapshots share the revision while the
/// index keys agree.
#[derive(Default)]
pub(super) struct CardIndex {
    revision: Option<u64>,
    pub(super) positions: HashMap<CardId, usize>,
    closed_terminals: HashMap<TerminalId, ClosedSources>,
    utility: Cell<UtilityCache>,
}

/// Two distinct sources guarantee there is one other than the queried card.
enum ClosedSources {
    One(CardId),
    Multiple,
}

impl CardIndex {
    pub(super) fn rebuild(&mut self, cards: &Cards) -> bool {
        if self.is_current(cards) {
            return false;
        }

        let _timing = measure(Stage::IndexRebuild);
        self.positions.clear();
        self.closed_terminals.clear();
        let revision = cards.structural_revision();
        let mut utility = UtilityCache {
            revision: Some(revision),
            ..UtilityCache::default()
        };
        for (index, card) in cards.iter().enumerate() {
            self.positions.insert(card.id, index);
            if card.existence.is_open() {
                if let Some(slot) = utility_slot(&card.kind) {
                    if utility.cards[slot].is_none() {
                        utility.cards[slot] = Some(card.id);
                    } else {
                        utility.has_duplicates = true;
                    }
                }
            } else if let CardKind::Terminal(session) = &card.kind {
                self.closed_terminals
                    .entry(session.id)
                    .and_modify(|sources| {
                        if let ClosedSources::One(id) = sources
                            && *id != card.id
                        {
                            *sources = ClosedSources::Multiple;
                        }
                    })
                    .or_insert(ClosedSources::One(card.id));
            }
        }
        self.utility.set(utility);
        self.revision = Some(revision);
        true
    }

    pub(super) fn is_current(&self, cards: &Cards) -> bool {
        self.revision == Some(cards.structural_revision())
    }

    fn utility_cache(&self, cards: &Cards) -> UtilityCache {
        let revision = cards.structural_revision();
        let cached = self.utility.get();
        if cached.revision == Some(revision) {
            return cached;
        }
        let mut fresh = UtilityCache {
            revision: Some(revision),
            ..UtilityCache::default()
        };
        for card in cards {
            if card.existence.is_open()
                && let Some(slot) = utility_slot(&card.kind)
            {
                if fresh.cards[slot].is_none() {
                    fresh.cards[slot] = Some(card.id);
                } else {
                    fresh.has_duplicates = true;
                }
            }
        }
        self.utility.set(fresh);
        fresh
    }

    pub(super) fn utility_card(&self, cards: &Cards, kind: &CardKind) -> Option<CardId> {
        let Some(slot) = utility_slot(kind) else {
            return cards
                .iter()
                .find(|card| card.existence.is_open() && card.kind == *kind)
                .map(|card| card.id);
        };
        self.utility_cache(cards).cards[slot]
    }

    pub(super) fn has_duplicate_utility(&self, cards: &Cards) -> bool {
        self.utility_cache(cards).has_duplicates
    }

    pub(super) fn position(&self, cards: &Cards, id: CardId) -> Option<usize> {
        let indexed = self.positions.get(&id).copied();
        if self.is_current(cards) {
            return indexed;
        }
        indexed
            .filter(|index| cards.get(*index).is_some_and(|card| card.id == id))
            .or_else(|| {
                #[cfg(test)]
                super::terminal_output_tests::record_card_lookup_scan();
                let _timing = measure(Stage::CardLookupScan);
                cards.iter().position(|card| card.id == id)
            })
    }

    /// Restoration may change cards midway through a reconciliation. Walk the
    /// changed list on those calls, deferring the rebuild to the next batch.
    pub(super) fn closed_terminal_elsewhere(
        &self,
        cards: &Cards,
        card: CardId,
        terminal: TerminalId,
    ) -> bool {
        if self.is_current(cards) {
            return self
                .closed_terminals
                .get(&terminal)
                .is_some_and(|sources| match sources {
                    ClosedSources::One(id) => *id != card,
                    ClosedSources::Multiple => true,
                });
        }
        #[cfg(test)]
        super::terminal_output_tests::record_card_lookup_scan();
        let _timing = measure(Stage::ArchivedTerminalScan);
        cards.iter().any(|source| {
            source.id != card
                && !source.existence.is_open()
                && matches!(&source.kind, CardKind::Terminal(session) if session.id == terminal)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CardState, Existence, Tombstone};

    fn utility_state(kind: CardKind) -> CardState {
        CardState {
            id: CardId::new(),
            generation: 0,
            title: String::new(),
            width_fraction: 0.5,
            existence: Existence::Open,
            kind,
        }
    }

    fn closed_existence() -> Existence {
        Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 0,
                reason: Some("closed".into()),
            },
        }
    }

    #[test]
    fn utility_card_cache_invalidates_on_open_close_reopen_kind_change_and_remove() {
        let mut index = CardIndex::default();
        let mut cards = Cards::new();

        for kind in [
            CardKind::Settings,
            CardKind::Accounts,
            CardKind::Automations,
            CardKind::Work,
        ] {
            assert_eq!(index.utility_card(&cards, &kind), None);
        }
        assert!(!index.has_duplicate_utility(&cards));

        // Open a utility card without calling `rebuild`: lazy cache refreshes.
        let settings = utility_state(CardKind::Settings);
        let settings_id = settings.id;
        cards.push(settings);
        assert_eq!(
            index.utility_card(&cards, &CardKind::Settings),
            Some(settings_id)
        );
        assert_eq!(index.utility_card(&cards, &CardKind::Automations), None);

        // Rebuild populates all utility slots in the same pass.
        let automations = utility_state(CardKind::Automations);
        let automations_id = automations.id;
        cards.push(automations);
        assert!(index.rebuild(&cards));
        assert_eq!(
            index.utility_card(&cards, &CardKind::Settings),
            Some(settings_id)
        );
        assert_eq!(
            index.utility_card(&cards, &CardKind::Automations),
            Some(automations_id)
        );

        // Closing invalidates via structural_revision.
        cards[0].existence = closed_existence();
        assert_eq!(index.utility_card(&cards, &CardKind::Settings), None);
        assert_eq!(
            index.utility_card(&cards, &CardKind::Automations),
            Some(automations_id)
        );

        // Reopening restores the cached lookup.
        cards[0].existence = Existence::Open;
        assert_eq!(
            index.utility_card(&cards, &CardKind::Settings),
            Some(settings_id)
        );

        // Mutating card.kind in place invalidates structural_revision too.
        cards[0].kind = CardKind::Work;
        assert_eq!(index.utility_card(&cards, &CardKind::Settings), None);
        assert_eq!(
            index.utility_card(&cards, &CardKind::Work),
            Some(settings_id)
        );

        // Duplicate open utility cards preserve first-match semantics and set the flag.
        let second_work = utility_state(CardKind::Work);
        cards.push(second_work);
        assert_eq!(
            index.utility_card(&cards, &CardKind::Work),
            Some(settings_id)
        );
        assert!(index.has_duplicate_utility(&cards));

        // Removing the first returns the second and clears has_duplicates.
        let second_work_id = cards[2].id;
        cards.remove(0);
        assert_eq!(
            index.utility_card(&cards, &CardKind::Work),
            Some(second_work_id)
        );
        assert!(!index.has_duplicate_utility(&cards));
    }
}
