//! The keys and buttons held down in a terminal, and who took each press.
//!
//! A press and its release belong together. Whoever took the press takes the
//! release, whatever the modifiers have become by then, and a child is owed the
//! release of every press it was sent, even when the person has moved on to
//! another pane, tab or window before letting go.

use cagents::terminal::{
    KeyAction, KeyInput, KeyModifiers, MouseAction, MouseButton, MouseInput, TerminalKey,
    TerminalSendError,
};
use cagents_terminal_client::TerminalSurface;
use cosmic::iced::keyboard::key::Physical;

use super::PasteTarget;

/// Who took the press of a key that is still down.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum KeyOwner {
    /// The child, with the press it was sent.
    Child(KeyInput),
    /// cagents, for a shortcut or for something this widget does itself, or an
    /// image paste, which sends the child the whole keystroke if it comes to
    /// nothing.
    Cagents,
}

enum Release {
    Key(KeyInput),
    Mouse(MouseInput),
}

#[derive(Default)]
pub(super) struct HeldInput {
    keys: Vec<(Physical, KeyOwner)>,
    /// The presses of the buttons the child holds, where it last saw each.
    buttons: Vec<MouseInput>,
    /// The terminal the child's presses went to. The widget may show another,
    /// or be gone, before they are released.
    terminal: Option<(PasteTarget, TerminalSurface)>,
    /// Releases children are owed, oldest first. They wait here while a
    /// terminal's command queue is full.
    owed: Vec<(TerminalSurface, Release)>,
}

impl HeldInput {
    /// Records that `owner` took `key`'s press.
    pub(super) fn press_key(&mut self, key: Physical, owner: KeyOwner) {
        self.keys.retain(|(held, _)| *held != key);
        self.keys.push((key, owner));
    }

    /// Records that the child was sent a button's press.
    pub(super) fn press_button(&mut self, press: MouseInput) {
        self.buttons.retain(|held| held.button != press.button);
        self.buttons.push(press);
    }

    /// Notes the terminal a child's press went to, which is the one every
    /// other hold is in: see [`Self::retarget`].
    pub(super) fn attach(&mut self, target: PasteTarget, terminal: &TerminalSurface) {
        self.terminal = Some((target, terminal.clone()));
    }

    /// The press the child was sent of `key`, if it still holds it.
    pub(super) fn child_press(&self, key: Physical) -> Option<&KeyInput> {
        self.keys.iter().find_map(|(held, owner)| match owner {
            KeyOwner::Child(press) if *held == key => Some(press),
            _ => None,
        })
    }

    pub(super) fn holds_button(&self, button: MouseButton) -> bool {
        self.buttons
            .iter()
            .any(|press| press.button == Some(button))
    }

    pub(super) fn any_button(&self) -> bool {
        !self.buttons.is_empty()
    }

    /// Notes where the child last saw the pointer, which is where the buttons
    /// it holds are released if the person leaves without letting go.
    pub(super) fn move_buttons(&mut self, x: f32, y: f32) {
        for press in &mut self.buttons {
            press.x = x;
            press.y = y;
        }
    }

    /// Ends `key`'s hold, owing the child the release of a press it took.
    /// Returns whether anything here had taken the press.
    pub(super) fn release_key(&mut self, key: Physical, modifiers: KeyModifiers) -> bool {
        let Some(index) = self.keys.iter().position(|(held, _)| *held == key) else {
            return false;
        };
        if let (_, KeyOwner::Child(press)) = self.keys.remove(index) {
            let release = self.key_release(press, modifiers);
            self.owe(Release::Key(release));
        }
        true
    }

    /// The release of `press`, which has left `keys`. It names the key its
    /// press named, for Num Lock or Shift may have changed what the key is
    /// called since, and the child knows only that press. Of two Shifts held,
    /// the child is told Shift is still down when one comes up.
    fn key_release(&self, press: KeyInput, mut modifiers: KeyModifiers) -> KeyInput {
        if let Some(twin) = twin(press.key) {
            let still_down = self
                .keys
                .iter()
                .any(|(_, owner)| matches!(owner, KeyOwner::Child(held) if held.key == twin));
            set_modifier(&mut modifiers, press.key, still_down);
        }
        KeyInput {
            action: KeyAction::Release,
            modifiers,
            text: None,
            ..press
        }
    }

