//! Throwing away what a closed chat never sent. Until the picker closes or a
//! chat is opened from it, that only takes it off the list, so Undo has
//! nothing to restore and a window that ends meanwhile still keeps it.
use super::*;
use crate::model::KeptChatDraft;

/// Unsent work taken off the list, to be let go of once Undo no longer can
/// bring it back.
pub(super) struct Discarded {
    /// The row that listed it.
    row: CardId,
    unsent: Box<unsent::Unsent>,
    /// Each closed pane that keeps some of it, with what it kept.
    drafts: Vec<(CardId, KeptChatDraft)>,
}

impl Cagents {
    /// The closed panes whose drafts `row` lists as its unsent work, where all
    /// of it can be let go of. Queued messages can't: their agent, or the
    /// daemon that has them, may still give them back.
    fn discardable_drafts(&self, row: &Row) -> Vec<CardId> {
        let (Source::Saved(entry), Some(_)) = (&row.source, &row.unsent) else {
            return Vec::new();
        };
        // A chat that is opening may take it back, and an agent not known to
        // have stopped may still send some of it.
        if self.resume_ui.loading
            || self.workspace_write_held()
            || self.has_background_close(&entry.session)
        {
            return Vec::new();
        }
        if entry.open {
            return self.closed_panes_of_open_chat(entry);
        }
        let draft = self
            .durable
            .kept_chat_drafts
            .get(&entry.card)
            .or_else(|| self.carried.aside_kept_draft(entry.card));
        draft
            .filter(|draft| draft.waiting.is_empty())
            .map(|_| entry.card)
            .into_iter()
            .collect()
    }

    /// Whether what the closed pane `card` keeps was thrown away, though Undo
    /// may still bring it back.
    pub(super) fn is_discarded(&self, card: CardId) -> bool {
        let mut drafts = self.resume_ui.discarded.iter().flat_map(|it| &it.drafts);
        drafts.any(|(kept, _)| *kept == card)
    }

    pub(super) fn offers_discard(&self, row: &Row) -> bool {
        self.resume_ui.open && !self.discardable_drafts(row).is_empty()
    }

    /// Whether Delete throws away what the chosen chat holds unsent, rather
    /// than a letter of the search.
    pub(super) fn delete_discards(&self) -> bool {
        self.resume_ui.query.is_empty()
            && self
                .resume_ui
                .selected_row()
                .is_some_and(|row| self.offers_discard(row))
    }

    pub(super) fn discard_unsent(&mut self, card: CardId) -> Task<Message> {
        let rows = &self.resume_ui.rows;
        let Some(at) = rows.iter().position(|row| row.card == card) else {
            return Task::none();
        };
        let cards = self.discardable_drafts(&rows[at]);
        let drafts: Vec<_> = cards
            .into_iter()
            .filter_map(|card| {
                Some((
                    card,
                    self.durable
                        .kept_chat_drafts
                        .get(&card)
                        .or_else(|| self.carried.aside_kept_draft(card))?
                        .clone(),
                ))
            })
            .collect();
        if drafts.is_empty() {
            return Task::none();
        }
        let state = &mut self.resume_ui;
        let Some(unsent) = state.rows[at].unsent.take() else {
            return Task::none();
        };
        state.rows[at].index();
        // Without its unsent message there is nothing to go back to.
        state.rows[at].gone = state.rows[at].never_started();
        state.invalidate_row_caches();
        state.discarded.push(Discarded {
            row: card,
            unsent,
            drafts,
        });
        self.relist_around(card)
    }

    /// Lists again what was thrown away last.
    pub(super) fn undo_discard_unsent(&mut self) -> Task<Message> {
        let state = &mut self.resume_ui;
        let Some(discarded) = state.discarded.pop() else {
            return Task::none();
        };
        if let Some(row) = state.rows.iter_mut().find(|row| row.card == discarded.row) {
            row.unsent = Some(discarded.unsent);
            row.gone = false;
            row.index();
            state.invalidate_row_caches();
        }
        self.relist_around(discarded.row)
    }

    /// Lists the rows anew, choosing `card`, or the one that takes its place
    /// where it is no longer listed.
    fn relist_around(&mut self, card: CardId) -> Task<Message> {
        let was = self.resume_ui.selected_index().unwrap_or_default();
        self.resume_ui.returning = None;
        self.resume_rows_changed(None);
        let state = &mut self.resume_ui;
        let mut listed = state.visible.iter().map(|&index| &state.rows[index]);
        state.selected = listed
            .position(|row| row.card == card)
            .or_else(|| Some(was.min(state.visible.len().checked_sub(1)?)));
        // The search keeps the keyboard, whichever way it was asked.
        Task::batch([
            self.reveal_resume_selection(),
            iced::widget::operation::focus(focus_id()).map(cosmic::Action::App),
        ])
    }

    /// Lets go of what was thrown away. What changed since stays kept.
    pub(super) fn finish_discards(&mut self) {
        let discarded = std::mem::take(&mut self.resume_ui.discarded);
        if discarded.is_empty() || self.workspace_write_held() {
            return;
        }
        for (card, listed) in discarded.into_iter().flat_map(|it| it.drafts) {
            if self.durable.kept_chat_drafts.get(&card) == Some(&listed) {
                self.discard_kept_text(card);
            } else if self.carried.aside_kept_draft(card) == Some(&listed) {
                self.carried.forget_aside_kept_draft(card);
            }
        }
        self.persist();
    }
}
