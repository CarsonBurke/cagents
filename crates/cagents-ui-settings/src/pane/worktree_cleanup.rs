//! Automatic finished-worktree deletion settings for this computer, for a
//! device window's computer, and for checking/updating other saved computers
//! on demand.

use super::*;
use cagents_ui_kit::ui_controls::CommonAction;

/// Human-readable wait presets in hours (within `3..=720`).
const WAIT_PRESETS: &[(u16, &str)] = &[
    (3, "3 hours"),
    (6, "6 hours"),
    (12, "12 hours"),
    (24, "1 day"),
    (48, "2 days"),
    (72, "3 days"),
    (168, "7 days"),
    (336, "14 days"),
    (720, "30 days"),
];

pub(super) const KEYWORDS: &str = "clean up cleanup merged landed remove disk space automatic \
     delete_finished_worktrees delete_finished_worktrees_after_hours wait hours days";

/// Formats a wait duration in hours the way people say it.
pub fn format_wait_hours(hours: u16) -> String {
    if let Some((_, label)) = WAIT_PRESETS.iter().find(|(preset, _)| *preset == hours) {
        return (*label).to_owned();
    }
    if hours.is_multiple_of(24) {
        let days = hours / 24;
        if days == 1 {
            "1 day".to_owned()
        } else {
            format!("{days} days")
        }
    } else if hours == 1 {
        "1 hour".to_owned()
    } else {
        format!("{hours} hours")
    }
}

fn wait_options(current: u16) -> (Vec<u16>, Vec<String>, usize) {
    let (options, selected) = with_current(
        WAIT_PRESETS
            .iter()
            .map(|(hours, label)| (*hours, (*label).to_owned())),
        current,
        |a, b| a == b,
        format_wait_hours,
    );
    let (values, names): (Vec<_>, Vec<_>) = options.into_iter().unzip();
    (values, names, selected)
}

/// Automatic finished-worktree deletion as the Settings pane shows it.
pub enum WorktreeCleanup<'a> {
    /// This computer, with optional on-demand controls for other saved computers.
    Here { other_computers: OtherComputers<'a> },
    /// Another computer that this window works on.
    Device {
        device: &'a str,
        status: DeviceWorktreeCleanup<'a>,
    },
}

/// What the window's device said of its finished-worktree deletion policy.
pub enum DeviceWorktreeCleanup<'a> {
    Reading,
    Known {
        supported: bool,
        enabled: bool,
        after_hours: u16,
        saving: bool,
        error: Option<&'a str>,
    },
    Unreached {
        again: bool,
    },
    Outdated(&'a str),
    Refused(&'a str),
    Unusable,
}

/// On-demand status of other saved computers in a local window.
#[derive(Default)]
pub enum OtherComputers<'a> {
    /// No other saved computers are configured.
    #[default]
    None,
    /// Saved computers exist, but haven't been checked yet (zero network traffic).
    NotChecked { count: usize },
    /// Currently reading policies from saved computers.
    Checking {
        computers: Vec<OtherComputerCleanup<'a>>,
    },
    /// Last checked results for saved computers.
    Checked {
        computers: Vec<OtherComputerCleanup<'a>>,
        applying_all: bool,
    },
}

/// One other saved computer's finished-worktree deletion status.
pub struct OtherComputerCleanup<'a> {
    pub name: &'a str,
    pub status: OtherComputerStatus<'a>,
}

