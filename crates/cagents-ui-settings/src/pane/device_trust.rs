//! The trusted projects of the device a window works with.

use super::*;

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
    pub(super) fn settings(&self, draft: &SettingsDraft) -> Vec<Setting<'a, Action>> {
        match self {
            Self::Here(answers) => trust_settings(draft, answers),
            Self::Device { device, answers } => device_settings(device, answers),
        }
    }
}

fn device_settings<'a>(device: &str, answers: &DeviceAnswers<'a>) -> Vec<Setting<'a, Action>> {
    let (line, elsewhere, again) = match answers {
        DeviceAnswers::Known {
            automatic,
            projects,
            saving,
            automatic_error,
            projects_error,
        } => {
            return switches(device, *automatic, projects, !saving)
                .into_iter()
                .zip([*automatic_error, *projects_error])
                .map(|(setting, error)| setting.error(error))
                .collect();
        }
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
            ui_controls::button::secondary("Try again")
                .on_press(Action::ReadDeviceTrust)
                .into(),
        );
    }
    let label = SettingsField::TrustProjectsInChats.label();
    let lines = widget::column::with_children(lines).spacing(space::S);
    vec![
        setting_field(label, device_detail(device), lines.into())
            .stacked()
            .keywords(KEYWORDS)
            .keywords("trusted projects project_trust"),
    ]
}

const KEYWORDS: &str = "trust folder workspace MCP hooks security trust_projects_in_chats";

/// What a reset in a window that works with `device` does to trust. This
/// computer's stays as it is unless its settings are `unreadable`.
pub fn reset_trust_detail(device: &str, unreadable: bool) -> String {
    if unreadable {
        format!(
            "cagents can’t read which projects chats trust on this computer. After a reset, chats here ask first, unless you already trusted the project in the provider. Projects stay off where cagents still finds a no, or an answer it can’t read. Trust on {device} doesn’t change."
        )
    } else {
        format!("Which projects chats trust stays as it is, on this computer and on {device}.")
    }
}

/// The master switch in words, where `off` is what chats do when it's off.
pub(super) fn detail(off: &str) -> String {
    format!(
        "Uses the permission rules, tools and settings a project brings. When off, {off}, unless you already trusted the project in the provider. In a terminal, the provider asks you itself."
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
    if !projects.is_empty() {
        let switches = projects
            .iter()
            .map(|answer| project_switch(answer, enabled));
        settings.push(
            setting_field(
                "Trusted projects",
                format!(
                    "New chats on {device} leave out what a project you turn off brings, even if you trusted it in the provider. Muse, Antigravity and Oh My Pi can still run some of it."
                ),
                widget::column::with_children(switches)
                    .spacing(space::S)
                    .into(),
            )
            .stacked()
            .keywords("trust project_trust"),
        );
    }
    settings
}
