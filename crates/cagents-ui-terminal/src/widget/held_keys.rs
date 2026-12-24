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

use cagents::terminal::{KeyInput, TerminalSendError};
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
        self.0.iter().any(|held| held.physical == physical)
    }

    /// Notes a press, or a repeat of one, that `terminal` accepted.
    pub fn press(&mut self, physical: Physical, release: KeyInput, terminal: &TerminalSurface) {
        if !self.contains(physical) {
            self.0.push(HeldKey {
                physical,
                release,
                terminal: terminal.clone(),
            });
        }
    }

    /// The keyboard released this key itself.
    pub fn forget(&mut self, physical: Physical) {
        self.0.retain(|held| held.physical != physical);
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
