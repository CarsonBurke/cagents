//! Which keyboard events reach `update` as [`Message::KeyEvent`].
//!
//! Every message rebuilds every window's view, and the shell broadcasts a
//! key to the subscriptions only after the window's widgets have answered
//! it, so a key that reaches `update` costs a rebuild of its own on top of
//! the one its widget's message already caused. Typing a character into the
//! composer, an editor or a terminal used to cost three: the widget's edit,
//! then the press and the release as `KeyEvent`s that nothing answered.
//!
//! The subscription therefore leaves out the keys [`Cagents::key_event`]
//! cannot act on: a plain typing key (a character, Space, Backspace, Delete,
//! an arrow, Home, End, Page Up or Page Down, with nothing but Shift held)
//! that a widget captured, and the release of any key but a modifier.
//! Everything else still arrives: chords with Ctrl, Alt or Super, Escape,
//! Enter, Tab, the function keys, modifier changes and every press no widget
//! took. So does a captured Space that pressed the focused control, after
//! which the keyboard may need a new place: see [`Cagents::keep_keyboard`].
//! A plain key still arrives while something in the window answers
//! such keys whoever captured them, which [`Cagents::key_interest`] states
//! and the end of every `update` publishes for the subscription to read: a
//! dialog, a popup, the palette or a rename, the workspace switcher, a
//! chat's picker, a page's menu, or a pane the pointer focused that the next
//! key chooses. Releases still arrive while a dictation shortcut is held
//! down, or while one of those owns the keyboard.
//!
//! The subscription's filter runs off the UI thread, after the widgets have
//! answered the key but possibly before `update` has handled the messages
//! they or the keys before it produced. A key that arrives here may change
//! what the next one needs, as Ctrl+Shift+P opens the palette that takes
//! what is typed after it: while any key the filter let through has not yet
//! been handled and the interest it left published, it lets every key
//! through. Keys that arrive in one batch while the UI thread is busy are
//! all broadcast before `update` handles the first one's widget message, so
//! a widget message that makes the next key in the same batch wanted, such
//! as Space on a button that opens a chat's picker followed at once by an
//! arrow, is not seen in time for it.
//!
//! Every unit test, and a development build with `CAGENTS_PROJECTION_ORACLE`
//! set, still delivers the keys left out and checks that each would have
//! been a no-op: no task, no projection and none of the keyboard state
//! below changed. A test fails on a difference; a development session logs
//! it under the `cagents::key_filter` target.

use super::*;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

/// What in the window answers keys a widget captured, or keys let go of.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Interest {
    /// Plain typing keys a widget captured.
    pub(super) presses: bool,
    /// Every key let go of, not only modifiers.
    pub(super) releases: bool,
}

impl Interest {
    /// What reaches `update` before the first one publishes.
    const ALL: Self = Self {
        presses: true,
        releases: true,
    };

    const fn bits(self) -> u8 {
        self.presses as u8 | (self.releases as u8) << 1
    }

    fn from_bits(bits: u8) -> Self {
        Self {
            presses: bits & 1 != 0,
            releases: bits & 2 != 0,
        }
    }
}

/// The interest the last `update` left, for the subscription's filter.
static PUBLISHED: AtomicU8 = AtomicU8::new(Interest::ALL.bits());
/// Keys the filter let through that `update` has not yet received.
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Records what the window answers now, for the keys that follow.
pub(super) fn publish(interest: Interest) {
    PUBLISHED.store(interest.bits(), Ordering::Relaxed);
}

/// The subscription's filter: whether `event`, which a widget `captured`
/// or not, goes to `update`. Called off the UI thread for every key.
pub(super) fn admit(event: &keyboard::Event, captured: bool) -> bool {
    #[cfg(any(test, feature = "development"))]
    let checking = projection_oracle::enabled();
    #[cfg(not(any(test, feature = "development")))]
    let checking = false;
    // Asked first, so that an answer never waits for a later Space.
    let pressed = captured && is_space_press(event) && crate::interaction::take_space_press();
    let admitted = checking
        || pressed
        || IN_FLIGHT.load(Ordering::Acquire) > 0
        || forwards(
            event,
            captured,
            Interest::from_bits(PUBLISHED.load(Ordering::Relaxed)),
        );
    if admitted {
        IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
    }
    admitted
}

/// A key the filter let through has been handled, and the interest it left
/// published: the filter may read the published interest again.
pub(super) fn received() {
    let _ = IN_FLIGHT.fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
        count.checked_sub(1)
    });
}

/// Whether `event` goes to `update` while the window answers `interest`.
pub(super) fn forwards(event: &keyboard::Event, captured: bool, interest: Interest) -> bool {
    match event {
        keyboard::Event::KeyPressed { key, modifiers, .. } => {
            !captured
                || interest.presses
                || modifiers.control()
                || modifiers.alt()
                || modifiers.logo()
                || !typing_key(key)
        }
        keyboard::Event::KeyReleased { key, .. } => interest.releases || modifier_key(key),
        keyboard::Event::ModifiersChanged(_) => true,
    }
}

