use std::{borrow::Cow, collections::HashMap};

use cagents::{
    account, agent, instance, notifications,
    settings::{
        self, AppTheme, KeyboardShortcuts, LinkOpenDestination, LinkOpenGesture,
        PullRequestOpenTarget,
    },
    terminal, version,
};
use cagents_ui_kit::{
    design::{self, space},
    dictation, interaction,
    settings_widgets::{self, Group, Setting, field as setting_field, group as settings_group},
    sidebar,
    ui_controls::{self, Icon, sentence},
    workspace_widget,
};
use cosmic::{
    Element,
    iced::{self, Alignment, Length, core::keyboard::LayoutKey, keyboard},
    widget,
};

use super::{
    ConflictLayout,
    form::{SettingsCategory, SettingsDraft, SettingsFeedback, SettingsField},
    shortcut_conflicts::{self, DraftShortcut},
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
    #[cfg(target_os = "linux")]
    ImportBrowserLogins,
    CancelDictationDownload,
    RemoveDictationModel(&'static str),
    InstallDictationModel(&'static str),
    FilterByKey,
    RecordShortcut(SettingsField),
}

/// One account the pane offers as a provider's default.
#[derive(Debug, Clone, PartialEq)]
pub struct DefaultChoice {
    pub id: account::AccountId,
    pub label: String,
    pub selected: bool,
}

/// What the About settings page shows about updates.
pub struct UpdateSummary {
    pub status: String,
    /// Whether `status` reports a failed check or update.
    pub failed: bool,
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
    pub apply_blocker: Option<&'static str>,
    pub detail: String,
}

const CONTENT_MAX_WIDTH: f32 = 560.0;

fn release_notes_button<'a>(url: &str) -> Element<'a, Action> {
    ui_controls::button::quiet("Release notes")
        .on_press(Action::OpenReleaseNotes(url.to_owned()))
        .into()
}

fn monospace_font_setting<'a>(family: &str, field: SettingsField) -> Setting<'a, Action> {
    static FAMILIES: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
        let fonts = cosmic::iced::advanced::graphics::text::font_system()
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let mut names: Vec<_> = fonts
            .db()
            .faces()
            .filter(|face| face.monospaced)
            .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    });
    let mut values = vec![String::new()];
    values.extend(FAMILIES.iter().cloned());
    if !values.iter().any(|value| value == family) {
        values.push(family.to_owned());
    }
    let selected = values.iter().position(|value| value == family);
    let labels: Vec<_> = values
        .iter()
        .map(|value| {
            if value.is_empty() {
                "System monospace".to_owned()
            } else {
                value.clone()
            }
        })
        .collect();
    setting_field(
        "Installed monospace fonts",
        "Choose a fixed-pitch font installed on this computer.",
        ui_controls::field::select(labels, selected, move |index| Action::SettingsChanged {
            field,
            value: values[index].clone(),
        })
        .into(),
    )
}

fn setting_input<'a>(
    detail: impl Into<Cow<'a, str>> + 'a,
    value: &'a str,
    field: SettingsField,
    invalid: &'a HashMap<SettingsField, String>,
) -> Setting<'a, Action> {
    let label = field.label();
    let error = invalid.get(&field).map(String::as_str);
    let mut input = ui_controls::field::text(label, value)
        .on_input(move |value| Action::SettingsDraftChanged { field, value })
        .width(Length::Fill);
    if let Some(error) = error {
        input = input.error(error);
    }
    setting_field(label, detail, input.into()).error(error)
}

fn setting_stepper<'a>(
    label: &'static str,
    detail: impl Into<Cow<'a, str>> + 'a,
    value: &'a str,
    field: SettingsField,
    min: f32,
    max: f32,
    step: f32,
    default: f32,
    unit: &'static str,
) -> Setting<'a, Action> {
    let current = value.parse::<f32>().unwrap_or(default).clamp(min, max);
    let change = |next: f32| Action::SettingsChanged {
        field,
        value: format!("{:.3}", next.clamp(min, max)),
    };
    let control = widget::row::with_children(vec![
        ui_controls::icon_button(Icon::Minus, format!("Decrease {label}"))
            .on_press_maybe((current > min).then(|| change(current - step)))
            .into(),
        widget::container(design::body(format!("{}{}", current, unit)))
            .center_x(72)
            .center_y(design::PRIMARY_CONTROL_SIZE)
            .into(),
        ui_controls::icon_button(Icon::Plus, format!("Increase {label}"))
            .on_press_maybe((current < max).then(|| change(current + step)))
            .into(),
        ui_controls::icon_button(Icon::Undo, format!("Reset {label}"))
            .on_press_maybe((current != default).then(|| change(default)))
            .into(),
    ])
    .spacing(space::XS)
    .align_y(Alignment::Center)
    .width(Length::Shrink)
    .into();
    setting_field(label, detail, control)
}

/// What the side-by-side limit does, and how many panes this window has
/// room for whatever the setting, so a person can pick a limit that matters.
fn side_by_side_detail(workspace_width: f32) -> String {
    const DETAIL: &str = "The most panes Fit panes to window lays out across the workspace, and the narrowest width Cycle pane width offers. Fewer fit where a pane would be too narrow to read.";
    if !workspace_width.is_finite() || workspace_width <= 0.0 {
        // Not measured yet.
        return DETAIL.to_owned();
    }
    match cagents_ui_kit::workspace::panes_side_by_side(
        workspace_width,
        cagents_ui_kit::workspace::WorkspaceConfig::default(),
        *settings::PANES_SIDE_BY_SIDE.end() as usize,
    ) {
        1 => format!("{DETAIL} This window is too narrow for two."),
        room => format!("{DETAIL} This window fits up to {room}."),
    }
}

/// The switch that turns a routine question on again after "Don't ask
/// again", or off without waiting for it to be asked.
fn confirmation_setting<'a>(kind: settings::Confirmation, asks: bool) -> Setting<'a, Action> {
    let (label, detail, keywords) = match kind {
        settings::Confirmation::StopWorkingChat => (
            "Confirm closing a working chat",
            "Ask before closing a chat that is still working. Closing stops it; the conversation stays in history.",
            "working_chats stop",
        ),
        settings::Confirmation::CloseActiveTerminal => (
            "Confirm closing active processes",
            "Ask before closing a terminal with a foreground program or background jobs. Idle shells close immediately.",
            "active_processes terminal",
        ),
        settings::Confirmation::DeleteChannel => (
            "Confirm deleting a channel",
            "Ask before deleting a channel and closing its conversations and terminals. Unsaved editors are always asked about.",
            "delete_channel",
        ),
        settings::Confirmation::RemoveProject => (
            "Confirm removing a project",
            "Ask before removing a project and closing its channels. Its files stay where they are.",
            "remove_project",
        ),
        settings::Confirmation::DeleteSidebarSelection => (
            "Confirm deleting several at once",
            "Ask before deleting several selected channels or removing several projects. Deleting worktrees always asks.",
            "delete_selection channels projects",
        ),
    };
    settings_widgets::toggle(label, detail, asks, move |ask| Action::SettingsChanged {
        field: SettingsField::Confirm(kind),
        value: ask.to_string(),
    })
    .keywords(keywords)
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
        draft.experiment(experiment),
        move |enabled| Action::SettingsChanged {
            field: SettingsField::Experiment(experiment),
            value: enabled.to_string(),
        },
    )
    .keywords(format!(
        "experiment experimental beta preview {}",
        experiment.key()
    ))
}

fn settings_choice<'a>(
    label: &'static str,
    detail: &'static str,
    field: SettingsField,
    choices: impl IntoIterator<Item = (&'static str, &'static str, bool)>,
) -> Setting<'a, Action> {
    let buttons: Vec<Element<'a, Action>> = choices
        .into_iter()
        .map(|(choice, value, selected)| {
            let marker: Element<'a, Action> = if selected {
                settings_icon(Icon::Check).into()
            } else {
                iced::widget::Space::new().width(16).height(16).into()
            };
            widget::button::custom(
                widget::row::with_children(vec![marker, design::body(choice).into()])
                    .spacing(space::S)
                    .align_y(Alignment::Center),
            )
            .name(choice)
            .class(sidebar::sidebar_button_style(selected))
            .selected(selected)
            .padding([space::XS, space::S])
            .height(design::ROW_HEIGHT)
            .width(Length::Fill)
            .on_press(Action::SettingsChanged {
                field,
                value: value.to_owned(),
            })
            .into()
        })
        .collect();
    setting_field(
        label,
        detail,
        widget::column::with_children(buttons)
            .spacing(space::XS)
            .width(Length::Fill)
            .into(),
    )
}

/// One provider's default-account choice: the accounts it has, each marked
/// when it is the one new conversations start on.
fn default_account_choice<'a>(
    provider: agent::Provider,
    choices: &[DefaultChoice],
) -> Setting<'a, Action> {
    use agent::Provider;

    let label = match provider {
        Provider::Claude => "Claude",
        Provider::Codex => "ChatGPT (Codex)",
        _ => provider.label(),
    };
    let (detail, automatic) = if provider == Provider::Antigravity {
        (
            "Automatic can choose another signed-in account when the default cannot start a new conversation. Existing conversations stay with their account. Project choices take precedence.",
            "Automatic — choose an account for new conversations",
        )
    } else {
        (
            "Automatic uses a signed-in plan and switches when its allowance runs out. Choosing an account pins new conversations and terminals; project choices take precedence.",
            "Automatic — use another signed-in plan when exhausted",
        )
    };
    let selected = Some(
        choices
            .iter()
            .position(|choice| choice.selected)
            .map_or(0, |index| index + 1),
    );
    let labels = std::iter::once(automatic.to_owned())
        .chain(choices.iter().map(|choice| choice.label.clone()))
        .collect::<Vec<_>>();
    let ids = std::iter::once(None)
        .chain(choices.iter().map(|choice| Some(choice.id.clone())))
        .collect::<Vec<_>>();
    setting_field(
        label,
        detail,
        ui_controls::field::select(labels, selected, move |index| match &ids[index] {
            Some(id) => Action::SetDefaultAccount(id.clone()),
            None => Action::SetAutomaticAccount(provider),
        })
        .into(),
    )
}

