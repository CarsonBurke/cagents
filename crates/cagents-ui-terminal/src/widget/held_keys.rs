//! The keys a terminal's program was sent the press of and not yet the
//! release.
//!
//! A key can come up where this terminal never hears of it: a shortcut moved
//! the focus while it was down, the window lost the keyboard, or the pane was
//! taken off the screen. A program that reads releases would then take the
//! key for held until its next press, so the terminal releases it on leaving.
//!
//! Only presses this widget sent are released, never pressed again. The
//! terminal's worker drops the release of a key it doesn't hold, so the one the
//! keyboard sends after the focus returns doesn't reach the program twice.

use cagents::terminal::{KeyInput, KeyModifiers, TerminalSendError};
use cagents_terminal_client::TerminalSurface;
use cosmic::iced::keyboard::key::Physical;

#[derive(Default)]
pub(super) struct HeldKeys(Vec<HeldKey>);

struct HeldKey {
    physical: Physical,
    /// The release of the press the program was sent, with its modifiers.
    release: KeyInput,
    /// The terminal that took the press, which the pane may since have left.
    terminal: TerminalSurface,
}

impl HeldKeys {
    pub fn contains(&self, physical: Physical) -> bool {
        self.held(physical).is_some()
    }

    /// The release owed for a key still down, naming the key as its press did.
    pub fn held(&self, physical: Physical) -> Option<&KeyInput> {
        self.0
            .iter()
            .find(|held| held.physical == physical)
            .map(|held| &held.release)
    }

    /// Notes a press, or a repeat of one, that `terminal` accepted. A new press
    /// of a key held already means that its release was never heard, so what the
    /// earlier press named is let go, unless this press names it again.
    pub fn press(
        &mut self,
        physical: Physical,
        release: KeyInput,
        repeat: bool,
        terminal: &TerminalSurface,
    ) {
        let held = self.0.iter().position(|held| held.physical == physical);
        if repeat && held.is_some() {
            return;
        }
        if let Some(old) = held.map(|index| self.0.swap_remove(index))
            && (old.release.key != release.key
                || old.terminal.terminal_id() != terminal.terminal_id())
        {
            let _ = old.terminal.key(old.release);
        }
        self.0.push(HeldKey {
            physical,
            release,
            terminal: terminal.clone(),
        });
    }

    /// Sends the release of a key that came up, or returns `None` when the
    /// program was sent no press of it. The key keeps the name its press had: a
    /// Shift or Num Lock that changed since would make a keypad key another
    /// one, and leave the first held. One a busy terminal refused is still
    /// owed, and goes when the terminal is left.
    pub fn release_key(
        &mut self,
        physical: Physical,
        modifiers: KeyModifiers,
    ) -> Option<Result<(), TerminalSendError>> {
        let index = self.0.iter().position(|held| held.physical == physical)?;
        let held = &self.0[index];
        let sent = held.terminal.key(KeyInput {
            modifiers,
            ..held.release.clone()
        });
        if !matches!(sent, Err(TerminalSendError::Full)) {
            self.0.swap_remove(index);
        }
        Some(sent)
    }

    /// Sends the release of every key still down. Returns false when a busy
    /// terminal left some to send again.
    pub fn release(&mut self) -> bool {
        self.0.retain(|held| {
            matches!(
                held.terminal.key(held.release.clone()),
                Err(TerminalSendError::Full)
            )
        });
        self.0.is_empty()
    }
}

/// A pane taken off the screen, as by switching tabs, gets no further event.
impl Drop for HeldKeys {
    fn drop(&mut self) {
        self.release();
    }
}
