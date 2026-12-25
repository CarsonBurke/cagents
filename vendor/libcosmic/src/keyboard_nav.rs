// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: MPL-2.0

//! Subscribe to common application keyboard shortcuts.

use iced::{Event, Subscription, event, keyboard};
use iced_core::keyboard::key::Named;
use iced_futures::event::listen_raw;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    Escape,
    FocusNext,
    FocusPrevious,
    Fullscreen,
    Search,
}

#[cold]
pub fn subscription() -> Subscription<Action> {
    listen_raw(|event, status, _| {
        if event::Status::Ignored != status {
            return None;
        }

        match event {
            Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. }) => {
                action(&key, modifiers)
            }
            _ => None,
        }
    })
}

/// The action a key press nothing else took asks for.
///
/// Tab, Shift+Tab, Escape and F11 act only on their own, and Ctrl+F only with
/// Ctrl. With another modifier held the chord belongs to the application or
/// the desktop, such as Ctrl+Tab between tabs, Alt+Tab between workspaces or
/// a shortcut bound to Shift+F11. Caps Lock is no modifier here.
pub fn action(key: &keyboard::Key, modifiers: keyboard::Modifiers) -> Option<Action> {
    let held = modifiers.difference(keyboard::Modifiers::CAPS_LOCK);
    match key {
        keyboard::Key::Named(Named::Tab) if held.is_empty() => Some(Action::FocusNext),
        keyboard::Key::Named(Named::Tab) if held == keyboard::Modifiers::SHIFT => {
            Some(Action::FocusPrevious)
        }
        keyboard::Key::Named(Named::Escape) if held.is_empty() => Some(Action::Escape),
        keyboard::Key::Named(Named::F11) if held.is_empty() => Some(Action::Fullscreen),
        keyboard::Key::Character(c) if c.as_str() == "f" && held == keyboard::Modifiers::CTRL => {
            Some(Action::Search)
        }
        _ => None,
    }
}
