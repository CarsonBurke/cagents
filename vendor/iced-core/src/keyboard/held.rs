use crate::keyboard::{Event, Key, key};

/// The key a control saw go down while it had focus and has not yet seen
/// released, so the control can tell the repeats of a key held on it from
/// those of a key pressed somewhere else.
///
/// A held key repeats only the key that went down last. When that press
/// moves focus, as Enter on a Close button that gives a text field the
/// keyboard, the repeats that follow arrive at the new focus, which must
/// not act on them: a held Enter would otherwise submit the field it
/// landed in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Held(Option<key::Physical>);

impl Held {
    /// Records `event`, seen by a control that is `focused` or not, and
    /// returns whether the control may act on it: every event but a repeat
    /// of a key that did not go down while it had focus.
    pub fn admits(&mut self, event: &Event, focused: bool) -> bool {
        match event {
            // A modifier joining a held key, as Shift does to select while
            // an arrow repeats, leaves that key repeating.
            Event::KeyPressed { key, .. } if modifier(key) => true,
            Event::KeyPressed {
                physical_key,
                repeat: false,
                ..
            } => {
                self.0 = focused.then_some(*physical_key);
                true
            }
            Event::KeyPressed {
                physical_key,
                repeat: true,
                ..
            } => !focused || self.0 == Some(*physical_key),
            Event::KeyReleased { physical_key, .. } => {
                if self.0 == Some(*physical_key) {
                    self.0 = None;
                }
                true
            }
            Event::ModifiersChanged(_) => true,
        }
    }
}

/// A key that only changes what the others mean.
fn modifier(key: &Key) -> bool {
    matches!(
        key,
        Key::Named(
            key::Named::Shift
                | key::Named::Control
                | key::Named::Alt
                | key::Named::AltGraph
                | key::Named::Super
                | key::Named::Meta
                | key::Named::Hyper
                | key::Named::Fn
                | key::Named::CapsLock
                | key::Named::NumLock
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keyboard::{Location, Modifiers};

    fn press(code: key::Code, repeat: bool) -> Event {
        Event::KeyPressed {
            key: match code {
                key::Code::ShiftLeft => Key::Named(key::Named::Shift),
                _ => Key::Unidentified,
            },
            modified_key: Key::Unidentified,
            physical_key: key::Physical::Code(code),
            location: Location::Standard,
            modifiers: Modifiers::empty(),
            text: None,
            repeat,
        }
    }

    fn release(code: key::Code) -> Event {
        Event::KeyReleased {
            key: Key::Unidentified,
            modified_key: Key::Unidentified,
            physical_key: key::Physical::Code(code),
            location: Location::Standard,
            modifiers: Modifiers::empty(),
        }
    }

    #[test]
    fn a_key_held_on_the_control_repeats_there() {
        let mut held = Held::default();
        assert!(held.admits(&press(key::Code::Enter, false), true));
        assert!(held.admits(&press(key::Code::Enter, true), true));
        assert!(held.admits(&release(key::Code::Enter), true));
        assert!(!held.admits(&press(key::Code::Enter, true), true));
    }

    #[test]
    fn repeats_of_a_key_pressed_before_focus_arrived_are_refused() {
        let mut held = Held::default();
        // Enter goes down on another control, which gives this one focus.
        assert!(held.admits(&press(key::Code::Enter, false), false));
        assert!(!held.admits(&press(key::Code::Enter, true), true));
        assert!(held.admits(&release(key::Code::Enter), true));
        // The next press is the control's own.
        assert!(held.admits(&press(key::Code::Enter, false), true));
        assert!(held.admits(&press(key::Code::Enter, true), true));
    }

    #[test]
    fn only_the_last_key_pressed_repeats() {
        let mut held = Held::default();
        assert!(held.admits(&press(key::Code::KeyA, false), true));
        assert!(held.admits(&press(key::Code::KeyB, false), true));
        assert!(!held.admits(&press(key::Code::KeyA, true), true));
        assert!(held.admits(&release(key::Code::KeyA), true));
        assert!(held.admits(&press(key::Code::KeyB, true), true));
    }

    #[test]
    fn an_unfocused_control_is_not_told_to_refuse() {
        let mut held = Held::default();
        assert!(held.admits(&press(key::Code::Enter, true), false));
    }

    #[test]
    fn a_modifier_joining_a_held_key_leaves_it_repeating() {
        let mut held = Held::default();
        assert!(held.admits(&press(key::Code::ArrowRight, false), true));
        assert!(held.admits(&press(key::Code::ShiftLeft, false), true));
        assert!(held.admits(&press(key::Code::ArrowRight, true), true));
    }
}
