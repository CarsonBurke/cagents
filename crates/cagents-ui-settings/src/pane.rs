use std::{borrow::Cow, collections::HashMap};

use cagents::{
    account, agent, instance, notifications,
    settings::{self, AppTheme, LinkOpenDestination, LinkOpenGesture, PullRequestOpenTarget},
    terminal, version,
};
use cagents_ui_kit::{
    design::{self, space},
    interaction,
    settings_widgets::{
        self, Group, Setting, TEXT_INPUT_WIDTH, field as setting_field, group as settings_group,
    },
    ui_controls::{self, Icon},
    workspace_widget,
};
use cosmic::{
    Element,
    iced::{self, Alignment, Length, core::keyboard::LayoutKey, keyboard},
    widget,
};

use super::{
    ConflictLayout,
    form::{SearchEngine, SettingsCategory, SettingsDraft, SettingsFeedback, SettingsField},
};

mod daemon_settings;
mod device_trust;
mod font_picker;
mod keyboard_page;
pub mod project_page;
mod worktree_cleanup;

pub use daemon_settings::{DaemonSettings, DeviceDaemonSettings};
pub use device_trust::{DeviceAnswers, Trust, reset_trust_detail};
pub use font_picker::{FontFocus, FontPicker, FontPickerAction, FontPickerEffect};
pub use keyboard_page::{
    KeyListener, Listening, PressedKey, Recording, add_shortcut_button, key_filter_button,
    key_listener, reassign_button, shortcut_button,
};
use keyboard_page::{Shown, keyboard_groups};
pub use worktree_cleanup::{
    DeviceWorktreeCleanup, OtherComputerCleanup, OtherComputerStatus, OtherComputers,
    WorktreeCleanup, format_wait_hours,
};

#[derive(Debug, Clone)]
pub enum Action {
    SelectSettingsCategory(SettingsCategory),
    SettingsSearchChanged(String),
    SelectConflictLayout(ConflictLayout),
    SettingsChanged {
        field: SettingsField,
        value: String,
    },
    SettingsDraftChanged {
        field: SettingsField,
        value: String,
    },
    FontPicker(FontPickerAction),
    ComposerStatusBar(ui_controls::MultiSelectAction<settings::ComposerStatusBarItem>),
    TrustedProjects(ui_controls::MultiSelectAction<String>),
    /// Changes an answer the person gave about trusting a project.
    TrustProject {
        project: String,
        trusted: bool,
    },
    /// What the page of a project was asked.
    Project(project_page::Command),
    /// Asks the window's device again which projects it trusts.
    ReadDeviceTrust,
    /// Asks the window's device again about what its background service goes by.
    ReadDeviceDaemonSettings,
    /// Asks the window's device again about automatic finished-worktree deletion.
    ReadDeviceWorktreeCleanup,
    /// Checks automatic finished-worktree deletion on other saved computers.
    CheckOtherComputersWorktreeCleanup,
    /// Turns automatic finished-worktree deletion on or off for one saved computer.
    SetOtherComputerWorktreeCleanupEnabled {
        device: String,
        enabled: bool,
    },
    /// Sets the wait period before deleting finished worktrees on one saved computer.
    SetOtherComputerWorktreeCleanupAfterHours {
        device: String,
        after_hours: u16,
    },
    /// Applies this computer's finished-worktree deletion policy to every
    /// reachable Linux computer.
    ApplyWorktreeCleanupToAllComputers,
    ResetSettings,
    SetDefaultAccount(account::AccountId),
    SetAutomaticAccount(agent::Provider),
    OpenAccounts,
    TestNotification,
    OpenReleaseNotes(String),
    CopyInstallerCommand,
    ReviewUpdate,
    CheckForUpdates,
    OpenUpdateLog,
    /// Go on to this version.
    UpdateTo(String),
    /// Go back to this one.
    GoBack(String),
    #[cfg(target_os = "linux")]
    ImportBrowserLogins,
    CancelDictationDownload,
    AskRemoveDictationModel(&'static str),
    CancelRemoveDictationModel,
    RemoveDictationModel(&'static str),
    InstallDictationModel(&'static str),
    FilterByKey,
    RecordShortcut(Recording),
    /// Stops reading keys and leaves everything as it was.
    CancelKeys,
    /// The pointer turned to something else while keys were read for this.
    LeaveKeys(Listening),
    /// Takes the refused keys from the shortcut that has them.
    ReassignShortcut,
}

/// One account the pane offers as a provider's default.
#[derive(Debug, Clone, PartialEq)]
pub struct DefaultChoice {
    pub id: account::AccountId,
    pub label: String,
    /// Its plan and what it has left, or why it can't be chosen.
    pub standing: Option<String>,
    pub selected: bool,
}

/// Whether new chats trust one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectAnswer {
    /// The project, as the settings keep it.
    pub project: String,
    pub name: String,
    /// `None` where the person hasn't answered and trusting isn't automatic.
    pub trusted: Option<bool>,
    /// The folder around it that is off, and it with that.
    pub off_with: Option<String>,
}

/// What the About settings page shows about updates.
pub struct UpdateSummary {
    pub status: String,
    /// Whether `status` reports a failed check or update.
    pub failed: bool,
    /// Whether a notice reported that failure.
    pub noticed: bool,
    /// The check button's label, when the page offers one: only to recover
    /// from a failure, or to check while automatic checks are off.
    pub check_label: Option<&'static str>,
    /// Whether the page offers the log of an update that failed.
    pub open_log: bool,
    /// Whether the check button can run now.
    pub can_check: bool,
    /// A newer release: its version and release notes.
    pub available: Option<(String, String)>,
    /// A newer release installed by running its installer in a terminal:
    /// its release notes and the command to copy.
    pub installer: Option<(String, String)>,
    /// Why this window would refuse to apply `available` right now.
    pub apply_blocker: Option<Cow<'static, str>>,
    pub detail: String,
    /// What the background service says, which takes the place of all this.
    pub face: Option<UpdateFace>,
}

/// An update that the background service carries out by itself.
pub struct UpdateFace {
    pub stands: String,
    /// Whether `stands` reports trouble or a skipped version.
    pub trouble: bool,
    /// The version to go on to.
    pub offer: Option<String>,
    /// The label of the button that looks for one, where nothing else does.
    pub check: Option<&'static str>,
    /// Whether `check` can run now.
    pub can_check: bool,
    /// The version to go back to.
    pub back: Option<String>,
    /// The address of its release notes.
    pub notes: Option<String>,
    /// The linked computers there is something to say about, a line each.
    pub computers: Vec<String>,
    /// Every linked computer and where its update stands, for Settings -> About.
    pub linked_computers: Vec<String>,
}

fn release_notes_button<'a>(url: &str) -> Element<'a, Action> {
    ui_controls::button::quiet("Release notes")
        .on_press(Action::OpenReleaseNotes(url.to_owned()))
        .into()
}

fn setting_input<'a>(
    detail: impl Into<Cow<'a, str>> + 'a,
    value: &'a str,
    field: SettingsField,
    invalid: &'a HashMap<SettingsField, String>,
) -> Setting<'a, Action> {
    let label = field.label();
    let error = invalid.get(&field).map(String::as_str);
    setting_field(
        label,
        detail,
        text_input(value, field, error, TEXT_INPUT_WIDTH).into(),
    )
    .about(field)
    .error(error)
}

/// A number typed beside its unit.
fn setting_amount<'a>(
    detail: impl Into<Cow<'a, str>> + 'a,
    value: &'a str,
    unit: &'static str,
    field: SettingsField,
    invalid: &'a HashMap<SettingsField, String>,
) -> Setting<'a, Action> {
    let error = invalid.get(&field).map(String::as_str);
    setting_field(
        field.label(),
        detail,
        settings_widgets::amount(
            text_input(value, field, error, settings_widgets::AMOUNT_INPUT_WIDTH),
            unit,
        ),
    )
    .about(field)
    .error(error)
}

fn text_input<'a>(
    value: &'a str,
    field: SettingsField,
    error: Option<&'a str>,
    width: f32,
) -> ui_controls::field::TextInput<'a, Action> {
    let input = ui_controls::field::text(field.label(), value)
        .on_input(move |value| Action::SettingsDraftChanged { field, value })
        .width(Length::Fixed(width));
    match error {
        Some(error) => input.error(error),
        None => input,
    }
}

/// The values a stepper moves through.
struct Steps {
    min: f32,
    max: f32,
    step: f32,
    default: f32,
}

#[derive(Clone, Copy)]
struct StepBounds {
    min: f32,
    max: f32,
    step: f32,
}

/// `value` as the settings file spells it: at most three decimals, and a
/// whole number without any.
fn step_value(value: f32) -> String {
    let value = format!("{value:.3}");
    value.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// The part of a number's stepper that `part` names.
fn stepper_button(field: SettingsField, part: &str) -> widget::Id {
    widget::Id::new(format!("settings.step.{part}.{field:?}"))
}

fn stepper_control<'a>(
    label: &'static str,
    field: SettingsField,
    current: f32,
    bounds: StepBounds,
    reset: Option<(String, Action)>,
    show: impl Fn(f32) -> String,
) -> Element<'a, Action> {
    let StepBounds { min, max, step } = bounds;
    let change = |next: f32| Action::SettingsChanged {
        field,
        value: step_value(next.clamp(min, max)),
    };
    // Resetting shows only once there is something to reset, in room kept
    // for it, so the other buttons never move.
    let changed = reset.is_some();
    let reset: Element<'a, Action> = match reset {
        Some((tip, action)) => ui_controls::icon_button(Icon::Undo, tip)
            .dense()
            .id(stepper_button(field, "reset"))
            .on_press(action)
            .into(),
        None => iced::widget::Space::new()
            .width(design::DENSE_ROW_HEIGHT)
            .into(),
    };
    // A button stays under the keyboard as the last step disables it, and
    // says why it is.
    let step_button = |icon: Icon,
                       part: &str,
                       title: String,
                       next: Option<f32>,
                       end: &'static str|
     -> Element<'a, Action> {
        let tip: interaction::TipBody<'a> = if next.is_some() {
            title.into()
        } else {
            interaction::RichTip::new(title).note(end).into()
        };
        ui_controls::icon_button(icon, tip)
            .dense()
            .id(stepper_button(field, part))
            .focus_stop()
            .on_press_maybe(next.map(change))
            .into()
    };
    let divider = || -> Element<'a, Action> {
        widget::container(iced::widget::Space::new())
            .width(Length::Fixed(design::BORDER_WIDTH))
            .height(Length::Fixed(14.0))
            .class(cosmic::theme::Container::custom(|theme| {
                widget::container::Style {
                    background: Some(iced::Background::Color(design::hairline(theme))),
                    ..Default::default()
                }
            }))
            .into()
    };
    let shown = show(current);
    // The keyboard is on a button as the value changes.
    let said = interaction::said_on_change(
        stepper_button(field, "value"),
        Some(format!("{label}, {shown}")),
    );
    let framed = widget::container(
        widget::row::with_children(vec![
            step_button(
                Icon::Minus,
                "decrease",
                format!("Decrease {label}"),
                (current > min).then_some(current - step),
                "Already at its lowest",
            ),
            divider(),
            widget::container(widget::row::with_children(vec![
                design::body(shown).into(),
                said,
            ]))
            .center_x(72)
            .center_y(design::DENSE_ROW_HEIGHT)
            .into(),
            divider(),
            step_button(
                Icon::Plus,
                "increase",
                format!("Increase {label}"),
                (current < max).then_some(current + step),
                "Already at its highest",
            ),
        ])
        .align_y(Alignment::Center)
        .height(Length::Fixed(design::DENSE_ROW_HEIGHT)),
    )
    .height(Length::Fixed(design::DENSE_ROW_HEIGHT))
    .class(cosmic::theme::Container::custom(|theme| {
        widget::container::Style {
            background: Some(iced::Background::Color(design::lift(theme))),
            border: iced::Border {
                radius: design::RADIUS_S.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }));
    let control = widget::row::with_children(vec![reset, framed.into()])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .width(Length::Shrink);
    // Reset goes once pressed, and hands the keyboard to the button beside it.
    interaction::focus_fallbacks(
        control,
        vec![(
            changed.then(|| stepper_button(field, "reset")),
            stepper_button(field, "decrease"),
        )],
    )
}

/// A number changed a step at a time, shown as `show` words it. A saved value
/// outside the steps is shown as it is and kept until it is changed.
fn setting_stepper<'a>(
    detail: impl Into<Cow<'a, str>> + 'a,
    value: &'a str,
    field: SettingsField,
    steps: Steps,
    show: impl Fn(f32) -> String,
) -> Setting<'a, Action> {
    let label = field.label();
    let Steps {
        min,
        max,
        step,
        default,
    } = steps;
    let current = value.parse::<f32>().unwrap_or(default);
    let reset = (current != default).then(|| {
        (
            format!("Reset {label}"),
            Action::SettingsChanged {
                field,
                value: step_value(default.clamp(min, max)),
            },
        )
    });
    let control = stepper_control(
        label,
        field,
        current,
        StepBounds { min, max, step },
        reset,
        show,
    );
    setting_field(label, detail, control).about(field)
}

/// Steps of one pixel through all of `range`.
fn pixel_steps(range: std::ops::RangeInclusive<u16>, default: u16) -> Steps {
    Steps {
        min: f32::from(*range.start()),
        max: f32::from(*range.end()),
        step: 1.0,
        default: f32::from(default),
    }
}

/// Editor font size stepper: steps from the terminal's font size while unset,
/// and resets back to following the terminal with an empty value.
fn editor_font_size_setting<'a>(
    draft: &SettingsDraft,
    invalid: &'a HashMap<SettingsField, String>,
) -> Setting<'a, Action> {
    let field = SettingsField::EditorFontSize;
    let label = field.label();
    let terminal_size = draft
        .terminal_font_size
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|size| (8.0..=40.0).contains(size))
        .unwrap_or(14.0);
    let has_explicit = !draft.editor_font_size.trim().is_empty();
    let current = draft
        .editor_font_size
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|size| size.is_finite())
        .unwrap_or(terminal_size);
    let detail = if has_explicit {
        ""
    } else {
        "Same as the terminal."
    };
    let reset = has_explicit.then(|| {
        (
            format!("Reset {label} to same as the terminal"),
            Action::SettingsChanged {
                field,
                value: String::new(),
            },
        )
    });
    let control = stepper_control(
        label,
        field,
        current,
        StepBounds {
            min: 8.0,
            max: 40.0,
            step: 1.0,
        },
        reset,
        pixels,
    );
    setting_field(label, detail, control)
        .about(field)
        .error(invalid.get(&field).map(String::as_str))
        .keywords("editor font size editor_font_size zoom same as the terminal")
}

/// Chat font size stepper: steps from one pixel above the interface size while
/// unset, and resets back to following the interface with an empty value.
fn chat_font_size_setting<'a>(
    draft: &SettingsDraft,
    invalid: &'a HashMap<SettingsField, String>,
) -> Setting<'a, Action> {
    let field = SettingsField::ChatFontSize;
    let label = field.label();
    let interface_size = draft
        .interface_font_size
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|size| size.is_finite())
        .unwrap_or(settings::DEFAULT_INTERFACE_FONT_SIZE);
    let inherited = (interface_size + 1.0).clamp(
        *settings::CHAT_FONT_SIZE_RANGE.start(),
        *settings::CHAT_FONT_SIZE_RANGE.end(),
    );
    let explicit = !draft.chat_font_size.trim().is_empty();
    let current = draft
        .chat_font_size
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|size| size.is_finite())
        .unwrap_or(inherited);
    let detail = if explicit {
        ""
    } else {
        "Follows the interface."
    };
    let reset = explicit.then(|| {
        (
            format!("Reset {label} to follow the interface"),
            Action::SettingsChanged {
                field,
                value: String::new(),
            },
        )
    });
    let control = stepper_control(
        label,
        field,
        current,
        StepBounds {
            min: *settings::CHAT_FONT_SIZE_RANGE.start(),
            max: *settings::CHAT_FONT_SIZE_RANGE.end(),
            step: 1.0,
        },
        reset,
        pixels,
    );
    setting_field(label, detail, control)
        .about(field)
        .error(invalid.get(&field).map(String::as_str))
        .keywords("chat markdown prose font size chat_font_size follows the interface")
}

fn percent(value: f32) -> String {
    format!("{:.0}%", value * 100.0)
}

fn pixels(value: f32) -> String {
    format!("{} px", step_value(value))
}

/// Menu entries for values with everyday names, and which is current. A saved
/// value without a name joins them in order, so opening the menu never hides
/// or changes it.
fn with_current<V: Copy + PartialOrd>(
    named: impl IntoIterator<Item = (V, String)>,
    current: V,
    same: impl Fn(V, V) -> bool,
    name: impl Fn(V) -> String,
) -> (Vec<(V, String)>, usize) {
    let mut options: Vec<_> = named.into_iter().collect();
    if let Some(index) = options.iter().position(|(value, _)| same(*value, current)) {
        return (options, index);
    }
    let index = options
        .iter()
        .position(|(value, _)| *value > current)
        .unwrap_or(options.len());
    options.insert(index, (current, name(current)));
    (options, index)
}

/// How much of the window a new pane takes.
fn pane_width_setting<'a>(value: &str) -> Setting<'a, Action> {
    let current = value
        .parse::<f32>()
        .unwrap_or(settings::DEFAULT_PANE_FRACTION);
    let (options, selected) = with_current(
        [
            (0.25, "A quarter of the window"),
            (1.0 / 3.0, "A third of the window"),
            (0.5, "Half the window"),
            (2.0 / 3.0, "Two thirds of the window"),
            (0.75, "Three quarters of the window"),
            (1.0, "The whole window"),
        ]
        .map(|(value, name)| (value, name.to_owned())),
        current,
        |a, b| (a - b).abs() < 0.005,
        |value| format!("{} of the window", percent(value)),
    );
    let (values, names): (Vec<_>, Vec<_>) = options.into_iter().unzip();
    settings_widgets::choice(
        SettingsField::DefaultColumnFraction.label(),
        "",
        names,
        Some(selected),
        move |index| Action::SettingsChanged {
            field: SettingsField::DefaultColumnFraction,
            value: step_value(values[index]),
        },
    )
    .about(SettingsField::DefaultColumnFraction)
    .keywords(
        "new pane width default column terminal browser chat fraction default_column_fraction",
    )
}

const SAME_AS_TERMINAL: &str = "Same as the terminal";

/// How many panes Fit panes to window and workspace slots show at this width,
/// so a person can pick a limit that matters without contradicting side-by-side
/// half-window splits. Empty until the window is measured.
fn side_by_side_detail(workspace_width: f32) -> String {
    if !workspace_width.is_finite() || workspace_width <= 0.0 {
        return String::new();
    }
    match cagents_ui_kit::workspace::panes_side_by_side(
        workspace_width,
        cagents_ui_kit::workspace::WorkspaceConfig::default(),
        *settings::PANES_SIDE_BY_SIDE.end() as usize,
    ) {
        1 => "For Fit panes to window. At this width, only 1 fits.".to_owned(),
        room => format!("For Fit panes to window. At this width, up to {room} fit."),
    }
}

/// The switch that turns a routine question on again after "Don't ask
/// again", or off without waiting for it to be asked.
fn confirmation_setting<'a>(kind: settings::Confirmation, asks: bool) -> Setting<'a, Action> {
    let (detail, keywords) = match kind {
        settings::Confirmation::StopWorkingChat => (
            "",
            "confirm closing a working chat working_chats close stop",
        ),
        settings::Confirmation::CloseActiveTerminal => (
            "",
            "confirm closing active processes active_processes terminal",
        ),
        settings::Confirmation::RemoveProject => ("", "confirm removing a project remove_project"),
    };
    let field = SettingsField::Confirm(kind);
    toggle(field, detail, asks).keywords(keywords)
}

/// A switch for a setting that is on or off, under its own label.
fn toggle<'a>(
    field: SettingsField,
    detail: impl Into<Cow<'a, str>>,
    on: bool,
) -> Setting<'a, Action> {
    settings_widgets::toggle(field.label(), detail, on, move |on| {
        Action::SettingsChanged {
            field,
            value: on.to_string(),
        }
    })
    .about(field)
}

/// Whether chats trust projects, and the projects answered for one by one.
fn trust_settings<'a>(
    draft: &SettingsDraft,
    answers: &[ProjectAnswer],
    trusted_projects: &'a ui_controls::MultiSelectState<String>,
) -> Vec<Setting<'a, Action>> {
    let mut settings = vec![
        toggle(
            SettingsField::TrustProjectsInChats,
            device_trust::detail("a chat asks first"),
            draft.trust_projects_in_chats,
        )
        .keywords(device_trust::KEYWORDS),
    ];
    if let Some(projects_setting) = trusted_projects_setting(
        "New chats leave out what a project you turn off brings. Muse, Antigravity and Oh My Pi can still run some of it.",
        answers,
        true,
        trusted_projects,
    ) {
        settings.push(projects_setting);
    }
    settings
}

/// Compact multi-select for answered projects, keeping explicit Trust / Turn off
/// prompts only for projects that have never been answered (whose Claude Code
/// hooks and MCP servers still run while unanswered).
fn trusted_projects_setting<'a>(
    detail: impl Into<Cow<'a, str>>,
    answers: &[ProjectAnswer],
    enabled: bool,
    state: &'a ui_controls::MultiSelectState<String>,
) -> Option<Setting<'a, Action>> {
    if answers.is_empty() {
        return None;
    }
    let answered: Vec<&ProjectAnswer> = answers
        .iter()
        .filter(|answer| answer.trusted.is_some())
        .collect();
    let unanswered: Vec<&ProjectAnswer> = answers
        .iter()
        .filter(|answer| answer.trusted.is_none())
        .collect();
    let keywords: String = answers
        .iter()
        .map(|answer| format!("{} {}", answer.name, answer.project))
        .collect::<Vec<_>>()
        .join(" ");

    let picker = (!answered.is_empty()).then(|| {
        let options: Vec<ui_controls::MultiOption<String>> = answered
            .iter()
            .map(|answer| {
                let option =
                    ui_controls::MultiOption::new(answer.project.clone(), answer.name.clone());
                match &answer.off_with {
                    Some(folder) => option.note(format!("Off with {folder}")),
                    None => option,
                }
            })
            .collect();
        let chosen = ui_controls::Chosen::These(
            answered
                .iter()
                .filter(|answer| answer.trusted == Some(true))
                .map(|answer| answer.project.clone())
                .collect(),
        );
        ui_controls::multi_select(
            "settings.trusted_projects",
            "Trusted projects",
            options,
            &chosen,
        )
        .filled()
        .waiting(!enabled)
        .placeholder("None")
        .search("Find a project")
        .view(state)
        .map(Action::TrustedProjects)
    });

    let unanswered_rows = (!unanswered.is_empty()).then(|| {
        let rows = unanswered
            .iter()
            .map(|answer| project_answer(answer, &answer.name, enabled));
        widget::column::with_children(rows)
            .spacing(space::S)
            .width(Length::Fill)
            .into()
    });

    let (control, stacked): (Element<'a, Action>, bool) = match (picker, unanswered_rows) {
        (Some(picker), None) => (picker, false),
        (None, Some(rows)) => (rows, true),
        (Some(picker), Some(rows)) => (
            widget::column::with_children(vec![picker, rows])
                .spacing(space::S)
                .width(Length::Fill)
                .into(),
            true,
        ),
        (None, None) => return None,
    };

    let setting = setting_field("Trusted projects", detail, control)
        // An answer takes its project's row, and the last one moves the picker
        // beside the name.
        .hands_keyboard_to(ui_controls::multi_select::trigger_id(
            "settings.trusted_projects",
        ))
        .keywords("trust project_trust")
        .keywords(keywords);
    Some(if stacked { setting.stacked() } else { setting })
}

/// The switch of a project that the person answered for.
fn project_switch(project: &str) -> widget::Id {
    widget::Id::new(format!("settings.trust.{project}"))
}

/// A project's switch, or both answers where the person gave none: a switch
/// would show it as off, while Claude Code runs what it doesn't hold back. It
/// goes by `label`.
fn project_answer<'a>(answer: &ProjectAnswer, label: &str, enabled: bool) -> Element<'a, Action> {
    let project = answer.project.clone();
    let Some(trusted) = answer.trusted else {
        let choose = |verb: &'static str, trusted| -> Element<'a, Action> {
            ui_controls::button::secondary(verb)
                .name(format!("{verb} {}", answer.name))
                .on_press_maybe(enabled.then(|| Action::TrustProject {
                    project: project.clone(),
                    trusted,
                }))
                // Until the device answers and the switch is there.
                .focus_stop(true)
                .into()
        };
        return ui_controls::labeled_controls(
            widget::column::with_children(vec![
                design::body(label.to_owned()).into(),
                design::caption(
                    "Not answered. Claude Code still runs its hooks and most MCP servers.",
                )
                .into(),
            ]),
            [choose("Trust", true), choose("Turn off", false)],
        )
        .min_label(PROJECT_LABEL_MIN_WIDTH)
        .spacing(space::S)
        .label_gap(space::S)
        .into();
    };
    let toggle = ui_controls::field::toggle(trusted)
        .id(project_switch(&answer.project))
        .label(label.to_owned())
        .spacing(space::M)
        .width(Length::Fill)
        .on_toggle_maybe(enabled.then_some(move |trusted| Action::TrustProject {
            project: project.clone(),
            trusted,
        }));
    let Some(folder) = &answer.off_with else {
        return toggle.into();
    };
    widget::column::with_children(vec![
        toggle.into(),
        design::caption(format!("Off with {folder}")).into(),
    ])
    .width(Length::Fill)
    .into()
}

/// What a reset leaves as it is. A window that works with `device` doesn't
/// show this computer's trusted projects, so it doesn't reset them.
fn reset_detail(device: Option<&str>, trust_unreadable: bool) -> Cow<'static, str> {
    match device {
        Some(device) => format!(
            "Your chats, channels and accounts stay. {}",
            reset_trust_detail(device, trust_unreadable)
        )
        .into(),
        None => "Your chats, channels and accounts stay. Chats trust your projects again.".into(),
    }
}

/// What crediting cagents adds, and why it can't where Git is too old.
fn credit_detail(outdated_git: Option<&str>, device: Option<&str>) -> Cow<'static, str> {
    const ADDS: &str = "Adds a Co-authored-by line, from an agent’s next start.";
    let Some(version) = outdated_git else {
        return ADDS.into();
    };
    let (major, minor) = agent::coauthor::GIT;
    format!(
        "{ADDS} Needs Git {major}.{minor}, and {} has {version}.",
        device.unwrap_or("this computer")
    )
    .into()
}

fn chosen_on(device: &str) -> String {
    format!("Chosen on {device}")
}

/// The switch for one experiment, saying when it waits for a restart.
fn experiment_setting<'a>(
    experiment: settings::Experiment,
    draft: &SettingsDraft,
) -> Setting<'a, Action> {
    let detail: Cow<'a, str> = if experiment.requires_restart() {
        format!(
            "{} Takes effect when cagents restarts.",
            experiment.description()
        )
        .into()
    } else {
        experiment.description().into()
    };
    settings_widgets::toggle(
        experiment.title(),
        detail,
        draft.shows_experiment(experiment),
        move |enabled| Action::SettingsChanged {
            field: SettingsField::Experiment(experiment),
            value: enabled.to_string(),
        },
    )
    .about(SettingsField::Experiment(experiment))
    .keywords(format!(
        "experiment experimental beta preview {}",
        experiment.key()
    ))
}

/// A menu of a setting's choices: each one's words, its saved key, and
/// whether it is the current one.
fn settings_choice<'a>(
    detail: impl Into<Cow<'a, str>>,
    field: SettingsField,
    choices: impl IntoIterator<Item = (&'static str, &'static str, bool)>,
) -> Setting<'a, Action> {
    let choices: Vec<_> = choices.into_iter().collect();
    let selected = choices.iter().position(|(_, _, selected)| *selected);
    let (names, values): (Vec<_>, Vec<_>) = choices
        .into_iter()
        .map(|(name, value, _)| (name, value))
        .unzip();
    settings_widgets::choice(field.label(), detail, names, selected, move |index| {
        Action::SettingsChanged {
            field,
            value: values[index].to_owned(),
        }
    })
    .about(field)
}

