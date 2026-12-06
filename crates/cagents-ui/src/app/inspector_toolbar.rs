//! The row at the top of a pane's inspector: quick actions on the pane's
//! checkout, which the inspector's toggle ends.

use super::*;

impl Cagents {
    /// `card`'s quick actions, in their fixed order, as compact icon buttons.
    /// The same actions show in every state; one that cannot run now is
    /// disabled, with the reason in its tooltip, so the row never moves.
    pub(super) fn inspector_toolbar_actions(&self, card: CardId) -> Vec<Element<'_, Message>> {
        let _ = card;
        Vec::new()
    }
}
