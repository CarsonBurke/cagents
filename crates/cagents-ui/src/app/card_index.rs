use std::collections::HashMap;

use crate::model::{CardId, CardKind, Cards, TerminalId};

use super::reconciliation_timing::{Stage, measure};

/// Positions in the saved card list, and closed cards grouped by terminal.
/// Workspace snapshots share the revision while the index keys agree.
#[derive(Default)]
pub(super) struct CardIndex {
    revision: Option<u64>,
    pub(super) positions: HashMap<CardId, usize>,
    closed_terminals: HashMap<TerminalId, ClosedSources>,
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
        for (index, card) in cards.iter().enumerate() {
            self.positions.insert(card.id, index);
            if !card.existence.is_open()
                && let CardKind::Terminal(session) = &card.kind
            {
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
        self.revision = Some(cards.structural_revision());
        true
    }

    pub(super) fn is_current(&self, cards: &Cards) -> bool {
        self.revision == Some(cards.structural_revision())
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