/// Whether usage counts up to a limit or down to it.
fn usage_choices(
    current: settings::AccountUsageDisplay,
) -> [(&'static str, &'static str, bool); 2] {
    settings::AccountUsageDisplay::ALL.map(|display| {
        (
            match display {
                settings::AccountUsageDisplay::Left => "How much is left",
                settings::AccountUsageDisplay::Used => "How much is used",
            },
            display.key(),
            display == current,
        )
    })
}

/// How a menu of accounts lists one.
fn account_label(choice: &DefaultChoice) -> String {
    match &choice.standing {
        Some(standing) => format!("{} · {standing}", choice.label),
        None => choice.label.clone(),
    }
}

/// One provider's default-account choice: the accounts it has, each marked
/// when it is the one new conversations start on.
fn default_account_choice<'a>(
    provider: agent::Provider,
    choices: &[DefaultChoice],
) -> Setting<'a, Action> {
    use agent::Provider;

    // Only what differs from the other agents is said here.
    let detail = if provider == Provider::Antigravity {
        "Open chats keep their account when it runs out."
    } else {
        ""
    };
    let selected = Some(
        choices
            .iter()
            .position(|choice| choice.selected)
            .map_or(0, |index| index + 1),
    );
    let labels = std::iter::once("Auto".to_owned())
        .chain(choices.iter().map(account_label))
        .collect::<Vec<_>>();
    let ids = std::iter::once(None)
        .chain(choices.iter().map(|choice| Some(choice.id.clone())))
        .collect::<Vec<_>>();
    settings_widgets::choice(
        provider.label(),
        detail,
        labels,
        selected,
        move |index| match &ids[index] {
            Some(id) => Action::SetDefaultAccount(id.clone()),
            None => Action::SetAutomaticAccount(provider),
        },
    )
    .keywords(match provider {
        Provider::Codex => "chatgpt openai",
        Provider::Claude => "anthropic",
        Provider::OpenCode => "opencode sst anomaly",
        Provider::Vibe => "mistral vibe",
        _ => "",
    })
}

/// What the settings pane shows besides the draft being edited, gathered
/// from the rest of the application once per frame.
pub struct SettingsContext<'a> {
    pub feedback: Option<&'a SettingsFeedback>,
    /// Refused values, by the field that refused them.
    pub invalid: &'a HashMap<SettingsField, String>,
    /// Ephemeral dropdown state for the monospace-font comboboxes.
    pub font_picker: &'a FontPicker,
    /// Ephemeral dropdown state for the composer status bar multi-select.
    pub composer_status_bar: &'a ui_controls::MultiSelectState<settings::ComposerStatusBarItem>,
    /// Ephemeral dropdown state for the trusted projects multi-select.
    pub trusted_projects: &'a ui_controls::MultiSelectState<String>,
    pub pressed_key: Option<&'a PressedKey>,
    pub keys: KeyListener<'a>,
    pub active_layout: Option<&'a [LayoutKey]>,
    pub conflict_layout: ConflictLayout,
    pub device: Option<&'a str>,
    /// After how many days `device` calls work stale, once it has said.
    pub device_stale_after_days: Option<u16>,
    pub accounts: Vec<(agent::Provider, Vec<DefaultChoice>)>,
    /// Every provider, in the order the app lists them, and how it stands.
    pub providers: Vec<(agent::Provider, Cow<'a, str>)>,
    pub project_trust: Trust<'a>,
    /// This computer's settings file can't say which projects chats trust.
    pub trust_unreadable: bool,
    /// What the background service goes by, here or on the window's device.
    pub daemon_settings: DaemonSettings<'a>,
    /// Automatic finished-worktree deletion for this computer or the window's device.
    pub worktree_cleanup: WorktreeCleanup<'a>,
    /// The version of Git on the computer the window works with, when it is
    /// too old to credit cagents in commits.
    pub outdated_git: Option<&'a str>,
    pub updates: UpdateSummary,
    /// How CEF browser frames are currently drawn, if a CEF host has reported it.
    pub browser_frames: Option<Cow<'a, str>>,
    pub testing_notification: bool,
    /// Where the notifications of the device this window works with appear.
    pub device_notifications: Option<String>,
    pub dictation: DictationSettings<'a>,
    /// How wide the workspace's panes are laid out, for saying how many fit
    /// side by side; zero before it is measured.
    pub workspace_width: f32,
}

/// How the speech models stand, for the Dictation settings.
#[derive(Default)]
pub struct DictationSettings<'a> {
    /// This copy of cagents has the dictation helper.
    pub available: bool,
    /// The models downloaded.
    pub installed: &'a [&'static str],
    /// The download under way: its model, bytes done and bytes in all.
    pub downloading: Option<(&'static str, u64, u64)>,
    /// Why the last download or removal failed.
    pub problem: Option<&'a str>,
    /// The models whose own last download or removal failed.
    pub failed: &'a [&'static str],
    /// The model waiting for deletion confirmation, if any.
    pub confirm_remove: Option<&'static str>,
}

/// The settings of a page that can do something here and now, which its page
/// and a search both list. [`SettingsDraft::offers`] says which those are, so
/// a page lists every setting it has without a condition of its own. One whose
/// value was refused stays, for the person to mend.
fn settings_category_controls<'a>(
    category: SettingsCategory,
    draft: &'a SettingsDraft,
    context: &SettingsContext<'a>,
    conflicts_only: bool,
) -> Vec<Group<'a, Action>> {
    every_category_control(category, draft, context, conflicts_only)
        .into_iter()
        .map(|group| {
            group.retain(|setting| {
                setting
                    .subject::<SettingsField>()
                    .is_none_or(|field| draft.offers(*field) || context.invalid.contains_key(field))
            })
        })
        .collect()
}

fn every_category_control<'a>(
    category: SettingsCategory,
    draft: &'a SettingsDraft,
    context: &SettingsContext<'a>,
    conflicts_only: bool,
) -> Vec<Group<'a, Action>> {
    let invalid = context.invalid;
    let testing_notification = context.testing_notification;
    match category {
        SettingsCategory::Notifications => {
            use notifications::Field;
            let on = draft.notifications.get(Field::Enabled);
            let event = |field: Field| {
                let setting = SettingsField::Notifications(field);
                settings_widgets::toggle_enabled(
                    setting.label(),
                    "",
                    draft.notifications.get(field),
                    on,
                    move |enabled| Action::SettingsChanged {
                        field: setting,
                        value: enabled.to_string(),
                    },
                )
                .about(setting)
            };
            vec![
                settings_group(
                    "",
                    "",
                    std::iter::once(
                        toggle(
                            SettingsField::Notifications(Field::Enabled),
                            "Even while cagents is closed.",
                            on,
                        )
                        .keywords("system notifications desktop alerts"),
                    )
                    .chain(context.device_notifications.clone().map(|explanation| {
                        setting_field(
                            "Where they appear",
                            "",
                            design::body(explanation)
                                .wrapping(iced::widget::text::Wrapping::Word)
                                .width(Length::Fill)
                                .into(),
                        )
                        .keywords("device computer desktop")
                    }))
                    .collect(),
                ),
                settings_group(
                    "Notify me when",
                    if on {
                        ""
                    } else {
                        "Turn on Notifications to choose."
                    },
                    vec![
                        event(Field::Success).keywords("successful completion success"),
                        event(Field::Failure)
                            .keywords("failure or cancellation cancelled not resumed"),
                        event(Field::Waiting).keywords("waiting for you approval permission"),
                        event(Field::ReviewRequests).keywords("review requests github pull"),
                        event(Field::WhileFocused).keywords("notify while focused while_focused"),
                    ],
                ),
                // Both of these also change what cagents itself shows, so
                // neither waits for system notifications to be on.
                settings_group(
                    "In notifications and in cagents",
                    "",
                    vec![
                        toggle(
                            SettingsField::Notifications(Field::MessagePreviews),
                            "Also on your phone and on locked screens.",
                            draft.notifications.get(Field::MessagePreviews),
                        )
                        .keywords("show message previews message_previews"),
                        context.daemon_settings.switch(
                            draft,
                            SettingsField::NotifyMergedWorktrees,
                            "",
                            |draft| draft.notify_merged_worktrees,
                            "notify about merged worktrees merged_worktrees notify_merged_worktrees delete uncommitted ignored .env",
                        ),
                    ],
                ),
                settings_group(
                    "",
                    "",
                    vec![
                        setting_field(
                            "Test notification",
                            "If nothing appears, your desktop is hiding it.",
                            ui_controls::button::secondary("Send")
                                .name("Send test notification")
                                .instead("Sending…", testing_notification)
                                .id(widget::Id::new("settings.notifications.test"))
                                .on_press_maybe(
                                    (!testing_notification).then_some(Action::TestNotification),
                                )
                                .into(),
                        )
                        .keywords("send test notification"),
                    ],
                ),
            ]
        }
        SettingsCategory::About => {
            let updates = &context.updates;
            let version = if instance::NAME == "development" {
                format!("{} (development build)", version())
            } else {
                version().to_owned()
            };
            let stands = match &updates.face {
                Some(face) => &face.stands,
                None => &updates.status,
            };
            let failed = match &updates.face {
                Some(face) => face.trouble,
                None => updates.failed,
            };
            let noticed = updates.noticed && updates.face.is_none();
            let status = design::body(stands.clone())
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill);
            let status: Element<'a, Action> = if failed {
                status
                    .class(cosmic::theme::Text::Custom(design::destructive_text))
                    .into()
            } else {
                status.into()
            };
            // Where updates stand as the page opens, and the answer to Check
            // for updates, unless a notice says it.
            let said = interaction::said(
                widget::Id::new("settings.updates.status"),
                (!noticed).then(|| stands.clone()),
            );
            let mut update_row: Vec<Element<'a, Action>> = vec![
                widget::row::with_children(vec![status, said])
                    .width(Length::Fill)
                    .into(),
            ];
            let check_button = |label: &'static str, enabled: bool| -> Element<'a, Action> {
                ui_controls::button::secondary(label)
                    .id(widget::Id::new("settings.updates.check"))
                    .on_press_maybe(enabled.then_some(Action::CheckForUpdates))
                    .into()
            };
            let installer = updates
                .installer
                .as_ref()
                .filter(|_| updates.face.is_none());
            if let Some(face) = &updates.face {
                update_row.extend(face.notes.as_deref().map(release_notes_button));
                if let Some(version) = &face.offer {
                    update_row.push(interaction::tooltip(
                        ui_controls::button::primary("Update")
                            .id(widget::Id::new("settings.updates.update"))
                            .on_press(Action::UpdateTo(version.clone())),
                        format!("Update to {version} — chats and terminals carry on"),
                    ));
                }
                update_row.extend(face.check.map(|label| check_button(label, face.can_check)));
            } else if let Some((url, _)) = installer {
                update_row.push(release_notes_button(url));
                update_row.push(
                    ui_controls::button::primary("Copy installer command")
                        .id(widget::Id::new("settings.updates.copy-installer"))
                        .on_press(Action::CopyInstallerCommand)
                        .into(),
                );
            } else if let Some((_, url)) = &updates.available {
                update_row.push(release_notes_button(url));
                update_row.push(
                    // `Apply` is refused while this window is blocked, so the
                    // button is disabled and the reason shown below it.
                    ui_controls::button::primary("Review update")
                        .on_press_maybe(
                            updates
                                .apply_blocker
                                .is_none()
                                .then_some(Action::ReviewUpdate),
                        )
                        .into(),
                );
            } else {
                if updates.open_log {
                    update_row.push(
                        ui_controls::button::secondary("Open update log")
                            .id(widget::Id::new("settings.updates.log"))
                            .on_press(Action::OpenUpdateLog)
                            .into(),
                    );
                }
                update_row.extend(
                    updates
                        .check_label
                        .map(|label| check_button(label, updates.can_check)),
                );
            }
            let version = design::body(version);
            let version: Element<'a, Action> =
                match updates.face.as_ref().and_then(|face| face.back.as_ref()) {
                    Some(back) => widget::row::with_children(vec![
                        version.width(Length::Fill).into(),
                        interaction::tooltip(
                            ui_controls::button::secondary(format!("Back to {back}"))
                                .id(widget::Id::new("settings.updates.back"))
                                .on_press(Action::GoBack(back.clone())),
                            format!("Switch back to {back} — chats and terminals carry on"),
                        ),
                    ])
                    .align_y(Alignment::Center)
                    .spacing(space::S)
                    .width(Length::Fill)
                    .into(),
                    None => version.into(),
                };
            let mut fields = vec![
                setting_field("Version", "", version).keywords("window version build"),
            ];
            if let Some(browser_frames) = &context.browser_frames {
                fields.push(
                    setting_field(
                        "Browser frames",
                        "",
                        design::body(browser_frames.as_ref().to_owned())
                            .wrapping(iced::widget::text::Wrapping::Word)
                            .width(Length::Fill)
                            .into(),
                    )
                    .stacked()
                    .keywords("cef software gpu rendering"),
                );
            }
            fields.push(setting_field(
                "Updates",
                match (&updates.face, &updates.apply_blocker) {
                    (Some(face), _) if !face.linked_computers.is_empty() => String::new(),
                    (Some(face), _) => face.computers.join("\n"),
                    (None, Some(reason)) => format!("{} {reason}", updates.detail),
                    (None, None) => updates.detail.clone(),
                },
                {
                    let row = widget::row::with_children(update_row)
                        .align_y(Alignment::Center)
                        .spacing(space::M)
                        .width(Length::Fill);
                    let linked = updates
                        .face
                        .as_ref()
                        .filter(|face| !face.linked_computers.is_empty())
                        .map(|face| {
                            widget::column::with_children(
                                face.linked_computers
                                    .iter()
                                    .map(|line| design::description(line.clone()).into())
                                    .collect::<Vec<Element<'a, Action>>>(),
                            )
                            .spacing(space::XXS)
                            .width(Length::Fill)
                        });
                    // The command is shown, across the whole field,
                    // as well as copied: the person sees what they
                    // will run.
                    match (installer, linked) {
                        (Some((_, command)), _) => widget::column::with_children(vec![
                            row.into(),
                            design::body(command.clone())
                                .font(iced::Font::MONOSPACE)
                                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                                .width(Length::Fill)
                                .into(),
                        ])
                        .spacing(space::S)
                        .width(Length::Fill)
                        .into(),
                        (None, Some(linked)) => widget::column::with_children(vec![
                            row.into(),
                            linked.into(),
                        ])
                        .spacing(space::XS)
                        .width(Length::Fill)
                        .into(),
                        (None, None) => row.into(),
                    }
                },
            )
            .stacked());
            fields.push(
                toggle(
                    SettingsField::CheckForUpdates,
                    "cagents updates only when you ask.",
                    draft.check_for_updates,
                )
                .keywords("automatic checks check_for_updates"),
            );
            fields.push(
                toggle(
                    SettingsField::EarlyUpdates,
                    "Newer, but less tested.",
                    draft.early_updates,
                )
                .keywords("early prerelease beta channel stable early_updates"),
            );
            if updates.face.is_none() {
                fields.push(
                    toggle(
                        SettingsField::RelaunchAgentsOnUpgrade,
                        "Some agents in terminals can’t continue by themselves. When off, cagents can’t update while one is open.",
                        draft.relaunch_agents_on_upgrade,
                    )
                    .keywords("general relaunch unresumable agents on upgrade upgrades unresumable_agents relaunch_agents_on_upgrade"),
                );
            }
