//! The chords a shell binds to the commands of the surfaces it shares with
//! another shell, so their tooltips can show them.
//!
//! The editor and the pull request review are drawn by both cagents and the
//! standalone editor, and each binds their commands in its own table: the
//! workspace's [`KeyboardShortcuts`], or the editor's own. A surface cannot
//! read either table, so the shell hands it the chords it binds here, read
//! from the user's bindings rather than written into the surface's labels,
//! and a rebind or an unbound command shows in the tooltips at once.

use crate::settings::{FIXED_SHORTCUTS, KeyboardShortcuts};
use crate::workspace_widget::{GlobalShortcut, primary_shortcut};

/// The first chord bound to each shared command, or `None` where the shell
/// binds none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditorChords {
    pub save: Option<String>,
    pub toggle_viewed: Option<String>,
    pub next_unviewed: Option<String>,
    pub next_change: Option<String>,
    pub previous_change: Option<String>,
    pub next_file: Option<String>,
    pub previous_file: Option<String>,
}

impl EditorChords {
    /// The chords the workspace binds: the review commands from the user's
    /// table, and saving, which every editor surface handles itself.
    pub fn workspace(shortcuts: &KeyboardShortcuts) -> Self {
        let bound = |action| primary_shortcut(action, shortcuts);
        Self {
            save: fixed_chord(SAVE_FILE).map(str::to_owned),
            toggle_viewed: bound(GlobalShortcut::ReviewToggleViewed),
            next_unviewed: bound(GlobalShortcut::ReviewNextUnviewed),
            next_change: bound(GlobalShortcut::ReviewNextChange),
            previous_change: bound(GlobalShortcut::ReviewPreviousChange),
            next_file: bound(GlobalShortcut::ReviewNextFile),
            previous_file: bound(GlobalShortcut::ReviewPreviousFile),
        }
    }
}

/// The fixed shortcut that saves the file an editor shows.
pub const SAVE_FILE: &str = "Save file";

/// The fixed shortcut that moves the keyboard from a chat's message box to
/// the request it waits on.
pub const ANSWER_REQUEST: &str = "Answer a request from the message box";

/// What opens Find with its Replace row in a file's text, where the platform
/// has a chord for it. It gives way to the reader's own binding of it.
pub const REPLACE_IN_FILE: Option<&str> = if cfg!(target_os = "macos") {
    None
} else {
    Some("Ctrl+H")
};

/// The first chord of the fixed shortcut named `label` on this platform,
/// such as `Ctrl+S` for [`SAVE_FILE`].
pub fn fixed_chord(label: &str) -> Option<&'static str> {
    FIXED_SHORTCUTS
        .iter()
        .find(|shortcut| shortcut.label == label)
        .and_then(|shortcut| shortcut.chords.first().copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_chords_follow_the_users_bindings() {
        let shortcuts = KeyboardShortcuts {
            review_next_change: vec!["Alt+N".to_owned(), "Alt+J".to_owned()],
            review_next_unviewed: Vec::new(),
            ..KeyboardShortcuts::default()
        };
        let chords = EditorChords::workspace(&shortcuts);
        assert_eq!(chords.next_change.as_deref(), Some("Alt+N"));
        assert_eq!(
            chords.next_unviewed, None,
            "an unbound command shows no keys"
        );
        assert_eq!(
            chords.previous_change,
            KeyboardShortcuts::default()
                .review_previous_change
                .first()
                .cloned()
        );
    }

    #[test]
    fn the_fixed_shortcuts_named_here_exist_on_every_platform() {
        for platform in [
            crate::settings::ShortcutPlatform::Linux,
            crate::settings::ShortcutPlatform::MacOs,
        ] {
            for label in [SAVE_FILE, ANSWER_REQUEST] {
                assert!(
                    platform
                        .fixed_shortcuts()
                        .iter()
                        .any(|shortcut| shortcut.label == label),
                    "{platform:?} has no {label} shortcut"
                );
            }
        }
        assert!(fixed_chord(SAVE_FILE).is_some());
        assert_eq!(fixed_chord(ANSWER_REQUEST), Some("Shift+Tab"));
    }
}
