//! The trusted projects of the device a window works with.

use super::*;
use cagents_ui_kit::ui_controls::CommonAction;

/// Which projects chats trust, as the computer they run on keeps it.
pub enum Trust<'a> {
    /// This computer, whose master switch is in the draft.
    Here(Vec<ProjectAnswer>),
    Device {
        device: &'a str,
        answers: DeviceAnswers<'a>,
    },
}

/// What the window's device said of the projects it trusts. Only
/// [`Self::Known`] has switches: this computer's answers say nothing of it.
pub enum DeviceAnswers<'a> {
    Reading,
    Known {
        automatic: bool,
        projects: Vec<ProjectAnswer>,
        /// A change waits for the device's answer.
        saving: bool,
        automatic_error: Option<&'a str>,
        projects_error: Option<&'a str>,
    },
    Unreached {
        /// Whether to offer another try. Otherwise the answers are read once
        /// the window is connected again.
        again: bool,
    },
    /// Its cagents can't be asked, in these words.
    Outdated(&'a str),
    /// It wouldn't say, in these words.
    Refused(&'a str),
    /// Its settings file can't be used.
    Unusable,
}

impl<'a> Trust<'a> {
    pub(super) fn settings(
        &self,
        draft: &SettingsDraft,
        trusted_projects: &'a ui_controls::MultiSelectState<String>,
    ) -> Vec<Setting<'a, Action>> {
        match self {
            Self::Here(answers) => trust_settings(draft, answers, trusted_projects),
            Self::Device { device, answers } => device_settings(device, answers, trusted_projects),
        }
    }
}

fn device_settings<'a>(
    device: &str,
    answers: &DeviceAnswers<'a>,
    trusted_projects: &'a ui_controls::MultiSelectState<String>,
) -> Vec<Setting<'a, Action>> {
    if let DeviceAnswers::Known {
        automatic,
        projects,
        saving,
        automatic_error,
        projects_error,
    } = answers
    {
        return switches(device, *automatic, projects, !saving, trusted_projects)
            .into_iter()
            .zip([*automatic_error, *projects_error])
            .map(|(setting, error)| setting.error(error))
            .collect();
    }
    let label = SettingsField::TrustProjectsInChats.label();
    unknown(device, answers)
        .map(|lines| {
            setting_field(label, device_detail(device), lines)
                .stacked()
                .keywords(KEYWORDS)
                .keywords("trusted projects project_trust")
        })
        .into_iter()
        .collect()
}

/// What stands in for the switches until the answers are known, if they
/// aren't.
pub(super) fn unknown<'a>(
    device: &str,
    answers: &DeviceAnswers<'a>,
) -> Option<Element<'a, Action>> {
    let (line, elsewhere, again) = match answers {
        DeviceAnswers::Known { .. } => return None,
        DeviceAnswers::Reading => (format!("Reading from {device}…"), false, false),
        DeviceAnswers::Unreached { again: true } => {
            (format!("Couldn’t reach {device}."), true, true)
        }
        DeviceAnswers::Unreached { again: false } => (
            format!("Couldn’t reach {device}. This is read again once it’s connected."),
            true,
            false,
        ),
        DeviceAnswers::Outdated(line) | DeviceAnswers::Refused(line) => {
            ((*line).to_owned(), true, false)
        }
        DeviceAnswers::Unusable => (
            format!(
                "The settings.toml on {device} can’t be read, so chats there don’t trust projects. Fix the file on {device}."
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
                .on_press(Action::ReadDeviceTrust)
                .into(),
        );
    }
    Some(
        widget::column::with_children(lines)
            .spacing(space::S)
            .into(),
    )
}

pub(super) const KEYWORDS: &str =
    "trust folder workspace MCP hooks variables helpers security trust_projects_in_chats";

/// What a reset in a window that works with `device` does to trust. This
/// computer's stays as it is unless its settings are `unreadable`.
pub fn reset_trust_detail(device: &str, unreadable: bool) -> String {
    if unreadable {
        format!(
            "cagents can’t read which projects chats trust on this computer. After a reset, chats here ask first, unless you already trusted the project in the agent. Projects stay off where cagents still finds a no, or an answer it can’t read. What is saved on {device} doesn’t change."
        )
    } else {
        format!(
            "What is saved on {device} stays, and so does which projects chats trust on this computer."
        )
    }
}

/// The master switch in words, where `off` is what chats do when it's off.
pub(super) fn detail(off: &str) -> String {
    format!(
        "Uses the permission rules, tools and settings a project brings. When off, {off}, unless you already trusted the project in the agent. Claude Code still runs some of it, such as hooks and most MCP servers, until you turn the project off."
    )
}

fn device_detail(device: &str) -> String {
    detail(&format!("chats on {device} start without them and say so"))
}

/// The master switch, then the projects if there are any.
fn switches<'a>(
    device: &str,
    automatic: bool,
    projects: &[ProjectAnswer],
    enabled: bool,
    trusted_projects: &'a ui_controls::MultiSelectState<String>,
) -> Vec<Setting<'a, Action>> {
    let field = SettingsField::TrustProjectsInChats;
    let mut settings = vec![
        settings_widgets::toggle_enabled(
            field.label(),
            device_detail(device),
            automatic,
            enabled,
            move |on| Action::SettingsChanged {
                field,
                value: on.to_string(),
            },
        )
        .keywords(KEYWORDS),
    ];
    if let Some(projects_setting) = trusted_projects_setting(
        format!(
            "New chats on {device} leave out what a project you turn off brings. Muse, Antigravity and Oh My Pi can still run some of it."
        ),
        projects,
        enabled,
        trusted_projects,
    ) {
        settings.push(projects_setting);
    }
    settings
}