/// What the settings pane shows besides the draft being edited, gathered
/// from the rest of the application once per frame.
pub struct SettingsContext<'a> {
    pub feedback: Option<&'a SettingsFeedback>,
    /// Refused values, by the field that refused them.
    pub invalid: &'a HashMap<SettingsField, String>,
    pub pressed_key: Option<&'a keyboard::Event>,
    pub active_layout: Option<&'a [LayoutKey]>,
    pub conflict_layout: ConflictLayout,
    pub device: Option<&'a str>,
    pub accounts: Vec<(agent::Provider, Vec<DefaultChoice>)>,
    /// Every provider, in the order the app lists them, and how it stands.
    pub providers: Vec<(agent::Provider, Cow<'a, str>)>,
    pub updates: UpdateSummary,
    /// How CEF browser frames are currently drawn, if a CEF host has reported it.
    pub browser_frames: Option<Cow<'a, str>>,
    pub testing_notification: bool,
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
}

fn settings_category_controls<'a>(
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
            let fields = [
                (
                    Field::Enabled,
                    "System notifications",
                    "Show desktop alerts for agent lifecycle events, including while all windows are closed.",
                ),
                (
                    Field::Success,
                    "Successful completion",
                    "Notify when a provider confirms that a turn finished.",
                ),
                (
                    Field::Failure,
                    "Failure or cancellation",
                    "Notify when a turn fails or is cancelled, or a session does not resume when this computer starts.",
                ),
                (
                    Field::Waiting,
                    "Waiting for you",
                    "Notify when an agent needs input or approval, or its outcome could not be confirmed.",
                ),
                (
                    Field::ReviewRequests,
                    "Review requests",
                    "Notify when GitHub requests your review, including requests discovered beyond the first page.",
                ),
                (
                    Field::WhileFocused,
                    "Notify while focused",
                    "Also notify while you are watching that agent. Off by default.",
                ),
                (
                    Field::MessagePreviews,
                    "Show message previews",
                    "Include conversation names and response or request excerpts on the desktop. These may be visible on a shared or locked screen. Off by default.",
                ),
            ];
            let mut controls: Vec<_> = fields
                .into_iter()
                .map(|(field, label, detail)| {
                    settings_widgets::toggle_enabled(
                        label,
                        detail,
                        draft.notifications.get(field),
                        matches!(field, Field::Enabled | Field::MessagePreviews)
                            || draft.notifications.get(Field::Enabled),
                        move |enabled| Action::SettingsChanged {
                            field: SettingsField::Notifications(field),
                            value: enabled.to_string(),
                        },
                    )
                })
                .collect();
            controls.push(setting_field(
                "Test notification",
                "Your desktop controls presentation and sound. Unavailable delivery keeps attention inside cagents; the result appears in notices.",
                ui_controls::button::secondary("Send test notification")
                    .instead("Sending test notification…", testing_notification)
                    .id(widget::Id::new("settings.notifications.test"))
                    .on_press_maybe(
                        (!testing_notification)
                            .then_some(Action::TestNotification),
                    )
                    .into(),
            )
            .label_in_control());
            vec![settings_group(
                "Agent notifications",
                "Private alerts show the provider and folder. Message previews are available when you choose to enable them.",
                controls,
            )]
        }
        SettingsCategory::About => {
            let updates = &context.updates;
            let version = if instance::NAME == "development" {
                format!("{} (development build)", version())
            } else {
                version().to_owned()
            };
            let status = design::body(updates.status.clone())
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill);
            let status: Element<'a, Action> = if updates.failed {
                status
                    .class(cosmic::theme::Text::Custom(design::destructive_text))
                    .into()
            } else {
                status.into()
            };
            let mut update_row: Vec<Element<'a, Action>> = vec![status];
            if let Some((url, _)) = &updates.installer {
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
                if let Some(label) = updates.check_label {
                    update_row.push(
                        ui_controls::button::secondary(label)
                            .id(widget::Id::new("settings.updates.check"))
                            .on_press_maybe(
                                updates.can_check.then_some(Action::CheckForUpdates),
                            )
                            .into(),
                    );
                }
            }
            let mut fields = vec![setting_field(
                "Window version",
                "The application build running in this window.",
                design::body(version).into(),
            )];
            if let Some(browser_frames) = &context.browser_frames {
                fields.push(
                    setting_field(
                        "Browser frames",
                        "How in-app browser pages are drawn.",
                        design::body(browser_frames.as_ref().to_owned())
                            .wrapping(iced::widget::text::Wrapping::Word)
                            .width(Length::Fill)
                            .into(),
                    )
                    .keywords("cef software gpu rendering"),
                );
            }
            fields.push(setting_field(
                "Updates",
                match updates.apply_blocker {
                    Some(reason) => format!("{} {reason}", updates.detail),
                    None => updates.detail.clone(),
                },
                {
                    let row = widget::row::with_children(update_row)
                        .align_y(Alignment::Center)
                        .spacing(space::S)
                        .width(Length::Fill);
                    // The command is shown, across the whole field,
                    // as well as copied: the person sees what they
                    // will run.
                    match &updates.installer {
                        Some((_, command)) => widget::column::with_children(vec![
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
                        None => row.into(),
                    }
                },
            ));
            fields.push(
                settings_widgets::toggle(
                    "Check for updates automatically",
                    "Look for a new release at startup, every six hours, and when you open About and the last check is over 15 minutes old. A check that cannot reach the server is retried quietly.",
                    draft.check_for_updates,
                    |enabled| Action::SettingsChanged {
                        field: SettingsField::CheckForUpdates,
                        value: enabled.to_string(),
                    },
                )
                .keywords("check_for_updates"),
            );
            vec![settings_group(
                "cagents",
                "The build you are running and how it stays current.",
                fields,
            )]
        }
        SettingsCategory::Accounts => {
            let mut settings: Vec<Setting<'a, Action>> = context
                .accounts
                .iter()
                .filter(|(_, choices)| !choices.is_empty())
                .map(|(provider, choices)| default_account_choice(*provider, choices))
                .collect();
            settings.push(setting_field(
                "Manage accounts",
                "Add, rename, sign in to or remove accounts, and compare their usage limits.",
                ui_controls::button::secondary("Open Accounts")
                    .on_press(Action::OpenAccounts)
                    .into(),
            )
            .label_in_control());
            let providers = context
                .providers
                .iter()
                .map(|(provider, status)| {
                    let provider = *provider;
                    let used = draft.providers.get(&provider).copied().unwrap_or(true);
                    settings_widgets::toggle(
                        provider.label(),
                        if used { status.clone() } else { "Turned off".into() },
                        used,
                        move |used| Action::SettingsChanged {
                            field: SettingsField::UseProvider(provider),
                            value: used.to_string(),
                        },
                    )
                    .keywords(format!("provider agent disable enable hide {}", provider.executable()))
                })
                .collect();
            vec![
                settings_group(
                    "Providers",
                    "Turn off an agent you don't use. It is no longer offered for new conversations or automations, Accounts and the status bar leave it out, and its accounts are not checked. Conversations already open keep running.",
                    providers,
                ),
                settings_group(
                    "Default accounts",
                    "Choose defaults for new conversations, or use Automatic to choose an account with available usage.",
                    settings,
                ),
                settings_group(
                    "Usage",
                    "How account allowances and conversation context appear throughout the app.",
                    vec![settings_choice(
                        "Account usage",
                        "Left shows remaining allowance in text and gauges. Used shows consumed allowance. Warning colours still indicate when an account is running low.",
                        SettingsField::AccountUsageDisplay,
                        settings::AccountUsageDisplay::ALL.map(|display| {
                            (
                                display.label(),
                                display.key(),
                                draft.account_usage_display == display,
                            )
                        }),
                    )
                    .keywords("account_usage_display remaining consumed"),
                    settings_choice(
                        "Context usage",
                        "Used shows how much of a conversation's context is taken. Left shows how much room it has before the agent auto-compacts it, summarizing older messages to make space, or before its context window fills when auto-compaction is off.",
                        SettingsField::ContextUsageDisplay,
                        settings::AccountUsageDisplay::ALL.map(|display| {
                            (
                                display.label(),
                                display.key(),
                                draft.context_usage_display == display,
                            )
                        }),
                    )
                    .keywords("context_usage_display remaining consumed compaction autocompact window tokens")],
                ),
            ]
        }
        SettingsCategory::General => {
            let reset = setting_field(
                "Reset all settings",
                "Restore default preferences; saved conversations and tabs are preserved.",
                ui_controls::button::destructive("Reset all settings")
                    .id(widget::Id::new("settings.reset"))
                    .on_press(Action::ResetSettings)
                    .into(),
            )
            .label_in_control();
            let directory = setting_input(
                "Absolute path, or relative to the repository root. Defaults to .worktrees/. Each new worktree gets its own subdirectory.",
                &draft.managed_worktree_directory,
                SettingsField::ManagedWorktreeDirectory,
                invalid,
            );
            let worktree_pane = settings_choice(
                "Default worktree pane",
                "Open this pane in an empty worktree. An unused native chat is removed when you switch worktrees.",
                SettingsField::DefaultWorktreePane,
                settings::DefaultPane::ALL.map(|pane| {
                    (
                        pane.label(),
                        pane.key(),
                        draft.default_worktree_pane == pane,
                    )
                }),
            );
            let cleanup = settings_widgets::toggle(
                "Notify about merged worktrees",
                "Alert you in the background when a GitHub worktree's pull request merges and local uncommitted changes or ignored files such as .env would be discarded if deleted. Clean merges stay quiet, and worktrees are never deleted automatically. Turn on Notification message previews to name the specific ignored files in notifications and the Notices list.",
                draft.notify_merged_worktrees,
                |enabled| Action::SettingsChanged {
                    field: SettingsField::NotifyMergedWorktrees,
                    value: enabled.to_string(),
                },
            )
            .keywords("merged_worktrees delete automation");
            let channel_pane = settings_choice(
                "Default channel pane",
                "Open this pane in an empty channel. An unused native chat is removed when you switch channels.",
                SettingsField::DefaultChannelPane,
                settings::DefaultPane::ALL
                    .map(|pane| (pane.label(), pane.key(), draft.default_channel_pane == pane)),
            );
            let sidebar_worktrees = settings_choice(
                "Checkouts in sidebar",
                "Checkouts start Hidden: each open pane is listed under its project instead, and no checkout gets a row, the repository's root checkout included. Grouped or Expanded shows each project's checkouts after its channels. Projects can override this default once checkouts show.",
                SettingsField::SidebarWorktrees,
                settings::SidebarWorktrees::ALL
                    .map(|mode| (mode.label(), mode.key(), draft.sidebar_worktrees == mode)),
            );
            let order = settings_choice(
                "Worktree order",
                "Main stays first. Imported worktrees with unknown creation dates follow dated worktrees, ordered by path.",
                SettingsField::WorktreeSort,
                [
                    ("Newest", "newest", draft.worktree_sort == "newest"),
                    ("Oldest", "oldest", draft.worktree_sort == "oldest"),
                    (
                        "Alphabetical",
                        "alphabetical",
                        draft.worktree_sort == "alphabetical",
                    ),
                ],
            );
            let activation = settings_widgets::toggle(
                "Focus follows mouse",
                "When on, moving the pointer into a pane focuses it and puts the keyboard in its message input, terminal or editor, without scrolling. When off, click a pane or use pane navigation to focus it.",
                draft.focus_follows_mouse,
                |enabled| Action::SettingsChanged {
                    field: SettingsField::FocusFollowsMouse,
                    value: enabled.to_string(),
                },
            )
            .keywords("Pane focus pane_focus");
            let commit_credit = settings_widgets::toggle(
                "Credit cagents in agents' commits",
                "Add a Co-authored-by: cagents line to commits by the chats and agent terminals this computer runs, from their next start. Your own commits, from a shell terminal or Source Control, are unchanged. Needs Git 2.54 or later.",
                draft.credit_cagents_in_commits,
                |enabled| Action::SettingsChanged {
                    field: SettingsField::CreditCagentsInCommits,
                    value: enabled.to_string(),
                },
            )
            .keywords("co-author coauthor attribution trailer git commit");
            let hot_panes = setting_input(
                "At least 1 pane. Extra background panes may hibernate.",
                &draft.max_hot_cards,
                SettingsField::MaxHotCards,
                invalid,
            );
            let hibernation = setting_input(
                "Milliseconds before an inactive pane hibernates; 0 suspends immediately.",
                &draft.hibernation_delay_ms,
                SettingsField::HibernationDelayMs,
                invalid,
            );
            let stale = setting_input(
                "A card with no commits, file changes or agent work for this many days moves to Stale.",
                &draft.work_stale_after_days,
                SettingsField::WorkStaleAfterDays,
                invalid,
            );
            let candidates = settings_widgets::toggle(
                "Show candidates",
                "Work that agents hand you to review before it becomes a pull request. When off, the Candidates view, its button, shortcut and links are hidden. Agents can still submit candidates, and they come back when you turn this on.",
                draft.candidates_enabled,
                |enabled| Action::SettingsChanged {
                    field: SettingsField::CandidatesEnabled,
                    value: enabled.to_string(),
                },
            )
            .keywords("candidates_enabled review draft pull request");
            vec![
                settings_group(
                    "Worktrees",
                    "Locations, ordering and the first pane in a worktree.",
                    // The sidebar lists no checkouts while their
                    // experiment is off, so there is no mode to choose.
                    draft
                        .experiment(settings::Experiment::SidebarCheckouts)
                        .then_some(sidebar_worktrees)
                        .into_iter()
                        .chain([directory, worktree_pane, cleanup, order])
                        .collect(),
                ),
                settings_group(
                    "Work",
                    "The Work pane's candidates, and when its board calls work stale.",
                    vec![candidates, stale],
                ),
                settings_group(
                    "Workspace",
                    "Channels and pane focus.",
                    vec![channel_pane, activation],
                ),
                settings_group(
                    "Commits",
                    "Credit for the commits agents make on this computer.",
                    vec![commit_credit],
                ),
                settings_group(
                    "Performance",
                    "Balance active panes and background resource use.",
                    vec![hot_panes, hibernation],
                ),
                settings_group(
                    "Confirmations",
                    "Questions asked before closing or deleting. Turn one back on here after choosing Don't ask again.",
                    settings::Confirmation::ALL
                        .into_iter()
                        .map(|kind| {
                            confirmation_setting(
                                kind,
                                draft.confirmations.get(&kind).copied().unwrap_or(true),
                            )
                        })
                        .collect(),
                ),
                settings_group(
                    "Reset",
                    "Restore preferences without removing conversations or panes.",
                    vec![reset],
                ),
            ]
        }
        SettingsCategory::NativeChat => {
            let messages = settings_group(
                "Messages",
                "Message composition and conversation presentation.",
                vec![
                    settings_widgets::toggle(
                        "Enter sends a chat message",
                        if cfg!(target_os = "macos") {
                            "Enter sends the message and Shift+Enter breaks the line. Turn this off to compose with Enter and send with Cmd+Enter."
                        } else {
                            "Enter sends the message and Shift+Enter breaks the line. Turn this off to compose with Enter and send with Ctrl+Enter."
                        },
                        draft.chat_enter_sends,
                        |enabled| Action::SettingsChanged {
                            field: SettingsField::ChatEnterSends,
                            value: enabled.to_string(),
                        },
                    )
                    .keywords("Chat send key chat_send_key"),
                    settings_widgets::toggle(
                        "Expand tool groups by default",
                        "Choose whether new tool-call groups start expanded. Individual disclosure choices are remembered while paging.",
                        draft.chat_expand_tool_groups,
                        |enabled| Action::SettingsChanged {
                            field: SettingsField::ChatExpandToolGroups,
                            value: enabled.to_string(),
                        },
                    )
                    .keywords("tool_groups"),
                ],
            );
            let status_bar_toggles = settings::ComposerStatusBarItem::ALL
                .into_iter()
                .map(|item| {
                    let synonyms = match item {
                        settings::ComposerStatusBarItem::Branch => "git worktree",
                        settings::ComposerStatusBarItem::Account => "usage ring provider",
                        settings::ComposerStatusBarItem::Model => "reasoning effort",
                        settings::ComposerStatusBarItem::Permissions => "approval mode",
                        settings::ComposerStatusBarItem::Context => "tokens usage ring",
                        settings::ComposerStatusBarItem::Cost => "dollars spend price",
                        settings::ComposerStatusBarItem::Schedule => "loop cron recurring next run",
                    };
                    settings_widgets::toggle(
                        item.label(),
                        item.description(),
                        draft.composer_status_bar.shows(item),
                        move |shown| Action::SettingsChanged {
                            field: SettingsField::ComposerStatusBar(item),
                            value: shown.to_string(),
                        },
                    )
                    .keywords(format!(
                        "composer status bar footer {} {synonyms}",
                        item.key()
                    ))
                })
                .collect();
            let composer_status_bar = settings_group(
                "Composer status bar",
                "Choose which details appear beneath the chat composer. Keyboard shortcuts still open hidden pickers.",
                status_bar_toggles,
            );
            [messages, composer_status_bar]
                .into_iter()
                .chain(dictation_group(draft, &context.dictation))
                .collect()
        }
        SettingsCategory::Inspector => vec![
            settings_group(
                "Inspector",
                "The panel beside a pane that shows what its agent is doing, where it works and what it changed.",
                vec![
                    settings_widgets::toggle(
                        SettingsField::InspectorOpenByDefault.label(),
                        inspector_default_detail(draft),
                        draft.inspector_open_by_default,
                        |enabled| Action::SettingsChanged {
                            field: SettingsField::InspectorOpenByDefault,
                            value: enabled.to_string(),
                        },
                    )
                    .keywords("inspector open default closed panel new panes hide all inspectors show inspectors open with each pane inspector_open_by_default"),
                    setting_stepper(
                        "Inspector width",
                        "Every docked inspector shares this width. Drag an inspector's edge to change it too.",
                        &draft.inspector_width,
                        SettingsField::InspectorWidth,
                        design::INSPECTOR_MIN_WIDTH,
                        design::INSPECTOR_MAX_WIDTH,
                        20.0,
                        design::INSPECTOR_DEFAULT_WIDTH,
                        " px",
                    ),
                ],
            ),
            settings_group(
                "Sections",
                "Choose what an inspector shows. Changes and files are always available.",
                vec![
                    settings_widgets::toggle(
                        "Work",
                        "List the pull requests and worktrees a chat worked on.",
                        draft.inspector_show_work,
                        |enabled| Action::SettingsChanged {
                            field: SettingsField::InspectorShowWork,
                            value: enabled.to_string(),
                        },
                    )
                    .keywords("inspector pull requests worktrees inspector_show_work"),
                    settings_widgets::toggle(
                        "Mentioned pull requests",
                        "Also list the pull requests a chat only mentioned, below its work.",
                        draft.show_mentioned_pull_requests,
                        |enabled| Action::SettingsChanged {
                            field: SettingsField::ShowMentionedPullRequests,
                            value: enabled.to_string(),
                        },
                    )
                    .keywords("Show mentioned pull requests show_mentioned_pull_requests"),
                    settings_choice(
                        "Copy pull requests as",
                        "What the Work section's copy button copies. Right-click the button, a pull request or the Merged row for other formats.",
                        SettingsField::PullRequestCopyFormat,
                        settings::PullRequestCopyFormat::ALL.map(|format| {
                            (
                                format.label(),
                                format.key(),
                                draft.pull_request_copy_format == format,
                            )
                        }),
                    )
                    .keywords("copy pull requests numbers links urls markdown clipboard pull_request_copy_format"),
                ],
            ),
        ],
        SettingsCategory::Editor => vec![
            settings_group(
                "Font",
                if cfg!(target_os = "macos") {
                            "Leave a field blank to follow the terminal font. Cmd+=, Cmd+− and Cmd+0 zoom the focused editor or terminal."
                        } else {
                            "Leave a field blank to follow the terminal font. Ctrl+=, Ctrl+− and Ctrl+0 zoom the focused editor or terminal."
                        },
                vec![
                    setting_input(
                        "Monospace font family, or blank to follow the terminal.",
                        &draft.editor_font_family,
                        SettingsField::EditorFontFamily,
                        invalid,
                    ),
                    setting_input(
                        "8–40 logical pixels, or blank to follow the terminal.",
                        &draft.editor_font_size,
                        SettingsField::EditorFontSize,
                        invalid,
                    ),
                ],
            ),
            settings_group("Editor", "Shared native editor and diff preferences.", {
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
                options.push(settings_widgets::toggle(
                    "Hide unchanged diff lines",
                    "Fold unchanged context between hunks. Turn off to show the complete file.",
                    draft.diff_hide_unchanged,
                    |enabled| Action::SettingsChanged {
                        field: SettingsField::DiffHideUnchanged,
                        value: enabled.to_string(),
                    },
                ));
                options
            }),
        ],
        SettingsCategory::Appearance => vec![
            settings_group(
                "Interface",
                "Make the workbench comfortable on your display. Changes apply immediately and are saved automatically.",
                vec![
                    setting_field(
                        "App theme",
                        "Colors for the entire application, including terminals and syntax colors that follow the app theme.",
                        ui_controls::field::select(
                            AppTheme::ALL
                                .iter()
                                .map(|theme| theme.label().to_owned())
                                .collect::<Vec<_>>(),
                            AppTheme::ALL
                                .iter()
                                .position(|theme| theme.key() == draft.app_theme),
                            |index| Action::SettingsChanged {
                                field: SettingsField::AppTheme,
                                value: AppTheme::ALL[index].key().into(),
                            },
                        )
                        .into(),
                    ),
                    setting_stepper(
                        "Interface scale",
                        "Scales the entire interface independently of display scaling.",
                        &draft.ui_scale,
                        SettingsField::UiScale,
                        0.8,
                        1.5,
                        0.05,
                        1.0,
                        "×",
                    ),
                    settings_widgets::toggle(
                        "Show the status bar",
                        "See each signed-in account's usage limits at the bottom of the window.",
                        draft.show_status_bar,
                        |enabled| Action::SettingsChanged {
                            field: SettingsField::ShowStatusBar,
                            value: enabled.to_string(),
                        },
                    )
                    .keywords("status_bar"),
                    settings_widgets::toggle(
                        "Show worktree change badges",
                        "Show a changes badge beside worktrees with uncommitted changes in Projects.",
                        draft.show_worktree_changes_icons,
                        |enabled| Action::SettingsChanged {
                            field: SettingsField::ShowWorktreeChangesIcons,
                            value: enabled.to_string(),
                        },
                    )
                    .keywords("Show worktree changes icons worktree_changes_icons show_worktree_changes_icons"),
                ],
            ),
            settings_group(
                "Workspace layout",
                "Keep navigation and context readable without giving up working space.",
                vec![
                    setting_stepper(
                        "New pane width",
                        "Fraction of the workspace a new pane takes beside others. A lone pane fills the workspace; existing pane widths are kept.",
                        &draft.default_column_fraction,
                        SettingsField::DefaultColumnFraction,
                        0.25,
                        1.0,
                        0.05,
                        settings::DEFAULT_PANE_FRACTION,
                        "×",
                    )
                    .keywords("default column terminal browser chat native pane width fraction"),
                    setting_stepper(
                        "Panes side by side",
                        side_by_side_detail(context.workspace_width),
                        &draft.panes_side_by_side,
                        SettingsField::PanesSideBySide,
                        *settings::PANES_SIDE_BY_SIDE.start() as f32,
                        *settings::PANES_SIDE_BY_SIDE.end() as f32,
                        1.0,
                        settings::DEFAULT_PANES_SIDE_BY_SIDE as f32,
                        "",
                    )
                    .keywords("fit panes minimum pane width narrowest columns many panes ratio"),
                ],
            ),
        ],
        SettingsCategory::Terminal => vec![
            settings_group(
                "Text & cursor",
                "Tune every open terminal live. Application colors are controlled by the shell or terminal program.",
                vec![
                    setting_stepper(
                        "Font size",
                        "Logical pixels before interface and display scaling.",
                        &draft.terminal_font_size,
                        SettingsField::TerminalFontSize,
                        8.0,
                        40.0,
                        1.0,
                        14.0,
                        " px",
                    ),
                    setting_input(
                        "Leave empty for system monospace. Use an installed fixed-pitch family, including a Nerd Font for Powerline glyphs. Saves after you pause typing.",
                        &draft.terminal_font_family,
                        SettingsField::TerminalFontFamily,
                        invalid,
                    ),
                    monospace_font_setting(
                        &draft.terminal_font_family,
                        SettingsField::TerminalFontFamily,
                    ),
                    setting_stepper(
                        "Line height",
                        "Space between text baselines, relative to font size.",
                        &draft.terminal_line_height,
                        SettingsField::TerminalLineHeight,
                        1.0,
                        2.0,
                        0.05,
                        1.286,
                        "×",
                    ),
                    setting_stepper(
                        "Inner padding",
                        "Breathing room between terminal text and the pane edge.",
                        &draft.terminal_padding,
                        SettingsField::TerminalPadding,
                        0.0,
                        24.0,
                        2.0,
                        8.0,
                        " px",
                    ),
                    setting_input(
                        "1–10 lines per mouse-wheel notch. Use scroll speed for high-resolution wheel or trackpad input.",
                        &draft.terminal_scroll_size,
                        SettingsField::TerminalScrollSize,
                        invalid,
                    ),
                    setting_stepper(
                        "Scroll speed",
                        "Multiplier for wheel scrolling. One keeps the configured scroll size unchanged.",
                        &draft.terminal_scroll_speed,
                        SettingsField::TerminalScrollSpeed,
                        0.25,
                        4.0,
                        0.25,
                        1.0,
                        "×",
                    ),
                    settings_widgets::toggle(
                        "Scroll to the bottom when typing",
                        "Typing in a terminal scrolled up into its history returns to the newest line.",
                        draft.terminal_scroll_on_input,
                        |enabled| Action::SettingsChanged {
                            field: SettingsField::TerminalScrollOnInput,
                            value: enabled.to_string(),
                        },
                    )
                    .keywords("terminal_scroll_on_input keystroke scrollback history"),
                    terminal_theme_choice(&draft.terminal_theme, draft.has_custom_terminal_theme),
                    settings_choice(
                        "Minimum text contrast",
                        "3:1 is the default. Raise low-contrast and dim terminal text to at least 3:1 or 4.5:1 against its cell background, or choose Off to show exact program colors. Box-drawing lines stay as designed.",
                        SettingsField::TerminalMinimumContrast,
                        cagents::terminal::TerminalMinimumContrast::ALL.map(|level| {
                            (
                                level.label(),
                                level.key(),
                                draft.terminal_minimum_contrast == level.key(),
                            )
                        }),
                    )
                    .keywords(
                        "terminal_minimum_contrast contrast wcag dim faint legibility readability",
                    ),
                    settings_widgets::toggle(
                        "Confirm multiline paste",
                        "Warn before pasting multiple lines when the program does not support bracketed paste.",
                        draft.confirm_multiline_paste,
                        |enabled| Action::SettingsChanged {
                            field: SettingsField::ConfirmMultilinePaste,
                            value: enabled.to_string(),
                        },
                    )
                    .keywords("multiline_paste"),
                    settings_choice(
                        "Cursor shape",
                        "Bar is the default. Application follows program cursor requests; explicit shapes override requests without forcing a hidden cursor visible.",
                        SettingsField::TerminalCursorStyle,
                        [
                            (
                                "Application",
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
                    ),
                ],
            ),
            settings_group(
                "History",
                "Keep enough output to investigate a task without retaining unlimited terminal history.",
                vec![setting_input(
                    "0–1,024 MiB per newly started terminal, allocated as needed. Existing history is preserved.",
                    &draft.terminal_scrollback_mib,
                    SettingsField::TerminalScrollbackMib,
                    invalid,
                )],
            ),
            settings_group(
                "Upgrades",
                "Replacing the daemon checkpoints terminals and conversations, then resumes them.",
                vec![settings_widgets::toggle(
                    "Relaunch unresumable agents on upgrade",
                    "Reopen an agent whose conversation cannot be resumed exactly in its resume picker, instead of refusing the upgrade. Other running jobs still block it.",
                    draft.relaunch_agents_on_upgrade,
                    |enabled| Action::SettingsChanged {
                        field: SettingsField::RelaunchAgentsOnUpgrade,
                        value: enabled.to_string(),
                    },
                )
                .keywords("unresumable_agents")],
            ),
            settings_group(
                "Restarts",
                "What happens when this computer starts again after a shutdown or reboot.",
                vec![settings_widgets::toggle(
                    "Resume sessions when this computer starts",
                    "After this computer restarts, reopen its stopped chats and agents the first time the daemon starts, such as when you open the app or run a cagents command. They start idle; any that cannot resume are reported in notifications. For another computer, run cagents daemon boot enable --resume-sessions on it, for example over SSH; that also starts its daemon when it starts.",
                    draft.resume_sessions_after_reboot,
                    |enabled| Action::SettingsChanged {
                        field: SettingsField::ResumeSessionsAfterReboot,
                        value: enabled.to_string(),
                    },
                )
                .keywords("reboot boot resume headless")],
            ),
        ],
        SettingsCategory::Links => vec![settings_group(
            "Link handling",
            "Choose the default browser for links. Modified clicks explicitly choose either browser.",
            vec![
                setting_input(
                    "Use {query} where the search terms belong, for example https://duckduckgo.com/?q={query}.",
                    &draft.browser_search_url,
                    SettingsField::BrowserSearchUrl,
                    invalid,
                ),
                #[cfg(target_os = "linux")]
                setting_field(
                    "Browser logins",
                    "Choose sites from local browser profiles to import into this app session.",
                    ui_controls::button::secondary("Import browser logins")
                        .on_press(Action::ImportBrowserLogins)
                        .into(),
                )
                .label_in_control(),
                settings_choice(
                    "Open links in",
                    if cfg!(target_os = "macos") {
                            "Regular clicks use this destination. Cmd+click and Cmd+Shift+click override it."
                        } else {
                            "Regular clicks use this destination. Ctrl+click and Ctrl+Shift+click override it."
                        },
                    SettingsField::LinkOpenDestination,
                    [
                        (
                            "In-app browser",
                            LinkOpenDestination::IntegratedBrowser.as_str(),
                            draft.link_open_destination == LinkOpenDestination::IntegratedBrowser,
                        ),
                        (
                            "System default",
                            LinkOpenDestination::SystemDefault.as_str(),
                            draft.link_open_destination == LinkOpenDestination::SystemDefault,
                        ),
                    ],
                ),
                settings_choice(
                    "System default gesture",
                    "Opens a link in the system browser, and a file an agent names in its default app. The other gesture opens either one in cagents. Both work regardless of the default above.",
                    SettingsField::LinkOpenGesture,
                    [
                        (
                            if cfg!(target_os = "macos") {
                            "Cmd+Click"
                        } else {
                            "Ctrl+Click"
                        },
                            LinkOpenGesture::ControlClick.as_str(),
                            draft.link_open_gesture == LinkOpenGesture::ControlClick,
                        ),
                        (
                            if cfg!(target_os = "macos") {
                            "Cmd+Shift+Click"
                        } else {
                            "Ctrl+Shift+Click"
                        },
                            LinkOpenGesture::ControlShiftClick.as_str(),
                            draft.link_open_gesture == LinkOpenGesture::ControlShiftClick,
                        ),
                    ],
                ),
                settings_choice(
                    "Open pull requests in",
                    "Where a pull request row in Projects opens. The review pane fetches the changes and tracks which files you have viewed.",
                    SettingsField::PullRequestOpenTarget,
                    [
                        (
                            "Review pane",
                            PullRequestOpenTarget::Review.as_str(),
                            draft.pull_request_open_target == PullRequestOpenTarget::Review,
                        ),
                        (
                            "Browser link",
                            PullRequestOpenTarget::Link.as_str(),
                            draft.pull_request_open_target == PullRequestOpenTarget::Link,
                        ),
                    ],
                ),
            ],
        )],
        SettingsCategory::Experimental => vec![settings_group(
            "Experimental",
            "Features still being worked out. Each is off until you turn it on, and may change or go away in a later version.",
            settings::Experiment::ALL
                .iter()
                .map(|&experiment| experiment_setting(experiment, draft))
                .collect(),
        )],
        SettingsCategory::Keyboard => keyboard_groups(
            draft,
            invalid,
            context.pressed_key,
            context.conflict_layout,
            context.active_layout,
            conflicts_only,
        ),
    }
}

fn category_icon(category: SettingsCategory) -> Icon {
    match category {
        SettingsCategory::Notifications => Icon::Attention,
        SettingsCategory::General => Icon::Settings,
        SettingsCategory::Appearance => Icon::Display,
        SettingsCategory::Terminal => Icon::Terminal,
        SettingsCategory::Links => Icon::Browser,
        SettingsCategory::Keyboard => Icon::Keyboard,
        SettingsCategory::NativeChat => Icon::Chat,
        SettingsCategory::Inspector => Icon::SplitPanel,
        SettingsCategory::Editor => Icon::Edit,
        SettingsCategory::Accounts => Icon::Users,
        SettingsCategory::Experimental => Icon::Experiment,
        SettingsCategory::About => Icon::Info,
    }
}

fn settings_icon(name: Icon) -> widget::icon::Icon {
    name.handle().icon().size(16)
}

fn category_button<'a>(
    item: SettingsCategory,
    selected: SettingsCategory,
    refused: bool,
) -> Element<'a, Action> {
    let mut row = ui_controls::list_row(Some(category_icon(item)), item.label())
        .selected(item == selected)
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
        SettingsFeedback::Saved => design::caption(SAVED).into(),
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
/// The width of the category rail beside the settings.
const RAIL_WIDTH: f32 = 42.0 * design::GRID_UNIT;
/// How narrow a shortcut's action name may become beside its keys before the
/// keys move beneath it: room for a short name, such as "Close pane", or about
/// half of a long one on each of two lines.
const SHORTCUT_LABEL_MIN_WIDTH: f32 = 120.0;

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
    let content_max_width = if category == SettingsCategory::Keyboard {
        960.0
    } else {
        CONTENT_MAX_WIDTH
    };
    let narrow = width < RAIL_BREAKPOINT;
    let refused = |item: SettingsCategory| invalid.keys().any(|field| field.category() == item);
    let searching = !query.trim().is_empty();
    let conflicts_only =
        context.pressed_key.is_none() && query.trim().eq_ignore_ascii_case("conflicts");
    let gutter = if narrow {
        space::M
    } else {
        5.0 * design::GRID_UNIT
    };

    let mut search = ui_controls::field::search("Search settings", query)
        .id(settings_widgets::search_id())
        .on_input(Action::SettingsSearchChanged)
        .width(Length::Fill);
    if !query.is_empty() {
        search = search.trailing_icon(ui_controls::field::clear(Action::SettingsSearchChanged(
            String::new(),
        )));
    }
    // Whether the page was saved is reported beside whatever names the page:
    // its title, or in a narrow pane the category picker, so the report never
    // adds a row that pushes the settings down under the pointer.
    let mut status = save_status(feedback, invalid.len());
    let navigation: Element<'a, Action> = if narrow {
        let mut rows: Vec<Element<'a, Action>> = vec![search.into()];
        // Search results span every category, so the picker gives its room
        // to them while a query is active.
        if !searching {
            let listed: Vec<_> = SettingsCategory::listed().collect();
            let labels: Vec<_> = listed.iter().map(|item| item.label()).collect();
            let selected = listed.iter().position(|item| *item == category);
            let picker = ui_controls::field::select(labels, selected, move |index| {
                Action::SelectSettingsCategory(listed[index])
            })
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
                widget::row::with_children([picker, report])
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
                    SettingsCategory::listed()
                        .map(|item| category_button(item, category, refused(item))),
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
        .class(cosmic::style::iced::Scrollable::Minimal)
        .width(Length::Fill)
        .height(Length::Fill);
        let categories = interaction::overflow_fade_y(categories, design::base);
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

    let categories: Vec<_> = if context.pressed_key.is_some() || conflicts_only {
        vec![SettingsCategory::Keyboard]
    } else if searching {
        SettingsCategory::listed().collect()
    } else {
        vec![category]
    };
    let mut results = Vec::new();
    let mut page_description = None;
    for category in categories {
        let filter = if context.pressed_key.is_some()
            || settings_widgets::matches(category.label(), query)
        {
            ""
        } else {
            query
        };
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
            let filter = if conflicts_only && group.title() == "Keyboard shortcuts" {
                ""
            } else {
                filter
            };
            group.view(category.label(), filter)
        }));
    }
    if conflicts_only && results.len() == 1 {
        // With no layout to check, an empty list would read as "no conflicts".
        let unchecked =
            context.conflict_layout == ConflictLayout::Active && context.active_layout.is_none();
        results.push(
            design::body(if unchecked {
                "Can’t read this keyboard’s layout. Choose a layout above, or use Filter by pressed key."
            } else {
                "No conflicts"
            })
            .wrapping(iced::widget::text::Wrapping::Word)
            .into(),
        );
    } else if context.pressed_key.is_some() && results.len() == 1 {
        // The filter controls remain available even when no binding matches.
        results.push(design::body("No matching shortcuts").into());
    } else if results.is_empty() {
        results.push(design::body("No matching settings").into());
    }
    if let Some(SettingsFeedback::Error(message)) = feedback {
        // Not any one field's fault, so it leads the page rather than
        // sitting under a control.
        results.insert(
            0,
            design::body(message)
                .class(cosmic::theme::Text::Custom(design::destructive_text))
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill)
                .into(),
        );
    }
    // The page title outranks the section titles under it. A narrow page
    // leaves the category's name, and its save state, to the picker above it.
    let titled = searching || !narrow;
    let mut header: Vec<Element<'a, Action>> = Vec::new();
    if titled || status.is_some() {
        let title: Element<'a, Action> = if titled {
            design::display(if conflicts_only {
                "Shortcut conflicts"
            } else if searching {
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
            widget::row::with_children(std::iter::once(title).chain(status))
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
        let scope = if searching || category == SettingsCategory::Accounts {
            format!(
                "Preferences are saved on this computer. Default accounts and sign-ins are on {device}."
            )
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
        widget::container(
            widget::container(widget::column::with_children(header).width(Length::Fill))
                .max_width(content_max_width),
        )
        .padding(iced::Padding {
            top: space::M,
            right: gutter,
            bottom: 0.0,
            left: gutter,
        })
        .width(Length::Fill)
    });
    let scroll = widget::scrollable(
        widget::container(
            widget::column::with_children(results)
                .spacing(design::rhythm::SECTION_TO_SECTION)
                .width(Length::Fill)
                .max_width(content_max_width),
        )
        .padding(iced::Padding {
            top: design::rhythm::PAGE_TO_SECTION,
            right: gutter,
            bottom: space::XL,
            left: gutter,
        })
        .width(Length::Fill),
    )
    .direction(cosmic::iced::widget::scrollable::Direction::Vertical(
        design::scrollbar(),
    ))
    .id(settings_widgets::content_id())
    .class(cosmic::style::iced::Scrollable::Minimal)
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
    setting_field(
        "Color theme",
        "Live terminal colors. Add a custom_terminal_theme table to settings.toml to create your own; application color overrides remain intact.",
        ui_controls::field::select(labels, index, move |index| Action::SettingsChanged {
            field: SettingsField::TerminalTheme,
            value: choices[index].1.to_owned(),
        })
        .into(),
    )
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
    let chosen = dictation::chosen_model(&draft.dictation_model);
    let rows: Vec<Element<'a, Action>> = catalog::MODELS
        .iter()
        .map(|model| {
            let selected = model.id == chosen.id;
            let installed = dictation.installed.contains(&model.id);
            let downloading = dictation
                .downloading
                .filter(|(id, _, _)| *id == model.id)
                .map(|(_, done, total)| (done, total));
            let size = dictation::megabytes(model.size());
            let status = match downloading {
                Some((done, total)) if total > 0 => format!(
                    "Downloading {} of {} MB",
                    dictation::megabytes(done),
                    dictation::megabytes(total)
                ),
                Some(_) => "Downloading…".to_owned(),
                None if installed => format!("Downloaded, {size} MB"),
                None => format!("{size} MB to download"),
            };
            let marker: Element<'a, Action> = if selected {
                settings_icon(Icon::Check).into()
            } else {
                iced::widget::Space::new().width(16).height(16).into()
            };
            let choice = widget::button::custom(
                widget::row::with_children(vec![
                    marker,
                    widget::column::with_children(vec![
                        design::body(model.name).into(),
                        design::caption(format!("{} · {status}", model.languages))
                            .class(cosmic::theme::Text::Custom(design::secondary_text))
                            .into(),
                    ])
                    .into(),
                ])
                .spacing(space::S)
                .align_y(Alignment::Center),
            )
            .name(model.name)
            .class(sidebar::sidebar_button_style(selected))
            .selected(selected)
            .padding([space::XS, space::S])
            .width(Length::Fill)
            .on_press(Action::SettingsChanged {
                field: SettingsField::DictationModel,
                value: model.id.to_owned(),
            });
            // The caption beside the command already says where the model
            // stands ("120 MB to download", "Downloaded"), so the command is
            // its verb alone, at one width in every row.
            let command: Element<'a, Action> = if downloading.is_some() {
                ui_controls::icon_button(Icon::Cancel, format!("Cancel downloading {}", model.name))
                    .on_press(Action::CancelDictationDownload)
                    .into()
            } else if installed {
                ui_controls::icon_button(Icon::Delete, format!("Remove {}", model.name))
                    .on_press(Action::RemoveDictationModel(model.id))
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
                    .focus_stop()
                    .into(),
                    None => ui_controls::icon_button(Icon::Download, title)
                        .on_press(Action::InstallDictationModel(model.id))
                        .into(),
                }
            };
            widget::row::with_children(vec![choice.into(), command])
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into()
        })
        .collect();
    let models = setting_field(
        "Speech model",
        format!(
            "Speech is recognized on this computer; your voice is not sent anywhere. \
             The model is downloaded once, here or when you first dictate. {}.",
            chosen.attribution
        ),
        widget::column::with_children(rows)
            .spacing(space::XS)
            .width(Length::Fill)
            .into(),
    )
    .error(dictation.problem)
    .keywords("dictation speech voice microphone parakeet dictation_model");
    let sends = settings_widgets::toggle(
        "Send when dictation stops",
        "Stopping with the microphone or the Dictate shortcut sends the message once the last words are in. Done and Escape always leave it in the draft for you to read and send.",
        draft.dictation_sends,
        |enabled| Action::SettingsChanged {
            field: SettingsField::DictationSends,
            value: enabled.to_string(),
        },
    )
    .keywords("dictation speech voice dictation_sends");
    Some(settings_group(
        "Dictation",
        "Speak a message instead of typing it, with the microphone beside the draft or its shortcut.",
        vec![models, sends],
    ))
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
    let button = match chord {
        Some(chord) => format!("the inspectors button at its top right, or {chord},"),
        None => "the inspectors button at its top right".to_owned(),
    };
    format!(
        "Applies to every pane whose inspector you haven't shown or hidden yourself. \
         When a strip has panes with inspectors, {button} shows or hides them all at once."
    )
}

