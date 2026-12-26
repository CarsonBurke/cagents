//! The open palette, as the window's next process opens it again.

use super::*;

#[derive(Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(in crate::app) struct KeptPalette {
    query: String,
    /// The result highlighted, by its [`name`].
    selected: Option<String>,
    /// The pane being moved to another channel, and whether to another
    /// project's.
    moves: Option<CardId>,
    moves_elsewhere: bool,
}

/// What `entry` is known by in every process.
fn name(entry: &Entry) -> String {
    match (&entry.identity, entry_key(&entry.message)) {
        (Some(EntryIdentity::MovePane(_, channel)), _) => RecentKey::Channel(*channel).to_key(),
        (_, Some(key)) => key,
        _ => format!("label:{}", entry.label),
    }
}

impl Cagents {
    /// The open palette, for the window's next process. A shortcut being
    /// recorded isn't among it: that process would take the first key pressed
    /// in it. Nor is the picker of a slot's pane, which is about a layout that
    /// may be another by then, nor a saved command that was sent to run: Enter
    /// would run it a second time.
    pub(in crate::app) fn kept_palette(&self) -> Option<KeptPalette> {
        let palette = &self.palette;
        let query = palette.query.as_ref()?;
        let sent = (palette.command_run.as_ref()).is_some_and(|run| !run.is_asking());
        if palette.slot_pick.is_some() || sent {
            return None;
        }
        let selected = match (&palette.command_run, &palette.returning) {
            // What was typed for it is kept apart, and found with it.
            (Some(run), _) => Some(RecentKey::SavedCommand(run.command_id()).to_key()),
            (None, Some(returning)) => Some(returning.clone()),
            (None, None) => (self.selected_palette_index())
                .and_then(|index| palette.results().nth(index))
                .map(name),
        };
        Some(KeptPalette {
            query: query.clone(),
            selected,
            moves: palette.move_pane,
            moves_elsewhere: palette.move_elsewhere,
        })
    }

    pub(in crate::app) fn hash_kept_palette(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        let palette = &self.palette;
        let Some(query) = palette.query.as_ref() else {
            false.hash(state);
            return;
        };
        let sent = (palette.command_run.as_ref()).is_some_and(|run| !run.is_asking());
        if palette.slot_pick.is_some() || sent {
            false.hash(state);
            return;
        }
        true.hash(state);
        query.hash(state);
        match (&palette.command_run, &palette.returning) {
            (Some(run), _) => {
                0u8.hash(state);
                run.command_id().hash(state);
            }
            (None, Some(returning)) => {
                1u8.hash(state);
                returning.hash(state);
            }
            (None, None) => match self
                .selected_palette_index()
                .and_then(|index| palette.results().nth(index))
            {
                None => 2u8.hash(state),
                Some(entry) => match (&entry.identity, RecentKey::from_message(&entry.message)) {
                    (Some(EntryIdentity::MovePane(_, channel)), _) => {
                        3u8.hash(state);
                        channel.hash(state);
                    }
                    (_, Some(key)) => {
                        4u8.hash(state);
                        key.hash(state);
                    }
                    (_, None) => {
                        5u8.hash(state);
                        entry.label.hash(state);
                    }
                },
            },
        }
        palette.move_pane.hash(state);
        palette.move_elsewhere.hash(state);
    }

    pub(in crate::app) fn reopen_palette(&mut self, kept: KeptPalette) -> Task<Message> {
        if self.inputs_blocked_over_quick_chat()
            || (kept.moves).is_some_and(|card| self.card_state(card).is_none())
        {
            return Task::none();
        }
        let shown = self.show_palette_page_with_mode(kept.query, |palette| {
            palette.move_pane = kept.moves;
            palette.move_elsewhere = kept.moves_elsewhere;
        });
        if kept.selected.is_none() {
            return shown;
        }
        self.palette.selected = None;
        self.palette.returning = kept.selected;
        self.highlight_returning_entry();
        shown.chain(self.reveal_palette_selection())
    }

    /// Whether the result to highlight again may yet be listed. A saved
    /// command would be, once they are read.
    pub(super) fn awaits_returning_entry(&self) -> bool {
        let read = matches!(self.commands.catalog, crate::command_ui::Catalog::Read);
        (self.palette.returning.as_deref()).is_some_and(|returning| {
            let command = matches!(
                RecentKey::parse(returning),
                Some(RecentKey::SavedCommand(_))
            );
            !(command && read)
        })
    }

    /// Highlights the result that was as the window's last process ended, once
    /// it is listed.
    pub(super) fn highlight_returning_entry(&mut self) {
        let Some(returning) = self.palette.returning.as_deref() else {
            return;
        };
        let highlighted = (self.palette.results())
            .find(|entry| name(entry) == returning)
            .and_then(|entry| entry.identity.clone());
        if highlighted.is_some() {
            self.palette.returning = None;
            self.palette.selected = highlighted;
        }
    }
}
