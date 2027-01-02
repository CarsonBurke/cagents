//! The Settings pane and its editable form. The application supplies the
//! window's settings and available actions, then routes the pane's messages
//! and applies accepted edits to the window and the settings file.

const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

mod form;
mod pane;
mod shortcut_conflicts;

pub use shortcut_conflicts::ConflictLayout;

pub use form::{
    SettingsCategory, SettingsDecision, SettingsDraft, SettingsFeedback, SettingsField, refusal,
    settings_update,
};
pub use pane::{
    Action, DaemonSettings, DefaultChoice, DeviceAnswers, DeviceDaemonSettings,
    DeviceWorktreeCleanup, DictationSettings, FontFocus, FontPicker, FontPickerAction,
    FontPickerEffect, KeyListener, Listening, OtherComputerCleanup, OtherComputerStatus,
    OtherComputers, PressedKey, ProjectAnswer, Recording, SettingsContext, Trust, UpdateFace,
    UpdateSummary, WorktreeCleanup, add_shortcut_button, category_icon, format_wait_hours,
    key_filter_button, key_listener, project_page, reassign_button, reset_trust_detail,
    settings_pane, shortcut_button,
};

cagents::test_binary_setup!();