fn shortcut_group(field: SettingsField) -> &'static str {
    use workspace_widget::GlobalShortcut as Action;
    match field.shortcut_action().expect("shortcut field") {
        Action::ChatPermissions
        | Action::ChatModel
        | Action::ChatAccount
        | Action::Dictate
        | Action::NewThread => "Chat",
        Action::ReviewToggleViewed
        | Action::ReviewNextFile
        | Action::ReviewPreviousFile
        | Action::ReviewNextUnviewed
        | Action::ReviewNextChange
        | Action::ReviewPreviousChange => "Review",
        Action::CycleWorkspace(_)
        | Action::CommandPalette
        | Action::RunSavedCommand
        | Action::FocusProjectSearch
        | Action::ToggleProjects
        | Action::FilterAttention
        | Action::ToggleCheckouts
        | Action::OpenProject
        | Action::OpenSettings
        | Action::OpenWorktrees
        | Action::OpenCandidates => "Navigation",
        Action::ToggleTabFocus => "Editor",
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

fn keyboard_groups<'a>(
    draft: &'a SettingsDraft,
    invalid: &'a HashMap<SettingsField, String>,
    pressed_key: Option<&keyboard::Event>,
    preview: ConflictLayout,
    active_layout: Option<&[LayoutKey]>,
    conflicts_only: bool,
) -> Vec<Group<'a, Action>> {
    // A shortcut the window does not offer is neither listed nor counted
    // in a conflict.
    let hidden: Vec<_> = SettingsField::SHORTCUTS
        .into_iter()
        .filter(|field| !draft.offers_shortcut(*field))
        .filter_map(SettingsField::shortcut_action)
        .collect();
    let values: Vec<_> = draft
        .shortcut_values()
        .into_iter()
        .filter(|(action, _)| !hidden.contains(action))
        .collect();
    let parsed: Vec<_> = values
        .iter()
        .flat_map(|&(action, value)| {
            settings::parse_chords(value)
                .into_iter()
                .filter_map(move |chord| {
                    let binding = settings::parse_shortcut(&chord).ok()?;
                    Some(DraftShortcut {
                        action,
                        binding,
                        matches_pressed_key: pressed_key.is_some_and(|event| {
                            workspace_widget::shortcut_event_matches(binding, event)
                        }),
                    })
                })
        })
        .collect();
    let preview = if pressed_key.is_some() || !conflicts_only {
        ConflictLayout::Active
    } else {
        preview
    };
    let warnings = shortcut_conflicts::warnings(&parsed, pressed_key, preview, active_layout);
    // These two lead the table with no label of their own, and the keyboard
    // glyph alone already means "Record shortcut" on every row beneath, so
    // each keeps its words beside its glyph. The conflicts filter names the
    // view it switches to, as a toggle; it keeps the room of both names so
    // the row does not shift when it is pressed.
    let conflicts_action = if conflicts_only {
        Action::SelectSettingsCategory(SettingsCategory::Keyboard)
    } else {
        Action::SelectConflictLayout(ConflictLayout::Active)
    };
    let filter_controls = widget::row::with_children(vec![
        ui_controls::button::quiet("Filter by pressed key")
            .icon(Icon::Keyboard.handle())
            .on_press(Action::FilterByKey)
            .into(),
        ui_controls::button::quiet("Show only conflicts")
            .instead("Show all shortcuts", conflicts_only)
            .icon(
                if conflicts_only {
                    Icon::List
                } else {
                    Icon::Filter
                }
                .handle(),
            )
            .on_press(conflicts_action)
            .into(),
    ])
    .spacing(space::XS)
    .into();
    let mut controls =
        vec![setting_field("Filter shortcuts", "", filter_controls).label_in_control()];
    // The main page and the pressed-key filter always check the active layout
    // or the pressed key, so the picker belongs to the Conflicts view alone.
    if conflicts_only && pressed_key.is_none() {
        let layouts = ConflictLayout::ALL;
        let selection = layouts.iter().position(|layout| *layout == preview);
        controls.push(setting_field(
            "Conflict layout",
            "",
            ui_controls::field::select(
                layouts.map(ConflictLayout::label).to_vec(),
                selection,
                move |index| Action::SelectConflictLayout(layouts[index]),
            )
            .into(),
        ));
    }
    // About every default at once rather than one key or its conflicts.
    if pressed_key.is_none() && !conflicts_only {
        controls.push(
            settings_widgets::toggle(
                "Send shell shortcuts to the terminal",
                SHELL_SHORTCUTS_DESCRIPTION,
                draft.terminal_takes_shell_shortcuts,
                |enabled| Action::SettingsChanged {
                    field: SettingsField::TerminalTakesShellShortcuts,
                    value: enabled.to_string(),
                },
            )
            .keywords("terminal_takes_shell_shortcuts shell vim tmux readline focus"),
        );
    }
    let mut groups = vec![settings_group(
        "Keyboard shortcuts",
        "Leave blank to unbind optional actions. Required actions need at least one chord. Fixed chords belong to native surfaces.",
        controls,
    ).compact()];
    for group in ["Panes", "Navigation", "Chat", "Review", "Editor"] {
        let mut rows: Vec<_> = SettingsField::shortcuts_in_display_order()
            .filter(|field| shortcut_group(*field) == group && draft.offers_shortcut(*field))
            .filter_map(|field| {
                let action = field.shortcut_action().expect("shortcut field");
                let value = values
                    .iter()
                    .find(|(candidate, _)| *candidate == action)
                    .expect("registered draft")
                    .1;
                (pressed_key.is_none()
                    || parsed
                        .iter()
                        .any(|shortcut| shortcut.action == action && shortcut.matches_pressed_key))
                .then(|| {
                    shortcut_input(
                        field.label(),
                        value,
                        field,
                        &parsed,
                        invalid,
                        warnings.get(&action).map(String::as_str),
                    )
                })
            })
            .collect();
        for fixed in settings::FIXED_SHORTCUTS
            .iter()
            .filter(|fixed| fixed.scope == group)
        {
            let keys = fixed.chords.join(", ");
            if !fixed_shortcut_matches_pressed_key(fixed, pressed_key) {
                continue;
            }
            let row = widget::row::with_children(vec![
                design::body(fixed.label)
                    .width(Length::FillPortion(3))
                    .into(),
                // The keys end where a bound row's do, before the Record
                // and Reset buttons a fixed chord has no use for, so the
                // Keys column keeps one edge.
                widget::container(interaction::chords_caps(
                    fixed
                        .chords
                        .iter()
                        .map(|chord| interaction::KeyChord::new(*chord)),
                ))
                .padding([0.0, space::S])
                .align_x(Alignment::End)
                .width(Length::FillPortion(4))
                .into(),
                iced::widget::Space::new()
                    .width(2.0 * design::COMPACT_CONTROL_SIZE + 2.0)
                    .into(),
                design::caption("Fixed").width(64).into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center);
            rows.push(
                setting_field(fixed.label, "", row.into())
                    .label_in_control()
                    .keywords(&keys)
                    .keywords("fixed"),
            );
        }
        if !rows.is_empty() {
            groups.push(settings_group(group, "Action · Keys · Source", rows).compact());
        }
    }
    groups
}