vec![settings_group("", "", fields),            settings_group(
                "",
                "",
                vec![
                    setting_field(
                        "Reset all settings",
                        reset_detail(context.device, context.trust_unreadable),
                        ui_controls::button::secondary("Reset")
                            .name("Reset all settings")
                            .id(widget::Id::new("settings.reset"))
                            .on_press(Action::ResetSettings)
                            .into(),
                    )
                    .keywords("general restore default preferences"),
                ],
            )]
        }
        SettingsCategory::Accounts => {
            let defaults: Vec<Setting<'a, Action>> = context
                .accounts
                .iter()
                .filter(|(_, choices)| !choices.is_empty())
                .map(|(provider, choices)| default_account_choice(*provider, choices))
                .collect();
            // The choices say the rest. That a chosen account is not used
            // strictly, and where one is, shows nowhere else, and matters
            // once there are others to stand in for it.
            let explanation = if context.accounts.iter().any(|(_, choices)| choices.len() > 1) {
                "When the account you choose runs out, work moves to another. To prevent that, choose “Use for … only” in a project’s Accounts."
            } else {
                ""
            };
            let providers = context
                .providers
                .iter()
                .map(|(provider, status)| {
                    let provider = *provider;
                    let used = draft.providers.get(&provider).copied().unwrap_or(true);
                    toggle(
                        SettingsField::UseProvider(provider),
                        if used {
                            status.clone()
                        } else {
                            "Turned off".into()
                        },
                        used,
                    )
                    .keywords(format!("disable enable hide {}", provider.executable()))
                })
                .collect();
            vec![
                settings_group(
                    "New chats use",
                    explanation,
                    defaults,
                )
                .keywords("default accounts automatic picks what is left runs out project"),
                settings_group(
                    "",
                    "",
                    vec![
                        setting_field(
                            "Add, rename or remove accounts",
                            "",
                            ui_controls::button::secondary("Open Accounts")
                                .on_press(Action::OpenAccounts)
                                .into(),
                        )
                        .keywords("all default manage sign in login compare what is left"),
                    ],
                ),
                settings_group(
                    "Usage limits",
                    "",
                    vec![
                        settings_choice(
                            "",
                            SettingsField::AccountUsageDisplay,
                            usage_choices(draft.account_usage_display),
                        )
                        .keywords("account usage account_usage_display remaining consumed"),
                        toggle(
                            SettingsField::ShowResetCountdown,
                            "In a chat’s account picker.",
                            draft.show_reset_countdown,
                        )
                        .keywords("account usage limit countdown days hours left show_reset_countdown"),
                    ],
                ),
                settings_group(
                    "Agents",
                    "Open chats keep running when you turn one off.",
                    providers,
                )
                .keywords("providers offered checked"),
            ]
        }
        SettingsCategory::Projects => {
            let default_pane = |field: SettingsField, current: settings::DefaultPane| {
                settings_choice(
                    "",
                    field,
                    settings::DefaultPane::ALL
                        .map(|pane| (pane.label(), pane.key(), current == pane)),
                )
            };
            let stale_after = context.daemon_settings.setting(
                draft,
                SettingsField::WorkStaleAfterDays,
                |draft, _| {
                    setting_amount(
                        "Without a commit, a change or an agent at work.",
                        &draft.work_stale_after_days,
                        "days",
                        SettingsField::WorkStaleAfterDays,
                        invalid,
                    )
                    .keywords("stale after (days) work_stale_after_days")
                },
            );
            // A device too old to change it still says it with its work.
            let stale_after = match context.device.zip(context.device_stale_after_days) {
                Some((device, days)) if context.daemon_settings.outdated() => stale_after
                    .set_elsewhere(format!(
                        "{days} {}. {}",
                        if days == 1 { "day" } else { "days" },
                        chosen_on(device)
                    )),
                _ => stale_after,
            };
            vec![
                settings_group(
                    "New channels and worktrees",
                    "",
                    vec![
                        default_pane(SettingsField::DefaultChannelPane, draft.default_channel_pane)
                            .keywords("default channel pane native chat default_channel_pane"),
                        default_pane(
                            SettingsField::DefaultWorktreePane,
                            draft.default_worktree_pane,
                        )
                        .keywords("default worktree pane native chat default_worktree_pane"),
                        context.daemon_settings.setting(
                            draft,
                            SettingsField::ManagedWorktreeDirectory,
                            |draft, _| {
                                setting_input(
                                    "Inside the project, or a full path.",
                                    &draft.managed_worktree_directory,
                                    SettingsField::ManagedWorktreeDirectory,
                                    invalid,
                                )
                                .keywords("managed worktree directory folder location managed_worktree_directory")
                            },
                        ),
                    ],
                ),
                settings_group(
                    "Sidebar",
                    "",
                    vec![
                        settings_choice(
                            "A project can choose its own.",
                            SettingsField::SidebarWorktrees,
                            settings::SidebarWorktrees::ALL
                                .into_iter()
                                // The experiment's switch hides them.
                                .filter(|mode| mode.shows_checkouts())
                                .map(|mode| {
                                    (mode.label(), mode.key(), draft.sidebar_worktrees == mode)
                                }),
                        )
                        .keywords("checkouts worktrees in the sidebar sidebar_worktrees"),
                        settings_choice(
                            "",
                            SettingsField::WorktreeSort,
                            [
                                ("Newest first", "newest", draft.worktree_sort == "newest"),
                                ("Oldest first", "oldest", draft.worktree_sort == "oldest"),
                                (
                                    "Name",
                                    "alphabetical",
                                    draft.worktree_sort == "alphabetical",
                                ),
                            ],
                        )
                        .keywords("worktree order alphabetical worktree_sort"),
                        toggle(
                            SettingsField::ShowWorktreeChangesIcons,
                            "",
                            draft.show_worktree_changes_icons,
                        )
                        .keywords("show worktree change badges changes icons show_worktree_changes_icons"),
                    ],
                ),
                settings_group(
                    "Trust",
                    "",
                    context
                        .project_trust
                        .settings(draft, context.trusted_projects),
                ),
                settings_group(
                    "Work",
                    "",
                    std::iter::once(stale_after)
                    .chain(context.worktree_cleanup.settings(draft))
                    .collect(),
                ),
                settings_group(
                    "Commits",
                    "",
                    vec![
                        context.daemon_settings.switch(
                            draft,
                            SettingsField::CreditCagentsInCommits,
                            credit_detail(context.outdated_git, context.device),
                            |draft| draft.credit_cagents_in_commits,
                            "co-author coauthor attribution trailer git commit credit_cagents_in_commits",
                        ),
                    ],
                ),
                settings_group(
                    "Pull requests",
                    "",
                    vec![
                        context.daemon_settings.switch(
                            draft,
                            SettingsField::SendProblemsBack,
                            "Conflicts, failed checks and requested changes in work started from the command line or your phone. Uses your usage limit.",
                            |draft| draft.send_problems_back,
                            "PR merge conflict failed check CI review changes requested send_problems_back",
                        ),
                    ],
                ),
            ]
        }
        SettingsCategory::General => vec![
            settings_group(
                "Ask before",
                "",
                settings::Confirmation::ALL
                    .into_iter()
                    .map(|kind| {
                        confirmation_setting(
                            kind,
                            draft.confirmations.get(&kind).copied().unwrap_or(true),
                        )
                    })
                    .collect(),
            )
            .keywords("general confirmations confirm don't ask again"),
            settings_group(
                match context.device {
                    Some(_) => "After a restart",
                    None => "When this computer restarts",
                },
                "",
                vec![
                    context.daemon_settings.switch(
                        draft,
                        SettingsField::ResumeSessionsAfterReboot,
                        "Tasks from another agent, the command line or a phone go on either way. Agents in terminals stay closed.",
                        |draft| draft.resume_sessions_after_reboot,
                        "resume sessions when this computer starts restarts reboot boot headless resume_sessions_after_reboot",
                    ),
                ],
            )
            .keywords("general"),
        ],
        SettingsCategory::NativeChat => {
            let text = settings_group(
                "Text",
                "",
                vec![
                    font_picker::font_setting(
                        &draft.chat_font_family,
                        font_picker::CHAT_FONT_UNSET,
                        SettingsField::ChatFontFamily,
                        invalid,
                        context.font_picker,
                    ),
                    chat_font_size_setting(draft, invalid),
                ],
            );
            let status_bar_options: Vec<ui_controls::MultiOption<settings::ComposerStatusBarItem>> =
                settings::ComposerStatusBarItem::ALL
                    .into_iter()
                    .map(|item| ui_controls::MultiOption::new(item, item.label()))
                    .collect();
            let status_bar_chosen = ui_controls::Chosen::These(
                settings::ComposerStatusBarItem::ALL
                    .into_iter()
                    .filter(|&item| draft.composer_status_bar.shows(item))
                    .collect(),
            );
            let status_bar_control = ui_controls::multi_select(
                "settings.composer_status_bar",
                "Under the message box",
                status_bar_options,
                &status_bar_chosen,
            )
            .filled()
            .placeholder("Nothing")
            .footer("Blocked permissions and missed scheduled runs always show.")
            .view(context.composer_status_bar)
            .map(Action::ComposerStatusBar);
            let status_bar_keywords = settings::ComposerStatusBarItem::ALL
                .into_iter()
                .map(|item| {
                    let synonyms = match item {
                        settings::ComposerStatusBarItem::Branch => "git worktree",
                        settings::ComposerStatusBarItem::Account => "usage ring",
                        settings::ComposerStatusBarItem::Model => "reasoning effort",
                        settings::ComposerStatusBarItem::Permissions => {
                            "approval mode allowed actions only don't ask dontask"
                        }
                        settings::ComposerStatusBarItem::Context => "tokens usage ring",
                        settings::ComposerStatusBarItem::Cost => "dollars spend price",
                        settings::ComposerStatusBarItem::Schedule => "loop cron recurring",
                    };
                    format!(
                        "{} {} {} {synonyms}",
                        item.label(),
                        item.key(),
                        item.description()
                    )
                })
                .collect::<Vec<_>>()
                .join(" ");
            let messages = settings_group(
                "Messages",
                "",
                vec![
                    toggle(
                        SettingsField::ChatEnterSends,
                        if cfg!(target_os = "macos") {
                            "When off, Cmd+Enter sends."
                        } else {
                            "When off, Ctrl+Enter sends."
                        },
                        draft.chat_enter_sends,
                    )
                    .keywords("chat send key chat_send_key shift new line"),
                    toggle(
                        SettingsField::ChatExpandToolGroups,
                        "When off, they fold into one line.",
                        draft.chat_expand_tool_groups,
                    )
                    .keywords("expand tool groups by default tool_groups"),
                    settings_choice(
                        "",
                        SettingsField::ContextUsageDisplay,
                        usage_choices(draft.context_usage_display),
                    )
                    .keywords("context usage context_usage_display remaining consumed compaction autocompact window tokens"),
                    setting_field("Under the message box", "", status_bar_control)
                        .keywords("composer status bar footer")
                        .keywords(status_bar_keywords),
                ],
            );
            [text, messages]
                .into_iter()
                .chain(dictation_group(draft, &context.dictation))
                .collect()
        }
        SettingsCategory::Inspector => vec![
            settings_group(
                "",
                "",
                vec![
                    toggle(
                        SettingsField::InspectorOpenByDefault,
                        inspector_default_detail(draft),
                        draft.inspector_open_by_default,
                    )
                    .keywords("open default closed panel new panes hide all inspectors show inspectors by default inspector_open_by_default"),
                    setting_stepper(
                        "Narrow panes give it less.",
                        &draft.inspector_width,
                        SettingsField::InspectorWidth,
                        Steps {
                            min: design::INSPECTOR_MIN_WIDTH,
                            max: design::INSPECTOR_MAX_WIDTH,
                            step: 20.0,
                            default: design::INSPECTOR_DEFAULT_WIDTH,
                        },
                        pixels,
                    )
                    .keywords("inspector_width"),
                ],
            ),
            settings_group(
                "What it shows",
                "Changes and files always show.",
                vec![
                    toggle(
                        SettingsField::InspectorShowWork,
                        "",
                        draft.inspector_show_work,
                    )
                    .keywords("work section inspector_show_work"),
                    toggle(
                        SettingsField::ShowMentionedPullRequests,
                        "",
                        draft.show_mentioned_pull_requests,
                    )
                    .keywords("show mentioned pull requests show_mentioned_pull_requests"),
                    settings_choice(
                        "Right-click the copy button for the others.",
                        SettingsField::PullRequestCopyFormat,
                        settings::PullRequestCopyFormat::ALL.map(|format| {
                            (
                                format.label(),
                                format.key(),
                                draft.pull_request_copy_format == format,
                            )
                        }),
                    )
                    .keywords("numbers links urls markdown clipboard pull_request_copy_format"),
                ],
            )
            .keywords("sections"),
        ],
        SettingsCategory::Editor => vec![
            settings_group(
                "Text",
                "",
                vec![
                    font_picker::font_setting(
                        &draft.editor_font_family,
                        SAME_AS_TERMINAL,
                        SettingsField::EditorFontFamily,
                        invalid,
                        context.font_picker,
                    )
                    .keywords("editor_font_family"),
                    editor_font_size_setting(draft, invalid),
                ],
            ),
            settings_group("Files and changes", "", {
                let mut options = settings_widgets::editor_options(
                    draft.editor_auto_save,
                    settings::EditorWrap {
                        lines: draft.editor_wrap_lines,
                        prose: draft.editor_wrap_prose,
                    },
                    draft.editor_syntax_theme,
                    |enabled| Action::SettingsChanged {
                        field: SettingsField::EditorAutoSave,
                        value: enabled.to_string(),
                    },
                    draft.editor_auto_close,
                    |enabled| Action::SettingsChanged {
                        field: SettingsField::EditorAutoClose,
                        value: enabled.to_string(),
                    },
                    |enabled| Action::SettingsChanged {
                        field: SettingsField::EditorWrapLines,
                        value: enabled.to_string(),
                    },
                    |enabled| Action::SettingsChanged {
                        field: SettingsField::EditorWrapProse,
                        value: enabled.to_string(),
                    },
                    |theme| Action::SettingsChanged {
                        field: SettingsField::EditorSyntaxTheme,
                        value: theme.key().into(),
                    },
                );
                options.push(
                    toggle(
                        SettingsField::DiffHideUnchanged,
                        "",
                        draft.diff_hide_unchanged,
                    )
                    .keywords("hide unchanged diff lines diff_hide_unchanged"),
                );
                options.push(
                    toggle(
                        SettingsField::DiffIgnoreWhitespace,
                        "",
                        draft.diff_ignore_whitespace,
                    )
                    .keywords("diff whitespace indent spaces diff_ignore_whitespace"),
                );
                options
            }),
        ],
        SettingsCategory::Appearance => vec![
            settings_group(
                "",
                "",
                vec![
                    settings_widgets::choice(
                        SettingsField::AppTheme.label(),
                        "",
                        AppTheme::ALL
                            .iter()
                            .map(|theme| theme.label().to_owned())
                            .collect(),
                        AppTheme::ALL
                            .iter()
                            .position(|theme| theme.key() == draft.app_theme),
                        |index| Action::SettingsChanged {
                            field: SettingsField::AppTheme,
                            value: AppTheme::ALL[index].key().into(),
                        },
                    )
                    .about(SettingsField::AppTheme)
                    .keywords("app theme colors app_theme"),
                    setting_stepper(
                        "",
                        &draft.ui_scale,
                        SettingsField::UiScale,
                        Steps {
                            min: 0.8,
                            max: 1.5,
                            step: 0.05,
                            default: 1.0,
                        },
                        percent,
                    )
                    .keywords("interface scale zoom text ui_scale"),
                    toggle(
                        SettingsField::ShowStatusBar,
                        // Saved here, so it doesn't name the device, as those
                        // that are saved there do.
                        if context.device.is_some() {
                            "Usage limits, the load of this window’s device and your devices."
                        } else {
                            "Usage limits, this computer’s load and your devices."
                        },
                        draft.show_status_bar,
                    )
                    .keywords("show the status bar usage limits accounts cpu memory phone computers show_status_bar"),
                ],
            ),
            settings_group(
                "Text",
                "",
                vec![
                    font_picker::font_setting(
                        &draft.interface_font_family,
                        font_picker::INTERFACE_FONT_UNSET,
                        SettingsField::InterfaceFontFamily,
                        invalid,
                        context.font_picker,
                    ),
                    setting_stepper(
                        "",
                        &draft.interface_font_size,
                        SettingsField::InterfaceFontSize,
                        Steps {
                            min: *settings::INTERFACE_FONT_SIZE_RANGE.start(),
                            max: *settings::INTERFACE_FONT_SIZE_RANGE.end(),
                            step: 1.0,
                            default: settings::DEFAULT_INTERFACE_FONT_SIZE,
                        },
                        pixels,
                    )
                    .keywords("interface font size ui text interface_font_size"),
                ],
            ),
            settings_group(
                "Panes",
                "",
                vec![
                    pane_width_setting(&draft.default_column_fraction),
                    setting_stepper(
                        side_by_side_detail(context.workspace_width),
                        &draft.panes_side_by_side,
                        SettingsField::PanesSideBySide,
                        Steps {
                            min: *settings::PANES_SIDE_BY_SIDE.start() as f32,
                            max: *settings::PANES_SIDE_BY_SIDE.end() as f32,
                            step: 1.0,
                            default: settings::DEFAULT_PANES_SIDE_BY_SIDE as f32,
                        },
                        step_value,
                    )
                    .keywords("fit panes to window cycle pane width narrowest columns workspace slots panes_side_by_side"),
                    setting_stepper(
                        "",
                        &draft.pane_gap,
                        SettingsField::PaneGap,
                        pixel_steps(settings::PANE_GAP, settings::DEFAULT_PANE_GAP),
                        pixels,
                    )
                    .keywords("pane gap gaps tiles tiling margin spacing pane_gap"),
                    setting_stepper(
                        "",
                        &draft.pane_corner_radius,
                        SettingsField::PaneCornerRadius,
                        pixel_steps(
                            settings::PANE_CORNER_RADIUS,
                            settings::DEFAULT_PANE_CORNER_RADIUS,
                        ),
                        pixels,
                    )
                    .keywords("rounded corners border radius rounding pane_corner_radius"),
                    setting_stepper(
                        "",
                        &draft.pane_outline_width,
                        SettingsField::PaneOutlineWidth,
                        pixel_steps(
                            settings::PANE_OUTLINE_WIDTH,
                            settings::DEFAULT_PANE_OUTLINE_WIDTH,
                        ),
                        pixels,
                    )
                    .keywords("pane border width thickness frame pane_outline_width"),
                    toggle(
                        SettingsField::PaneHighlightActive,
                        "",
                        draft.pane_highlight_active,
                    )
                    .keywords("focused pane border focus ring outline pane_highlight_active"),
                    toggle(
                        SettingsField::FocusFollowsMouse,
                        "",
                        draft.focus_follows_mouse,
                    )
                    .keywords("focus follows mouse pane focus pane_focus focus_follows_mouse hover"),
                ],
            )
            .keywords("workspace layout"),
        ],
        SettingsCategory::Terminal => vec![
            settings_group(
                "Text",
                "",
                vec![
                    font_picker::font_setting(
                        &draft.terminal_font_family,
                        font_picker::TERMINAL_FONT_UNSET,
                        SettingsField::TerminalFontFamily,
                        invalid,
                        context.font_picker,
                    )
                    .keywords("terminal_font_family"),
                    setting_stepper(
                        "",
                        &draft.terminal_font_size,
                        SettingsField::TerminalFontSize,
                        Steps {
                            min: 8.0,
                            max: 40.0,
                            step: 1.0,
                            default: 14.0,
                        },
                        pixels,
                    )
                    .keywords("terminal_font_size zoom"),
                    setting_stepper(
                        "",
                        &draft.terminal_line_height,
                        SettingsField::TerminalLineHeight,
                        Steps {
                            min: 1.0,
                            max: 2.0,
                            step: 0.05,
                            default: 1.286,
                        },
                        percent,
                    )
                    .keywords("terminal_line_height"),
                    setting_stepper(
                        "",
                        &draft.terminal_padding,
                        SettingsField::TerminalPadding,
                        Steps {
                            min: 0.0,
                            max: 24.0,
                            step: 2.0,
                            default: 8.0,
                        },
                        pixels,
                    )
                    .keywords("inner padding terminal_padding margin"),
                ],
            ),
            settings_group(
                "Colors",
                "",
                vec![
                    terminal_theme_choice(&draft.terminal_theme, draft.has_custom_terminal_theme),
                    settings_choice(
                        "Off keeps programs’ own colors.",
                        SettingsField::TerminalMinimumContrast,
                        terminal::TerminalMinimumContrast::ALL.map(|level| {
                            (
                                match level {
                                    terminal::TerminalMinimumContrast::Off => "Off",
                                    terminal::TerminalMinimumContrast::Standard => {
                                        "Readable (3:1)"
                                    }
                                    terminal::TerminalMinimumContrast::High => {
                                        "High contrast (4.5:1)"
                                    }
                                },
                                level.key(),
                                draft.terminal_minimum_contrast == level.key(),
                            )
                        }),
                    )
                    .keywords(
                        "minimum text contrast terminal_minimum_contrast wcag dim legibility readability",
                    ),
                ],
            ),
            settings_group(
                "Cursor, scrolling and pasting",
                "",
                vec![
                    settings_choice(
                        "",
                        SettingsField::TerminalCursorStyle,
                        [
                            (
                                "The program’s choice",
                                "application",
                                draft.terminal_cursor_style == "application",
                            ),
                            ("Block", "block", draft.terminal_cursor_style == "block"),
                            ("Bar", "beam", draft.terminal_cursor_style == "beam"),
                            (
                                "Underline",
                                "underline",
                                draft.terminal_cursor_style == "underline",
                            ),
                        ],
                    )
                    .keywords("application terminal_cursor_style"),
                    setting_stepper(
                        "",
                        &draft.terminal_scroll_speed,
                        SettingsField::TerminalScrollSpeed,
                        Steps {
                            min: 0.25,
                            max: 4.0,
                            step: 0.25,
                            default: 1.0,
                        },
                        percent,
                    )
                    .keywords(
                        "mouse wheel trackpad scroll size lines per wheel step terminal_scroll_speed",
                    ),
                    toggle(
                        SettingsField::TerminalScrollOnInput,
                        "",
                        draft.terminal_scroll_on_input,
                    )
                    .keywords("scroll to bottom on keystroke typing terminal_scroll_on_input"),
                    toggle(
                        SettingsField::TerminalClipboardWrite,
                        "Only in the focused terminal. They can never read it.",
                        draft.terminal_clipboard_write,
                    )
                    .keywords("osc 52 tmux vim yank copy ssh terminal_clipboard_write"),
                    toggle(
                        SettingsField::ConfirmMultilinePaste,
                        "Only where each line would run as soon as it’s pasted.",
                        draft.confirm_multiline_paste,
                    )
                    .keywords("confirm multiline paste multiline_paste bracketed"),
                ],
            ),
            settings_group(
                "History",
                "",
                vec![
                    setting_amount(
                        "For new terminals.",
                        &draft.terminal_scrollback_mib,
                        "MB",
                        SettingsField::TerminalScrollbackMib,
                        invalid,
                    )
                    .keywords("scrollback (mib) terminal_scrollback_mib"),
                ],
            ),
        ],
        SettingsCategory::Links => vec![
            settings_group(
                "Links",
                "",
                vec![
                    settings_choice(
                        "",
                        SettingsField::LinkOpenDestination,
                        [
                            (
                                "The browser in cagents",
                                LinkOpenDestination::IntegratedBrowser.as_str(),
                                draft.link_open_destination
                                    == LinkOpenDestination::IntegratedBrowser,
                            ),
                            (
                                "Your system’s browser",
                                LinkOpenDestination::SystemDefault.as_str(),
                                draft.link_open_destination == LinkOpenDestination::SystemDefault,
                            ),
                        ],
                    )
                    .keywords("in-app browser system default link_open_destination"),
                    settings_choice(
                        // The gesture that isn't chosen.
                        match (draft.link_open_gesture, cfg!(target_os = "macos")) {
                            (LinkOpenGesture::ControlClick, false) => {
                                "Ctrl+Shift+click opens it in cagents."
                            }
                            (LinkOpenGesture::ControlShiftClick, false) => {
                                "Ctrl+click opens it in cagents."
                            }
                            // cagents has no browser there, so both open the
                            // system's.
                            (_, true) => "",
                        },
                        SettingsField::LinkOpenGesture,
                        [
                            (
                                if cfg!(target_os = "macos") {
                                    "Cmd+click"
                                } else {
                                    "Ctrl+click"
                                },
                                LinkOpenGesture::ControlClick.as_str(),
                                draft.link_open_gesture == LinkOpenGesture::ControlClick,
                            ),
                            (
                                if cfg!(target_os = "macos") {
                                    "Cmd+Shift+click"
                                } else {
                                    "Ctrl+Shift+click"
                                },
                                LinkOpenGesture::ControlShiftClick.as_str(),
                                draft.link_open_gesture == LinkOpenGesture::ControlShiftClick,
                            ),
                        ],
                    )
                    .keywords("system default gesture modifier files link_open_gesture"),
                    settings_choice(
                        "",
                        SettingsField::PullRequestOpenTarget,
                        [
                            (
                                "A review in cagents",
                                PullRequestOpenTarget::Review.as_str(),
                                draft.pull_request_open_target == PullRequestOpenTarget::Review,
                            ),
                            (
                                "The browser",
                                PullRequestOpenTarget::Link.as_str(),
                                draft.pull_request_open_target == PullRequestOpenTarget::Link,
                            ),
                        ],
                    )
                    .keywords("review pane browser link pull_request_open_target"),
                ],
            )
            .keywords("link handling"),
            settings_group(
                "The browser in cagents",
                "",
                vec![
                    settings_choice(
                        "",
                        SettingsField::BrowserSearchEngine,
                        SearchEngine::ALL
                            .iter()
                            .map(|engine| {
                                let chosen = !draft.browser_search_custom
                                    && engine.address == draft.browser_search_url;
                                (engine.name, engine.name, chosen)
                            })
                            .chain([(
                                SearchEngine::CUSTOM,
                                SearchEngine::CUSTOM,
                                draft.browser_search_custom,
                            )]),
                    )
                    .keywords("browser search url engine address browser_search_url"),
                    setting_input(
                        "{query} stands for what you type.",
                        &draft.browser_search_url,
                        SettingsField::BrowserSearchUrl,
                        invalid,
                    )
                    .keywords("browser search url engine browser_search_url"),
                    #[cfg(target_os = "linux")]
                    setting_field(
                        "Logins from another browser",
                        "Stay signed in on the sites you choose.",
                        ui_controls::button::secondary("Import")
                            .name("Import browser logins")
                            .on_press(Action::ImportBrowserLogins)
                            .into(),
                    )
                    .keywords("browser logins import cookies profiles"),
                ],
            ),
        ],
        SettingsCategory::Experimental => vec![settings_group(
            "Experimental",
            "These may change or go away.",
            settings::Experiment::ALL
                .iter()
                .map(|&experiment| experiment_setting(experiment, draft))
                .collect(),
        )],
        SettingsCategory::Keyboard => keyboard_groups(
            draft,
            context.invalid,
            Shown {
                pressed_key: context.pressed_key.map(|pressed| &pressed.event),
                conflicts_only,
                layout: context.conflict_layout,
                active_layout: context.active_layout,
            },
            &context.keys,
        ),
    }
}

/// The glyph a page of Settings goes by.
pub fn category_icon(category: SettingsCategory) -> Icon {
    match category {
        SettingsCategory::Notifications => Icon::Attention,
        SettingsCategory::General => Icon::Settings,
        SettingsCategory::Appearance => Icon::Display,
        SettingsCategory::Terminal => Icon::Terminal,
        SettingsCategory::Links => Icon::Browser,
        SettingsCategory::Projects => Icon::Folder,
        SettingsCategory::Keyboard => Icon::Keyboard,
        SettingsCategory::NativeChat => Icon::Chat,
        SettingsCategory::Inspector => Icon::SplitPanel,
        SettingsCategory::Editor => Icon::Edit,
        SettingsCategory::Accounts => Icon::Users,
        SettingsCategory::Experimental => Icon::Experiment,
        SettingsCategory::About => Icon::Info,
    }
}

/// A page's row in the rail.
fn category_row(item: SettingsCategory) -> widget::Id {
    widget::Id::new(format!("settings.category.{item:?}"))
}

fn category_button<'a>(
    item: SettingsCategory,
    selected: bool,
    refused: bool,
) -> Element<'a, Action> {
    let mut row = ui_controls::list_row(Some(category_icon(item)), item.label())
        .selected(selected)
        .id(category_row(item))
        .on_press(Action::SelectSettingsCategory(item));
    if refused {
        // Points back to a refused value from wherever the user went next.
        row = row.trailing(refused_marker()).name(format!(
            "{}, has a setting that was not saved",
            item.label()
        ));
    }
    row.into()
}

/// A small dot in the error tone, beside a category holding a refused value.
fn refused_marker<'a>() -> Element<'a, Action> {
    widget::container(iced::widget::Space::new().width(6).height(6))
        .class(cosmic::theme::Container::custom(|theme| {
            cosmic::widget::container::Style {
                background: Some(design::destructive_color(theme).into()),
                border: cosmic::iced::Border {
                    radius: 3.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        }))
        .into()
}

const SAVED: &str = "Saved";
const SAVING: &str = "Saving…";
const NOT_SAVED: &str = "Not saved";
/// Every save report of a fixed length. Only a count of refused settings
/// may be longer.
const FIXED_SAVE_REPORTS: [&str; 3] = [SAVING, SAVED, NOT_SAVED];

/// Whether the last edits reached the settings file, beside the page title.
fn save_status<'a>(
    feedback: Option<&'a SettingsFeedback>,
    refused: usize,
) -> Option<Element<'a, Action>> {
    let refused_text = |text: String| {
        design::caption(text)
            .class(cosmic::theme::Text::Custom(design::destructive_text))
            .into()
    };
    Some(match feedback? {
        SettingsFeedback::Saved => design::announced(design::caption(SAVED)).into(),
        SettingsFeedback::Pending => design::caption(SAVING).into(),
        SettingsFeedback::Invalid => refused_text(match refused {
            1 => "1 setting not saved".to_owned(),
            count => format!("{count} settings not saved"),
        }),
        SettingsFeedback::Error(_) => refused_text(NOT_SAVED.to_owned()),
    })
}

/// Card width below which the category rail folds above the settings. The
/// rail needs its own width plus a readable column beside it.
const RAIL_BREAKPOINT: f32 = 560.0;
/// The width of the category rail beside the settings: room for its longest name,
/// "Closing & restarting", in full.
const RAIL_WIDTH: f32 = 46.0 * design::GRID_UNIT;
/// The narrowest an unanswered project's name and caption become beside its
/// answers before those move beneath them.
const PROJECT_LABEL_MIN_WIDTH: f32 = 200.0;

/// The settings pane's body. Its layout follows the card's width, which the
/// user sets per card, not the window's.
pub fn settings_pane<'a>(
    category: SettingsCategory,
    draft: &'a SettingsDraft,
    query: &'a str,
    context: SettingsContext<'a>,
) -> Element<'a, Action> {
    ui_controls::responsive(move |size| {
        settings_layout(category, draft, query, &context, size.width)
    })
    .into()
}

fn settings_layout<'a>(
    category: SettingsCategory,
    draft: &'a SettingsDraft,
    query: &'a str,
    context: &SettingsContext<'a>,
    width: f32,
) -> Element<'a, Action> {
    let (feedback, invalid) = (context.feedback, context.invalid);
    let narrow = width < RAIL_BREAKPOINT;
    let refused = |item: SettingsCategory| invalid.keys().any(|field| field.category() == item);
    let conflicts_only =
        context.pressed_key.is_none() && query.trim().eq_ignore_ascii_case("conflicts");
    // The Keyboard page's own filters list less of that page, where a search
    // lists what it finds on every one.
    let filtered = context.pressed_key.is_some() || conflicts_only;
    let searching = !filtered && !query.trim().is_empty();
    let category = if filtered {
        SettingsCategory::Keyboard
    } else {
        category
    };
    let mut filters = (category == SettingsCategory::Keyboard && !searching)
        .then(|| keyboard_page::filters(context.pressed_key, &context.keys, conflicts_only));
    let page_width = if narrow { width } else { width - RAIL_WIDTH };
    let gutter = ui_controls::page_gutter(page_width);

    let search = ui_controls::field::clearable(
        ui_controls::field::search("Search settings", query)
            .id(settings_widgets::search_id())
            .on_input(Action::SettingsSearchChanged)
            .width(Length::Fill),
        query,
        Some(Action::SettingsSearchChanged(String::new())),
    );
    // Whether the page was saved is reported beside whatever names the page:
    // its title, or in a narrow pane the category picker, so the report never
    // adds a row that pushes the settings down under the pointer.
    let mut status = save_status(feedback, invalid.len());
    let navigation: Element<'a, Action> = if narrow {
        let mut rows: Vec<Element<'a, Action>> = vec![search];
        // Search results span every category, so the picker gives its room
        // to them while a query is active.
        if !searching {
            let listed: Vec<_> = SettingsCategory::listed().collect();
            let labels: Vec<_> = listed.iter().map(|item| item.label()).collect();
            let selected = listed.iter().position(|item| *item == category);
            let picker = ui_controls::field::select(labels, selected, move |index| {
                Action::SelectSettingsCategory(listed[index])
            })
            .name("Settings page")
            .width(Length::Fill)
            .into();
            // The report keeps the room of every fixed-length one, so the
            // picker keeps its width while a save comes and goes. Only a
            // count of refused settings may take more.
            let report = ui_controls::reserved(
                status
                    .take()
                    .unwrap_or_else(|| iced::widget::Space::new().into()),
                FIXED_SAVE_REPORTS
                    .into_iter()
                    .map(|report| design::caption(report).into()),
                iced::alignment::Horizontal::Right,
            );
            rows.push(
                widget::row::with_children([picker, report].into_iter().chain(filters.take()))
                    .spacing(space::S)
                    .align_y(Alignment::Center)
                    .width(Length::Fill)
                    .into(),
            );
        }
        widget::container(
            widget::column::with_children(rows)
                .spacing(space::XS)
                .width(Length::Fill),
        )
        .padding([space::S, gutter])
        .width(Length::Fill)
        .into()
    } else {
        // The search field and the rows share one gutter, so the field and
        // a selected row's highlight span the same width; the scrollbar rail
        // lives inside the rows' trailing gutter. See `design::list`.
        let categories = widget::scrollable(
            widget::container(
                widget::column::with_children(
                    // Results come from every page, so none is marked as the
                    // one being read.
                    SettingsCategory::listed().map(|item| {
                        interaction::keyboard_list_row(category_button(
                            item,
                            !searching && item == category,
                            refused(item),
                        ))
                    }),
                )
                .spacing(space::XXS)
                .width(Length::Fill),
            )
            // The gap below the search field is the list's own leading
            // padding, so the rows scroll right up to the field.
            .padding(design::list::scroll_padding(space::XS * 2.0).bottom(space::XS))
            .width(Length::Fill),
        )
        .direction(cosmic::iced::widget::scrollable::Direction::Vertical(
            design::scrollbar(),
        ))
        .width(Length::Fill)
        .height(Length::Fill);
        // Around the scrolling, so that the arrows scroll to the row they reach.
        let categories = interaction::keyboard_list(
            interaction::overflow_fade_y(categories, design::base),
            true,
        );
        widget::column::with_children(vec![
            widget::container(search)
                .padding(design::list::edge_padding(space::M, 0.0))
                .width(Length::Fill)
                .into(),
            categories,
        ])
        .width(Length::Fixed(RAIL_WIDTH))
        .height(Length::Fill)
        .into()
    };

    let categories: Vec<_> = if searching {
        SettingsCategory::listed().collect()
    } else {
        vec![category]
    };
    let mut results = Vec::new();
    let mut page_description = None;
    for category in categories {
        let category_matched = settings_widgets::matches(category.label(), query)
            || category
                .former_label()
                .is_some_and(|label| settings_widgets::matches(label, query));
        let mut groups = settings_category_controls(category, draft, context, conflicts_only);
        // A page with one group of its own name would say it twice, once as
        // the page title and again, larger, as the section title. Its
        // description then introduces the page, under the page title.
        if !searching
            && let [group] = groups.as_mut_slice()
            && group.title() == category.label()
        {
            page_description = Some(group.untitled()).filter(|detail| !detail.is_empty());
        }
        results.extend(groups.into_iter().filter_map(|group| {
            // A filtered page keeps its plain group titles.
            if filtered {
                group.view(category.label(), "")
            } else {
                group.view_matching(category.label(), query, category_matched)
            }
        }));
    }
    if conflicts_only && results.len() == 1 {
        // With no layout to check, an empty list would read as "no conflicts".
        let unchecked =
            context.conflict_layout == ConflictLayout::Active && context.active_layout.is_none();
        results.push(
            design::body(if unchecked {
                "Can’t read this keyboard’s layout. Choose a layout above, or filter by pressed key."
            } else {
                "No conflicts"
            })
            .wrapping(iced::widget::text::Wrapping::Word)
            .into(),
        );
    } else if context.pressed_key.is_some() && results.is_empty() {
        results.push(design::body("No matching shortcuts").into());
    } else if results.is_empty() {
        results.push(design::body("No matching settings").into());
    }
    // Not any one field's fault, so it leads the page rather than sitting
    // under a control. Its place is there without it too: were it one more
    // section, each control below would take its neighbour's focus. The notice
    // of the same words is what a screen reader hears.
    let failed: Element<'a, Action> = if let Some(SettingsFeedback::Error(message)) = feedback {
        widget::container(
            design::body(message)
                .class(cosmic::theme::Text::Custom(design::destructive_text))
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill),
        )
        .padding(iced::Padding {
            bottom: design::rhythm::SECTION_TO_SECTION,
            ..iced::Padding::ZERO
        })
        .width(Length::Fill)
        .into()
    } else {
        iced::widget::Space::new().into()
    };
    // The page title outranks the section titles under it. A narrow page
    // leaves the category's name, and its save state, to the picker above it.
    let titled = searching || !narrow;
    let mut header: Vec<Element<'a, Action>> = Vec::new();
    if titled || status.is_some() {
        let title: Element<'a, Action> = if titled {
            design::display(if searching {
                "Search results"
            } else {
                category.label()
            })
            .width(Length::Fill)
            .into()
        } else {
            iced::widget::Space::new().width(Length::Fill).into()
        };
        header.push(
            widget::row::with_children(std::iter::once(title).chain(status).chain(filters))
                .align_y(Alignment::Center)
                .spacing(space::S)
                .width(Length::Fill)
                // The height of the search field beside it, so the page
                // title and the field share one centre line.
                .height(design::DENSE_ROW_HEIGHT)
                .into(),
        );
    }
    if let Some(device) = context.device {
        if !header.is_empty() {
            header.push(
                iced::widget::Space::new()
                    .height(design::rhythm::TITLE_TO_DESCRIPTION)
                    .into(),
            );
        }
        // Said once for the rows that have nothing to press.
        let mut there = format!("A setting that names {device} is saved there.");
        if context.daemon_settings.outdated() {
            there = format!(
                "{there} To change one that says “{}”, update cagents on {device}, or use it there.",
                chosen_on(device)
            );
        }
        let accounts = "Preferences are saved on this computer. Sign-ins, and the accounts new chats use, are on";
        let scope = if searching {
            format!("{accounts} {device}. {there}")
        } else if category == SettingsCategory::Accounts {
            format!("{accounts} {device}.")
        } else if matches!(
            category,
            SettingsCategory::General
                | SettingsCategory::Notifications
                | SettingsCategory::Projects
        ) {
            format!("{there} Other settings are saved on this computer.")
        } else {
            "Settings are saved on this computer.".into()
        };
        header.push(design::description(scope).into());
    }
    if let Some(description) = page_description {
        if !header.is_empty() {
            header.push(
                iced::widget::Space::new()
                    .height(design::rhythm::TITLE_TO_DESCRIPTION)
                    .into(),
            );
        }
        header.push(design::description(description).into());
    }
    let header = (!header.is_empty()).then(|| {
        ui_controls::page_column(
            widget::column::with_children(header).width(Length::Fill),
            page_width,
            ui_controls::PAGE_WIDTH,
            ui_controls::page_top(page_width),
            0.0,
        )
    });
    let scroll = widget::scrollable(ui_controls::page_column(
        widget::column::with_children(vec![
            failed,
            widget::column::with_children(results)
                .spacing(design::rhythm::SECTION_TO_SECTION)
                .width(Length::Fill)
                .into(),
        ])
        .width(Length::Fill),
        page_width,
        ui_controls::PAGE_WIDTH,
        design::rhythm::PAGE_TO_SECTION,
        space::XL,
    ))
    .direction(cosmic::iced::widget::scrollable::Direction::Vertical(
        design::scrollbar(),
    ))
    .id(settings_widgets::content_id())
    .width(Length::Fill)
    .height(Length::Fill);
    // The title and save state stay put while the page scrolls under them,
    // fading out beneath the title rather than being cut at its foot. A
    // control Tab reaches below the fold scrolls into view.
    let scroll = interaction::overflow_fade_y(interaction::reveal_focus(scroll), design::base);
    let content: Element<'a, Action> =
        widget::column::with_children(header.map(Element::from).into_iter().chain([scroll]))
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
    if narrow {
        widget::column::with_children(vec![navigation, design::horizontal_rule(), content])
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    } else {
        widget::row::with_children(vec![navigation, design::vertical_rule(), content])
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }
}