/// Live state for one other saved computer.
pub enum OtherComputerStatus<'a> {
    Reading,
    Known {
        supported: bool,
        enabled: bool,
        after_hours: u16,
        saving: bool,
        error: Option<&'a str>,
    },
    Unreached(&'a str),
    Outdated(&'a str),
    Refused(&'a str),
    Unusable,
}

impl<'a> WorktreeCleanup<'a> {
    pub(super) fn settings(&self, draft: &'a SettingsDraft) -> Vec<Setting<'a, Action>> {
        match self {
            Self::Here { other_computers } => local_settings(draft, other_computers),
            Self::Device { device, status } => device_settings(device, status),
        }
    }
}

fn local_settings<'a>(
    draft: &'a SettingsDraft,
    other_computers: &OtherComputers<'a>,
) -> Vec<Setting<'a, Action>> {
    let mut settings = Vec::new();
    if cfg!(target_os = "linux") {
        settings.push(
            toggle(
                SettingsField::DeleteFinishedWorktrees,
                "After a pull request merges, if nothing is unsaved or in use. Branches stay.",
                draft.delete_finished_worktrees,
            )
            .keywords(KEYWORDS),
        );
        let (values, names, selected) = wait_options(draft.delete_finished_worktrees_after_hours);
        settings.push(
            settings_widgets::choice(
                SettingsField::DeleteFinishedWorktreesAfterHours.label(),
                "How long a finished worktree must stay untouched before deletion.",
                names,
                Some(selected),
                move |index| Action::SettingsChanged {
                    field: SettingsField::DeleteFinishedWorktreesAfterHours,
                    value: values[index].to_string(),
                },
            )
            .about(SettingsField::DeleteFinishedWorktreesAfterHours)
            .keywords(KEYWORDS),
        );
    } else if !matches!(other_computers, OtherComputers::None) {
        let note = design::body("Only available on Linux computers.")
            .wrapping(iced::widget::text::Wrapping::Word)
            .width(Length::Fill);
        settings.push(
            setting_field(
                SettingsField::DeleteFinishedWorktrees.label(),
                "After a pull request merges, if nothing is unsaved or in use. Branches stay.",
                note.into(),
            )
            .stacked()
            .keywords(KEYWORDS),
        );
    }

    if let Some(fleet) = other_computers_setting(other_computers) {
        settings.push(fleet);
    }
    settings
}

fn other_computers_setting<'a>(
    other_computers: &OtherComputers<'a>,
) -> Option<Setting<'a, Action>> {
    match other_computers {
        OtherComputers::None => None,
        OtherComputers::NotChecked { count } => {
            let label = if *count == 1 {
                "1 saved computer".to_owned()
            } else {
                format!("{count} saved computers")
            };
            let controls = widget::row::with_children(vec![
                design::body(label).width(Length::Fill).into(),
                ui_controls::button::secondary("Check other computers")
                    .on_press(Action::CheckOtherComputersWorktreeCleanup)
                    .into(),
            ])
            .spacing(space::S)
            .align_y(iced::Alignment::Center)
            .width(Length::Fill);
            Some(
                setting_field(
                    "Other computers",
                    "Check or change finished-worktree deletion on your other running computers.",
                    controls.into(),
                )
                .stacked()
                .keywords(KEYWORDS)
                .keywords("other computers devices network fleet apply all override"),
            )
        }
        OtherComputers::Checking { computers } => {
            let mut rows = Vec::with_capacity(computers.len() + 1);
            rows.push(
                design::caption("Checking running background services…")
                    .width(Length::Fill)
                    .into(),
            );
            for computer in computers {
                rows.push(other_computer_row(computer, false));
            }
            Some(
                setting_field(
                    "Other computers",
                    "Check or change finished-worktree deletion on your other running computers.",
                    widget::column::with_children(rows)
                        .spacing(space::S)
                        .width(Length::Fill)
                        .into(),
                )
                .stacked()
                .keywords(KEYWORDS)
                .keywords("other computers devices network fleet apply all override"),
            )
        }
        OtherComputers::Checked {
            computers,
            applying_all,
        } => {
            let any_supported = computers.iter().any(|computer| {
                matches!(
                    computer.status,
                    OtherComputerStatus::Known {
                        supported: true,
                        ..
                    }
                )
            });
            let can_apply_all = cfg!(target_os = "linux") && any_supported;
            let mut rows = Vec::with_capacity(computers.len() + 1);
            for computer in computers {
                rows.push(other_computer_row(computer, !*applying_all));
            }
            let mut actions = Vec::new();
            if can_apply_all {
                actions.push(
                    ui_controls::button::secondary(if *applying_all {
                        "Applying…"
                    } else {
                        "Apply this computer’s setting to all"
                    })
                    .on_press_maybe(
                        (!*applying_all).then_some(Action::ApplyWorktreeCleanupToAllComputers),
                    )
                    .into(),
                );
            }
            actions.push(
                ui_controls::button::secondary("Check again")
                    .on_press_maybe(
                        (!*applying_all).then_some(Action::CheckOtherComputersWorktreeCleanup),
                    )
                    .into(),
            );
            rows.push(
                widget::row::with_children(actions)
                    .spacing(space::S)
                    .align_y(iced::Alignment::Center)
                    .into(),
            );
            let detail = if can_apply_all {
                "Change each computer individually, or apply this computer’s setting to every reachable Linux computer."
            } else {
                "Change each reachable Linux computer individually."
            };
            Some(
                setting_field(
                    "Other computers",
                    detail,
                    widget::column::with_children(rows)
                        .spacing(space::S)
                        .width(Length::Fill)
                        .into(),
                )
                .stacked()
                .keywords(KEYWORDS)
                .keywords("other computers devices network fleet apply all override"),
            )
        }
    }
}