/// A key that types or moves through text, which no workspace command uses
/// without Ctrl, Alt or Super: a shortcut needs one of them unless it is a
/// function key (`settings::parse_shortcut`).
fn typing_key(key: &keyboard::Key) -> bool {
    use keyboard::key::Named;
    match key {
        keyboard::Key::Character(_) => true,
        keyboard::Key::Named(named) => matches!(
            named,
            Named::Backspace
                | Named::Delete
                | Named::ArrowLeft
                | Named::ArrowRight
                | Named::ArrowUp
                | Named::ArrowDown
                | Named::Home
                | Named::End
                | Named::PageUp
                | Named::PageDown
        ),
        keyboard::Key::Unidentified => false,
    }
}

/// A key that changes what others do and types nothing itself.
pub(super) fn modifier_key(key: &keyboard::Key) -> bool {
    use keyboard::key::Named;
    matches!(
        key,
        keyboard::Key::Named(
            Named::Shift
                | Named::Control
                | Named::Alt
                | Named::AltGraph
                | Named::Super
                | Named::Meta
                | Named::Hyper
                | Named::CapsLock
                | Named::NumLock
        )
    )
}

impl Cagents {
    /// What answers keys a widget captured, or keys let go of, mirroring
    /// [`Self::key_event`]'s own conditions: anything holding the window's
    /// keyboard answers every key, and the key that chooses a pane the
    /// pointer focused is noted whatever took it.
    pub(super) fn key_interest(&self) -> Interest {
        // Dialogs (the update, recovery and daemon confirmations, an
        // automation's approval, the image viewer, form dialogs, close
        // questions), the palette and shortcut recording, a rename and a
        // chrome popup all answer keys their fields captured, and some
        // answer releases. The message box over the window answers a typing
        // key only when its composer didn't take it.
        #[allow(unused_mut)]
        let mut holds = self.inputs_blocked_over_quick_chat()
            || self.palette_records_keys()
            || self.chrome_ui.workspace_preview.is_some()
            || self.chat_picker_owns_keyboard();
        #[cfg(target_os = "linux")]
        {
            holds |= self.browser_menu_open() || self.window_overlay_holds_surface();
        }
        let chooses_pane = !holds
            && !self.quick_chat.is_shown()
            && self.input_focus.hover_focus.is_some_and(|hover| {
                !hover.keyboard_outside && self.workspace.focused() == Some(hover.card)
            });
        Interest {
            presses: holds || chooses_pane,
            releases: holds || self.chat_ui.dictation.held_key().is_some(),
        }
    }

    /// Whether the filter would have left out the key `message` carries:
    /// decided before anything in the update runs, against the interest the
    /// last update published, which is what the filter read.
    #[cfg(any(test, feature = "development"))]
    pub(super) fn key_filtered(&self, message: &Message) -> Option<String> {
        let Message::KeyEvent { event, captured } = message else {
            return None;
        };
        (projection_oracle::enabled() && !forwards(event, *captured, self.key_interest()))
            .then(|| format!("{event:?} captured={captured}"))
    }

    /// The check for a key [`Self::key_filtered`] found the filter would
    /// have left out, taken just before `key_event` answers it.
    #[cfg(any(test, feature = "development"))]
    pub(super) fn key_filter_check(&self, label: String) -> Check {
        Check {
            label,
            before: KeyState::capture(self),
        }
    }

    /// Reports a key the filter would have left out that did something.
    #[cfg(any(test, feature = "development"))]
    pub(super) fn verify_key_filtered(
        &self,
        check: Check,
        task: &Task<Message>,
        projection: &Projection,
    ) {
        let after = KeyState::capture(self);
        let mut differences = Vec::new();
        if task.units() != 0 {
            differences.push(format!("returned a task of {} units", task.units()));
        }
        if !matches!(projection, Projection::Unchanged) {
            differences.push(format!("asked for the {} projection", projection.name()));
        }
        if check.before != after {
            differences.push(format!("changed {:?} to {after:?}", check.before));
        }
        if differences.is_empty() {
            return;
        }
        #[cfg(test)]
        panic!(
            "the key filter leaves out {}, but key_event acted on it: {}",
            check.label,
            differences.join("; ")
        );
        #[cfg(not(test))]
        tracing::error!(
            target: "cagents::key_filter",
            key = %check.label,
            "the key filter leaves out a key that key_event acted on: {}",
            differences.join("; ")
        );
    }
}

