//! What the background service goes by: this computer's, or those of the
//! device a window works with.

use super::*;

/// The settings the background service goes by, as the computer the window
/// works with has them.
pub enum DaemonSettings<'a> {
    /// This computer's, which are in the draft.
    Here,
    Device {
        device: &'a str,
        status: DeviceDaemonSettings<'a>,
    },
}

/// What the window's device said of them. Only [`Self::Known`] has controls:
/// this computer's settings say nothing of the device's.
pub enum DeviceDaemonSettings<'a> {
    Reading,
    Known {
        /// The device's settings, and what is being typed.
        draft: &'a SettingsDraft,
        /// A change waits for the device's answer.
        saving: bool,
        /// The last change, if the device didn't make it, and what it said.
        error: Option<(SettingsField, &'a str)>,
    },
    Unreached {
        /// Whether to offer another try. Otherwise they're read once the
        /// window is connected again.
        again: bool,
    },
    /// Its cagents can't be asked.
    Outdated,
    /// It wouldn't say, in these words.
    Refused(&'a str),
    /// Its settings file can't be used.
    Unusable,
}

impl<'a> DaemonSettings<'a> {
    /// The row of `field`, one of [`SettingsField::OF_THE_DAEMON`]. `row`
    /// draws it from the settings that hold it, and says whether its switch
    /// can be pressed.
    pub(super) fn setting(
        &self,
        draft: &'a SettingsDraft,
        field: SettingsField,
        row: impl FnOnce(&'a SettingsDraft, bool) -> Setting<'a, Action>,
    ) -> Setting<'a, Action> {
        debug_assert!(SettingsField::OF_THE_DAEMON.contains(&field));
        let Self::Device { device, status } = self else {
            return row(draft, true);
        };
        let (line, again) = match status {
            DeviceDaemonSettings::Known {
                draft,
                saving,
                error,
            } => {
                let setting = row(draft, !saving).also(format!("Saved on {device}."));
                return match error {
                    Some((failed, error)) if *failed == field => setting.error(Some(*error)),
                    _ => setting,
                };
            }
            DeviceDaemonSettings::Reading => (format!("Reading from {device}…"), false),
            DeviceDaemonSettings::Unreached { again: true } => {
                (format!("Couldn’t reach {device}."), true)
            }
            DeviceDaemonSettings::Unreached { again: false } => (
                format!("Couldn’t reach {device}. This is read again once it’s connected."),
                false,
            ),
            DeviceDaemonSettings::Outdated => (chosen_on(device), false),
            DeviceDaemonSettings::Refused(line) => ((*line).to_owned(), false),
            DeviceDaemonSettings::Unusable => (
                format!("The settings.toml on {device} can’t be read. Fix the file on {device}."),
                true,
            ),
        };
        let setting = row(draft, false);
        if !again {
            return setting.set_elsewhere(line);
        }
        setting.replaced_by(
            widget::column::with_children(vec![
                design::body(line)
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .width(Length::Fill)
                    .into(),
                ui_controls::button::secondary("Try again")
                    .on_press(Action::ReadDeviceDaemonSettings)
                    .into(),
            ])
            .spacing(space::S)
            .into(),
        )
    }

    /// The switch of `field`, one of [`SettingsField::OF_THE_DAEMON`].
    pub(super) fn switch(
        &self,
        draft: &'a SettingsDraft,
        field: SettingsField,
        detail: impl Into<Cow<'a, str>>,
        on: impl FnOnce(&SettingsDraft) -> bool,
        keywords: &str,
    ) -> Setting<'a, Action> {
        self.setting(draft, field, |draft, enabled| {
            settings_widgets::toggle_enabled(field.label(), detail, on(draft), enabled, move |on| {
                Action::SettingsChanged {
                    field,
                    value: on.to_string(),
                }
            })
            .about(field)
            .keywords(keywords)
        })
    }

    /// Whether the device must be updated before they can be changed here.
    pub(super) fn outdated(&self) -> bool {
        matches!(
            self,
            Self::Device {
                status: DeviceDaemonSettings::Outdated,
                ..
            }
        )
    }
}