fn other_computer_row<'a>(
    computer: &OtherComputerCleanup<'a>,
    interactive: bool,
) -> Element<'a, Action> {
    match &computer.status {
        OtherComputerStatus::Reading => widget::row::with_children(vec![
            design::body(computer.name.to_owned())
                .width(Length::Fill)
                .into(),
            design::caption("Reading…").into(),
        ])
        .spacing(space::S)
        .align_y(iced::Alignment::Center)
        .width(Length::Fill)
        .into(),
        OtherComputerStatus::Known {
            supported: false, ..
        } => widget::row::with_children(vec![
            design::body(computer.name.to_owned())
                .width(Length::Fill)
                .into(),
            design::caption("Linux only").into(),
        ])
        .spacing(space::S)
        .align_y(iced::Alignment::Center)
        .width(Length::Fill)
        .into(),
        OtherComputerStatus::Known {
            supported: true,
            enabled,
            after_hours,
            saving,
            error,
        } => {
            let can_edit = interactive && !*saving;
            let (values, names, selected) = wait_options(*after_hours);
            let name_for_toggle = computer.name.to_owned();
            let name_for_wait = computer.name.to_owned();
            let toggle = ui_controls::field::toggle(*enabled)
                .label(computer.name.to_owned())
                .spacing(space::M)
                .width(Length::Fill)
                .on_toggle_maybe(can_edit.then_some(move |enabled| {
                    Action::SetOtherComputerWorktreeCleanupEnabled {
                        device: name_for_toggle.clone(),
                        enabled,
                    }
                }));
            let wait_control = enabled.then(|| -> Element<'a, Action> {
                if can_edit {
                    ui_controls::field::select(names, Some(selected), move |index| {
                        Action::SetOtherComputerWorktreeCleanupAfterHours {
                            device: name_for_wait.clone(),
                            after_hours: values[index],
                        }
                    })
                    .name(format!("Wait before deleting on {}", computer.name))
                    .into()
                } else {
                    design::caption(format_wait_hours(*after_hours)).into()
                }
            });
            let row: Element<'a, Action> =
                widget::row::with_children(std::iter::once(toggle.into()).chain(wait_control))
                    .spacing(space::S)
                    .align_y(iced::Alignment::Center)
                    .width(Length::Fill)
                    .into();
            if let Some(error) = error {
                widget::column::with_children(vec![
                    row,
                    design::caption((*error).to_owned())
                        .wrapping(iced::widget::text::Wrapping::Word)
                        .width(Length::Fill)
                        .into(),
                ])
                .spacing(space::XS)
                .width(Length::Fill)
                .into()
            } else {
                row
            }
        }
        OtherComputerStatus::Unreached(detail)
        | OtherComputerStatus::Outdated(detail)
        | OtherComputerStatus::Refused(detail) => widget::column::with_children(vec![
            design::body(computer.name.to_owned())
                .width(Length::Fill)
                .into(),
            design::caption((*detail).to_owned())
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill)
                .into(),
        ])
        .spacing(space::XS)
        .width(Length::Fill)
        .into(),
        OtherComputerStatus::Unusable => widget::column::with_children(vec![
            design::body(computer.name.to_owned())
                .width(Length::Fill)
                .into(),
            design::caption(format!(
                "The settings.toml can’t be read. Fix the file on {}.",
                computer.name
            ))
            .wrapping(iced::widget::text::Wrapping::Word)
            .width(Length::Fill)
            .into(),
        ])
        .spacing(space::XS)
        .width(Length::Fill)
        .into(),
    }
}