#[cfg(any(test, feature = "development"))]
thread_local! {
    /// Whether the filter would have left out the key the update running
    /// carries, from before anything else in that update ran until its
    /// handler.
    static PENDING: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Holds the label of a key the filter would have left out for the key
/// update's handler, replacing any left by a key that never reached it.
#[cfg(any(test, feature = "development"))]
pub(super) fn hold(filtered: Option<String>) {
    PENDING.set(filtered);
}

/// The label held for the key being handled, if the filter would have left
/// it out.
#[cfg(any(test, feature = "development"))]
pub(super) fn take() -> Option<String> {
    PENDING.take()
}

/// A key the filter would have left out, checked after `key_event`.
#[cfg(any(test, feature = "development"))]
pub(super) struct Check {
    label: String,
    before: KeyState,
}

/// The keyboard state `key_event` writes without asking for a projection
/// or returning a task, and what keys the window answers.
#[cfg(any(test, feature = "development"))]
#[derive(Debug, PartialEq)]
struct KeyState {
    interest: Interest,
    hover_focus: Option<HoverFocus>,
    keyboard_modifiers: keyboard::Modifiers,
    workspace_cycle_modifiers: keyboard::Modifiers,
    tab_history: String,
    dictation_held: Option<keyboard::key::Physical>,
    escape_answered: bool,
    keyboard_owed: Option<CardId>,
}

#[cfg(any(test, feature = "development"))]
impl KeyState {
    fn capture(app: &Cagents) -> Self {
        Self {
            interest: app.key_interest(),
            hover_focus: app.input_focus.hover_focus,
            keyboard_modifiers: app.keyboard_modifiers,
            workspace_cycle_modifiers: app.workspace_cycle_modifiers,
            tab_history: format!("{:?}", app.tab_history),
            dictation_held: app.chat_ui.dictation.held_key(),
            escape_answered: app.input_focus.escape_answered,
            keyboard_owed: app.input_focus.keyboard_owed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::KeyPress;
    use keyboard::key::Named;

    fn release(key: keyboard::Key) -> keyboard::Event {
        keyboard::Event::KeyReleased {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
        }
    }

    /// Typing into a focused field reaches `update` only through the
    /// field's own message: the captured press and every release of a key
    /// that is not a modifier are left out.
    #[test]
    fn captured_typing_and_releases_are_left_out_while_nothing_answers_them() {
        let none = Interest::default();
        for press in [
            KeyPress::character("a"),
            KeyPress::character("A").shift(true),
            KeyPress::character(" "),
            KeyPress::named(Named::Backspace),
            KeyPress::named(Named::ArrowLeft),
            KeyPress::named(Named::End).shift(true),
            KeyPress::named(Named::PageDown),
            KeyPress::character("a").repeat(true),
        ] {
            let event = press.event();
            assert!(!forwards(&event, true, none), "{event:?}");
            // Nothing took it: the chat's message input may.
            assert!(forwards(&event, false, none), "{event:?}");
        }
        for key in [
            keyboard::Key::Character("a".into()),
            keyboard::Key::Named(Named::Enter),
            keyboard::Key::Named(Named::Escape),
        ] {
            assert!(!forwards(&release(key.clone()), true, none));
            assert!(!forwards(&release(key), false, none));
        }
    }

    /// Chords, the keys dialogs and panes answer, function keys and every
    /// modifier change still arrive, captured or not.
    #[test]
    fn chords_named_keys_and_modifiers_always_arrive() {
        let none = Interest::default();
        for press in [
            KeyPress::character("c").modifiers(keyboard::Modifiers::CTRL),
            KeyPress::character("p")
                .modifiers(keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT),
            KeyPress::character("1").modifiers(keyboard::Modifiers::ALT),
            KeyPress::named(Named::ArrowDown).modifiers(keyboard::Modifiers::ALT),
            KeyPress::character("a").modifiers(keyboard::Modifiers::LOGO),
            KeyPress::named(Named::Escape),
            KeyPress::named(Named::Enter),
            KeyPress::named(Named::Tab),
            KeyPress::named(Named::Tab).shift(true),
            KeyPress::named(Named::F2),
            KeyPress::named(Named::F3).shift(true),
            KeyPress::named(Named::Shift),
            KeyPress::named(Named::Control),
            KeyPress::named(Named::ContextMenu),
            KeyPress::new(keyboard::Key::Unidentified),
        ] {
            let event = press.event();
            assert!(forwards(&event, true, none), "{event:?}");
        }
        for key in [Named::Control, Named::Alt, Named::Super, Named::Shift] {
            assert!(forwards(&release(keyboard::Key::Named(key)), true, none));
        }
        assert!(forwards(
            &keyboard::Event::ModifiersChanged(keyboard::Modifiers::empty()),
            true,
            none
        ));
    }

    /// While something answers keys whoever captured them, they arrive.
    #[test]
    fn interest_lets_typing_and_releases_through() {
        let typed = KeyPress::character("a").event();
        let released = release(keyboard::Key::Character("a".into()));
        let presses = Interest {
            presses: true,
            releases: false,
        };
        assert!(forwards(&typed, true, presses));
        assert!(!forwards(&released, true, presses));
        let releases = Interest {
            presses: false,
            releases: true,
        };
        assert!(!forwards(&typed, true, releases));
        assert!(forwards(&released, true, releases));
        assert_eq!(Interest::from_bits(Interest::ALL.bits()), Interest::ALL);
        assert_eq!(
            Interest::from_bits(presses.bits()),
            presses,
            "the published bits round-trip"
        );
    }
}