/// What a focused terminal gets, by the keys this platform's defaults share
/// with shells.
const SHELL_SHORTCUTS_DESCRIPTION: &str = if cfg!(target_os = "macos") {
    "When on, a focused terminal gets default shortcuts its programs may use, such as F2. Shortcuts with Cmd still work there, as do keys you choose in place of a default. When off, cagents takes them first."
} else {
    "When on, a focused terminal gets default shortcuts its programs may use, such as Ctrl+W, Ctrl+F, F2 and those with Alt. By default, Ctrl+Shift+W then closes the pane, Ctrl+Shift+F finds, and Ctrl+PageUp and Ctrl+PageDown change pane. Keys you choose in place of a default still work there. When off, cagents takes them first."
};

/// The Record button of a shortcut row.
pub fn record_shortcut_button(field: SettingsField) -> widget::Id {
    widget::Id::new(format!("settings.shortcut.record.{field:?}"))
}

fn shortcut_input<'a>(
    label: &'static str,
    value: &'a str,
    field: SettingsField,
    parsed: &[DraftShortcut],
    invalid: &'a HashMap<SettingsField, String>,
    warning: Option<&str>,
) -> Setting<'a, Action> {
    let action = field
        .shortcut_action()
        .expect("shortcut setting has command");
    let index = SettingsField::SHORTCUTS
        .iter()
        .position(|candidate| *candidate == field)
        .expect("shortcut index");
    let chords = settings::parse_chords(value);
    let default = workspace_widget::shortcut_chords(action, &KeyboardShortcuts::default());
    let source = if value == default { "Default" } else { "User" };
    let mut controls: Vec<Element<'a, Action>> = chords
        .iter()
        .enumerate()
        .map(|(index, chord)| {
            let mut remaining = chords.clone();
            remaining.remove(index);
            let keys = interaction::KeyChord::new(chord.as_str());
            let name = format!("Remove {keys} shortcut for {label}");
            let control = widget::button::custom(
                widget::container(
                    widget::row::with_children(vec![
                        interaction::key_caps(&keys),
                        widget::icon(Icon::Close.handle())
                            .size(design::COMPACT_ICON_SIZE)
                            .into(),
                    ])
                    .spacing(space::XS)
                    .align_y(Alignment::Center),
                )
                .center_y(Length::Fill),
            )
            .name(name.clone())
            .class(ui_controls::button::quiet_class())
            .padding([0.0, space::S])
            .height(design::DENSE_ROW_HEIGHT)
            .on_press(Action::SettingsDraftChanged {
                field,
                value: settings::format_chords(&remaining),
            });
            interaction::tooltip(control, name)
        })
        .collect();
    // Record, Reset and Source end the row as one unit: they never part
    // across lines, Source keeps its column in every row, and it stays on
    // the keys' line when they move beneath the action's name.
    controls.push(
        widget::row::with_children(vec![
            widget::row::with_children(vec![
                ui_controls::icon_button(Icon::Keyboard, format!("Record shortcut for {label}"))
                    .id(record_shortcut_button(field))
                    .compact()
                    .on_press(Action::RecordShortcut(field))
                    .into(),
                ui_controls::icon_button(Icon::Undo, format!("Reset {label} shortcut"))
                    .compact()
                    .on_press_maybe((value != default).then_some(Action::SettingsDraftChanged {
                        field,
                        value: default,
                    }))
                    .into(),
            ])
            .spacing(2)
            .into(),
            design::caption(source).width(64).into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center)
        .into(),
    );
    let required = if settings::shortcut_required(index) {
        " · required"
    } else {
        ""
    };
    let mut error = invalid.get(&field).cloned();
    if error.is_none() {
        for chord in &chords {
            match settings::parse_shortcut(chord) {
                Err(reason) => {
                    error = Some(sentence(reason));
                    break;
                }
                Ok(binding) => {
                    if let Some(reason) = settings::shortcut_chord_refusal(binding) {
                        error = Some(sentence(reason));
                        break;
                    }
                    if let Some(other) = parsed
                        .iter()
                        .find(|other| other.action != action && other.binding == binding)
                    {
                        error = Some(format!(
                            "Conflicts with {}",
                            workspace_widget::shortcut_descriptor(other.action).label
                        ));
                        break;
                    }
                }
            }
        }
    }
    // The keys and their buttons end the action's line while its name keeps
    // readable room, and otherwise move beneath the name and wrap there, in
    // order.
    let row = ui_controls::labeled_controls(design::body(format!("{label}{required}")), controls)
        .min_label(SHORTCUT_LABEL_MIN_WIDTH)
        .spacing(2.0)
        .label_gap(space::S);
    let mut children = vec![row.into()];
    let (feedback, keywords) = if let Some(reason) = error {
        (
            Some(
                design::caption(reason)
                    .class(cosmic::theme::Text::Custom(design::destructive_text)),
            ),
            "conflicts unsaved",
        )
    } else if let Some(warning) = warning {
        (
            Some(
                design::caption(warning.to_owned())
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .width(Length::Fill),
            ),
            "conflicts",
        )
    } else {
        (None, "")
    };
    if let Some(feedback) = feedback {
        children.push(feedback.into());
    }
    setting_field(
        label,
        "",
        widget::column::with_children(children).spacing(2).into(),
    )
    .label_in_control()
    .keywords(value)
    .keywords(settings::shortcut_search_keywords(value))
    .keywords(format!("keyboard_shortcuts {source} {keywords}"))
}

