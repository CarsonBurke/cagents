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
    Action, Answerers, Answers, DefaultChoice, DeviceAnswers, DictationSettings, FontFocus,
    FontPicker, FontPickerAction, FontPickerEffect, ProjectAnswer, SettingsContext, Trust,
    UpdateFace, UpdateSummary, category_icon, record_shortcut_button, reset_trust_detail,
    settings_pane,
};

cagents::test_binary_setup!();
