//! Which surface a held key went down on.
//!
//! A held key keeps repeating wherever the keyboard goes. When its press
//! closes or changes what had it, as Enter answering one automation
//! approval that the next one replaces, or choosing a palette entry that
//! opens another of the palette's pages, the repeats that follow reach
//! whatever shows next. Widgets refuse those repeats themselves
//! (`keyboard::Held`); this does the same for the window's own key
//! handlers, which answer a dialog's focused choice or the palette's
//! selection on Enter. Each acts on a repeat only of the press it saw, on
//! the same instance of the same surface.

use super::*;

/// A surface the window answers keys for, naming the instance that shows:
/// each takes a new name when it opens again or shows something else in
/// its place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Surface {
    /// An automation's approval, by the generation that showed it.
    AutomationApproval(u64),
    /// Terminal ownership recovery, by the generation that opened it.
    SessionRecovery(u64),
    /// The daemon restart confirmation, by the generation of the restart
    /// it offers.
    DaemonHealth(u64),
    /// The palette's page, and the stage of the saved command it runs.
    Palette(palette_ui::Page),
    /// A page's context menu, by its popup.
    #[cfg(feature = "integrated-browser")]
    BrowserMenu(window::Id),
    /// The workspace switcher, by when its hold began.
    WorkspaceSwitcher(Option<Instant>),
}

/// The key last pressed, and the surface that acted on it, if any did.
#[derive(Debug, Default)]
pub(super) struct HeldKey(Option<(keyboard::key::Physical, Surface)>);

impl HeldKey {
    /// Notes a key `event` before any handler sees it: pressed again, the
    /// key has not reached a surface yet.
    pub(super) fn note(&mut self, event: &keyboard::Event) {
        if let keyboard::Event::KeyPressed {
            physical_key,
            repeat: false,
            ..
        } = event
            && self.0.is_some_and(|(key, _)| key == *physical_key)
        {
            self.0 = None;
        }
    }

    /// Forgets which surface the key went down on, when that surface moves
    /// its choice under the key, as a failed answer returning to Cancel
    /// does: the key's repeats then answer nothing.
    pub(super) fn forget(&mut self) {
        self.0 = None;
    }

    /// Whether `surface` may act on the key `event`, which it would act on:
    /// a press, which it then owns, or a repeat of a press it owns.
    pub(super) fn admits(&mut self, event: &keyboard::Event, surface: Surface) -> bool {
        match event {
            keyboard::Event::KeyPressed {
                physical_key,
                repeat: false,
                ..
            } => {
                self.0 = Some((*physical_key, surface));
                true
            }
            keyboard::Event::KeyPressed {
                physical_key,
                repeat: true,
                ..
            } => self.0 == Some((*physical_key, surface)),
            keyboard::Event::KeyReleased { .. } | keyboard::Event::ModifiersChanged(_) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keyboard::key::{Code, Named, Physical};

    fn enter(code: Code, repeat: bool) -> keyboard::Event {
        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::Enter),
            modified_key: keyboard::Key::Named(Named::Enter),
            physical_key: Physical::Code(code),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat,
        }
    }

    #[test]
    fn a_surface_answers_the_repeats_of_its_own_press() {
        let mut held = HeldKey::default();
        let surface = Surface::SessionRecovery(1);
        held.note(&enter(Code::Enter, false));
        assert!(held.admits(&enter(Code::Enter, false), surface));
        held.note(&enter(Code::Enter, true));
        assert!(held.admits(&enter(Code::Enter, true), surface));
    }

    #[test]
    fn the_surface_that_replaces_it_refuses_them() {
        let mut held = HeldKey::default();
        held.note(&enter(Code::Enter, false));
        assert!(held.admits(&enter(Code::Enter, false), Surface::AutomationApproval(1)));
        held.note(&enter(Code::Enter, true));
        assert!(!held.admits(&enter(Code::Enter, true), Surface::AutomationApproval(2)));
    }

    #[test]
    fn a_press_no_surface_took_owns_nothing() {
        let mut held = HeldKey::default();
        let surface = Surface::DaemonHealth(1);
        held.note(&enter(Code::Enter, false));
        assert!(held.admits(&enter(Code::Enter, false), surface));
        // Pressed again where the surface did not act on it, as on a
        // focused button that answered it itself.
        held.note(&enter(Code::Enter, false));
        held.note(&enter(Code::Enter, true));
        assert!(!held.admits(&enter(Code::Enter, true), surface));
    }

    #[test]
    fn a_surface_that_moved_its_choice_refuses_them() {
        let mut held = HeldKey::default();
        let surface = Surface::SessionRecovery(1);
        assert!(held.admits(&enter(Code::Enter, false), surface));
        // Recovery failed and put the keyboard back on Cancel.
        held.forget();
        assert!(!held.admits(&enter(Code::Enter, true), surface));
        assert!(held.admits(&enter(Code::Enter, false), surface));
    }

    #[test]
    fn another_enter_key_is_another_press() {
        let mut held = HeldKey::default();
        let surface = Surface::WorkspaceSwitcher(None);
        assert!(held.admits(&enter(Code::Enter, false), surface));
        held.note(&enter(Code::NumpadEnter, true));
        assert!(!held.admits(&enter(Code::NumpadEnter, true), surface));
    }
}