#[cfg(test)]
mod keyboard_table_tests {
    use super::*;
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
        let room = |width: f32| {
            side_by_side_detail(width)
                .rsplit_once(". ")
                .map(|(_, hint)| hint.to_owned())
        };
        assert_eq!(
            room(0.0),
            Some("Fewer fit where a pane would be too narrow to read.".into())
        );
        assert_eq!(room(f32::NAN), room(0.0), "unmeasured");
        assert_eq!(
            room(700.0).as_deref(),
            Some("This window is too narrow for two.")
        );
        // A 2560 px window less the sidebar, whatever the setting says.
        assert_eq!(room(2_300.0).as_deref(), Some("This window fits up to 4."));
        // Wider than the largest setting still names that most.
        assert_eq!(room(8_000.0).as_deref(), Some("This window fits up to 8."));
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
                    "Can’t read this keyboard’s layout. Choose a layout above, or use Filter by pressed key.",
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
        for group in keyboard_groups(&draft, &invalid, event, preview, active, true) {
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
            source: Option<Rectangle>,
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
                if matches!(text, "Default" | "User") {
                    self.source = Some(bounds);
                } else if text.starts_with(self.label) {
                    self.label_bounds = Some(bounds);
                }
            }
        }
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let invalid = HashMap::new();
        for width in [360.0, 560.0] {
            for field in SettingsField::SHORTCUTS {
                let action = field.shortcut_action().unwrap();
                let value = draft
                    .keyboard_shortcuts
                    .shortcut_values()
                    .into_iter()
                    .find(|(candidate, _)| *candidate == action)
                    .unwrap()
                    .1;
                let row = shortcut_input(field.label(), value, field, &[], &invalid, None);
                let mut element = settings_group("Keyboard", "", vec![row])
                    .compact()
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
                assert_eq!(
                    controls.buttons.len(),
                    settings::parse_chords(value).len() + 2
                );
                for bounds in &controls.buttons {
                    assert!(
                        bounds.width > 0.0 && bounds.height > 0.0,
                        "{field:?} at{width}: empty native control {bounds:?}"
                    );
                    assert!(
                        bounds.x >= 0.0 && bounds.x + bounds.width <= width + 0.1,
                        "{field:?} at{width}: clipped native control {bounds:?}"
                    );
                }
                // Chips may wrap in a narrow pane, but in reading order: each
                // follows the previous one on its line or starts a lower line.
                for pair in controls.buttons.windows(2) {
                    let same_line = (pair[0].center_y() - pair[1].center_y()).abs() < 4.1;
                    assert!(
                        if same_line {
                            pair[0].x + pair[0].width <= pair[1].x + 0.1
                        } else {
                            pair[1].y >= pair[0].y + pair[0].height - 0.1
                        },
                        "{field:?} at{width}: controls out of order {:?}",
                        controls.buttons
                    );
                }
                // Record and Reset stay together after the last chip.
                let [.., record, reset] = controls.buttons[..] else {
                    unreachable!("every row has Record and Reset");
                };
                assert!(
                    (record.center_y() - reset.center_y()).abs() < 0.1,
                    "{field:?} at{width}: Record and Reset separated {:?}",
                    controls.buttons
                );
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
                    "{field:?} at{width}: label {label:?} meets {:?}",
                    controls.buttons
                );
                if width == 560.0 {
                    let center = controls.buttons[0].center_y();
                    assert!(
                        label.x + label.width <= controls.buttons[0].x + 0.1,
                        "{field:?} at{width}: keys left the name's line {label:?} {:?}",
                        controls.buttons
                    );
                    assert!(
                        controls
                            .buttons
                            .iter()
                            .all(|bounds| (bounds.center_y() - center).abs() < 4.1),
                        "{field:?} at{width}: controls wrapped {:?}",
                        controls.buttons
                    );
                }
                let source = controls.source.expect("Source remains visible");
                assert!(source.width > 0.0 && source.height > 0.0);
                assert!(source.x >= 0.0 && source.x + source.width <= width + 0.1);
                assert!(
                    reset.x + reset.width <= source.x + 0.1
                        && (source.center_y() - reset.center_y()).abs() < 4.1,
                    "{field:?} at{width}: Source {source:?} left Reset {reset:?}"
                );
                if width == 560.0 {
                    assert!(
                        node.size().height <= 64.0,
                        "{field:?} atwide table must stay compact: {:?}",
                        node.size()
                    );
                }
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
    fn antigravity_default_setting_describes_fresh_conversation_routing() {
        use iced::advanced::{Layout, layout, widget::Tree};

        let choice = default_account_choice(agent::Provider::Antigravity, &[]);
        let mut element = settings_group("Default account", "", vec![choice])
            .view("Accounts", "")
            .unwrap();
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(700.0, 600.0)),
        );
        let mut found = Focusables::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut found);
        assert!(found.1.iter().any(|(text, _)| text == "Antigravity"));
        assert!(
            found.1.iter().any(|(text, _)| {
                text.contains("Existing conversations stay with their account.")
            })
        );
        assert!(!found.1.iter().any(|(text, _)| text.contains("terminals")));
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
        use iced::advanced::{Layout, layout, widget::Tree};
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let draft = SettingsDraft::from_settings(&AppSettings::default());
        let invalid = HashMap::new();
        let mut context = test_context(&invalid, DictationSettings::default());
        context.feedback = feedback;
        context.active_layout = active_layout;
        context.conflict_layout = conflict_layout;
        context.device = device;
        let mut element = settings_layout(category, &draft, query, &context, width);
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 2000.0)),
        );
        let mut found = Focusables::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut found);
        found
    }

    fn test_context<'a>(
        invalid: &'a HashMap<SettingsField, String>,
        dictation: DictationSettings<'a>,
    ) -> SettingsContext<'a> {
        SettingsContext {
            feedback: None,
            invalid,
            pressed_key: None,
            active_layout: None,
            conflict_layout: ConflictLayout::Active,
            device: None,
            accounts: Vec::new(),
            providers: account::Account::REPORTED
                .into_iter()
                .map(|provider| (provider, "Account available".into()))
                .collect(),
            updates: UpdateSummary {
                status: String::new(),
                failed: false,
                check_label: None,
                open_log: false,
                can_check: false,
                available: None,
                installer: None,
                apply_blocker: None,
                detail: String::new(),
            },
            browser_frames: None,
            testing_notification: false,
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
        use iced::advanced::{Layout, layout, mouse, widget::Tree};
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let draft = SettingsDraft::from_settings(settings);
        let invalid = HashMap::new();
        let context = test_context(&invalid, dictation);
        let mut element = settings_layout(category, &draft, query, &context, 900.0);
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

    /// While the sidebar's checkouts experiment is off, Settings offers
    /// neither their mode nor their shortcut, as the window offers neither.
    #[test]
    fn sidebar_checkout_settings_wait_for_their_experiment() {
        let mut settings = AppSettings::default();
        for enabled in [false, true] {
            settings.set_experiment(settings::Experiment::SidebarCheckouts, enabled);
            for (category, name) in [
                (SettingsCategory::General, "Checkouts in sidebar"),
                (SettingsCategory::Keyboard, "Show or hide checkouts"),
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

    /// General always offers the candidates toggle, on by default; Keyboard
    /// lists their shortcut only while they are on, as the window offers it.
    #[test]
    fn the_candidates_shortcut_waits_for_candidates() {
        let mut settings = AppSettings::default();
        for enabled in [true, false] {
            settings.set_candidates_enabled(enabled);
            let names = |category| {
                announced_from(&settings, category, "", DictationSettings::default())
                    .into_iter()
                    .map(|control| control.name)
                    .collect::<Vec<_>>()
            };
            let general = names(SettingsCategory::General);
            assert!(
                general.iter().any(|name| name.contains("Show candidates")),
                "{general:#?}"
            );
            let keyboard = names(SettingsCategory::Keyboard);
            assert_eq!(
                keyboard.iter().any(|name| name.contains("Open candidates")),
                enabled,
                "candidates {enabled}: {keyboard:#?}"
            );
            assert!(keyboard.iter().any(|name| name.contains("Open worktrees")));
        }
    }

    /// The filters are kit buttons named for what they do, and in the
    /// conflicts view the same control returns to every shortcut.
    #[test]
    fn shortcut_filters_name_what_they_do() {
        for query in ["", "conflicts"] {
            let controls = announced(
                SettingsCategory::Keyboard,
                query,
                DictationSettings::default(),
            );
            assert!(
                find(&controls, "Filter by pressed key").enabled,
                "{query:?}"
            );
            let (toggle, hidden) = if query.is_empty() {
                ("Show only conflicts", "Show all shortcuts")
            } else {
                ("Show all shortcuts", "Show only conflicts")
            };
            assert!(find(&controls, toggle).enabled, "{query:?}");
            assert!(
                !controls.iter().any(|control| control.name == hidden),
                "{query:?}: the name it keeps room for is not announced"
            );
            assert!(
                !controls
                    .iter()
                    .any(|control| control.name == "Conflicts" || control.name == "All shortcuts"),
                "{query:?}"
            );
        }
    }

    /// A shortcut's key chip removes that chord, and says which one.
    #[test]
    fn shortcut_chips_name_the_chord_they_remove() {
        let controls = announced(SettingsCategory::Keyboard, "", DictationSettings::default());
        assert!(
            controls
                .iter()
                .any(|control| control.name.starts_with("Remove ")
                    && control.name.contains(" shortcut for ")
                    && control.enabled),
            "{controls:#?}"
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
                    "Default accounts and sign-ins are on amd.",
                ),
                (
                    SettingsCategory::Appearance,
                    "default accounts",
                    "Default accounts and sign-ins are on amd.",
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
        for (width, edge) in [
            (narrow, narrow - space::M),
            (700.0, 700.0 - 5.0 * design::GRID_UNIT),
        ] {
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
        let category = SettingsCategory::NativeChat;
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
                .filter(|(text, _)| text.starts_with("Message composition"))
                .count();
            assert_eq!(description, 1, "page description at {width}");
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
        assert!(detail.starts_with("Applies to every pane whose inspector"));
        assert!(
            detail.contains("or Alt+Shift+I, shows or hides"),
            "{detail}"
        );

        draft.set(
            SettingsField::ShortcutToggleAllInspectors,
            "Hyper+Nope, Ctrl+Alt+J".into(),
        );
        assert!(inspector_default_detail(&draft).contains("or Ctrl+Alt+J, shows"));

        draft.set(SettingsField::ShortcutToggleAllInspectors, String::new());
        let detail = inspector_default_detail(&draft);
        assert!(
            detail.contains("at its top right shows or hides them all"),
            "{detail}"
        );
    }

    #[test]
    fn an_experiments_shortcut_is_listed_only_while_the_experiment_is_on() {
        let mut draft = SettingsDraft::from_settings(&AppSettings::default());
        let invalid = HashMap::new();
        let listed = |draft: &SettingsDraft| {
            keyboard_groups(draft, &invalid, None, ConflictLayout::Active, None, false)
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
        let groups = keyboard_groups(&draft, &invalid, None, ConflictLayout::Active, None, false);
        let matches = groups
            .into_iter()
            .filter_map(|group| group.view("Keyboard", "Ctrl+Tab"))
            .count();
        assert_eq!(
            matches, 3,
            "the pane action, chat action and fixed navigation row all match"
        );
        assert_eq!(
            keyboard_groups(&draft, &invalid, None, ConflictLayout::Active, None, false)
                .into_iter()
                .filter_map(|group| group.view("Keyboard", "Ctrl+="))
                .count(),
            1
        );
        draft.set(SettingsField::ShortcutRenamePane, "Control + F8".into());
        draft.set(SettingsField::ShortcutChatModel, "F8 + Control".into());
        assert_eq!(
            keyboard_groups(&draft, &invalid, None, ConflictLayout::Active, None, false)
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
            keyboard_groups(
                &draft,
                &invalid,
                Some(&shifted),
                ConflictLayout::Active,
                None,
                false
            )
            .into_iter()
            .filter_map(|group| group.view("Keyboard", ""))
            .count(),
            3,
            "filter controls and both numeric/symbol action groups are visible"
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
            keyboard_groups(
                &draft,
                &invalid,
                Some(&numpad),
                ConflictLayout::Active,
                None,
                false
            )
            .len(),
            1,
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
            keyboard_groups(
                &draft,
                &invalid,
                Some(&keypad_reset),
                ConflictLayout::Active,
                None,
                false
            )
            .len(),
            2,
            "the pressed keypad filter renders its controls and the actual fixed reset row"
        );

        let non_latin = press(
            "à",
            "à",
            keyboard::key::Code::Digit0,
            keyboard::Modifiers::CTRL,
        );
        assert!(shortcut_matches_pressed_key("Ctrl+0", Some(&non_latin)));
        assert_eq!(
            keyboard_groups(
                &draft,
                &invalid,
                Some(&non_latin),
                ConflictLayout::Active,
                None,
                false
            )
            .len(),
            2,
            "filter controls and fixed Reset font size remain visible"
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
    fn native_chat_settings_expose_composer_status_bar_toggles_and_search() {
        let controls = announced(
            SettingsCategory::NativeChat,
            "",
            DictationSettings::default(),
        );
        for item in settings::ComposerStatusBarItem::ALL {
            let toggle = find(&controls, item.label());
            assert!(toggle.enabled, "{} should be enabled", item.label());
        }
        let searched = announced(
            SettingsCategory::General,
            "composer status bar",
            DictationSettings::default(),
        );
        for item in settings::ComposerStatusBarItem::ALL {
            let toggle = find(&searched, item.label());
            assert!(
                toggle.enabled,
                "{} should match composer status bar search",
                item.label()
            );
        }
        let cost_only = announced(
            SettingsCategory::General,
            "dollars",
            DictationSettings::default(),
        );
        assert!(find(&cost_only, "Cost").enabled);
        assert!(
            !cost_only.iter().any(|control| control.name == "Branch"),
            "searching dollars should narrow to Cost: {cost_only:#?}"
        );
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
}