fn terminal_theme_choice<'a>(selected: &str, has_custom: bool) -> Setting<'a, Action> {
    let mut choices: Vec<(&str, &str)> = terminal::TerminalTheme::PRESETS
        .iter()
        .map(|(_, label, id)| (*label, *id))
        .collect();
    if has_custom || selected == "custom" {
        choices.push(("Custom", "custom"));
    }
    let index = choices.iter().position(|(_, id)| *id == selected);
    let labels: Vec<String> = choices
        .iter()
        .map(|(label, _)| (*label).to_owned())
        .collect();
    settings_widgets::choice(
        SettingsField::TerminalTheme.label(),
        "",
        labels,
        index,
        move |index| Action::SettingsChanged {
            field: SettingsField::TerminalTheme,
            value: choices[index].1.to_owned(),
        },
    )
    .about(SettingsField::TerminalTheme)
    .keywords("color theme colors terminal_theme custom_terminal_theme")
}

fn chosen_dictation_model(id: &str) -> &'static cagents_dictate::catalog::Model {
    cagents_dictate::catalog::find(id)
        .or_else(|| cagents_dictate::catalog::find(cagents_dictate::catalog::DEFAULT))
        .expect("the default model is in the catalog")
}

fn megabytes(bytes: u64) -> u64 {
    bytes.div_ceil(1 << 20)
}

fn dictation_command_button(id: &str) -> widget::Id {
    widget::Id::new(format!("settings.dictation.command.{id}"))
}

fn dictation_cancel_remove_button(id: &str) -> widget::Id {
    widget::Id::new(format!("settings.dictation.remove-cancel.{id}"))
}

fn dictation_confirm_remove_button(id: &str) -> widget::Id {
    widget::Id::new(format!("settings.dictation.remove-confirm.{id}"))
}

/// Dictation: which speech model, downloading or removing it, and whether
/// stopping sends. None where this copy of cagents cannot dictate.
fn dictation_group<'a>(
    draft: &'a SettingsDraft,
    dictation: &DictationSettings<'a>,
) -> Option<Group<'a, Action>> {
    use cagents_dictate::catalog;
    // A copy of cagents without the helper offers no dictation.
    if !dictation.available {
        return None;
    }
    let chosen = chosen_dictation_model(&draft.dictation_model);
    let rows: Vec<Element<'a, Action>> = catalog::MODELS
        .iter()
        .map(|model| {
            let selected = model.id == chosen.id;
            let installed = dictation.installed.contains(&model.id);
            let confirming = installed && dictation.confirm_remove == Some(model.id);
            let downloading = dictation
                .downloading
                .filter(|(id, _, _)| *id == model.id)
                .map(|(_, done, total)| (done, total));
            let size = megabytes(model.size());
            let status = match downloading {
                Some((done, total)) if total > 0 => {
                    format!("Downloading {} of {} MB", megabytes(done), megabytes(total))
                }
                Some(_) => "Downloading…".to_owned(),
                None if installed => format!("Downloaded, {size} MB"),
                None => format!("{size} MB to download"),
            };
            // What a screen reader is told, without the figures, which change
            // with every megabyte.
            let state = if downloading.is_some() {
                "Downloading"
            } else {
                status.as_str()
            };
            let described = format!("{}. {state}", model.languages);
            // The keyboard is on the command, or elsewhere by the time a
            // download ends or is cancelled. Why one failed is said beneath
            // the models, so that model says nothing until it is tried again.
            let said = interaction::said_on_change(
                widget::Id::new(format!("settings.dictation.{}", model.id)),
                if downloading.is_some() {
                    Some(format!("Downloading {}", model.name))
                } else if installed {
                    Some(format!("{} is downloaded", model.name))
                } else {
                    (!dictation.failed.contains(&model.id))
                        .then(|| format!("{} isn’t downloaded", model.name))
                },
            );
            let choice: Element<'a, Action> = ui_controls::option_row(model.name)
                .description(format!("{} · {status}", model.languages))
                .accessible_description(described)
                .selected(selected)
                .on_press(Action::SettingsChanged {
                    field: SettingsField::DictationModel,
                    value: model.id.to_owned(),
                })
                .into();
            // The caption beside the command already says where the model
            // stands ("120 MB to download", "Downloaded"), so the command is
            // its verb alone, at one width in every row.
            let command: Element<'a, Action> = if downloading.is_some() {
                ui_controls::icon_button(Icon::Cancel, format!("Cancel downloading {}", model.name))
                    .dense()
                    .id(dictation_command_button(model.id))
                    .on_press(Action::CancelDictationDownload)
                    .into()
            } else if installed {
                ui_controls::icon_button(Icon::Delete, format!("Remove {}", model.name))
                    .dense()
                    .id(dictation_command_button(model.id))
                    .selected(confirming)
                    .on_press(if confirming {
                        Action::CancelRemoveDictationModel
                    } else {
                        Action::AskRemoveDictationModel(model.id)
                    })
                    .into()
            } else {
                let title = format!("Download {}", model.name);
                match dictation.downloading {
                    // One model downloads at a time; the keyboard can still
                    // land here and read why.
                    Some((other, _, _)) => ui_controls::icon_button(
                        Icon::Download,
                        interaction::RichTip::new(title).note(format!(
                            "Available once {} finishes downloading",
                            catalog::find(other).map_or("the other model", |other| other.name)
                        )),
                    )
                    .dense()
                    .id(dictation_command_button(model.id))
                    .focus_stop()
                    .into(),
                    None => ui_controls::icon_button(Icon::Download, title)
                        .dense()
                        .id(dictation_command_button(model.id))
                        .on_press(Action::InstallDictationModel(model.id))
                        .into(),
                }
            };
            let row = widget::row::with_children(vec![choice, command])
                .spacing(space::S)
                .align_y(Alignment::Center);
            let mut parts: Vec<Element<'a, Action>> = vec![row.into()];
            if let Some((done, total)) = downloading {
                let progress = if total > 0 {
                    ui_controls::budget_bar(
                        (done as f32 / total as f32).clamp(0.0, 1.0),
                        design::Tone::Themed(design::accent_color),
                    )
                } else {
                    ui_controls::indeterminate_progress_bar(true, design::BUDGET_BAR_HEIGHT)
                };
                parts.push(
                    widget::container(progress)
                        .padding(iced::Padding {
                            top: 0.0,
                            right: design::DENSE_ROW_HEIGHT + space::S,
                            bottom: space::XXS,
                            left: design::POPOVER_ROW_INSET_X,
                        })
                        .width(Length::Fill)
                        .into(),
                );
            }
            if confirming {
                let prompt = format!(
                    "Remove {}? You’ll need to download {size} MB again to use it.",
                    model.name
                );
                let confirm_bar = widget::container(
                    widget::column::with_children(vec![
                        design::description(prompt).width(Length::Fill).into(),
                        widget::row::with_children(vec![
                            iced::widget::Space::new().width(Length::Fill).into(),
                            ui_controls::button::secondary("Cancel")
                                .id(dictation_cancel_remove_button(model.id))
                                .on_press(Action::CancelRemoveDictationModel)
                                .into(),
                            ui_controls::button::destructive("Remove")
                                .id(dictation_confirm_remove_button(model.id))
                                .name(format!("Confirm removing {}", model.name))
                                .on_press(Action::RemoveDictationModel(model.id))
                                .into(),
                        ])
                        .spacing(space::S)
                        .align_y(Alignment::Center)
                        .into(),
                    ])
                    .spacing(space::S),
                )
                .padding([space::S, design::POPOVER_ROW_INSET_X])
                .width(Length::Fill)
                .class(design::surface(
                    Some(design::base),
                    [design::RADIUS_S; 4],
                    true,
                ));
                parts.push(confirm_bar.into());
            }
            // Keep `said` at a permanent child slot so toggling progress or
            // confirmation never shifts its index and resets `SaidState`.
            let content = widget::column::with_children(vec![
                widget::column::with_children(parts)
                    .spacing(space::XXS)
                    .width(Length::Fill)
                    .into(),
                said,
            ])
            .width(Length::Fill);
            interaction::focus_fallbacks(
                content,
                vec![
                    (
                        confirming.then(|| dictation_cancel_remove_button(model.id)),
                        dictation_command_button(model.id),
                    ),
                    (
                        confirming.then(|| dictation_confirm_remove_button(model.id)),
                        dictation_command_button(model.id),
                    ),
                ],
            )
        })
        .collect();
    let models = setting_field(
        "Speech model",
        format!("Your voice stays on this computer. {}.", chosen.attribution),
        widget::column::with_children(rows)
            .spacing(space::XS)
            .width(Length::Fill)
            .into(),
    )
    .stacked()
    .error(dictation.problem)
    .keywords("dictation speech voice microphone parakeet dictation_model");
    let sends = toggle(
        SettingsField::DictationSends,
        "Done and Escape never send.",
        draft.dictation_sends,
    )
    .keywords("dictation speech voice dictation_sends");
    Some(settings_group("Dictation", "", vec![models, sends]))
}

/// What the inspector default applies to, and how to show or hide every
/// inspector at once, naming the first chord bound to that, if any.
fn inspector_default_detail(draft: &SettingsDraft) -> String {
    let chord = draft
        .shortcut_value(workspace_widget::GlobalShortcut::ToggleAllInspectors)
        .map(settings::parse_chords)
        .and_then(|chords| {
            chords
                .into_iter()
                .find(|chord| settings::parse_shortcut(chord).is_ok())
        });
    let all = match chord {
        Some(chord) => format!("{chord} shows or hides all, new ones too."),
        None => "The button in the window’s header shows or hides all, new ones too.".to_owned(),
    };
    format!("Panes where you changed it stay as they are. {all}")
}

fn shortcut_group(field: SettingsField) -> &'static str {
    use workspace_widget::GlobalShortcut as Action;
    match field.shortcut_action().expect("shortcut field") {
        Action::ChatPermissions
        | Action::ChatModel
        | Action::ChatAccount
        | Action::Dictate
        | Action::NewThread
        | Action::QuickChat => "Chat",
        Action::ReviewToggleViewed
        | Action::ReviewNextFile
        | Action::ReviewPreviousFile
        | Action::ReviewNextUnviewed
        | Action::ReviewNextChange
        | Action::ReviewNextPullRequest
        | Action::ReviewPreviousPullRequest
        | Action::ReviewPreviousChange => "Review",
        Action::CycleWorkspace(_)
        | Action::CommandPalette
        | Action::RunSavedCommand
        | Action::FocusProjectSearch
        | Action::SearchFiles
        | Action::ToggleProjects
        | Action::FilterAttention
        | Action::ToggleCheckouts
        | Action::OpenProject
        | Action::OpenSettings
        | Action::OpenWorktrees
        | Action::OpenCandidates
        | Action::NextDecision
        | Action::PreviousDecision => "Navigation",
        Action::ToggleTabFocus | Action::GoBack | Action::GoForward | Action::GoToLine => "Editor",
        _ => "Panes",
    }
}

fn shortcut_matches_pressed_key(chords: &str, event: Option<&keyboard::Event>) -> bool {
    event.is_none_or(|event| {
        settings::parse_chords(chords).iter().any(|chord| {
            settings::parse_shortcut(chord)
                .is_ok_and(|binding| workspace_widget::shortcut_event_matches(binding, event))
        })
    })
}

fn fixed_shortcut_matches_pressed_key(
    fixed: &settings::FixedShortcut,
    event: Option<&keyboard::Event>,
) -> bool {
    let Some(event) = event else {
        return true;
    };
    if let Some(expected) = fixed.font_zoom_delta {
        let keyboard::Event::KeyPressed {
            key,
            physical_key,
            modifiers,
            ..
        } = event
        else {
            return false;
        };
        return interaction::font_zoom_chord(key, *physical_key, *modifiers) == Some(expected);
    }
    fixed
        .chords
        .iter()
        .any(|chord| shortcut_matches_pressed_key(chord, Some(event)))
}

#[cfg(test)]
mod keyboard_table_tests {
    use super::{keyboard_page::reset_shortcut_button, *};
    use settings::AppSettings;

    #[cfg(target_os = "linux")]
    use keyboard::key::{Code, Physical};

    #[cfg(target_os = "linux")]
    fn active_key(code: Code, base: char, shifted: char) -> [LayoutKey; 1] {
        [LayoutKey {
            physical: Physical::Code(code),
            base: Some(base),
            shifted: Some(shifted),
        }]
    }