fn device_settings<'a>(
    device: &str,
    status: &DeviceWorktreeCleanup<'a>,
) -> Vec<Setting<'a, Action>> {
    let (line, elsewhere, again) = match status {
        DeviceWorktreeCleanup::Known {
            supported: true,
            enabled,
            after_hours,
            saving,
            error,
        } => {
            let can_edit = !*saving;
            let toggle = settings_widgets::toggle_enabled(
                SettingsField::DeleteFinishedWorktrees.label(),
                format!(
                    "On {device}, after a pull request merges, if nothing is unsaved or in use. Branches stay."
                ),
                *enabled,
                can_edit,
                |enabled| Action::SettingsChanged {
                    field: SettingsField::DeleteFinishedWorktrees,
                    value: enabled.to_string(),
                },
            )
            .error(*error)
            .keywords(KEYWORDS);
            if !*enabled {
                return vec![toggle];
            }
            let (values, names, selected) = wait_options(*after_hours);
            let wait = if can_edit {
                settings_widgets::choice(
                    SettingsField::DeleteFinishedWorktreesAfterHours.label(),
                    format!("How long a finished worktree on {device} must stay untouched before deletion."),
                    names,
                    Some(selected),
                    move |index| Action::SettingsChanged {
                        field: SettingsField::DeleteFinishedWorktreesAfterHours,
                        value: values[index].to_string(),
                    },
                )
            } else {
                setting_field(
                    SettingsField::DeleteFinishedWorktreesAfterHours.label(),
                    format!("How long a finished worktree on {device} must stay untouched before deletion."),
                    design::body(format_wait_hours(*after_hours)).into(),
                )
            }
            .keywords(KEYWORDS);
            return vec![toggle, wait];
        }
        DeviceWorktreeCleanup::Known {
            supported: false, ..
        } => (
            format!(
                "{device} isn’t Linux. Only Linux computers can delete finished worktrees automatically."
            ),
            false,
            false,
        ),
        DeviceWorktreeCleanup::Reading => (format!("Reading from {device}…"), false, false),
        DeviceWorktreeCleanup::Unreached { again: true } => {
            (format!("Couldn’t reach {device}."), true, true)
        }
        DeviceWorktreeCleanup::Unreached { again: false } => (
            format!("Couldn’t reach {device}. This is read again once it’s connected."),
            true,
            false,
        ),
        DeviceWorktreeCleanup::Outdated(line) | DeviceWorktreeCleanup::Refused(line) => {
            ((*line).to_owned(), true, false)
        }
        DeviceWorktreeCleanup::Unusable => (
            format!(
                "The settings.toml on {device} can’t be read, so finished worktrees aren’t deleted automatically there. Fix the file on {device}."
            ),
            false,
            true,
        ),
    };
    let said = |line: String| -> Element<'a, Action> {
        design::body(line)
            .wrapping(iced::widget::text::Wrapping::Word)
            .width(Length::Fill)
            .into()
    };
    let mut lines = vec![said(line)];
    if elsewhere {
        lines.push(said(chosen_on(device)));
    }
    if again {
        lines.push(
            ui_controls::button::secondary(CommonAction::TryAgain.label())
                .on_press(Action::ReadDeviceWorktreeCleanup)
                .into(),
        );
    }
    vec![
        setting_field(
            SettingsField::DeleteFinishedWorktrees.label(),
            format!(
                "On {device}, after a pull request merges, if nothing is unsaved or in use. Branches stay."
            ),
            widget::column::with_children(lines)
                .spacing(space::S)
                .into(),
        )
        .stacked()
        .keywords(KEYWORDS),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_hours_formats_human_durations_and_preserves_custom_values() {
        assert_eq!(format_wait_hours(3), "3 hours");
        assert_eq!(format_wait_hours(24), "1 day");
        assert_eq!(format_wait_hours(48), "2 days");
        assert_eq!(format_wait_hours(168), "7 days");
        assert_eq!(format_wait_hours(120), "5 days");
        assert_eq!(format_wait_hours(36), "36 hours");

        let (values, names, selected) = wait_options(36);
        assert_eq!(values[selected], 36);
        assert_eq!(names[selected], "36 hours");

        let (values, names, selected) = wait_options(24);
        assert_eq!(values[selected], 24);
        assert_eq!(names[selected], "1 day");
    }
}