    /// Ends `button`'s hold where the pointer is now, or where the child last
    /// saw it when it has left the grid.
    pub(super) fn release_button(
        &mut self,
        button: MouseButton,
        modifiers: KeyModifiers,
        position: Option<(f32, f32)>,
    ) {
        let Some(index) = self
            .buttons
            .iter()
            .position(|press| press.button == Some(button))
        else {
            return;
        };
        let press = self.buttons.remove(index);
        let (x, y) = position.unwrap_or((press.x, press.y));
        self.owe(Release::Mouse(MouseInput {
            action: MouseAction::Release,
            modifiers,
            x,
            y,
            any_button_pressed: self.any_button(),
            ..press
        }));
    }

    /// Ends every key's hold, the last pressed first, as when the keyboard
    /// goes to another pane or window and this widget will not see them come
    /// up.
    pub(super) fn release_keys(&mut self) {
        while let Some((_, owner)) = self.keys.pop() {
            if let KeyOwner::Child(press) = owner {
                let modifiers = press.modifiers;
                let release = self.key_release(press, modifiers);
                self.owe(Release::Key(release));
            }
        }
    }

    /// Ends every hold: see [`Self::release_keys`].
    pub(super) fn release_all(&mut self) {
        self.release_keys();
        while let Some(press) = self.buttons.pop() {
            self.owe(Release::Mouse(MouseInput {
                action: MouseAction::Release,
                any_button_pressed: self.any_button(),
                ..press
            }));
        }
    }

    /// Ends every hold when the presses went to a terminal, or to a run of its
    /// program, other than `target`.
    pub(super) fn retarget(&mut self, target: PasteTarget) {
        if self.terminal.as_ref().is_some_and(|(held, _)| {
            held.terminal != target.terminal
                || held.execution.is_some() && held.execution != target.execution
        }) {
            self.release_all();
            self.terminal = None;
        }
    }

    fn owe(&mut self, release: Release) {
        if let Some((_, terminal)) = &self.terminal {
            self.owed.push((terminal.clone(), release));
        }
    }

    /// Sends the releases owed. Returns whether any still waits for room in
    /// its terminal's command queue, and so for another try. A terminal that
    /// refuses them for another reason is gone, and its child with it.
    pub(super) fn settle(&mut self) -> bool {
        let sent = self
            .owed
            .iter()
            .take_while(|(terminal, release)| {
                let result = match release {
                    Release::Key(key) => terminal.key(key.clone()),
                    Release::Mouse(mouse) => terminal.mouse(*mouse),
                };
                result != Err(TerminalSendError::Full)
            })
            .count();
        self.owed.drain(..sent);
        !self.owed.is_empty()
    }
}

/// A widget goes when its pane, tab or window does, which can happen with a key
/// down: the shortcut that closed or switched it is often still held.
impl Drop for HeldInput {
    fn drop(&mut self) {
        self.release_all();
        self.settle();
    }
}

/// Sets the modifier `key` holds down, if it is a modifier key.
pub(super) fn set_modifier(modifiers: &mut KeyModifiers, key: TerminalKey, down: bool) {
    match key {
        TerminalKey::ShiftLeft | TerminalKey::ShiftRight => modifiers.shift = down,
        TerminalKey::ControlLeft | TerminalKey::ControlRight => modifiers.control = down,
        TerminalKey::AltLeft | TerminalKey::AltRight => modifiers.alt = down,
        TerminalKey::SuperLeft | TerminalKey::SuperRight => modifiers.super_key = down,
        _ => {}
    }
}

/// The key that holds the same modifier down from the other side.
fn twin(key: TerminalKey) -> Option<TerminalKey> {
    Some(match key {
        TerminalKey::ShiftLeft => TerminalKey::ShiftRight,
        TerminalKey::ShiftRight => TerminalKey::ShiftLeft,
        TerminalKey::ControlLeft => TerminalKey::ControlRight,
        TerminalKey::ControlRight => TerminalKey::ControlLeft,
        TerminalKey::AltLeft => TerminalKey::AltRight,
        TerminalKey::AltRight => TerminalKey::AltLeft,
        TerminalKey::SuperLeft => TerminalKey::SuperRight,
        TerminalKey::SuperRight => TerminalKey::SuperLeft,
        _ => return None,
    })
}