    #[test]
    fn the_side_by_side_hint_says_how_many_this_window_has_room_for() {
        assert_eq!(side_by_side_detail(0.0), "", "unmeasured");
        assert_eq!(side_by_side_detail(f32::NAN), "", "unmeasured");
        assert_eq!(
            side_by_side_detail(700.0),
            "For Fit panes to window. At this width, only 1 fits."
        );
        // A 2560 px window less the sidebar, whatever the setting says.
        assert_eq!(
            side_by_side_detail(2_300.0),
            "For Fit panes to window. At this width, up to 4 fit."
        );
        // Wider than the largest setting still names that most.
        assert_eq!(
            side_by_side_detail(8_000.0),
            "For Fit panes to window. At this width, up to 8 fit."
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn conflicts_show_who_wins_using_base_match_then_registry_order() {
        let mut settings = AppSettings::default();
        settings.keyboard_shortcuts.chat_model = vec!["Ctrl+Shift+!".into()];
        settings.keyboard_shortcuts.rename_pane = vec!["Ctrl+Shift+1".into()];
        let settings = settings.validate().expect("layout conflicts are advisory");
        let us = active_key(Code::Digit1, '1', '!');
        let warnings = shortcut_warning_text(&settings, None, ConflictLayout::Active, Some(&us));
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings.iter().all(|text| text ==
            "In chat, Ctrl+Shift+1 runs Rename focused pane, so Ctrl+Shift+! can’t run Choose chat model. Change one of these shortcuts."
        ));

        let mut settings = settings;
        settings.keyboard_shortcuts.chat_model = vec!["Ctrl+Shift+&".into()];
        let french = active_key(Code::Digit1, '&', '1');
        let warnings =
            shortcut_warning_text(&settings, None, ConflictLayout::Active, Some(&french));
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings.iter().all(|text| text ==
            "In chat, Ctrl+Shift+& runs Choose chat model, so Ctrl+Shift+1 can’t run Rename focused pane. Change one of these shortcuts."
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn another_layouts_conflicts_appear_only_in_its_preview() {
        let mut settings = AppSettings::default();
        settings.keyboard_shortcuts.rename_pane = vec!["Alt+-".into()];
        settings.keyboard_shortcuts.focus_pane_6 = vec!["Alt+6".into()];
        let us = active_key(Code::Digit6, '6', '^');
        let french = active_key(Code::Digit6, '-', '6');

        for layout in [Some(us.as_slice()), None] {
            assert!(
                shortcut_warning_text(&settings, None, ConflictLayout::Active, layout).is_empty()
            );
            let warnings = shortcut_warning_text(&settings, None, ConflictLayout::French, layout);
            assert_eq!(warnings.len(), 2, "{warnings:?}");
            assert!(
                warnings
                    .iter()
                    .all(|text| text.contains("On French AZERTY keyboards"))
            );
        }
        let warnings =
            shortcut_warning_text(&settings, None, ConflictLayout::Active, Some(&french));
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings
                .iter()
                .all(|text| text.starts_with("Alt+- runs Rename focused pane, so Alt+6 can’t run "))
        );
    }

    #[test]
    fn french_preview_includes_the_latin1_base_and_shift_pairs() {
        for (base, shifted) in [('!', '§'), (')', '°'), ('ù', '%'), ('$', '£'), ('*', 'µ')] {
            let mut settings = AppSettings::default();
            settings.keyboard_shortcuts.chat_model = vec![format!("Ctrl+Shift+{shifted}")];
            settings.keyboard_shortcuts.rename_pane = vec![format!("Ctrl+Shift+{base}")];
            let settings = settings.validate().expect("the symbols can be saved");
            let warnings = shortcut_warning_text(&settings, None, ConflictLayout::French, None);
            assert_eq!(warnings.len(), 2, "{base}/{shifted}: {warnings:?}");
            assert!(
                warnings
                    .iter()
                    .all(|text| text.contains("runs Rename focused pane"))
            );
        }
    }

    #[test]
    fn shortcut_warnings_require_overlapping_scopes_and_modifiers() {
        let mut settings = AppSettings::default();
        settings.keyboard_shortcuts.chat_model = vec!["Ctrl+Shift+!".into()];
        settings.keyboard_shortcuts.review_next_change = vec!["Ctrl+Shift+1".into()];
        settings.keyboard_shortcuts.rename_pane = vec!["Ctrl+1".into()];
        assert!(shortcut_warning_text(&settings, None, ConflictLayout::Us, None).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pressed_key_filter_reports_observed_collisions_outside_the_known_layouts() {
        let mut settings = AppSettings::default();
        settings.keyboard_shortcuts.chat_model = vec!["Ctrl+Shift+!".into()];
        settings.keyboard_shortcuts.rename_pane = vec!["Ctrl+Shift+8".into()];
        assert!(shortcut_warning_text(&settings, None, ConflictLayout::Us, None).is_empty());
        settings
            .keyboard_shortcuts
            .rename_pane
            .insert(0, "Ctrl+Shift+1".into());

        let event = |code| keyboard::Event::KeyPressed {
            key: keyboard::Key::Character("8".into()),
            modified_key: keyboard::Key::Character("!".into()),
            physical_key: Physical::Code(code),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT,
            text: None,
            repeat: false,
        };
        let warnings = shortcut_warning_text(
            &settings,
            Some(&event(Code::Digit8)),
            ConflictLayout::Active,
            None,
        );
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings
                .iter()
                .all(|text| text.contains("Ctrl+Shift+8 runs Rename focused pane"))
        );
        assert!(
            shortcut_warning_text(
                &settings,
                Some(&event(Code::Numpad8)),
                ConflictLayout::Active,
                None
            )
            .is_empty()
        );
    }

    #[test]
    fn empty_conflicts_keep_the_layout_picker_and_say_whether_anything_was_checked() {
        for width in [400.0, 1000.0] {
            for (layout, active, expected) in [
                (ConflictLayout::Us, None, "No conflicts"),
                (ConflictLayout::Active, Some(&[][..]), "No conflicts"),
                (
                    ConflictLayout::Active,
                    None,
                    "Can’t read this keyboard’s layout. Choose a layout above, or filter by pressed key.",
                ),
            ] {
                let found = laid_out_in(
                    SettingsCategory::Keyboard,
                    width,
                    "conflicts",
                    layout,
                    active,
                );
                let texts: Vec<_> = found.1.iter().map(|(text, _)| text.as_str()).collect();
                assert!(texts.contains(&expected), "{layout:?}: {texts:?}");
                assert!(texts.contains(&"Conflict layout"), "{texts:?}");
                assert!(!texts.contains(&"No matching settings"), "{texts:?}");
            }
        }
        let main_page = laid_out(SettingsCategory::Keyboard, 1000.0);
        assert!(
            !main_page
                .1
                .iter()
                .any(|(text, _)| text == "Conflict layout"),
            "the picker belongs to the Conflicts view"
        );
    }

    fn all_shortcuts<'a>(
        draft: &'a SettingsDraft,
        invalid: &'a HashMap<SettingsField, String>,
    ) -> Vec<Group<'a, Action>> {
        keyboard_groups(draft, invalid, Shown::default(), &KeyListener::default())
    }

    #[cfg(target_os = "linux")]
    fn shortcuts_of<'a>(
        draft: &'a SettingsDraft,
        invalid: &'a HashMap<SettingsField, String>,
        pressed_key: &keyboard::Event,
    ) -> Vec<Group<'a, Action>> {
        let shown = Shown {
            pressed_key: Some(pressed_key),
            ..Shown::default()
        };
        keyboard_groups(draft, invalid, shown, &KeyListener::default())
    }

    fn shortcut_warning_text(
        settings: &AppSettings,
        event: Option<&keyboard::Event>,
        preview: ConflictLayout,
        active: Option<&[LayoutKey]>,
    ) -> Vec<String> {
        use iced::{
            Size,
            advanced::{Layout, layout, widget::Tree},
        };

        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let draft = SettingsDraft::from_settings(settings);
        let invalid = HashMap::new();
        let mut found = Focusables::default();
        let shown = Shown {
            pressed_key: event,
            conflicts_only: true,
            layout: preview,
            active_layout: active,
        };
        for group in keyboard_groups(&draft, &invalid, shown, &KeyListener::default()) {
            let Some(mut element) = group.view("Keyboard", "conflicts") else {
                continue;
            };
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(700.0, 1000.0)),
            );
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut found);
        }
        found
            .1
            .into_iter()
            .map(|(text, _)| text)
            .filter(|text| text.contains(" can’t run "))
            .collect()
    }

    /// Every row has one height while its keys fit beside its name, and all
    /// their keys end in one line, whether or not they can be changed.
    #[test]
    fn default_shortcut_rows_keep_every_control_visible_and_in_order() {
        use iced::{
            Rectangle, Size,
            advanced::{
                Layout, layout,
                widget::{Operation, Tree, operation::Focusable},
            },
        };
        #[derive(Default)]
        struct Controls {
            label: &'static str,
            buttons: Vec<Rectangle>,
            label_bounds: Option<Rectangle>,
        }
        impl Operation for Controls {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                _: Option<&widget::Id>,
                bounds: Rectangle,
                _: &mut dyn Focusable,
            ) {
                self.buttons.push(bounds);
            }
            fn text(&mut self, _: Option<&widget::Id>, bounds: Rectangle, text: &str) {
                if text.starts_with(self.label) {
                    self.label_bounds = Some(bounds);
                }
            }
        }
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        for width in [360.0, 640.0] {
            let mut heights = std::collections::BTreeSet::new();
            for field in SettingsField::SHORTCUTS
                .into_iter()
                .filter(|field| *field != SettingsField::ShortcutOpenWorktrees)
            {
                let action = field.shortcut_action().unwrap();
                let value = draft.shortcut_value(action).unwrap();
                let row = keyboard_page::shortcut_row(value, field, None, &KeyListener::default());
                let mut element = settings_group("Keyboard", "", vec![row])
                    .view("Keyboard", "")
                    .unwrap();
                let mut tree = Tree::new(element.as_widget());
                let node = element.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::new(width, 0.0), Size::new(width, 1000.0)),
                );
                let mut controls = Controls {
                    label: field.label(),
                    ..Controls::default()
                };
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut controls,
                );
                assert!(
                    controls.buttons.len() > settings::parse_chords(value).len(),
                    "{field:?} at {width}: {:?}",
                    controls.buttons
                );
                for bounds in &controls.buttons {
                    assert!(
                        bounds.width > 0.0 && bounds.height > 0.0,
                        "{field:?} at {width}: empty native control {bounds:?}"
                    );
                    assert!(
                        bounds.x >= 0.0 && bounds.x + bounds.width <= width + 0.1,
                        "{field:?} at {width}: clipped native control {bounds:?}"
                    );
                }
                // Keys may wrap in a narrow pane, but in reading order: each
                // follows the previous one on its line or starts a lower line.
                for pair in controls.buttons.windows(2) {
                    let same_line = (pair[0].center_y() - pair[1].center_y()).abs() < 4.1;
                    assert!(
                        if same_line {
                            pair[0].x + pair[0].width <= pair[1].x + 0.1
                        } else {
                            pair[1].y >= pair[0].y + pair[0].height - 0.1
                        },
                        "{field:?} at {width}: controls out of order {:?}",
                        controls.buttons
                    );
                }
                let label = controls
                    .label_bounds
                    .expect("the action label remains visible");
                // The name sits before the controls on their line, or above
                // them once they move beneath it; it never overlaps one.
                assert!(
                    label.width > 0.0
                        && controls.buttons.iter().all(|bounds| {
                            label.x + label.width <= bounds.x + 0.1
                                || label.y + label.height <= bounds.y + 0.1
                        }),
                    "{field:?} at {width}: label {label:?} meets {:?}",
                    controls.buttons
                );
                heights.insert(node.size().height.round() as u32);
            }
            if width == 640.0 {
                assert_eq!(heights.len(), 1, "rows of one height: {heights:?}");
            }
        }
    }

    /// Focusable controls and their bounds, in traversal order. A text field
    /// reports itself as focusable too.
    #[derive(Default)]
    struct Focusables(Vec<iced::Rectangle>, Vec<(String, iced::Rectangle)>);

    impl iced::advanced::widget::Operation for Focusables {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            _: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn iced::advanced::widget::operation::Focusable,
        ) {
            self.0.push(bounds);
        }
        fn text(&mut self, _: Option<&widget::Id>, bounds: iced::Rectangle, text: &str) {
            self.1.push((text.to_owned(), bounds));
        }
    }

    fn laid_out_settings(category: SettingsCategory, width: f32) -> Vec<iced::Rectangle> {
        laid_out(category, width).0
    }

    #[test]
    fn antigravity_default_setting_says_open_chats_keep_their_account() {
        let found = laid_out_group(settings_group(
            "New chats use",
            "",
            vec![default_account_choice(agent::Provider::Antigravity, &[])],
        ));
        assert!(found.1.iter().any(|(text, _)| text == "Antigravity"));
        assert!(
            found
                .1
                .iter()
                .any(|(text, _)| text.contains("Open chats keep their account"))
        );
        assert!(!found.1.iter().any(|(text, _)| text.contains("terminals")));
    }

    /// The focusable controls and the text runs of `group`.
    fn laid_out_group(group: Group<'_, Action>) -> Focusables {
        let element = group.view("Accounts", "").unwrap();
        found_in(element, iced::Size::new(700.0, 600.0))
    }

    /// The focusable controls and the text runs of `element` laid out within
    /// `size`.
    fn found_in(mut element: Element<'_, Action>, size: iced::Size) -> Focusables {
        use iced::advanced::{Layout, layout, widget::Tree};

        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, size),
        );
        let mut found = Focusables::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut found);
        found
    }

    /// The focusable controls and the text runs of a settings page laid out
    /// at `width`.
    fn laid_out(category: SettingsCategory, width: f32) -> Focusables {
        laid_out_with(category, width, None, "", None)
    }

    fn laid_out_with(
        category: SettingsCategory,
        width: f32,
        feedback: Option<&SettingsFeedback>,
        query: &str,
        device: Option<&str>,
    ) -> Focusables {
        laid_out_full(
            category,
            width,
            feedback,
            query,
            device,
            ConflictLayout::Active,
            None,
        )
    }

    fn laid_out_in(
        category: SettingsCategory,
        width: f32,
        query: &str,
        conflict_layout: ConflictLayout,
        active_layout: Option<&[LayoutKey]>,
    ) -> Focusables {
        laid_out_full(
            category,
            width,
            None,
            query,
            None,
            conflict_layout,
            active_layout,
        )
    }

    fn laid_out_full(
        category: SettingsCategory,
        width: f32,
        feedback: Option<&SettingsFeedback>,
        query: &str,
        device: Option<&str>,
        conflict_layout: ConflictLayout,
        active_layout: Option<&[LayoutKey]>,
    ) -> Focusables {
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let invalid = HashMap::new();
        let mut context = test_context(&invalid, DictationSettings::default());
        context.feedback = feedback;
        context.active_layout = active_layout;
        context.conflict_layout = conflict_layout;
        context.device = device;
        if let Some(device) = device {
            context.project_trust = Trust::Device {
                device,
                answers: DeviceAnswers::Unreached { again: false },
            };
            context.worktree_cleanup = WorktreeCleanup::Device {
                device,
                status: DeviceWorktreeCleanup::Unreached { again: false },
            };
            context.daemon_settings = DaemonSettings::Device {
                device,
                status: DeviceDaemonSettings::Outdated,
            };
        }
        found_in(
            settings_layout(category, &draft, query, &context, width),
            iced::Size::new(width, 2000.0),
        )
    }

    #[test]
    fn crediting_cagents_mentions_git_only_where_it_is_too_old() {
        let told = |outdated_git, device| {
            let invalid = HashMap::new();
            let context = SettingsContext {
                outdated_git,
                device,
                ..test_context(&invalid, DictationSettings::default())
            };
            let draft = SettingsDraft::from_settings(&AppSettings::default());
            let page = settings_layout(SettingsCategory::Projects, &draft, "", &context, 900.0);
            found_in(page, iced::Size::new(900.0, 2000.0))
                .1
                .into_iter()
                .map(|(text, _)| text)
                .find(|text| text.contains("Co-authored-by"))
                .expect("what crediting adds")
        };
        assert_eq!(
            told(None, None),
            "Adds a Co-authored-by line, from an agent’s next start."
        );
        assert_eq!(
            told(Some("2.43"), None),
            "Adds a Co-authored-by line, from an agent’s next start. \
             Needs Git 2.54, and this computer has 2.43."
        );
        assert_eq!(
            told(Some("2.43"), Some("laptop")),
            "Adds a Co-authored-by line, from an agent’s next start. \
             Needs Git 2.54, and laptop has 2.43."
        );
    }

    fn test_context<'a>(
        invalid: &'a HashMap<SettingsField, String>,
        dictation: DictationSettings<'a>,
    ) -> SettingsContext<'a> {
        static EMPTY_FONT_PICKER: FontPicker = FontPicker::new();
        static EMPTY_COMPOSER_STATUS_BAR: std::sync::LazyLock<
            ui_controls::MultiSelectState<settings::ComposerStatusBarItem>,
        > = std::sync::LazyLock::new(ui_controls::MultiSelectState::default);
        static EMPTY_TRUSTED_PROJECTS: std::sync::LazyLock<ui_controls::MultiSelectState<String>> =
            std::sync::LazyLock::new(ui_controls::MultiSelectState::default);
        SettingsContext {
            feedback: None,
            invalid,
            font_picker: &EMPTY_FONT_PICKER,
            composer_status_bar: &EMPTY_COMPOSER_STATUS_BAR,
            trusted_projects: &EMPTY_TRUSTED_PROJECTS,
            pressed_key: None,
            keys: KeyListener::default(),
            active_layout: None,
            conflict_layout: ConflictLayout::Active,
            device: None,
            device_stale_after_days: None,
            accounts: Vec::new(),
            providers: account::Account::REPORTED
                .into_iter()
                .map(|provider| (provider, "Ready".into()))
                .collect(),
            project_trust: Trust::Here(Vec::new()),
            trust_unreadable: false,
            daemon_settings: DaemonSettings::Here,
            worktree_cleanup: WorktreeCleanup::Here {
                other_computers: OtherComputers::None,
            },
            outdated_git: None,
            updates: UpdateSummary {
                status: String::new(),
                failed: false,
                noticed: false,
                check_label: None,
                open_log: false,
                can_check: false,
                available: None,
                installer: None,
                apply_blocker: None,
                detail: String::new(),
                face: None,
            },
            browser_frames: None,
            testing_notification: false,
            device_notifications: None,
            dictation,
            workspace_width: 0.0,
        }
    }

    /// One control as assistive technology reads it.
    #[derive(Debug)]
    struct Announced {
        name: String,
        description: Option<String>,
        enabled: bool,
    }

    /// Every named node of a settings page, as assistive technology reads it.
    fn announced(
        category: SettingsCategory,
        query: &str,
        dictation: DictationSettings<'_>,
    ) -> Vec<Announced> {
        announced_from(&AppSettings::default(), category, query, dictation)
    }

    /// [`announced`], for a page drafted from `settings`.
    fn announced_from(
        settings: &AppSettings,
        category: SettingsCategory,
        query: &str,
        dictation: DictationSettings<'_>,
    ) -> Vec<Announced> {
        let draft = SettingsDraft::from_settings(settings);
        let invalid = HashMap::new();
        let context = test_context(&invalid, dictation);
        announced_in(settings_layout(category, &draft, query, &context, 900.0))
    }

    /// Every named node of `element`, as assistive technology reads it.
    fn announced_in(mut element: Element<'_, Action>) -> Vec<Announced> {
        use iced::advanced::{Layout, layout, mouse, widget::Tree};
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(900.0, 4000.0)),
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .filter_map(|node| {
                let node = node.node();
                Some(Announced {
                    name: node.label()?.to_owned(),
                    description: node.description().map(ToOwned::to_owned),
                    enabled: !node.is_disabled(),
                })
            })
            .collect()
    }

    fn find<'a>(controls: &'a [Announced], name: &str) -> &'a Announced {
        controls
            .iter()
            .find(|control| control.name == name)
            .unwrap_or_else(|| panic!("no control named {name:?} in {controls:#?}"))
    }

    fn device_trust(answers: DeviceAnswers<'_>) -> Group<'_, Action> {
        static EMPTY_TRUSTED_PROJECTS: std::sync::LazyLock<ui_controls::MultiSelectState<String>> =
            std::sync::LazyLock::new(ui_controls::MultiSelectState::default);
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let trust = Trust::Device {
            device: "amd",
            answers,
        };
        settings_group("Trust", "", trust.settings(&draft, &EMPTY_TRUSTED_PROJECTS))
    }

    #[test]
    fn a_text_font_that_is_not_installed_says_so() {
        let installed = vec!["Inter".to_owned(), "Source Serif 4".to_owned()];
        let invalid = HashMap::new();
        for (field, unset) in [
            (
                SettingsField::InterfaceFontFamily,
                font_picker::INTERFACE_FONT_UNSET,
            ),
            (SettingsField::ChatFontFamily, font_picker::CHAT_FONT_UNSET),
        ] {
            for (family, warns) in [
                ("Missing Sans", true),
                ("Inter", false),
                ("inter", false),
                ("", false),
            ] {
                let shown = announced_in(
                    settings_group(
                        "Text",
                        "",
                        vec![font_picker::font_setting_with_families(
                            family,
                            unset,
                            field,
                            &invalid,
                            &FontPicker::default(),
                            &installed,
                        )],
                    )
                    .view("Text", "")
                    .unwrap(),
                );
                assert_eq!(
                    shown
                        .iter()
                        .any(|control| control.name == font_picker::MISSING_TEXT_FONT_WARNING),
                    warns,
                    "{field:?} {family:?}"
                );
            }
        }
    }

    /// A device's answers are switches only once it gave them, and one that
    /// waits for the device can't be turned over again.
    #[test]
    fn a_devices_trust_switches_show_what_it_answered() {
        let known = |saving, automatic_error, projects_error| {
            device_trust(DeviceAnswers::Known {
                automatic: false,
                projects: vec![ProjectAnswer {
                    project: "/work/example".into(),
                    name: "example".into(),
                    trusted: Some(true),
                    off_with: None,
                }],
                saving,
                automatic_error,
                projects_error,
            })
        };
        for saving in [false, true] {
            let controls = announced_in(known(saving, None, None).view("Projects", "").unwrap());
            let switch = find(&controls, SettingsField::TrustProjectsInChats.label());
            assert_eq!(
                switch.enabled, !saving,
                "master switch while saving: {saving}"
            );
            let picker = controls
                .iter()
                .find(|control| control.name == "Trusted projects" && control.description.is_some())
                .unwrap_or_else(|| panic!("no Trusted projects picker in {controls:#?}"));
            assert_eq!(
                picker.enabled, !saving,
                "Trusted projects picker while saving: {saving}, {controls:#?}"
            );
        }
        let says = |group, expected: &str| {
            laid_out_group(group)
                .1
                .iter()
                .any(|(text, _)| text.contains(expected))
        };
        assert!(says(known(false, None, None), "chats on amd start without"));
        assert!(says(
            known(false, None, None),
            "unless you already trusted the project in the agent"
        ));
        assert!(says(known(false, None, None), "New chats on amd leave out"));
        assert!(says(known(false, Some("Not saved."), None), "Not saved."));
        assert!(says(known(false, None, Some("Not saved.")), "Not saved."));
    }

    /// A project that is off with a folder around it says so on either
    /// computer, and can be turned on by itself.
    #[test]
    fn a_project_off_with_a_folder_says_which_and_can_be_turned_on() {
        let project = |name: &str, trusted, off_with: Option<&str>| ProjectAnswer {
            project: format!("/work/{name}"),
            name: name.into(),
            trusted,
            off_with: off_with.map(str::to_owned),
        };
        let projects = || {
            vec![
                project("inner", Some(false), Some("/work")),
                project("kept", Some(true), None),
            ]
        };
        static EMPTY_TRUSTED_PROJECTS: std::sync::LazyLock<ui_controls::MultiSelectState<String>> =
            std::sync::LazyLock::new(ui_controls::MultiSelectState::default);
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let here = || {
            settings_group(
                "Trust",
                "",
                Trust::Here(projects()).settings(&draft, &EMPTY_TRUSTED_PROJECTS),
            )
        };
        let there = || {
            device_trust(DeviceAnswers::Known {
                automatic: true,
                projects: projects(),
                saving: false,
                automatic_error: None,
                projects_error: None,
            })
        };
        for group in [&here as &dyn Fn() -> Group<'static, Action>, &there] {
            let controls = announced_in(group().view("Projects", "").unwrap());
            let picker = controls
                .iter()
                .find(|control| control.name == "Trusted projects" && control.description.is_some())
                .unwrap_or_else(|| panic!("no Trusted projects picker in {controls:#?}"));
            assert!(picker.enabled, "{controls:#?}");
            assert_eq!(
                picker.description.as_deref(),
                Some("1 chosen: kept"),
                "{controls:#?}"
            );
            // Opening the multi-select exposes each project and its "Off with" note.
            let mut open = ui_controls::MultiSelectState::<String>::default();
            let mut row = group().view("Projects", "").unwrap();
            let actions = click_labeled(&mut row, "Trusted projects");
            let mut chosen = ui_controls::Chosen::These(vec!["/work/kept".into()]);
            for action in actions {
                if let Action::TrustedProjects(action) = action {
                    let _ = open.update::<()>(action, &mut chosen);
                }
            }
            assert!(open.is_open());
            let open_group =
                settings_group("Trust", "", Trust::Here(projects()).settings(&draft, &open));
            let mut open_view = open_group.view("Projects", "").unwrap();
            let renderer = ui_controls::accessibility_probe::headless_renderer();
            let viewport = iced::Rectangle::new(iced::Point::ORIGIN, iced::Size::new(900.0, 900.0));
            let mut tree = iced::advanced::widget::Tree::new(open_view.as_widget());
            let node = open_view.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &iced::advanced::layout::Limits::new(iced::Size::ZERO, viewport.size()),
            );
            if let Some(mut overlay) = open_view.as_widget_mut().overlay(
                &mut tree,
                iced::advanced::Layout::new(&node),
                &renderer,
                &viewport,
                iced::Vector::ZERO,
            ) {
                let _ = overlay.as_overlay_mut().layout(&renderer, viewport.size());
            }
            let open_nodes = open_view.as_widget().a11y_nodes(
                iced::advanced::Layout::new(&node),
                &tree,
                iced::advanced::mouse::Cursor::Unavailable,
            );
            let options: Vec<_> = open_nodes
                .root()
                .iter()
                .chain(open_nodes.children())
                .map(|entry| entry.node())
                .filter_map(|entry| {
                    Some((
                        entry.label()?.to_owned(),
                        entry.description().map(ToOwned::to_owned),
                    ))
                })
                .collect();
            assert!(
                options.iter().any(|(name, desc)| {
                    name == "inner" && desc.as_deref() == Some("Off with /work")
                }),
                "{options:#?}"
            );
            assert!(
                options.iter().any(|(name, _)| name == "kept"),
                "{options:#?}"
            );
        }
    }

    /// A project nobody answered for on the device says so there too, and is
    /// neither on nor off. Its answers wait while the device takes a change.
    #[test]
    fn a_devices_project_without_an_answer_is_neither_on_nor_off() {
        for saving in [false, true] {
            let group = || {
                device_trust(DeviceAnswers::Known {
                    automatic: false,
                    projects: vec![ProjectAnswer {
                        project: "/work/example".into(),
                        name: "example".into(),
                        trusted: None,
                        off_with: None,
                    }],
                    saving,
                    automatic_error: None,
                    projects_error: None,
                })
            };
            let texts = laid_out_group(group()).1;
            assert!(
                texts
                    .iter()
                    .any(|(text, _)| text.starts_with("Not answered.")),
                "{texts:?}"
            );
            let controls = announced_in(group().view("Projects", "").unwrap());
            for name in ["Trust example", "Turn off example"] {
                assert_eq!(
                    controls
                        .iter()
                        .any(|control| control.name == name && control.enabled),
                    !saving,
                    "{name}: {controls:#?}"
                );
            }
        }
    }

    #[test]
    fn a_device_that_gave_no_answers_gets_words_instead_of_switches() {
        for (answers, expected, elsewhere, controls) in [
            (DeviceAnswers::Reading, "Reading from amd…", false, 0),
            (
                DeviceAnswers::Unreached { again: true },
                "Couldn’t reach amd.",
                true,
                1,
            ),
            (
                DeviceAnswers::Unreached { again: false },
                "Couldn’t reach amd. This is read again once it’s connected.",
                true,
                0,
            ),
            (
                DeviceAnswers::Outdated("amd runs an older cagents."),
                "amd runs an older cagents.",
                true,
                0,
            ),
            (
                DeviceAnswers::Refused("Not from here."),
                "Not from here.",
                true,
                0,
            ),
            (
                DeviceAnswers::Unusable,
                "The settings.toml on amd can’t be read, so chats there don’t trust projects. Fix the file on amd.",
                false,
                1,
            ),
        ] {
            let found = laid_out_group(device_trust(answers));
            let says = |line: &str| found.1.iter().any(|(text, _)| text == line);
            assert!(says(expected), "{expected}: {:?}", found.1);
            assert_eq!(says(&chosen_on("amd")), elsewhere, "{expected}");
            // The one control is Try again.
            assert_eq!(found.0.len(), controls, "{expected}");
            assert_eq!(says("Try again"), controls == 1, "{expected}");
        }
    }

    /// A window that works with a device says where the device's
    /// notifications appear; one that works with this computer doesn't ask.
    #[test]
    fn a_device_window_says_where_its_notifications_appear() {
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let invalid = HashMap::new();
        let labels = |device: Option<String>| {
            let mut context = test_context(&invalid, DictationSettings::default());
            context.device_notifications = device;
            let group = settings_category_controls(
                SettingsCategory::Notifications,
                &draft,
                &context,
                false,
            )
            .remove(0);
            group.view("Notifications", "where they appear").is_some()
        };
        assert!(!labels(None));
        assert!(labels(Some("On this computer.".into())));
    }

    /// A switch can't tell a project that is off from one nobody answered for,
    /// whose hooks still run.
    #[test]
    fn a_project_without_an_answer_offers_both_and_one_with_an_answer_a_switch() {
        const NOT_ANSWERED: &str =
            "Not answered. Claude Code still runs its hooks and most MCP servers.";
        let row = |trusted, width| {
            use iced::advanced::{Layout, layout, mouse, widget::Tree};
            let renderer = ui_controls::accessibility_probe::headless_renderer();
            let answer = ProjectAnswer {
                project: "/work/example/.git".into(),
                name: "example".into(),
                trusted,
                off_with: None,
            };
            let mut element = project_answer(&answer, &answer.name, true);
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 600.0)),
            );
            let mut found = Focusables::default();
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut found);
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            let names: Vec<_> = nodes
                .root()
                .iter()
                .chain(nodes.children())
                .filter_map(|node| node.node().label().map(ToOwned::to_owned))
                .collect();
            (found, names)
        };
        for width in [240.0, 640.0] {
            let (found, names) = row(None, width);
            assert!(
                found.1.iter().any(|(text, _)| text == NOT_ANSWERED),
                "{:?}",
                found.1
            );
            assert_eq!(found.0.len(), 2, "both answers take the keyboard");
            for bounds in &found.0 {
                assert!(
                    bounds.x >= 0.0 && bounds.x + bounds.width <= width + 0.1,
                    "{bounds:?} at {width}"
                );
            }
            for name in ["Trust example", "Turn off example"] {
                assert!(names.iter().any(|found| found == name), "{names:?}");
            }
            for trusted in [true, false] {
                let (found, names) = row(Some(trusted), width);
                assert_eq!(found.0.len(), 1, "one switch");
                assert!(!found.1.iter().any(|(text, _)| text == NOT_ANSWERED));
                assert_eq!(names, ["example"]);
            }
        }
    }

    /// While the sidebar's checkouts experiment is off, Settings offers
    /// neither their mode, their mark nor their shortcut, as the window shows
    /// none of them.
    #[test]
    fn sidebar_checkout_settings_wait_for_their_experiment() {
        let mut settings = AppSettings::default();
        for enabled in [false, true] {
            settings.set_experiment(settings::Experiment::SidebarCheckouts, enabled);
            for (category, name) in [
                (SettingsCategory::Projects, "Show worktrees"),
                (
                    SettingsCategory::Projects,
                    "Mark worktrees with uncommitted changes",
                ),
                (SettingsCategory::Keyboard, "Show or hide worktrees"),
            ] {
                let controls =
                    announced_from(&settings, category, "", DictationSettings::default());
                assert_eq!(
                    controls.iter().any(|control| control.name.contains(name)),
                    enabled,
                    "{name}, experiment {enabled}: {:#?}",
                    controls
                        .iter()
                        .map(|control| &control.name)
                        .collect::<Vec<_>>()
                );
            }
        }
    }

    /// A setting that would change nothing with what else is chosen is neither
    /// on its page nor found, and is back as soon as it would.
    #[test]
    fn a_setting_that_would_change_nothing_is_neither_listed_nor_found() {
        use settings::{Experiment, SidebarWorktrees};
        let listed = |settings: &AppSettings, field: SettingsField, query: &str| {
            announced_from(
                settings,
                field.category(),
                query,
                DictationSettings::default(),
            )
            .iter()
            .any(|control| control.name.contains(field.label()))
        };
        let with = |change: fn(&mut AppSettings)| {
            let mut settings = AppSettings::default();
            change(&mut settings);
            settings
        };
        for (field, useless, useful) in [
            (
                SettingsField::SidebarWorktrees,
                with(|settings| {
                    settings.set_experiment(Experiment::SidebarCheckouts, true);
                    settings.set_sidebar_worktrees(SidebarWorktrees::Hidden);
                }),
                with(|settings| settings.set_experiment(Experiment::SidebarCheckouts, true)),
            ),
            (
                SettingsField::ShowWorktreeChangesIcons,
                AppSettings::default(),
                with(|settings| settings.set_experiment(Experiment::SidebarCheckouts, true)),
            ),
            (
                SettingsField::PaneHighlightActive,
                with(|settings| settings.pane_outline_width = 0),
                with(|settings| settings.pane_outline_width = 1),
            ),
            (
                SettingsField::EditorWrapProse,
                with(|settings| settings.editor_wrap_lines = true),
                with(|settings| settings.editor_wrap_lines = false),
            ),
            #[cfg(target_os = "linux")]
            (
                SettingsField::DeleteFinishedWorktreesAfterHours,
                with(|settings| settings.delete_finished_worktrees = false),
                with(|settings| settings.delete_finished_worktrees = true),
            ),
        ] {
            for query in ["", field.label()] {
                assert!(!listed(&useless, field, query), "{field:?} for {query:?}");
                assert!(listed(&useful, field, query), "{field:?} for {query:?}");
            }
        }
    }

    /// The sidebar has its own button for its worktrees, and the switch says
    /// what the sidebar shows.
    #[test]
    fn the_worktrees_switch_says_whether_the_sidebar_shows_them() {
        use settings::{Experiment, SidebarWorktrees};
        let shown = |settings: &AppSettings| {
            SettingsDraft::from_settings(settings).shows_experiment(Experiment::SidebarCheckouts)
        };
        let mut settings = AppSettings::default();
        assert!(!shown(&settings));
        settings.set_experiment(Experiment::SidebarCheckouts, true);
        assert!(shown(&settings));
        settings.set_sidebar_worktrees(SidebarWorktrees::Hidden);
        assert!(!shown(&settings));
    }

    /// Candidates is one row with every key that opens it, those the settings
    /// file has under either name.
    #[test]
    fn candidates_has_one_row_with_all_its_keys() {
        let mut settings = AppSettings::default();
        settings.keyboard_shortcuts.open_candidates = vec!["Ctrl+Alt+J".into()];
        settings.keyboard_shortcuts.open_worktrees = vec!["Ctrl+Alt+L".into()];
        let names: Vec<_> = announced_from(
            &settings,
            SettingsCategory::Keyboard,
            "",
            DictationSettings::default(),
        )
        .into_iter()
        .map(|control| control.name)
        .collect();
        assert_eq!(
            names
                .iter()
                .filter(|name| *name == "Add shortcut for Candidates")
                .count(),
            1,
            "{names:#?}"
        );
        let draft = SettingsDraft::from_settings(&settings);
        assert_eq!(
            draft.shortcut_value(workspace_widget::GlobalShortcut::OpenCandidates),
            Some("Ctrl+Alt+J, Ctrl+Alt+L")
        );
    }

    /// Someone who knows a row by its older name still finds it.
    #[test]
    fn shortcuts_are_found_by_their_older_names() {
        for (query, label) in [
            ("new thread", "New chat"),
            ("permission mode", "Choose chat permissions"),
            ("allowed actions only", "Choose chat permissions"),
            ("Don't ask", "Choose chat permissions"),
            ("don’t ask", "Choose chat permissions"),
            ("dontAsk", "Choose chat permissions"),
            ("open worktrees", "Candidates"),
        ] {
            let controls = announced(
                SettingsCategory::Keyboard,
                query,
                DictationSettings::default(),
            );
            assert!(
                controls.iter().any(|control| control.name.contains(label)),
                "{query:?}: {:?}",
                controls
                    .iter()
                    .map(|control| &control.name)
                    .collect::<Vec<_>>()
            );
        }
    }

    /// The Keyboard page as `keys` reads keys, filtered by `pressed_key`.
    fn keyboard_page_with<'a>(
        draft: &'a SettingsDraft,
        invalid: &'a HashMap<SettingsField, String>,
        query: &'a str,
        pressed_key: Option<&'a PressedKey>,
        keys: KeyListener<'a>,
    ) -> Element<'a, Action> {
        let mut context = test_context(invalid, DictationSettings::default());
        context.pressed_key = pressed_key;
        context.keys = keys;
        settings_layout(SettingsCategory::Keyboard, draft, query, &context, 900.0)
    }

    fn pressed(key: keyboard::key::Named) -> keyboard::Event {
        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key),
            modified_key: keyboard::Key::Named(key),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::F24),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        }
    }

    /// The filters keep their places while one is on, and each is what turns
    /// itself off.
    #[test]
    fn a_shortcut_filter_that_is_on_is_what_turns_it_off() {
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let none = HashMap::new();
        for query in ["", "conflicts"] {
            let page = || keyboard_page_with(&draft, &none, query, None, KeyListener::default());
            let controls = announced_in(page());
            assert!(
                find(&controls, "Filter by pressed key").enabled,
                "{query:?}"
            );
            let messages = click_labeled(&mut page(), "Show only conflicts");
            assert!(
                if query.is_empty() {
                    matches!(messages[..], [Action::SelectConflictLayout(_)])
                } else {
                    matches!(messages[..], [Action::SelectSettingsCategory(_)])
                },
                "{query:?}: {messages:?}"
            );
        }
        let filter = PressedKey {
            event: pressed(keyboard::key::Named::F9),
            chord: "F9".into(),
        };
        let page = || keyboard_page_with(&draft, &none, "", Some(&filter), KeyListener::default());
        let controls = announced_in(page());
        assert!(
            controls
                .iter()
                .any(|control| control.name == "No matching shortcuts"),
            "{controls:#?}"
        );
        assert!(
            !controls
                .iter()
                .any(|control| control.name == "Filter by pressed key")
        );
        assert!(matches!(
            click_labeled(&mut page(), "Show all shortcuts")[..],
            [Action::SelectSettingsCategory(SettingsCategory::Keyboard)]
        ));
    }

    /// A shortcut's keys are pressed to give it others, and what removes
    /// them says which ones, in words.
    #[test]
    fn shortcut_keys_change_the_shortcut_and_name_what_they_change() {
        let mut settings = AppSettings::default();
        settings.keyboard_shortcuts.rename_pane = vec!["Ctrl+Alt+F9".into(), "Ctrl+Alt+F10".into()];
        let draft = SettingsDraft::from_settings(&settings);
        let none = HashMap::new();
        let page = || keyboard_page_with(&draft, &none, "", None, KeyListener::default());
        let field = SettingsField::ShortcutRenamePane;
        let label = field.label();
        let keys = interaction::KeyChord::new("Ctrl+Alt+F10");
        let spoken = keys.spoken();
        let changed = click_labeled(
            &mut page(),
            &format!("Change {spoken} shortcut for {label}"),
        );
        assert!(
            matches!(
                &changed[..],
                [Action::RecordShortcut(Recording { field: found, replaces: Some(chord) })]
                    if *found == field && chord == "Ctrl+Alt+F10"
            ),
            "{changed:?}"
        );
        let added = click_labeled(&mut page(), &format!("Add shortcut for {label}"));
        assert!(
            matches!(
                &added[..],
                [Action::RecordShortcut(Recording { field: found, replaces: None })]
                    if *found == field
            ),
            "{added:?}"
        );
        let removed = click_labeled(
            &mut page(),
            &format!("Remove {spoken} shortcut for {label}"),
        );
        assert!(
            matches!(
                &removed[..],
                [Action::SettingsDraftChanged { field: found, value }]
                    if *found == field && value == "Ctrl+Alt+F9"
            ),
            "{removed:?}"
        );
    }

    /// The last keys of an action that always needs some can be changed, and
    /// say why they can't be removed.
    #[test]
    fn the_last_keys_of_a_shortcut_that_is_needed_are_not_removed() {
        let index = (0..SettingsField::SHORTCUTS.len())
            .find(|index| settings::shortcut_required(*index))
            .unwrap();
        let field = SettingsField::SHORTCUTS[index];
        let label = field.label();
        let mut draft = SettingsDraft::from_settings(&AppSettings::default());
        let none = HashMap::new();
        for (value, removable) in [("Ctrl+Alt+F9", 0), ("Ctrl+Alt+F9, Ctrl+Alt+F10", 2)] {
            draft.set(field, value.into());
            let controls = announced_in(keyboard_page_with(
                &draft,
                &none,
                "",
                None,
                KeyListener::default(),
            ));
            let named = |verb: &str| {
                controls
                    .iter()
                    .filter(|control| {
                        control.name.starts_with(verb)
                            && control.name.ends_with(&format!(" shortcut for {label}"))
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(named("Remove ").len(), removable, "{value}");
            assert!(
                named("Change ").iter().all(|keys| {
                    keys.description
                        .as_deref()
                        .is_some_and(|description| description.contains("always needs one"))
                        == (removable == 0)
                }),
                "{value}: {controls:#?}"
            );
        }
    }

    /// Keys that can't be the shortcut say why in the row they were pressed
    /// for, which offers to take them from the one that has them.
    #[test]
    fn refused_keys_are_answered_in_the_row_that_reads_them() {
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let none = HashMap::new();
        let field = SettingsField::ShortcutRenamePane;
        let recording = Recording {
            field,
            replaces: Some(
                settings::parse_chords(
                    draft
                        .shortcut_value(field.shortcut_action().unwrap())
                        .unwrap(),
                )
                .remove(0),
            ),
        };
        let owner = SettingsField::ShortcutCommandPalette;
        let page = || {
            keyboard_page_with(
                &draft,
                &none,
                "",
                None,
                KeyListener {
                    listening: Some(Listening::Shortcut(recording.clone())),
                    refused: Some("Someone else’s."),
                    owner: Some(owner),
                },
            )
        };
        let controls = announced_in(page());
        find(&controls, "Someone else’s.");
        find(&controls, &format!("Press the keys for {}", field.label()));
        assert!(
            !controls.iter().any(|control| {
                control.name.starts_with("Change ") && control.name.ends_with(field.label())
            }),
            "the field stands where the keys were: {controls:#?}"
        );
        // Neither its offer nor its x is a press elsewhere.
        for (control, expected) in [
            (
                format!("Reassign from {}", owner.label()),
                "ReassignShortcut",
            ),
            ("Cancel".to_owned(), "CancelKeys"),
        ] {
            assert_eq!(
                format!("{:?}", click_labeled(&mut page(), &control)),
                format!("[{expected}]")
            );
        }
        let elsewhere = click_labeled(&mut page(), "Filter by pressed key");
        assert!(
            matches!(
                &elsewhere[..],
                [Action::LeaveKeys(Listening::Shortcut(left)), Action::FilterByKey]
                    if *left == recording
            ),
            "{elsewhere:?}"
        );
    }

    #[test]
    fn recorded_keys_take_the_place_of_the_ones_pressed() {
        let field = SettingsField::ShortcutRenamePane;
        let had = || vec!["Ctrl+Alt+A".to_owned(), "Ctrl+Alt+B".to_owned()];
        let replacing = |chord: &str| Recording {
            field,
            replaces: Some(chord.to_owned()),
        };
        for (recording, pressed, chords, place) in [
            (
                Recording::another(field),
                "Ctrl+Alt+C",
                "Ctrl+Alt+A, Ctrl+Alt+B, Ctrl+Alt+C",
                2,
            ),
            (
                Recording::another(field),
                "Alt+Ctrl+B",
                "Ctrl+Alt+A, Ctrl+Alt+B",
                1,
            ),
            (
                replacing("Ctrl+Alt+A"),
                "Ctrl+Alt+C",
                "Ctrl+Alt+C, Ctrl+Alt+B",
                0,
            ),
            (
                replacing("Ctrl+Alt+A"),
                "Ctrl+Alt+A",
                "Ctrl+Alt+A, Ctrl+Alt+B",
                0,
            ),
            (replacing("Ctrl+Alt+A"), "Ctrl+Alt+B", "Ctrl+Alt+B", 0),
            (replacing("Ctrl+Alt+B"), "Ctrl+Alt+A", "Ctrl+Alt+A", 0),
        ] {
            let (recorded, at) = recording.record(had(), pressed);
            assert_eq!(
                (settings::format_chords(&recorded).as_str(), at),
                (chords, place),
                "{recording:?} {pressed}"
            );
        }
    }

    /// Delete on the keys removes them, as their x does, and with a modifier
    /// held it is somebody else's.
    #[test]
    fn delete_removes_the_keys_that_have_the_keyboard() {
        use iced::advanced::{
            Layout, Shell, clipboard::Null, layout, mouse, widget::Tree,
            widget::operation::focusable,
        };
        let field = SettingsField::ShortcutRenamePane;
        let mut draft = SettingsDraft::from_settings(&AppSettings::default());
        draft.set(field, "Ctrl+Alt+F9".into());
        let none = HashMap::new();
        let mut page = keyboard_page_with(&draft, &none, "", None, KeyListener::default());
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let size = iced::Size::new(900.0, 4000.0);
        let mut tree = Tree::new(page.as_widget());
        let node = page.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, size),
        );
        page.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut focusable::focus::<()>(shortcut_button(field, 0)),
        );
        let mut messages = Vec::new();
        page.as_widget_mut().update(
            &mut tree,
            &iced::Event::Keyboard(pressed(keyboard::key::Named::Delete)),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut Null,
            &mut Shell::new(&mut messages),
            &iced::Rectangle::with_size(size),
        );
        assert!(
            matches!(
                &messages[..],
                [Action::SettingsDraftChanged { field: found, value }]
                    if *found == field && value.is_empty()
            ),
            "{messages:?}"
        );
    }

    /// Each model's command is named for its model, and a download that has
    /// to wait for another says why instead of only greying out.
    #[test]
    fn dictation_model_commands_name_their_model_and_explain_a_wait() {
        let v3 = "parakeet-tdt-0.6b-v3";
        let v2 = "parakeet-tdt-0.6b-v2";
        let idle = announced(
            SettingsCategory::NativeChat,
            "",
            DictationSettings {
                available: true,
                installed: &[v2],
                downloading: None,
                problem: None,
                failed: &[],
                confirm_remove: None,
            },
        );
        let download = find(&idle, "Download Parakeet TDT 0.6B v3");
        assert!(download.enabled && download.description.is_none());
        assert!(find(&idle, "Remove Parakeet TDT 0.6B v2").enabled);

        let busy = announced(
            SettingsCategory::NativeChat,
            "",
            DictationSettings {
                available: true,
                installed: &[],
                downloading: Some((v3, 10, 100)),
                problem: None,
                failed: &[],
                confirm_remove: None,
            },
        );
        assert!(find(&busy, "Cancel downloading Parakeet TDT 0.6B v3").enabled);
        let waiting = find(&busy, "Download Parakeet TDT 0.6B v2");
        assert!(!waiting.enabled);
        assert_eq!(
            waiting.description.as_deref(),
            Some("Available once Parakeet TDT 0.6B v3 finishes downloading")
        );
    }

    #[test]
    fn device_settings_label_local_preferences_and_remote_accounts() {
        for width in [400.0, 900.0] {
            for (category, query, expected) in [
                (
                    SettingsCategory::Appearance,
                    "",
                    "Settings are saved on this computer.",
                ),
                (
                    SettingsCategory::Accounts,
                    "",
                    "Sign-ins, and the accounts new chats use, are on amd.",
                ),
                (
                    SettingsCategory::Appearance,
                    "default accounts",
                    "Sign-ins, and the accounts new chats use, are on amd.",
                ),
                (
                    SettingsCategory::General,
                    "",
                    "A setting that names amd is saved there. To change one that says “Chosen on amd”, update cagents on amd, or use it there.",
                ),
                (
                    SettingsCategory::Projects,
                    "",
                    "A setting that names amd is saved there. To change one that says “Chosen on amd”, update cagents on amd, or use it there.",
                ),
                (
                    SettingsCategory::Notifications,
                    "",
                    "A setting that names amd is saved there. To change one that says “Chosen on amd”, update cagents on amd, or use it there.",
                ),
                (
                    SettingsCategory::Appearance,
                    "send_problems_back",
                    "A setting that names amd is saved there. To change one that says “Chosen on amd”, update cagents on amd, or use it there.",
                ),
            ] {
                let scope_is_visible = |device| {
                    laid_out_with(category, width, None, query, device)
                        .1
                        .iter()
                        .any(|(text, _)| text.contains(expected))
                };
                assert!(scope_is_visible(Some("amd")), "{category:?} at {width}");
                assert!(!scope_is_visible(None), "{category:?} at {width}");
            }
        }
    }

    /// A device too old to be asked has its settings changed there, so its
    /// window says where instead of offering a control, and a search still
    /// finds it.
    #[test]
    fn a_device_window_says_where_what_its_daemon_reads_is_set() {
        const CHOSEN: &str = "Chosen on amd";
        for (category, key, lines) in [
            (
                SettingsCategory::Notifications,
                "notify_merged_worktrees",
                1,
            ),
            (SettingsCategory::General, "resume_sessions_after_reboot", 1),
            (SettingsCategory::Projects, "managed_worktree_directory", 1),
            (SettingsCategory::Projects, "trust_projects_in_chats", 1),
            (SettingsCategory::Projects, "project_trust", 1),
            (SettingsCategory::Projects, "work_stale_after_days", 1),
            #[cfg(target_os = "linux")]
            (SettingsCategory::Projects, "delete_finished_worktrees", 1),
            (SettingsCategory::Projects, "credit_cagents_in_commits", 1),
            (SettingsCategory::Projects, "send_problems_back", 1),
            // The window reads these itself.
            (SettingsCategory::Projects, "worktree_sort", 0),
        ] {
            let shown = |device| {
                laid_out_with(category, 900.0, None, key, device)
                    .1
                    .iter()
                    .filter(|(text, _)| text == CHOSEN)
                    .count()
            };
            assert_eq!(shown(Some("amd")), lines, "{key}");
            assert_eq!(shown(None), 0, "{key}");
        }
    }

    /// An older device still says after how long it calls work stale, so its
    /// window shows that rather than this computer's own number.
    #[test]
    fn a_device_window_shows_when_the_device_calls_work_stale() {
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let invalid = HashMap::new();
        for (days, expected) in [(1, "1 day. Chosen on amd"), (30, "30 days. Chosen on amd")] {
            let mut context = test_context(&invalid, DictationSettings::default());
            context.device = Some("amd");
            context.device_stale_after_days = Some(days);
            context.daemon_settings = DaemonSettings::Device {
                device: "amd",
                status: DeviceDaemonSettings::Outdated,
            };
            let work =
                settings_category_controls(SettingsCategory::Projects, &draft, &context, false)
                    .into_iter()
                    .find(|group| group.title() == "Work")
                    .unwrap();
            let found = laid_out_group(work);
            assert!(
                found.1.iter().any(|(text, _)| text == expected),
                "{:?}",
                found.1
            );
        }
    }

    /// The settings a device's background service goes by are shown as the
    /// device has them, and wait while it takes a change.
    #[test]
    fn a_device_window_shows_and_changes_what_its_daemon_goes_by() {
        let here = SettingsDraft::from_settings(&AppSettings::default());
        let there = SettingsDraft::from_settings(&AppSettings {
            notify_merged_worktrees: true,
            managed_worktree_directory: "../trees".into(),
            work_stale_after_days: 30,
            credit_cagents_in_commits: true,
            send_problems_back: false,
            resume_sessions_after_reboot: true,
            ..AppSettings::default()
        });
        let invalid = HashMap::new();
        let shown = |category, saving, error| {
            let mut context = test_context(&invalid, DictationSettings::default());
            context.device = Some("amd");
            context.daemon_settings = DaemonSettings::Device {
                device: "amd",
                status: DeviceDaemonSettings::Known {
                    draft: &there,
                    saving,
                    error,
                },
            };
            let page = settings_category_controls(category, &here, &context, false);
            let (mut texts, mut controls) = (Vec::new(), Vec::new());
            for group in page {
                texts.extend(laid_out_group(group).1.into_iter().map(|(text, _)| text));
            }
            for group in settings_category_controls(category, &here, &context, false) {
                if let Some(view) = group.view(category.label(), "") {
                    controls.extend(announced_in(view));
                }
            }
            (texts, controls)
        };
        for (category, fields) in [
            (
                SettingsCategory::Notifications,
                vec![SettingsField::NotifyMergedWorktrees],
            ),
            (
                SettingsCategory::General,
                vec![SettingsField::ResumeSessionsAfterReboot],
            ),
            (
                SettingsCategory::Projects,
                vec![
                    SettingsField::CreditCagentsInCommits,
                    SettingsField::SendProblemsBack,
                ],
            ),
        ] {
            for saving in [false, true] {
                let (texts, controls) = shown(category, saving, None);
                assert!(
                    texts.iter().any(|text| text.contains("Saved on amd.")),
                    "{texts:?}"
                );
                assert!(!texts.contains(&chosen_on("amd")), "{texts:?}");
                for field in &fields {
                    assert_eq!(
                        controls
                            .iter()
                            .find(|control| control.name == field.label())
                            .map(|control| control.enabled),
                        Some(!saving),
                        "{}: {controls:#?}",
                        field.label()
                    );
                }
            }
        }
        let failed = Some((SettingsField::SendProblemsBack, "amd is full."));
        let (texts, _) = shown(SettingsCategory::Projects, false, failed);
        assert_eq!(
            texts.iter().filter(|text| *text == "amd is full.").count(),
            1,
            "{texts:?}"
        );
    }

    #[test]
    fn a_device_that_does_not_say_what_it_goes_by_gets_words_instead_of_controls() {
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        for (status, expected, controls) in [
            (DeviceDaemonSettings::Reading, "Reading from amd…", 0),
            (
                DeviceDaemonSettings::Unreached { again: true },
                "Couldn’t reach amd.",
                1,
            ),
            (
                DeviceDaemonSettings::Unreached { again: false },
                "Couldn’t reach amd. This is read again once it’s connected.",
                0,
            ),
            (DeviceDaemonSettings::Outdated, "Chosen on amd", 0),
            (
                DeviceDaemonSettings::Refused("Not from here."),
                "Not from here.",
                0,
            ),
            (
                DeviceDaemonSettings::Unusable,
                "The settings.toml on amd can’t be read. Fix the file on amd.",
                1,
            ),
        ] {
            let settings = DaemonSettings::Device {
                device: "amd",
                status,
            };
            let found = laid_out_group(settings_group(
                "",
                "",
                vec![settings.switch(
                    &draft,
                    SettingsField::SendProblemsBack,
                    "",
                    |draft| draft.send_problems_back,
                    "",
                )],
            ));
            assert!(
                found.1.iter().any(|(text, _)| text == expected),
                "{expected}: {:?}",
                found.1
            );
            // The one control is Try again.
            assert_eq!(found.0.len(), controls, "{expected}");
        }
    }

    /// An agent cut off in a task it was given goes on whether chats are
    /// reopened or not.
    #[test]
    fn reopening_says_which_agents_go_on_and_which_stay_closed() {
        let said = laid_out(SettingsCategory::General, 900.0).1;
        for words in [
            "Tasks from another agent, the command line or a phone go on either way.",
            "Agents in terminals stay closed.",
        ] {
            assert!(
                said.iter().any(|(text, _)| text.contains(words)),
                "{words:?} is not said: {said:?}"
            );
        }
    }

    /// Reporting that a change was saved adds no row: the controls stay where
    /// they were, so a second click on a stepper lands on the same control.
    #[test]
    fn saving_does_not_move_the_settings_under_the_pointer() {
        for width in [400.0, 900.0] {
            let category = SettingsCategory::Appearance;
            let unsaved = laid_out_with(category, width, None, "", None);
            let saving = laid_out_with(category, width, Some(&SettingsFeedback::Pending), "", None);
            let saved = laid_out_with(category, width, Some(&SettingsFeedback::Saved), "", None);
            assert_eq!(
                unsaved.0, saving.0,
                "controls moved while saving at {width}"
            );
            assert_eq!(unsaved.0, saved.0, "controls moved at {width}");
            assert!(
                !unsaved
                    .1
                    .iter()
                    .any(|(text, _)| FIXED_SAVE_REPORTS.contains(&text.as_str())),
                "reserved reports stay hidden at {width}"
            );
            assert!(
                saved.1.iter().any(|(text, _)| text == "Saved"),
                "no save report at {width}"
            );
        }
    }

    /// Settings belongs to no worktree, so it has no inspector toggle to
    /// keep clear of: the narrow page's search field and the save report
    /// run to the page's trailing gutter.
    #[test]
    fn the_search_field_and_save_report_reach_the_trailing_gutter() {
        let right = |bounds: iced::Rectangle| bounds.x + bounds.width;
        let narrow = 400.0;
        let search = laid_out_settings(SettingsCategory::Appearance, narrow)[0];
        assert_eq!(
            right(search),
            narrow - space::M,
            "the search field ends one gutter before the edge: {search:?}"
        );
        for (width, edge) in [(narrow, narrow - space::M), (700.0, 700.0 - space::XL)] {
            let saved = laid_out_with(
                SettingsCategory::Appearance,
                width,
                Some(&SettingsFeedback::Saved),
                "",
                None,
            )
            .1;
            let (_, report) = saved
                .iter()
                .find(|(text, _)| text == "Saved")
                .expect("a save report");
            assert_eq!(
                right(*report),
                edge,
                "the save report ends at the gutter at {width}: {report:?}"
            );
        }
    }

    /// A wide page is titled with its category; a narrow one leaves that to
    /// the category picker above it rather than naming the page twice. A
    /// page whose only group shares its name keeps that group's description,
    /// set once, above its settings.
    #[test]
    fn a_page_names_its_category_once_at_every_width() {
        let category = SettingsCategory::Experimental;
        for (width, titles) in [(900.0, 1), (400.0, 0)] {
            let texts = laid_out(category, width).1;
            let display = texts
                .iter()
                .filter(|(text, bounds)| {
                    text == category.label() && bounds.height == design::LINE_DISPLAY
                })
                .count();
            assert_eq!(display, titles, "page titles at {width}");
            let sections = texts
                .iter()
                .filter(|(text, bounds)| {
                    text == category.label() && bounds.height == design::LINE_TITLE
                })
                .count();
            assert_eq!(sections, 0, "section titled like its page at {width}");
            let description = texts
                .iter()
                .filter(|(text, _)| text.starts_with("These may change"))
                .count();
            assert_eq!(description, 1, "page description at {width}");
        }
    }

    /// What people learned to call a setting still finds it, whatever page it
    /// moved to.
    #[test]
    fn every_earlier_name_finds_its_setting() {
        use settings::{Confirmation, Experiment};
        let mut settings = AppSettings::default();
        settings.set_experiment(Experiment::SidebarCheckouts, true);
        let confirm = SettingsField::Confirm;
        let notifies = SettingsField::Notifications;
        for (earlier, field) in [
            (
                "System notifications",
                notifies(notifications::Field::Enabled),
            ),
            (
                "Successful completion",
                notifies(notifications::Field::Success),
            ),
            (
                "Failure or cancellation",
                notifies(notifications::Field::Failure),
            ),
            ("Waiting for you", notifies(notifications::Field::Waiting)),
            (
                "Review requests",
                notifies(notifications::Field::ReviewRequests),
            ),
            (
                "Notify while focused",
                notifies(notifications::Field::WhileFocused),
            ),
            (
                "Show message previews",
                notifies(notifications::Field::MessagePreviews),
            ),
            (
                "Notify about merged worktrees",
                SettingsField::NotifyMergedWorktrees,
            ),
            ("Account usage", SettingsField::AccountUsageDisplay),
            ("Context usage", SettingsField::ContextUsageDisplay),
            (
                "Providers",
                SettingsField::UseProvider(agent::Provider::Codex),
            ),
            (
                "Managed worktree directory",
                SettingsField::ManagedWorktreeDirectory,
            ),
            ("Default worktree pane", SettingsField::DefaultWorktreePane),
            ("Default channel pane", SettingsField::DefaultChannelPane),
            ("Worktrees in the sidebar", SettingsField::SidebarWorktrees),
            ("Worktree order", SettingsField::WorktreeSort),
            ("Focus follows mouse", SettingsField::FocusFollowsMouse),
            ("Pane focus", SettingsField::FocusFollowsMouse),
            (
                "Credit cagents in agents' commits",
                SettingsField::CreditCagentsInCommits,
            ),
            ("Stale after (days)", SettingsField::WorkStaleAfterDays),
            ("Confirmations", confirm(Confirmation::StopWorkingChat)),
            (
                "Confirm closing a working chat",
                confirm(Confirmation::StopWorkingChat),
            ),
            (
                "Confirm closing active processes",
                confirm(Confirmation::CloseActiveTerminal),
            ),
            (
                "Confirm removing a project",
                confirm(Confirmation::RemoveProject),
            ),
            ("Enter sends a chat message", SettingsField::ChatEnterSends),
            ("Chat send key", SettingsField::ChatEnterSends),
            (
                "Expand tool groups by default",
                SettingsField::ChatExpandToolGroups,
            ),
            (
                "Show inspectors by default",
                SettingsField::InspectorOpenByDefault,
            ),
            ("Inspector width", SettingsField::InspectorWidth),
            ("Work section", SettingsField::InspectorShowWork),
            (
                "Mentioned pull requests",
                SettingsField::ShowMentionedPullRequests,
            ),
            ("Editor font family", SettingsField::EditorFontFamily),
            ("Editor font size", SettingsField::EditorFontSize),
            ("Auto-save", SettingsField::EditorAutoSave),
            ("Auto-close", SettingsField::EditorAutoClose),
            ("Word wrap", SettingsField::EditorWrapLines),
            ("Syntax theme", SettingsField::EditorSyntaxTheme),
            (
                "Hide unchanged diff lines",
                SettingsField::DiffHideUnchanged,
            ),
            ("App theme", SettingsField::AppTheme),
            ("Interface scale", SettingsField::UiScale),
            ("Show the status bar", SettingsField::ShowStatusBar),
            (
                "Show worktree change badges",
                SettingsField::ShowWorktreeChangesIcons,
            ),
            (
                "Worktree changes icons",
                SettingsField::ShowWorktreeChangesIcons,
            ),
            ("New pane width", SettingsField::DefaultColumnFraction),
            ("Workspace layout", SettingsField::DefaultColumnFraction),
            ("Panes side by side", SettingsField::PanesSideBySide),
            ("Pane gap", SettingsField::PaneGap),
            ("Border radius", SettingsField::PaneCornerRadius),
            ("Pane border", SettingsField::PaneOutlineWidth),
            ("Font family", SettingsField::TerminalFontFamily),
            (
                "Installed monospace fonts",
                SettingsField::TerminalFontFamily,
            ),
            ("Inner padding", SettingsField::TerminalPadding),
            ("Scroll size", SettingsField::TerminalScrollSpeed),
            ("Lines per wheel step", SettingsField::TerminalScrollSpeed),
            (
                "Minimum text contrast",
                SettingsField::TerminalMinimumContrast,
            ),
            (
                "Confirm multiline paste",
                SettingsField::ConfirmMultilinePaste,
            ),
            ("Scrollback (MiB)", SettingsField::TerminalScrollbackMib),
            (
                "Relaunch unresumable agents on upgrade",
                SettingsField::RelaunchAgentsOnUpgrade,
            ),
            ("Unresumable agents", SettingsField::RelaunchAgentsOnUpgrade),
            (
                "Resume sessions when this computer starts",
                SettingsField::ResumeSessionsAfterReboot,
            ),
            ("Automatic checks", SettingsField::CheckForUpdates),
            #[cfg(target_os = "linux")]
            ("Browser search URL", SettingsField::BrowserSearchEngine),
            ("System default gesture", SettingsField::LinkOpenGesture),
            #[cfg(target_os = "linux")]
            ("Link handling", SettingsField::LinkOpenDestination),
            ("Native chat", SettingsField::ChatEnterSends),
        ] {
            let found = announced_from(
                &settings,
                SettingsCategory::About,
                earlier,
                DictationSettings::default(),
            );
            assert!(
                found
                    .iter()
                    .any(|control| control.name.contains(field.label())),
                "{earlier:?} no longer finds {:?}",
                field.label()
            );
        }
    }

    /// "Closing & restarting" was "General" and held more. The old name still
    /// finds all it held, wherever it is now.
    #[test]
    fn general_finds_every_setting_it_held() {
        use settings::Confirmation;
        let held = Confirmation::ALL
            .map(|kind| SettingsField::Confirm(kind).label())
            .into_iter()
            .chain([
                SettingsField::ResumeSessionsAfterReboot.label(),
                SettingsField::RelaunchAgentsOnUpgrade.label(),
                "Reset all settings",
            ]);
        for query in ["General", "general"] {
            let found = announced(
                SettingsCategory::Appearance,
                query,
                DictationSettings::default(),
            );
            for label in held.clone() {
                assert!(
                    found.iter().any(|control| control.name.contains(label)),
                    "{query:?} no longer finds {label:?}: {found:#?}"
                );
            }
        }
    }

    /// About ends with the reset, below everything it would undo.
    #[test]
    fn the_reset_ends_about() {
        let about = announced(SettingsCategory::About, "", DictationSettings::default());
        let last = about.last().expect("About has controls");
        assert_eq!(last.name, "Reset all settings");
    }

    /// A reset in a device's window leaves trust alone on both computers, and
    /// says so by the device's name.
    #[test]
    fn the_reset_says_what_it_leaves_of_trust() {
        let says = |device, expected: &str| {
            laid_out_with(SettingsCategory::About, 700.0, None, "", device)
                .1
                .iter()
                .any(|(text, _)| text.contains(expected))
        };
        let again = "Chats trust your projects again.";
        let stays =
            "What is saved on amd stays, and so does which projects chats trust on this computer.";
        assert!(says(None, again) && !says(None, stays));
        assert!(says(Some("amd"), stays) && !says(Some("amd"), again));

        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let invalid = HashMap::new();
        let mut context = test_context(&invalid, DictationSettings::default());
        context.device = Some("amd");
        context.trust_unreadable = true;
        let reset = settings_category_controls(SettingsCategory::About, &draft, &context, false)
            .pop()
            .unwrap();
        let unreadable = format!(
            "Your chats, channels and accounts stay. {}",
            reset_trust_detail("amd", true)
        );
        let found = laid_out_group(reset).1;
        assert!(
            found.iter().any(|(text, _)| text.contains(&unreadable)),
            "{found:?}"
        );
    }

    /// Every control of a setting is on the page its category names, so a
    /// refused value is marked beside the page that holds it.
    #[test]
    fn each_setting_is_on_the_page_its_category_names() {
        let settings = AppSettings::default();
        for field in [
            SettingsField::ContextUsageDisplay,
            SettingsField::ShowResetCountdown,
            SettingsField::NotifyMergedWorktrees,
            SettingsField::FocusFollowsMouse,
            SettingsField::WorkStaleAfterDays,
            SettingsField::ManagedWorktreeDirectory,
            #[cfg(target_os = "linux")]
            SettingsField::DeleteFinishedWorktrees,
            SettingsField::CreditCagentsInCommits,
            SettingsField::WorktreeSort,
            SettingsField::ResumeSessionsAfterReboot,
            SettingsField::RelaunchAgentsOnUpgrade,
            SettingsField::PanesSideBySide,
            SettingsField::PaneGap,
            SettingsField::PaneCornerRadius,
            SettingsField::PaneOutlineWidth,
            SettingsField::PaneHighlightActive,
            SettingsField::TerminalKeepsShellKeys,
        ] {
            let page = announced_from(
                &settings,
                field.category(),
                "",
                DictationSettings::default(),
            );
            assert!(
                page.iter()
                    .any(|control| control.name.contains(field.label())),
                "{field:?} is not on {:?}",
                field.category()
            );
        }
    }

    /// Only Antigravity's open chats stay where they are when an account runs
    /// out, so only its row says so.
    #[test]
    fn only_an_agent_whose_open_chats_stay_put_says_so() {
        for provider in agent::Provider::ALL {
            let found = laid_out_group(settings_group(
                "",
                "",
                vec![default_account_choice(provider, &[])],
            ));
            let says = |words: &str| found.1.iter().any(|(text, _)| text.contains(words));
            let stays = provider == agent::Provider::Antigravity;
            assert_eq!(says("Open chats keep their account"), stays);
        }
    }

    /// The choices speak for themselves, so the page says only that work moves
    /// on from a chosen account, and where to keep it on one, once there is
    /// another. A search
    /// for what it no longer says still finds each row.
    #[test]
    fn default_accounts_say_only_what_the_choices_cannot() {
        let settings = AppSettings::default();
        let draft = SettingsDraft::from_settings(&settings);
        let invalid = HashMap::new();
        let mut context = test_context(&invalid, DictationSettings::default());
        let choices = |count: usize| {
            (0..count)
                .map(|index| DefaultChoice {
                    id: account::Account::system(agent::Provider::Claude).id(),
                    label: format!("Account {index}"),
                    standing: None,
                    selected: false,
                })
                .collect::<Vec<_>>()
        };
        let shown = |context: &SettingsContext<'_>, query: &str| {
            settings_category_controls(SettingsCategory::Accounts, &draft, context, false)
                .into_iter()
                .filter_map(|group| group.view("Accounts", query))
                .count()
        };
        let detail = |context: &SettingsContext<'_>| {
            settings_category_controls(SettingsCategory::Accounts, &draft, context, false)
                .into_iter()
                .find(|group| group.title() == "New chats use")
                .map(|mut group| group.untitled())
                .unwrap()
        };
        context.accounts = vec![(agent::Provider::Claude, choices(1))];
        assert_eq!(detail(&context), "");
        context.accounts = vec![(agent::Provider::Claude, choices(2))];
        assert_eq!(
            detail(&context),
            "When the account you choose runs out, work moves to another. To prevent that, choose “Use for … only” in a project’s Accounts."
        );
        for query in [
            "automatic",
            "project account",
            "all accounts",
            "sign in",
            "compare",
            "offered",
        ] {
            assert!(shown(&context, query) > 0, "{query:?} finds nothing");
        }
    }

    /// A saved value the menus and steppers don't offer is shown as it is.
    #[test]
    fn values_saved_by_an_earlier_version_are_shown_as_they_are() {
        use iced::advanced::{Layout, layout, widget::Tree};
        let (settings, _) = super::super::form::tests::settings_from_0_2_19();
        let draft = SettingsDraft::from_settings(&settings);
        let invalid = HashMap::new();
        let context = test_context(&invalid, DictationSettings::default());
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        for (category, shown) in [
            (
                SettingsCategory::Appearance,
                vec!["55% of the window", "Nord"],
            ),
            (
                SettingsCategory::Terminal,
                vec!["Fira Code", "15.5 px", "140%", "5 px", "110%"],
            ),
            (SettingsCategory::Editor, vec!["Iosevka", "13.5 px"]),
            (SettingsCategory::Inspector, vec!["405 px"]),
        ] {
            let mut element = settings_layout(category, &draft, "", &context, 900.0);
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(900.0, 4000.0)),
            );
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                iced::advanced::mouse::Cursor::Unavailable,
            );
            let texts: Vec<String> = nodes
                .root()
                .iter()
                .chain(nodes.children())
                .flat_map(|node| {
                    let node = node.node();
                    [node.label(), node.value()].map(|text| text.map(str::to_owned))
                })
                .flatten()
                .collect();
            for value in shown {
                assert!(
                    texts.iter().any(|text| text == value),
                    "{category:?} doesn't show {value:?}: {texts:#?}"
                );
            }
        }
    }

    #[test]
    fn a_step_is_written_the_way_the_settings_file_spells_it() {
        for (value, written) in [
            (6.0, "6"),
            (10.0, "10"),
            (0.0, "0"),
            (1.05, "1.05"),
            (1.0 / 3.0, "0.333"),
            (1.286, "1.286"),
        ] {
            assert_eq!(step_value(value), written);
        }
    }

    #[test]
    fn category_rows_span_the_search_field_and_share_its_text_column() {
        let found = laid_out_settings(SettingsCategory::Appearance, 900.0);
        let search = found[0];
        assert_eq!(search.x, design::list::GUTTER);
        let rows: Vec<_> = found
            .iter()
            .skip(1)
            .take(SettingsCategory::listed().count())
            .collect();
        assert_eq!(rows.len(), SettingsCategory::listed().count());
        for row in rows {
            assert_eq!(row.x, search.x, "{row:?} against {search:?}");
            assert_eq!(row.width, search.width, "{row:?} against {search:?}");
            assert_eq!(row.height, design::ROW_HEIGHT);
        }
        assert_eq!(
            search.x + search.width,
            RAIL_WIDTH - design::list::GUTTER,
            "the field and the rows end one gutter before the rail's edge"
        );
    }

    #[test]
    fn every_control_stays_inside_the_pane_at_every_width() {
        for category in SettingsCategory::ALL {
            for width in [320.0, 480.0, 560.0, 720.0, 1200.0] {
                for bounds in laid_out_settings(category, width) {
                    assert!(
                        bounds.x >= 0.0 && bounds.x + bounds.width <= width + 0.5,
                        "{category:?} at {width}: control {bounds:?} leaves the pane",
                    );
                }
            }
        }
    }

    // Spelled from the Linux table.

    /// The inspector default's description holds whether it is on or off,
    /// and names the chord bound to showing or hiding every inspector as
    /// the draft has it, or none while nothing valid is bound.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_inspector_default_names_the_bulk_toggles_chord_as_drafted() {
        let mut draft = SettingsDraft::from_settings(&AppSettings::default());
        let detail = inspector_default_detail(&draft);
        assert!(detail.starts_with("Panes where you changed it stay as they are."));
        assert!(
            detail.contains("Alt+Shift+I shows or hides all, new ones too."),
            "{detail}"
        );

        draft.set(
            SettingsField::ShortcutToggleAllInspectors,
            "Hyper+Nope, Ctrl+Alt+J".into(),
        );
        assert!(inspector_default_detail(&draft).contains("Ctrl+Alt+J shows"));

        draft.set(SettingsField::ShortcutToggleAllInspectors, String::new());
        let detail = inspector_default_detail(&draft);
        assert!(
            detail.contains("The button in the window’s header shows or hides all, new ones too."),
            "{detail}"
        );
    }

    #[test]
    fn an_experiments_shortcut_is_listed_only_while_the_experiment_is_on() {
        let mut draft = SettingsDraft::from_settings(&AppSettings::default());
        let invalid = HashMap::new();
        let listed = |draft: &SettingsDraft| {
            all_shortcuts(draft, &invalid)
                .into_iter()
                .filter_map(|group| group.view("Keyboard", "Enter or leave the workspace"))
                .count()
        };
        assert_eq!(listed(&draft), 0);
        draft.set(
            SettingsField::Experiment(settings::Experiment::WorkspaceView),
            "true".into(),
        );
        assert_eq!(listed(&draft), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn key_filter_includes_fixed_rows_and_all_matching_registered_actions() {
        let mut draft = SettingsDraft::from_settings(&AppSettings::default());
        draft.set(SettingsField::ShortcutRenamePane, "Ctrl+Tab".into());
        draft.set(SettingsField::ShortcutChatModel, "Ctrl+Tab".into());
        let invalid = HashMap::new();
        let groups = all_shortcuts(&draft, &invalid);
        let matches = groups
            .into_iter()
            .filter_map(|group| group.view("Keyboard", "Ctrl+Tab"))
            .count();
        assert_eq!(
            matches, 3,
            "the pane action, chat action and fixed navigation row all match"
        );
        assert_eq!(
            all_shortcuts(&draft, &invalid)
                .into_iter()
                .filter_map(|group| group.view("Keyboard", "Ctrl+="))
                .count(),
            1
        );
        draft.set(SettingsField::ShortcutRenamePane, "Control + F8".into());
        draft.set(SettingsField::ShortcutChatModel, "F8 + Control".into());
        assert_eq!(
            all_shortcuts(&draft, &invalid)
                .into_iter()
                .filter_map(|group| group.view("Keyboard", "Ctrl+F8"))
                .count(),
            2,
            "pressed keys find accepted aliases and modifier order"
        );

        // A pressed key can match both numeric and symbol bindings.
        draft.set(SettingsField::ShortcutRenamePane, "Ctrl+Shift+1".into());
        draft.set(SettingsField::ShortcutChatModel, "Ctrl+Shift+!".into());
        let press = |value: &str, modified: &str, code, modifiers| keyboard::Event::KeyPressed {
            key: keyboard::Key::Character(value.into()),
            modified_key: keyboard::Key::Character(modified.into()),
            physical_key: keyboard::key::Physical::Code(code),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        };
        // Native iced-winit events carry key_without_modifiers separately
        // from the logical key after Shift.
        let shifted = press(
            "1",
            "!",
            keyboard::key::Code::Digit1,
            keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT,
        );
        assert_eq!(
            shortcuts_of(&draft, &invalid, &shifted)
                .into_iter()
                .filter_map(|group| group.view("Keyboard", ""))
                .count(),
            2,
            "both numeric/symbol action groups are visible"
        );
        for chord in ["Ctrl+Shift+1", "Ctrl+Shift+!"] {
            assert!(shortcut_matches_pressed_key(chord, Some(&shifted)));
        }
        let numpad = press(
            "1",
            "1",
            keyboard::key::Code::Numpad1,
            keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT,
        );
        assert_eq!(
            shortcuts_of(&draft, &invalid, &numpad).len(),
            0,
            "a numpad digit matches neither the number-row nor symbol binding"
        );
        // This covers a source-admitted logical-zero event, not a claim about
        // the default native keypad layout. XKB may instead emit unmodified
        // Insert with modified_key 0, which the actual zoom handler rejects.
        let keypad_reset = press(
            "0",
            "0",
            keyboard::key::Code::Numpad0,
            keyboard::Modifiers::CTRL,
        );
        assert_eq!(
            interaction::font_zoom_chord(
                &keyboard::Key::Character("0".into()),
                keyboard::key::Physical::Code(keyboard::key::Code::Numpad0),
                keyboard::Modifiers::CTRL,
            ),
            Some(0),
            "the actual native handler accepts this logical keypad zero"
        );
        assert!(
            !shortcut_matches_pressed_key("Ctrl+0", Some(&keypad_reset)),
            "configurable digit bindings still require the number row"
        );
        let fixed_matches: Vec<_> = settings::FIXED_SHORTCUTS
            .iter()
            .filter(|fixed| fixed_shortcut_matches_pressed_key(fixed, Some(&keypad_reset)))
            .map(|fixed| fixed.label)
            .collect();
        assert_eq!(fixed_matches, ["Reset font size"]);
        assert_eq!(
            shortcuts_of(&draft, &invalid, &keypad_reset).len(),
            1,
            "the pressed keypad filter renders the actual fixed reset row"
        );

        let non_latin = press(
            "à",
            "à",
            keyboard::key::Code::Digit0,
            keyboard::Modifiers::CTRL,
        );
        assert!(shortcut_matches_pressed_key("Ctrl+0", Some(&non_latin)));
        assert_eq!(
            shortcuts_of(&draft, &invalid, &non_latin).len(),
            1,
            "fixed Reset font size remains visible"
        );
    }

    #[test]
    fn about_shows_browser_frames_diagnostic_only_when_reported() {
        use iced::advanced::{Layout, layout, mouse, widget::Tree};

        let render_labels = |query: &str, browser_frames: Option<&str>| -> Vec<String> {
            let renderer = ui_controls::accessibility_probe::headless_renderer();
            let draft = SettingsDraft::from_settings(&AppSettings::default());
            let invalid = HashMap::new();
            let mut context = test_context(&invalid, DictationSettings::default());
            context.browser_frames = browser_frames.map(Cow::Borrowed);
            let mut element =
                settings_layout(SettingsCategory::About, &draft, query, &context, 900.0);
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(900.0, 4000.0)),
            );
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            nodes
                .root()
                .iter()
                .chain(nodes.children())
                .filter_map(|node| node.node().label().map(ToOwned::to_owned))
                .collect()
        };

        let without = render_labels("", None);
        assert!(
            !without.iter().any(|label| label.contains("Browser frames")),
            "{without:#?}"
        );

        let diagnostic = "software (Chromium drew no frame on the GPU)";
        let with = render_labels("", Some(diagnostic));
        assert!(
            with.iter().any(|label| label.contains("Browser frames")),
            "{with:#?}"
        );
        assert!(
            with.iter().any(|label| label.contains(diagnostic)),
            "{with:#?}"
        );

        let searched = render_labels("software", Some(diagnostic));
        assert!(
            searched.iter().any(|label| label.contains(diagnostic)),
            "{searched:#?}"
        );
    }

    #[test]
    fn native_chat_settings_expose_composer_status_bar_multi_select_and_search() {
        let controls = announced(
            SettingsCategory::NativeChat,
            "",
            DictationSettings::default(),
        );
        let picker = controls
            .iter()
            .find(|control| {
                control.name == "Under the message box" && control.description.is_some()
            })
            .unwrap_or_else(|| panic!("no Under the message box picker in {controls:#?}"));
        assert!(picker.enabled);
        assert_eq!(
            picker.description.as_deref(),
            Some("4 chosen: Account, Model, Permissions and 1 more")
        );

        for query in ["composer status bar", "dollars", "Schedule", "branch"] {
            let searched = announced(
                SettingsCategory::General,
                query,
                DictationSettings::default(),
            );
            assert!(
                searched.iter().any(|control| {
                    control.name == "Under the message box"
                        && control.description.is_some()
                        && control.enabled
                }),
                "{query:?} should match Under the message box: {searched:#?}"
            );
        }
    }

    #[test]
    fn dictation_remove_requires_inline_confirmation() {
        let v2 = "parakeet-tdt-0.6b-v2";
        let installed = [v2];
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let invalid = HashMap::new();
        let make_page = |confirm_remove| {
            let context = test_context(
                &invalid,
                DictationSettings {
                    available: true,
                    installed: &installed,
                    downloading: None,
                    problem: None,
                    failed: &[],
                    confirm_remove,
                },
            );
            settings_layout(SettingsCategory::NativeChat, &draft, "", &context, 900.0)
        };

        // First click asks for confirmation instead of immediately removing.
        let actions = click_labeled(&mut make_page(None), "Remove Parakeet TDT 0.6B v2");
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, Action::AskRemoveDictationModel(id) if *id == v2)),
            "{actions:?}"
        );
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, Action::RemoveDictationModel(_))),
            "first click must not immediately delete the model: {actions:?}"
        );

        // Confirmation bar offers Cancel and destructive Remove.
        let confirming = announced_in(make_page(Some(v2)));
        assert!(find(&confirming, "Cancel").enabled);
        assert!(find(&confirming, "Confirm removing Parakeet TDT 0.6B v2").enabled);

        let cancel = click_labeled(&mut make_page(Some(v2)), "Cancel");
        assert!(
            cancel
                .iter()
                .any(|action| matches!(action, Action::CancelRemoveDictationModel)),
            "{cancel:?}"
        );

        let remove = click_labeled(
            &mut make_page(Some(v2)),
            "Confirm removing Parakeet TDT 0.6B v2",
        );
        assert!(
            remove
                .iter()
                .any(|action| matches!(action, Action::RemoveDictationModel(id) if *id == v2)),
            "{remove:?}"
        );
    }

    #[test]
    fn stepper_and_font_picker_match_dense_row_silhouette() {
        use iced::advanced::{layout, widget::Tree};
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let invalid = HashMap::new();

        let mut stepper: Element<'_, Action> = stepper_control(
            "Font size",
            SettingsField::TerminalFontSize,
            14.0,
            StepBounds {
                min: 8.0,
                max: 40.0,
                step: 1.0,
            },
            None,
            pixels,
        );
        let mut tree = Tree::new(stepper.as_widget());
        let node = stepper.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(400.0, 200.0)),
        );
        assert_eq!(node.size().height, design::DENSE_ROW_HEIGHT);

        let picker = FontPicker::default();
        let installed = vec!["Fira Code".to_owned()];
        let mut font_row = settings_group(
            "Text",
            "",
            vec![font_picker::font_setting_with_families(
                "Fira Code",
                font_picker::TERMINAL_FONT_UNSET,
                SettingsField::TerminalFontFamily,
                &invalid,
                &picker,
                &installed,
            )],
        )
        .view("Terminal", "")
        .unwrap();
        let mut tree = Tree::new(font_row.as_widget());
        let node = font_row.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(640.0, 200.0)),
        );
        let a11y = font_row.as_widget().a11y_nodes(
            iced::advanced::Layout::new(&node),
            &tree,
            iced::advanced::mouse::Cursor::Unavailable,
        );
        let nodes: Vec<_> = a11y.root().iter().chain(a11y.children()).collect();
        let combo = nodes
            .iter()
            .find(|n| {
                n.node().label() == Some("Font")
                    && n.node().role()
                        == ui_controls::accessibility_probe::iced_accessibility::accesskit::Role::EditableComboBox
            })
            .unwrap()
            .node()
            .bounds()
            .unwrap();
        let chevron = nodes
            .iter()
            .find(|n| n.node().label() == Some("Choose Font"))
            .unwrap()
            .node()
            .bounds()
            .unwrap();
        // The chevron sits inside the input frame, not beside it.
        assert!(
            chevron.x0 >= combo.x0 && chevron.x1 <= combo.x1,
            "{combo:?} vs {chevron:?}"
        );
        assert!(
            chevron.y0 >= combo.y0 && chevron.y1 <= combo.y1,
            "{combo:?} vs {chevron:?}"
        );
        assert!(((combo.y1 - combo.y0) as f32 - design::DENSE_ROW_HEIGHT).abs() < 1.0);
    }

    #[test]
    fn settings_feedback_error_renders_verbatim_without_redundant_prefix() {
        use iced::advanced::{Layout, layout, mouse, widget::Tree};
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let invalid = HashMap::new();
        let message = "Couldn't save your settings. Change the setting again to retry.";
        let feedback = SettingsFeedback::Error(message.to_owned());
        let mut context = test_context(&invalid, DictationSettings::default());
        context.feedback = Some(&feedback);
        let mut element = settings_layout(SettingsCategory::General, &draft, "", &context, 900.0);
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(900.0, 2000.0)),
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let labels: Vec<String> = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .filter_map(|node| node.node().label().map(ToOwned::to_owned))
            .collect();
        assert!(
            labels.iter().any(|label| label == message),
            "expected verbatim plain message in rendered labels: {labels:#?}"
        );
        assert!(
            !labels
                .iter()
                .any(|label| label.contains("Settings could not be saved:")),
            "must not double-prefix SettingsFeedback::Error: {labels:#?}"
        );
    }

    /// The names of the controls that have the keyboard on `page`, after it
    /// was given to `focus`.
    fn keyboard_after(
        tree: &mut iced::advanced::widget::Tree,
        page: &mut Element<'_, Action>,
        focus: Option<widget::Id>,
    ) -> Vec<Option<widget::Id>> {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, operation},
        };
        struct Focused(Vec<Option<widget::Id>>);
        impl Operation for Focused {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                _: iced::Rectangle,
                state: &mut dyn operation::Focusable,
            ) {
                if state.is_focused() {
                    self.0.push(id.cloned());
                }
            }
        }
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        tree.diff(page.as_widget_mut());
        let node = page.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(900.0, 4000.0)),
        );
        if let Some(focus) = focus {
            let mut focus = operation::focusable::focus::<()>(focus);
            page.as_widget_mut()
                .operate(tree, Layout::new(&node), &renderer, &mut focus);
        }
        let mut focused = Focused(Vec::new());
        page.as_widget_mut()
            .operate(tree, Layout::new(&node), &renderer, &mut focused);
        focused.0
    }

    /// Reset has nothing to do once it is pressed, and a key's button goes
    /// with its key: the keyboard goes on from the row's + button.
    #[test]
    fn a_shortcut_that_is_reset_or_removed_keeps_the_keyboard_in_its_row() {
        let field = SettingsField::ShortcutRenamePane;
        let default = AppSettings::default();
        assert_eq!(default.keyboard_shortcuts.rename_pane.len(), 1);
        let mut changed = default.clone();
        changed.keyboard_shortcuts.rename_pane = vec!["Ctrl+Alt+F9".into()];
        let changed = SettingsDraft::from_settings(&changed);
        let default = SettingsDraft::from_settings(&default);
        let invalid = HashMap::new();
        let context = test_context(&invalid, DictationSettings::default());
        let page = |draft| settings_layout(SettingsCategory::Keyboard, draft, "", &context, 900.0);

        let mut before = page(&changed);
        let mut tree = iced::advanced::widget::Tree::new(before.as_widget());
        let reset = reset_shortcut_button(field);
        assert_eq!(
            keyboard_after(&mut tree, &mut before, Some(reset.clone())),
            [Some(reset)]
        );
        assert_eq!(
            keyboard_after(&mut tree, &mut page(&default), None),
            [Some(add_shortcut_button(field))]
        );
    }

    /// A project that is answered for leaves the rows with both answers for
    /// the picker, which the keyboard goes on from once no row is left, on
    /// either computer.
    #[test]
    fn the_last_project_answered_for_hands_the_keyboard_to_the_picker() {
        use iced::advanced::widget::operation::focusable;
        let projects = |answers: [Option<bool>; 2]| {
            ["kept", "new"]
                .into_iter()
                .zip(answers)
                .map(|(name, trusted)| ProjectAnswer {
                    project: format!("/work/{name}"),
                    name: name.into(),
                    trusted,
                    off_with: None,
                })
                .collect::<Vec<_>>()
        };
        static CLOSED: std::sync::LazyLock<ui_controls::MultiSelectState<String>> =
            std::sync::LazyLock::new(ui_controls::MultiSelectState::default);
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let here = |answers| {
            settings_group(
                "Trust",
                "",
                Trust::Here(projects(answers)).settings(&draft, &CLOSED),
            )
            .view("Projects", "")
            .unwrap()
        };
        let there = |answers| {
            device_trust(DeviceAnswers::Known {
                automatic: true,
                projects: projects(answers),
                saving: false,
                automatic_error: None,
                projects_error: None,
            })
            .view("Projects", "")
            .unwrap()
        };
        let picker = ui_controls::multi_select::trigger_id("settings.trusted_projects");
        for page in [
            &here as &dyn Fn([Option<bool>; 2]) -> Element<'static, Action>,
            &there,
        ] {
            // The picker is there already, or the answer brings it.
            for before in [[Some(true), None], [None, None]] {
                let mut shown = page(before);
                let mut tree = iced::advanced::widget::Tree::new(shown.as_widget());
                // Its first button, which has no Id of its own.
                let renderer = ui_controls::accessibility_probe::headless_renderer();
                let node = shown.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &iced::advanced::layout::Limits::new(
                        iced::Size::ZERO,
                        iced::Size::new(900.0, 4000.0),
                    ),
                );
                // The master switch and the picker come first.
                let stops = if before[0].is_some() { 3 } else { 2 };
                for _ in 0..stops {
                    let mut next: Box<dyn iced::advanced::widget::Operation> =
                        Box::new(focusable::focus_next::<()>());
                    loop {
                        shown.as_widget_mut().operate(
                            &mut tree,
                            iced::advanced::Layout::new(&node),
                            &renderer,
                            next.as_mut(),
                        );
                        match next.finish() {
                            iced::advanced::widget::operation::Outcome::Chain(then) => next = then,
                            _ => break,
                        }
                    }
                }
                let on = keyboard_after(&mut tree, &mut shown, None);
                assert_eq!(on.len(), 1);
                assert_ne!(on, [Some(picker.clone())], "on Trust");
                assert_eq!(
                    keyboard_after(&mut tree, &mut page([Some(true), Some(true)]), None),
                    [Some(picker.clone())],
                    "{before:?}"
                );
            }
        }
    }

    /// What `page` says to a screen reader by itself, drawn over what `tree`
    /// had before, and once what changed has stayed.
    fn said(
        tree: &mut iced::advanced::widget::Tree,
        page: &mut Element<'_, Action>,
    ) -> Vec<String> {
        use iced::advanced::{Layout, Shell, clipboard, layout, mouse};
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let size = iced::Size::new(900.0, 4000.0);
        tree.diff(page.as_widget_mut());
        let node = page.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, size),
        );
        let now = std::time::Instant::now();
        for frame in [now, now + std::time::Duration::from_secs(1)] {
            page.as_widget_mut().update(
                tree,
                &iced::Event::Window(iced::window::Event::RedrawRequested(frame)),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
                &iced::Rectangle::with_size(size),
            );
        }
        let nodes =
            page.as_widget()
                .a11y_nodes(Layout::new(&node), tree, mouse::Cursor::Unavailable);
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .map(|node| node.node())
            .filter(|node| node.live().is_some())
            .filter_map(|node| node.label().map(ToOwned::to_owned))
            .collect()
    }

    /// A number's value is said as it changes, not as its page opens. Its
    /// buttons keep the keyboard: Reset hands it on as it goes, and a step
    /// that reaches the end leaves it where it was.
    #[test]
    fn a_stepped_number_is_said_and_keeps_the_keyboard() {
        let field = SettingsField::TerminalFontSize;
        let invalid = HashMap::new();
        let context = test_context(&invalid, DictationSettings::default());
        let drafts = ["9", "8", "14"].map(|size| SettingsDraft {
            terminal_font_size: size.to_owned(),
            ..SettingsDraft::from_settings(&AppSettings::default())
        });
        let [small, smallest, default] = &drafts;
        let page = |draft| settings_layout(SettingsCategory::Terminal, draft, "", &context, 900.0);
        let mut tree = iced::advanced::widget::Tree::new(page(small).as_widget());
        let mut after = |draft, focus: Option<&str>| {
            let mut page = page(draft);
            let heard = said(&mut tree, &mut page);
            let focus = focus.map(|part| stepper_button(field, part));
            (heard, keyboard_after(&mut tree, &mut page, focus))
        };
        let label = field.label();
        let decrease = || vec![Some(stepper_button(field, "decrease"))];
        assert_eq!(after(small, Some("decrease")), (Vec::new(), decrease()));
        assert_eq!(
            after(smallest, None),
            (vec![format!("{label}, 8 px")], decrease())
        );
        assert_eq!(
            after(smallest, Some("reset")).1,
            [Some(stepper_button(field, "reset"))]
        );
        assert_eq!(
            after(default, None),
            (vec![format!("{label}, 14 px")], decrease())
        );
    }

    /// The arrow keys walk the pages in the rail, as in the app's other lists.
    #[test]
    fn the_arrow_keys_walk_the_settings_pages() {
        use iced::advanced::{Layout, Shell, clipboard, layout, mouse, widget::Tree};
        use iced::keyboard::{self, key::Named};
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let invalid = HashMap::new();
        let context = test_context(&invalid, DictationSettings::default());
        let pages: Vec<_> = SettingsCategory::listed().collect();
        let mut page = settings_layout(pages[0], &draft, "", &context, 900.0);
        let mut tree = Tree::new(page.as_widget());
        keyboard_after(&mut tree, &mut page, Some(category_row(pages[0])));
        for (key, reached) in [
            (Named::ArrowDown, pages[1]),
            (Named::End, pages[pages.len() - 1]),
            (Named::ArrowUp, pages[pages.len() - 2]),
            (Named::Home, pages[0]),
        ] {
            let bounds = iced::Rectangle::with_size(iced::Size::new(900.0, 700.0));
            let node = page.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, bounds.size()),
            );
            page.as_widget_mut().update(
                &mut tree,
                &iced::Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(key),
                    modified_key: keyboard::Key::Named(key),
                    physical_key: keyboard::key::Physical::Unidentified(
                        keyboard::key::NativeCode::Unidentified,
                    ),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    text: None,
                    repeat: false,
                }),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
                &bounds,
            );
            assert_eq!(
                keyboard_after(&mut tree, &mut page, None),
                [Some(category_row(reached))],
                "{key:?}"
            );
        }
    }

    /// A model says its languages and where it stands, and the start and end
    /// of its download, cancelled or not, but not each megabyte of it.
    #[test]
    fn a_dictation_model_says_where_it_stands() {
        const MODEL: &str = "parakeet-tdt-0.6b-v3";
        const NAME: &str = "Parakeet TDT 0.6B v3";
        const OTHER: &str = "parakeet-tdt-0.6b-v2";
        const OTHER_NAME: &str = "Parakeet TDT 0.6B v2";
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let invalid = HashMap::new();
        let dictation = |installed, downloading| DictationSettings {
            available: true,
            installed,
            downloading,
            problem: None,
            failed: &[],
            confirm_remove: None,
        };
        let without = || vec![format!("{NAME} isn’t downloaded")];
        let page = |dictation| {
            let context = test_context(&invalid, dictation);
            settings_layout(SettingsCategory::NativeChat, &draft, "", &context, 900.0)
        };
        let mut tree = iced::advanced::widget::Tree::new(page(dictation(&[], None)).as_widget());
        let started = format!("Downloading {NAME}");
        for (state, heard) in [
            (dictation(&[], None), vec![]),
            (
                dictation(&[], Some((MODEL, 10, 100))),
                vec![started.clone()],
            ),
            (
                dictation(&[], Some((MODEL, 90, 100))),
                vec![started.clone()],
            ),
            // Cancelled.
            (dictation(&[], None), without()),
            (dictation(&[], Some((MODEL, 10, 100))), vec![started]),
            (
                dictation(&[MODEL], None),
                vec![format!("{NAME} is downloaded")],
            ),
            // Removed.
            (dictation(&[], None), without()),
        ] {
            assert_eq!(said(&mut tree, &mut page(state)), heard);
        }

        // Why one failed is said beneath the models. Neither that nor another
        // try, of it or of the other model, makes a model speak that nothing
        // happened to.
        let failing = |downloading, problem, failed| DictationSettings {
            available: true,
            installed: &[],
            downloading,
            problem,
            failed,
            confirm_remove: None,
        };
        let why = Some("The speech model did not download: no network.");
        let mut tree = iced::advanced::widget::Tree::new(page(dictation(&[], None)).as_widget());
        for (state, heard) in [
            (
                failing(Some((MODEL, 10, 100)), None, &[]),
                vec![format!("Downloading {NAME}")],
            ),
            (failing(None, why, &[MODEL]), vec![]),
            (
                failing(Some((MODEL, 10, 100)), None, &[]),
                vec![format!("Downloading {NAME}")],
            ),
            (failing(None, why, &[MODEL]), vec![]),
            (
                failing(Some((OTHER, 10, 100)), None, &[MODEL]),
                vec![format!("Downloading {OTHER_NAME}")],
            ),
            (failing(None, why, &[MODEL, OTHER]), vec![]),
        ] {
            let mut words = said(&mut tree, &mut page(state));
            words.retain(|words| words.contains("Parakeet"));
            assert_eq!(words, heard);
        }

        let described = |downloading| {
            let controls = announced(
                SettingsCategory::NativeChat,
                "",
                dictation(&[], downloading),
            );
            // The text in the button has its name, but no description.
            controls
                .into_iter()
                .filter(|control| control.name == NAME)
                .find_map(|control| control.description)
                .expect("the model's button")
        };
        assert!(described(None).ends_with(" MB to download"));
        assert!(described(Some((MODEL, 10, 100))).ends_with(". Downloading"));
    }

    /// About says where updates stand as it opens. Checking for them leaves
    /// the keyboard on its button, so the answer is said too, unless a notice
    /// says it.
    #[test]
    fn the_answer_to_an_update_check_is_said() {
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let invalid = HashMap::new();
        let page = |status: &str, failed, noticed| {
            let mut context = test_context(&invalid, DictationSettings::default());
            context.updates.status = status.to_owned();
            context.updates.failed = failed;
            context.updates.noticed = noticed;
            settings_layout(SettingsCategory::About, &draft, "", &context, 900.0)
        };
        let mut tree =
            iced::advanced::widget::Tree::new(page("Not checked yet", false, false).as_widget());
        for (status, failed, noticed) in [
            ("Not checked yet", false, false),
            ("cagents is up to date", false, false),
            ("Could not check for updates", true, false),
            ("Could not check for updates", true, true),
        ] {
            let heard: &[&str] = if noticed { &[] } else { &[status] };
            assert_eq!(
                said(&mut tree, &mut page(status, failed, noticed)),
                heard,
                "{status}, noticed: {noticed}"
            );
        }
    }

    /// The message above the page moves no control's focus to another.
    #[test]
    fn a_failed_save_leaves_the_keyboard_where_it_is() {
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let invalid = HashMap::new();
        let failed = SettingsFeedback::Error("Couldn’t save your settings.".to_owned());
        let page = |feedback| {
            let mut context = test_context(&invalid, DictationSettings::default());
            context.feedback = feedback;
            settings_layout(SettingsCategory::Keyboard, &draft, "", &context, 900.0)
        };
        let record = add_shortcut_button(SettingsField::ShortcutRenamePane);
        let before = page(None);
        let mut tree = iced::advanced::widget::Tree::new(before.as_widget());
        let mut focus = Some(record.clone());
        for feedback in [None, Some(&failed), None] {
            assert_eq!(
                keyboard_after(&mut tree, &mut page(feedback), focus.take()),
                [Some(record.clone())]
            );
        }
    }

    /// A setting that couldn't be saved says why without the keyboard leaving
    /// it, and the choices drawn beside no label have a name.
    #[test]
    fn a_refused_setting_is_announced_and_every_menu_is_named() {
        use iced::advanced::{Layout, layout, mouse, widget::Tree};
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        // What a page says, whether it has a value, as a menu has, and
        // whether it is said by itself.
        let read = |category, query: &str, invalid: &HashMap<_, _>, width| {
            let context = test_context(invalid, DictationSettings::default());
            let mut element = settings_layout(category, &draft, query, &context, width);
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 4000.0)),
            );
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            nodes
                .root()
                .iter()
                .chain(nodes.children())
                .filter_map(|node| {
                    let node = node.node();
                    Some((
                        node.label()?.to_owned(),
                        node.value().is_some(),
                        node.live().is_some(),
                    ))
                })
                .collect::<Vec<_>>()
        };
        let spoken = |said: &[(String, bool, bool)]| -> Vec<String> {
            said.iter()
                .filter(|(_, _, live)| *live)
                .map(|(text, _, _)| text.clone())
                .collect()
        };
        let menu = |said: &[(String, bool, bool)], name: &str| {
            said.iter().any(|(text, chosen, _)| *chosen && text == name)
        };

        let none = HashMap::new();
        let page = read(SettingsCategory::Keyboard, "conflicts", &none, 900.0);
        assert_eq!(spoken(&page), Vec::<String>::new());
        assert!(menu(&page, "Conflict layout"));

        let reason = "This shortcut can’t be used.";
        let shortcut = SettingsField::SHORTCUTS[0];
        let refused = HashMap::from([(shortcut, reason.to_owned())]);
        let page = read(SettingsCategory::Keyboard, "", &refused, 900.0);
        assert_eq!(spoken(&page), [reason]);

        let page = read(SettingsCategory::General, "", &none, 420.0);
        assert!(menu(&page, "Settings page"));
    }

    /// Clicks the center of the a11y node labeled `label` in `element` and
    /// returns the messages emitted.
    fn click_labeled(element: &mut Element<'_, Action>, label: &str) -> Vec<Action> {
        use iced::{
            Event, Point, Rectangle, Size,
            advanced::{Layout, Shell, clipboard::Null, layout, mouse, widget::Tree},
        };
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(900.0, 2000.0));
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let rect = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .find_map(|entry| {
                let entry = entry.node();
                if entry.label() == Some(label)
                    && entry.role()
                        == ui_controls::accessibility_probe::iced_accessibility::accesskit::Role::Button
                {
                    entry.bounds()
                } else {
                    None
                }
            })
            .or_else(|| {
                nodes
                    .root()
                    .iter()
                    .chain(nodes.children())
                    .find_map(|entry| {
                        let entry = entry.node();
                        (entry.label() == Some(label))
                            .then(|| entry.bounds())
                            .flatten()
                    })
            })
            .unwrap_or_else(|| panic!("no accessible node labeled {label:?}"));
        let center = Point::new(
            ((rect.x0 + rect.x1) / 2.0) as f32,
            ((rect.y0 + rect.y1) / 2.0) as f32,
        );
        let mut messages = Vec::new();
        for event in [
            Event::Mouse(mouse::Event::CursorMoved { position: center }),
            Event::Window(iced::window::Event::RedrawRequested(
                std::time::Instant::now(),
            )),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(center),
                &renderer,
                &mut Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
        }
        messages
    }

    #[test]
    fn editor_font_size_stepper_steps_from_terminal_respects_bounds_and_resets() {
        let mut settings = AppSettings {
            terminal_font_size: 16.0,
            editor_font_size: None,
            ..AppSettings::default()
        };
        let invalid = HashMap::new();
        let make_row = |settings: &AppSettings| {
            let draft = SettingsDraft::from_settings(settings);
            settings_group("Text", "", vec![editor_font_size_setting(&draft, &invalid)])
                .view("Editor", "")
                .unwrap()
        };

        // Unset: shows terminal size + "Same as the terminal.", no reset button.
        let controls = announced_in(make_row(&settings));
        assert!(controls.iter().any(|c| c.name == "16 px"), "{controls:#?}");
        assert!(
            controls.iter().any(|c| c.name == "Same as the terminal."),
            "{controls:#?}"
        );
        assert!(
            !controls.iter().any(|c| c.name.contains("Reset Font size")),
            "no reset button while already following terminal: {controls:#?}"
        );
        assert!(find(&controls, "Decrease Font size").enabled);
        assert!(find(&controls, "Increase Font size").enabled);

        let down = click_labeled(&mut make_row(&settings), "Decrease Font size");
        assert!(
            matches!(
                down.as_slice(),
                [Action::SettingsChanged {
                    field: SettingsField::EditorFontSize,
                    value,
                }] if value == "15"
            ),
            "{down:?}"
        );
        let up = click_labeled(&mut make_row(&settings), "Increase Font size");
        assert!(
            matches!(
                up.as_slice(),
                [Action::SettingsChanged {
                    field: SettingsField::EditorFontSize,
                    value,
                }] if value == "17"
            ),
            "{up:?}"
        );

        // Lower bound (8 px): Decrease disabled, Increase steps to 9, Reset clears to "".
        settings.editor_font_size = Some(8.0);
        let at_min = announced_in(make_row(&settings));
        assert!(at_min.iter().any(|c| c.name == "8 px"), "{at_min:#?}");
        assert!(!at_min.iter().any(|c| c.name == "Same as the terminal."));
        assert!(!find(&at_min, "Decrease Font size").enabled);
        assert!(find(&at_min, "Increase Font size").enabled);
        let reset_label = "Reset Font size to same as the terminal";
        assert!(find(&at_min, reset_label).enabled);
        let reset = click_labeled(&mut make_row(&settings), reset_label);
        assert!(
            matches!(
                reset.as_slice(),
                [Action::SettingsChanged {
                    field: SettingsField::EditorFontSize,
                    value,
                }] if value.is_empty()
            ),
            "{reset:?}"
        );

        // Upper bound (40 px): Increase disabled, Decrease steps to 39.
        settings.editor_font_size = Some(40.0);
        let at_max = announced_in(make_row(&settings));
        assert!(at_max.iter().any(|c| c.name == "40 px"), "{at_max:#?}");
        assert!(find(&at_max, "Decrease Font size").enabled);
        assert!(!find(&at_max, "Increase Font size").enabled);
        let down = click_labeled(&mut make_row(&settings), "Decrease Font size");
        assert!(
            matches!(
                down.as_slice(),
                [Action::SettingsChanged {
                    field: SettingsField::EditorFontSize,
                    value,
                }] if value == "39"
            ),
            "{down:?}"
        );
    }

    #[test]
    fn non_installed_font_family_saves_and_warns_until_installed_font_is_picked() {
        use super::super::form::{SettingsDecision, settings_update};
        use iced::{
            Event, Point, Rectangle, Size, Vector,
            advanced::{Layout, Shell, clipboard::Null, layout, mouse, widget::Tree},
        };

        let installed = vec![
            "DejaVu Sans Mono".to_owned(),
            "Fira Code".to_owned(),
            "JetBrains Mono".to_owned(),
        ];
        let missing = "Nonexistent Test Mono 9999";
        let invalid = HashMap::new();

        for (field, unset, category) in [
            (
                SettingsField::TerminalFontFamily,
                font_picker::TERMINAL_FONT_UNSET,
                SettingsCategory::Terminal,
            ),
            (
                SettingsField::EditorFontFamily,
                SAME_AS_TERMINAL,
                SettingsCategory::Editor,
            ),
        ] {
            // 1. Typing and saving a non-installed font family succeeds (persists).
            let SettingsDecision::Persist(updated) =
                settings_update(&AppSettings::default(), field, missing)
            else {
                panic!("{field:?} must persist a non-installed font family");
            };
            let draft = SettingsDraft::from_settings(&updated);
            let value = match field {
                SettingsField::TerminalFontFamily => draft.terminal_font_family.as_str(),
                SettingsField::EditorFontFamily => draft.editor_font_family.as_str(),
                _ => unreachable!(),
            };
            assert_eq!(value, missing);

            // 2. Rendering the setting shows the inline fallback warning and no
            //    outdated settings.toml instruction.
            let mut picker = FontPicker::default();
            let controls = announced_in(
                settings_group(
                    "Text",
                    "",
                    vec![font_picker::font_setting_with_families(
                        value, unset, field, &invalid, &picker, &installed,
                    )],
                )
                .view(category.label(), "")
                .unwrap(),
            );
            assert!(
                controls
                    .iter()
                    .any(|c| c.name == font_picker::MISSING_FONT_WARNING),
                "{field:?} should show missing-font warning: {controls:#?}"
            );
            assert!(
                !controls.iter().any(|c| c.name.contains("settings.toml")),
                "{field:?} should no longer direct users to settings.toml: {controls:#?}"
            );

            // Also verify the full settings page renders the warning end-to-end.
            let page_controls =
                announced_from(&updated, category, "", DictationSettings::default());
            assert!(
                page_controls
                    .iter()
                    .any(|c| c.name == font_picker::MISSING_FONT_WARNING),
                "{category:?} page should render missing-font warning: {page_controls:#?}"
            );

            // 3. Open the combobox dropdown via its toggle and pick an installed
            //    font ("Fira Code"), then verify saving it clears the warning.
            let mut closed_row = settings_group(
                "Text",
                "",
                vec![font_picker::font_setting_with_families(
                    value, unset, field, &invalid, &picker, &installed,
                )],
            )
            .view(category.label(), "")
            .unwrap();
            let toggled = click_labeled(&mut closed_row, "Choose Font");
            assert!(
                toggled.iter().any(|action| matches!(
                    action,
                    Action::FontPicker(font_picker::FontPickerAction::Toggle(action_field))
                        if *action_field == field
                )),
                "expected Toggle action from Choose Font, got {toggled:?}"
            );
            for action in toggled {
                let Action::FontPicker(picker_action) = action else {
                    panic!("expected FontPicker action from Choose Font, got {action:?}");
                };
                assert!(
                    matches!(
                        picker_action,
                        font_picker::FontPickerAction::Unfocused(action_field)
                            | font_picker::FontPickerAction::Toggle(action_field)
                            if action_field == field
                    ),
                    "unexpected FontPicker action from Choose Font: {picker_action:?}"
                );
                let _ = picker.update_with_families(picker_action, value, &installed);
            }
            assert!(picker.is_open(), "combobox menu opens on chevron click");

            let mut open_row = settings_group(
                "Text",
                "",
                vec![font_picker::font_setting_with_families(
                    value, unset, field, &invalid, &picker, &installed,
                )],
            )
            .view(category.label(), "")
            .unwrap();
            let renderer = ui_controls::accessibility_probe::headless_renderer();
            let viewport = Rectangle::new(Point::ORIGIN, Size::new(900.0, 2000.0));
            let mut tree = Tree::new(open_row.as_widget());
            let node = open_row.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            let mut messages = Vec::new();
            {
                let mut overlay = open_row
                    .as_widget_mut()
                    .overlay(
                        &mut tree,
                        Layout::new(&node),
                        &renderer,
                        &viewport,
                        Vector::ZERO,
                    )
                    .expect("combobox menu opens on chevron click");
                let menu_node = overlay.as_overlay_mut().layout(&renderer, viewport.size());
                drop(overlay);
                let nodes = open_row.as_widget().a11y_nodes(
                    Layout::new(&node),
                    &tree,
                    mouse::Cursor::Unavailable,
                );
                let fira_rect = nodes
                    .root()
                    .iter()
                    .chain(nodes.children())
                    .find_map(|entry| {
                        let entry = entry.node();
                        if entry.label() == Some("Fira Code") {
                            entry.bounds()
                        } else {
                            None
                        }
                    })
                    .expect("Fira Code option in open dropdown");
                let fira_center = Point::new(
                    ((fira_rect.x0 + fira_rect.x1) / 2.0) as f32,
                    ((fira_rect.y0 + fira_rect.y1) / 2.0) as f32,
                );
                let mut overlay = open_row
                    .as_widget_mut()
                    .overlay(
                        &mut tree,
                        Layout::new(&node),
                        &renderer,
                        &viewport,
                        Vector::ZERO,
                    )
                    .expect("combobox menu overlay");
                for event in [
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                ] {
                    overlay.as_overlay_mut().update(
                        &event,
                        Layout::new(&menu_node),
                        mouse::Cursor::Available(fira_center),
                        &renderer,
                        &mut Null,
                        &mut Shell::new(&mut messages),
                    );
                }
            }
            let picked = match messages.as_slice() {
                [Action::FontPicker(pick_action)] => {
                    let effect =
                        picker.update_with_families(pick_action.clone(), value, &installed);
                    assert!(!picker.is_open(), "picking an option closes the dropdown");
                    match effect.commit {
                        Some((f, committed)) if f == field => committed,
                        other => panic!("expected commit for {field:?}, got {other:?}"),
                    }
                }
                other => panic!("expected FontPicker Pick for {field:?}, got {other:?}"),
            };
            assert_eq!(picked, "Fira Code");

            let SettingsDecision::Persist(repaired) = settings_update(&updated, field, &picked)
            else {
                panic!("picking an installed font must persist");
            };
            let repaired_draft = SettingsDraft::from_settings(&repaired);
            let repaired_value = match field {
                SettingsField::TerminalFontFamily => repaired_draft.terminal_font_family.as_str(),
                SettingsField::EditorFontFamily => repaired_draft.editor_font_family.as_str(),
                _ => unreachable!(),
            };
            for clear_value in [repaired_value, "fira code", ""] {
                let cleared = announced_in(
                    settings_group(
                        "Text",
                        "",
                        vec![font_picker::font_setting_with_families(
                            clear_value,
                            unset,
                            field,
                            &invalid,
                            &picker,
                            &installed,
                        )],
                    )
                    .view(category.label(), "")
                    .unwrap(),
                );
                assert!(
                    !cleared
                        .iter()
                        .any(|c| c.name == font_picker::MISSING_FONT_WARNING),
                    "{field:?} with {clear_value:?} should clear warning: {cleared:#?}"
                );
            }
        }
    }

    /// Trust descriptions use the canonical `docs/words.md` term ("agent")
    /// instead of "provider", while Settings search still matches old words
    /// like "provider" and "sessions".
    #[test]
    fn trust_descriptions_use_agent_and_search_still_matches_old_words() {
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let projects = || {
            vec![ProjectAnswer {
                project: "/work/example".into(),
                name: "example".into(),
                trusted: Some(false),
                off_with: None,
            }]
        };
        static EMPTY_TRUSTED_PROJECTS: std::sync::LazyLock<ui_controls::MultiSelectState<String>> =
            std::sync::LazyLock::new(ui_controls::MultiSelectState::default);
        let here = laid_out_group(settings_group(
            "Trust",
            "",
            Trust::Here(projects()).settings(&draft, &EMPTY_TRUSTED_PROJECTS),
        ))
        .1;
        for said in [
            "unless you already trusted the project in the agent.",
            "Claude Code still runs some of it, such as hooks and most MCP servers, until you turn the project off.",
            "leave out what a project you turn off brings.",
        ] {
            assert!(
                here.iter().any(|(text, _)| text.contains(said)),
                "{said:?} in {here:?}"
            );
        }
        assert!(
            !here
                .iter()
                .any(|(text, _)| text.to_ascii_lowercase().contains("provider")),
            "{here:?}"
        );

        let remote = laid_out_group(device_trust(DeviceAnswers::Known {
            automatic: false,
            projects: projects(),
            saving: false,
            automatic_error: None,
            projects_error: None,
        }))
        .1;
        for said in [
            "unless you already trusted the project in the agent.",
            "Claude Code still runs some of it, such as hooks and most MCP servers, until you turn the project off.",
            "leave out what a project you turn off brings.",
        ] {
            assert!(
                remote.iter().any(|(text, _)| text.contains(said)),
                "{said:?} in {remote:?}"
            );
        }
        assert!(
            remote.iter().any(|(text, _)| text
                .contains("New chats on amd leave out what a project you turn off brings.")),
            "{remote:?}"
        );
        assert!(
            !remote
                .iter()
                .any(|(text, _)| text.to_ascii_lowercase().contains("provider")),
            "{remote:?}"
        );

        let reset = reset_trust_detail("amd", true);
        assert!(
            reset.contains("unless you already trusted the project in the agent."),
            "{reset}"
        );
        assert!(!reset.to_ascii_lowercase().contains("provider"), "{reset}");

        for (query, field) in [
            (
                "provider",
                SettingsField::UseProvider(agent::Provider::Codex),
            ),
            ("sessions", SettingsField::ResumeSessionsAfterReboot),
        ] {
            let found = announced(SettingsCategory::About, query, DictationSettings::default());
            assert!(
                found
                    .iter()
                    .any(|control| control.name.contains(field.label())),
                "{query:?} no longer finds {:?}: {found:#?}",
                field.label()
            );
        }
    }

    #[test]
    fn escape_clears_settings_search_when_non_empty_and_propagates_when_empty() {
        use iced::advanced::{
            clipboard,
            widget::{Id, Operation, operation},
        };
        use iced::runtime::{UserInterface, user_interface::Cache};
        use iced::{Event, Rectangle, Size, mouse};

        #[derive(Debug, Clone)]
        enum Out {
            Setting(Action),
            Outer,
        }

        #[derive(Default)]
        struct Focused(Option<Id>);
        impl Operation for Focused {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn focusable(
                &mut self,
                id: Option<&Id>,
                _: Rectangle,
                state: &mut dyn operation::Focusable,
            ) {
                if state.is_focused() {
                    self.0 = id.cloned();
                }
            }
        }

        let escape = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let invalid = HashMap::new();
        let context = test_context(&invalid, DictationSettings::default());
        let mut renderer = ui_controls::accessibility_probe::headless_renderer();

        for width in [400.0, 900.0] {
            let size = Size::new(width, 800.0);
            let build = |query: &'static str| {
                interaction::focused_unclaimed_key(
                    settings_layout(SettingsCategory::Appearance, &draft, query, &context, width)
                        .map(Out::Setting),
                    |event| {
                        matches!(
                            event,
                            keyboard::Event::KeyPressed {
                                key: keyboard::Key::Named(keyboard::key::Named::Escape),
                                ..
                            }
                        )
                        .then_some(Out::Outer)
                    },
                )
            };

            let mut ui = UserInterface::build(build("theme"), size, Cache::new(), &mut renderer);
            ui.operate(
                &renderer,
                &mut operation::focusable::focus::<()>(settings_widgets::search_id()),
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                std::slice::from_ref(&escape),
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert!(
                matches!(
                    messages.as_slice(),
                    [Out::Setting(Action::SettingsSearchChanged(value))] if value.is_empty()
                ),
                "width {width}: {messages:?}"
            );
            let mut focused = Focused::default();
            ui.operate(&renderer, &mut focused);
            assert_eq!(
                focused.0,
                Some(settings_widgets::search_id()),
                "width {width}: focus stays in Search settings after clearing"
            );

            let cache = ui.into_cache();
            let mut ui = UserInterface::build(build(""), size, cache, &mut renderer);
            messages.clear();
            let _ = ui.update(
                std::slice::from_ref(&escape),
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert!(
                matches!(messages.as_slice(), [Out::Outer]),
                "width {width}: empty Escape should propagate: {messages:?}"
            );
        }
    }

    #[test]
    fn about_with_service_face_uses_plain_update_button_adds_back_tooltip_and_hides_legacy_relaunch_toggle()
     {
        let settings = AppSettings::default();
        let draft = SettingsDraft::from_settings(&settings);
        let invalid = HashMap::new();
        let mut context = test_context(&invalid, DictationSettings::default());
        context.updates.face = Some(UpdateFace {
            stands: "0.2.21 is ready".into(),
            trouble: false,
            offer: Some("0.2.21".into()),
            check: None,
            can_check: false,
            back: Some("0.2.20".into()),
            notes: Some("https://example.invalid/release/0.2.21".into()),
            computers: Vec::new(),
            linked_computers: Vec::new(),
        });

        let controls = announced_in(settings_layout(
            SettingsCategory::About,
            &draft,
            "",
            &context,
            900.0,
        ));
        let described = |name: &str| {
            controls
                .iter()
                .filter(|control| control.name == name)
                .find_map(|control| control.description.as_deref())
        };
        assert_eq!(
            described("Update"),
            Some("Update to 0.2.21 — chats and terminals carry on")
        );
        assert!(
            !controls.iter().any(|c| c.name == "Update to 0.2.21"),
            "About's Updates row should not repeat the version on the Update button: {controls:#?}"
        );
        let _ = find(&controls, "Release notes");

        assert_eq!(
            described("Back to 0.2.20"),
            Some("Switch back to 0.2.20 — chats and terminals carry on")
        );

        let relaunch = SettingsField::RelaunchAgentsOnUpgrade.label();
        assert!(
            !controls.iter().any(|c| c.name.contains(relaunch)),
            "legacy RelaunchAgentsOnUpgrade toggle must be hidden when service face is active"
        );
        let searched = announced_in(settings_layout(
            SettingsCategory::About,
            &draft,
            "unresumable",
            &context,
            900.0,
        ));
        assert!(
            !searched.iter().any(|c| c.name.contains(relaunch)),
            "hidden legacy RelaunchAgentsOnUpgrade toggle must not appear in search"
        );
    }

    #[test]
    fn about_renders_linked_computers_under_updates_only_when_present() {
        use iced::advanced::{Layout, layout, widget::Tree};

        let render_texts = |face: UpdateFace| -> Vec<(String, iced::Rectangle)> {
            let settings = AppSettings::default();
            let draft = SettingsDraft::from_settings(&settings);
            let invalid = HashMap::new();
            let mut context = test_context(&invalid, DictationSettings::default());
            context.updates.face = Some(face);
            let mut element = settings_layout(SettingsCategory::About, &draft, "", &context, 900.0);
            let renderer = ui_controls::accessibility_probe::headless_renderer();
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(900.0, 2000.0)),
            );
            let mut found = Focusables::default();
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut found);
            found.1
        };

        let with_linked = render_texts(UpdateFace {
            stands: "Up to date".into(),
            trouble: false,
            offer: None,
            check: None,
            can_check: false,
            back: Some("0.2.20".into()),
            notes: None,
            computers: vec!["laptop updates when it's back".into()],
            linked_computers: vec![
                "workstation — updating…".into(),
                "laptop — updates when it's back".into(),
            ],
        });
        let status_y = with_linked
            .iter()
            .find(|(text, _)| text == "Up to date")
            .expect("Up to date status row")
            .1
            .y;
        let workstation_y = with_linked
            .iter()
            .find(|(text, _)| text == "workstation — updating…")
            .expect("workstation linked computer line")
            .1
            .y;
        let laptop_y = with_linked
            .iter()
            .find(|(text, _)| text == "laptop — updates when it's back")
            .expect("laptop linked computer line")
            .1
            .y;
        assert!(
            workstation_y > status_y && laptop_y > workstation_y,
            "linked computers should appear in order beneath the Updates status row"
        );
        assert!(
            !with_linked
                .iter()
                .any(|(text, _)| text == "laptop updates when it's back"),
            "exception line must not be duplicated above the status row when linked computers are shown"
        );

        let without_linked = render_texts(UpdateFace {
            stands: "Up to date".into(),
            trouble: false,
            offer: None,
            check: None,
            can_check: false,
            back: None,
            notes: None,
            computers: Vec::new(),
            linked_computers: Vec::new(),
        });
        assert!(without_linked.iter().any(|(text, _)| text == "Up to date"));
        assert!(
            !without_linked
                .iter()
                .any(|(text, _)| text.contains("workstation") || text.contains("laptop")),
            "linked computers must be hidden when empty"
        );
    }
}
