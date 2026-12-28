//! Schedule descriptions, relative timestamps, timezone matching, and shared controls.

use super::*;
use crate::chat::permission_mode;

/// What starts `automation`, and when it runs next, on a line. Being on is
/// the rule and goes without saying.
pub(super) fn standing(
    automation: &Automation,
    zone: Option<&jiff::tz::TimeZone>,
    calendar: &Calendar,
) -> String {
    let definition = &automation.definition;
    let mut facts: Vec<Cow<'_, str>> = Vec::with_capacity(4);
    if !automation.enabled {
        facts.push("Paused".into());
    }
    let directory = &definition.agent.target.directory;
    match &definition.when {
        When::Schedule(schedule) => {
            facts.push(schedule_description(schedule, zone, calendar).into());
            if let Some(next) = &automation.next {
                facts.push(format!("Next: {}", next_moment(calendar, next, zone)).into());
            }
            if definition.bot.project_agnostic {
                facts.push("Project-agnostic".into());
            } else {
                facts.push(crate::ui_controls::display_path(directory));
            }
        }
        When::PermissionPrompt { scope }
        | When::PullRequestMerged { scope }
        | When::StewardQueue { scope, .. } => {
            let event = definition.when.event_summary().unwrap_or_default();
            match scope {
                PromptScope::Everywhere => facts.push(format!("{event}, in every project").into()),
                // Which one is told by its folder.
                PromptScope::Project => {
                    facts.push(event.into());
                    facts.push(crate::ui_controls::display_path(directory));
                }
            }
            if let When::StewardQueue { at_once, .. } = &definition.when {
                facts.push(format!("Up to {at_once} at once").into());
            }
        }
        When::External { .. } | When::ShellCommand { .. } => {
            facts.push(definition.when.trigger_summary().into());
            if definition.bot.project_agnostic {
                facts.push("Project-agnostic".into());
            } else if !directory.as_os_str().is_empty() {
                facts.push(crate::ui_controls::display_path(directory));
            }
        }
    }
    if !definition.bot.extra_triggers.is_empty() {
        let count = definition.bot.extra_triggers.len();
        facts.push(if count == 1 {
            "+1 trigger".into()
        } else {
            format!("+{count} triggers").into()
        });
    }
    facts.join(" · ")
}

/// Where an automation's settings are read, which decides how much is said of
/// what starts it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingsIn {
    /// Before it is turned on: all of it.
    Enabling,
    /// Before a run by hand, where it goes without saying.
    Running,
    /// On its page: only what the line at its top leaves out.
    Page,
}

/// `automation`'s settings, as `shown_in` has them.
/// `checkout` is the main checkout of the project `automation` runs in.
pub(super) fn launch_description<'a>(
    automation: &'a Automation,
    checkout: &std::path::Path,
    mut accounts: impl Iterator<Item = &'a AccountChoice>,
    calendar: &Calendar,
    shown_in: SettingsIn,
) -> Element<'a, Action> {
    let definition = &automation.definition;
    let account = match &definition.agent.account {
        None => AUTO,
        Some(saved) => accounts
            .find(|account| account.id == *saved)
            .map_or("Saved account is unavailable", |account| {
                account.label.as_str()
            }),
    };
    let agent = &definition.agent;
    let directory = crate::ui_controls::display_path(&agent.target.directory);
    let place = if checkout == agent.target.directory {
        directory
    } else {
        format!("{directory}, a worktree of {}", folder_name(checkout)).into()
    };
    let mut facts: Vec<(&'static str, String)> = Vec::new();
    let starts = match shown_in {
        SettingsIn::Enabling => true,
        SettingsIn::Running => false,
        SettingsIn::Page => {
            definition.when.is_shell_command() || definition.when.labeled_external().is_some()
        }
    };
    if starts {
        facts.push((
            "Trigger",
            match &definition.when {
                When::Schedule(_) | When::External { .. } | When::ShellCommand { .. } => {
                    trigger_in_full(&definition.when, calendar)
                }
                When::PermissionPrompt { scope }
                | When::PullRequestMerged { scope }
                | When::StewardQueue { scope, .. } => format!(
                    "{}, {}",
                    definition.when.event_summary().unwrap_or_default(),
                    scope.label().to_lowercase()
                ),
            },
        ));
    }
    if shown_in != SettingsIn::Running {
        // Each has a place of its own, so that no line of a command can pass
        // for another trigger.
        facts.extend(
            definition
                .bot
                .extra_triggers
                .iter()
                .map(|when| ("Also", trigger_in_full(when, calendar))),
        );
    }
    facts.extend([
        (
            "Runs in",
            match &definition.when {
                // As the automation's page says it.
                When::StewardQueue { scope, .. } => format!(
                    "Each item's worktree. One without a worktree runs in {place}{}",
                    match scope {
                        PromptScope::Everywhere => ", or in its own project's folder",
                        PromptScope::Project => "",
                    }
                ),
                _ => place.into_owned(),
            },
        ),
        (
            "Agent",
            format!(
                "{}{} · Account: {account}",
                provider_index(agent.provider).map_or(agent.provider.label(), |index| {
                    AUTOMATION_PROVIDERS[index].label()
                }),
                // Its own defaults go without saying.
                [&agent.model, &agent.reasoning_effort]
                    .into_iter()
                    .flatten()
                    .map(|chosen| format!(" · {chosen}"))
                    .collect::<String>(),
            ),
        ),
        (
            "Permissions",
            format!(
                "{}. {}",
                permission_label(agent.provider, agent.permission_mode.as_deref()),
                if definition.when.answers_prompts() {
                    "It can read files but change nothing.".to_owned()
                } else {
                    permission_effect(
                        agent.provider,
                        agent.permission_mode.as_deref(),
                        while_asking(
                            definition.when.stewards(),
                            matches!(definition.when, When::PullRequestMerged { .. }),
                        ),
                    )
                }
            ),
        ),
    ]);
    if definition.session_mode == SessionMode::Reuse {
        facts.push((
            "Chat",
            match definition.reuse_minutes {
                None => "Runs continue in the same agent.".to_owned(),
                Some(minutes) => format!(
                    "Runs continue in the same agent, starting a new one after {} idle.",
                    reuse_time_label(Some(minutes))
                ),
            },
        ));
    }
    if let Some(precheck) = &definition.precheck {
        facts.push((
            "First runs",
            format!(
                "For up to {} seconds:\n{}",
                precheck.timeout_seconds,
                command_in_full(&precheck.command)
            ),
        ));
    }
    if let Some(command) = &definition.command {
        facts.push((
            "Command",
            format!(
                "{}{}\nA run follows its instructions as they are when it starts. They now read as below.",
                command.name,
                command
                    .input
                    .as_ref()
                    .map(|input| format!(" · {input}"))
                    .unwrap_or_default()
            ),
        ));
    }
    // An agent may have written them.
    let shown = crate::hidden_text::reveal(&definition.prompt);
    let hides = |command: &str| crate::hidden_text::reveal_command(command).is_some();
    if shown.is_some()
        || definition
            .precheck
            .as_ref()
            .is_some_and(|precheck| hides(&precheck.command))
        || shown_in != SettingsIn::Running
            && definition
                .all_triggers()
                .any(|when| matches!(when, When::ShellCommand { command, .. } if hides(command)))
    {
        facts.push(("Note", crate::hidden_text::NOTE.to_owned()));
    }
    facts.push((
        "Instructions",
        shown.unwrap_or_else(|| definition.prompt.clone()),
    ));
    widget::column::with_children(facts.into_iter().map(|(name, value)| {
        widget::row::with_children(vec![
            widget::container(
                crate::design::body(name)
                    .class(cosmic::theme::Text::Custom(crate::design::muted_text)),
            )
            .width(Length::Fixed(FACT_NAME_WIDTH))
            .into(),
            // A command can go on without a place to break, and nothing of it
            // may run past the edge.
            crate::design::body(value)
                .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
                .width(Length::Fill)
                .into(),
        ])
        .spacing(space::M)
        .into()
    }))
    .spacing(space::S)
    .width(Length::Fill)
    .into()
}

/// A command as a person agrees to it: every line, with nothing hidden.
fn command_in_full(command: &str) -> Cow<'_, str> {
    crate::hidden_text::reveal_command(command).map_or(Cow::Borrowed(command), Cow::Owned)
}

/// [`when_description`] for where a person agrees to it, with all of the
/// command that a trigger runs.
fn trigger_in_full(when: &When, calendar: &Calendar) -> String {
    match when {
        When::ShellCommand {
            command,
            interval_seconds,
            timeout_seconds,
        } => format!(
            "Every {interval_seconds} seconds, for up to {timeout_seconds} seconds:\n{}",
            command_in_full(command)
        ),
        _ => when.labeled_external().unwrap_or_else(|| {
            crate::hidden_text::shown_line(&when_description(when, calendar)).into_owned()
        }),
    }
}

/// What turning on `definition` is asked as.
pub(super) fn enabling_question(definition: &Definition) -> &'static str {
    if definition.when.answers_prompts() {
        "Let this automation answer permission prompts?"
    } else if definition.when.stewards() {
        "Let this automation work through the steward queue?"
    } else if definition.has_shell_command() {
        "Let this automation run a shell command to see when to start?"
    } else if matches!(definition.when, When::PullRequestMerged { .. }) {
        "Run this automation when pull requests merge?"
    } else if definition.has_external() && definition.has_schedule() {
        "Enable this automation?"
    } else if definition.has_external() {
        "Let `cagents bot trigger` start this automation?"
    } else {
        "Run this automation on its schedule?"
    }
}

/// What to know of each kind of trigger `definition` has before turning it on,
/// for one that no app event starts alone.
pub(super) fn enabling_effect(definition: &Definition) -> String {
    let mut said = Vec::with_capacity(3);
    if definition.has_shell_command() {
        said.push("The command runs as you, outside the agent's permissions. A run starts when it exits with 0. If its output hasn't changed since the last run, another starts only after 5 minutes or more.");
    }
    if definition.has_external() {
        said.push("A trigger that arrives during a run is skipped.");
    }
    if definition.has_schedule() {
        said.push("A scheduled run is skipped if the one before is still going, or if it's missed by more than 15 minutes.");
    }
    said.join(" ")
}

/// The column that names what an automation starts with.
const FACT_NAME_WIDTH: f32 = 84.0;

/// What an agent of `provider` started with permission `mode` is said to have.
pub fn permission_label(provider: Provider, mode: Option<&str>) -> &str {
    mode.map_or("The agent's default", |mode| {
        permission_mode::spec_label(provider, mode)
    })
}

/// What becomes of the work after a run that waits for an answer: what the
/// steward queue holds goes to other runs, a merge waits, and a scheduled run
/// is skipped.
pub(super) fn while_asking(stewards: bool, merges: bool) -> &'static str {
    if stewards {
        "while other items go on"
    } else if merges {
        "and later merges wait until then"
    } else {
        "and later runs are skipped until then"
    }
}

/// What an agent of `provider` started with permission `mode` may do.
pub fn permission_allows(provider: Provider, mode: Option<&str>) -> String {
    match mode {
        // Codex reads only until something chooses more.
        None if provider == Provider::Codex => {
            "Reads files without changing them, unless Codex's own settings allow more".to_owned()
        }
        None => format!("What {}'s own settings allow", provider.label()),
        Some(mode) => permission_mode::spec_description(provider, mode).to_owned(),
    }
}

/// What a run whose agent has `mode` may do with nobody there, and what
/// becomes of it when it has to ask, and `meanwhile` of the runs after it.
pub(super) fn permission_effect(provider: Provider, mode: Option<&str>, meanwhile: &str) -> String {
    let allows = permission_allows(provider, mode);
    if mode.is_some_and(|mode| permission_mode::never_asks(provider, mode)) {
        format!("{allows}. A run never stops for approval.")
    } else {
        format!("{allows}. A run that has to ask stops until you answer it, {meanwhile}.")
    }
}

/// The name of the folder at `path`.
pub(super) fn folder_name(path: &std::path::Path) -> String {
    path.file_name()
        .map_or_else(|| path.to_string_lossy(), |name| name.to_string_lossy())
        .into_owned()
}

/// What was read of why the system paused an automation; see
/// [`State::pause_cause`].
#[derive(Clone, Copy, Debug)]
pub(super) struct PauseCause {
    pub(super) id: Uuid,
    pub(super) updated_ms: u64,
    pub(super) pause: Option<SystemPause>,
}

/// With what the system paused an automation, and when.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SystemPause {
    pub(super) cause: crate::automations::LifecycleCause,
    pub(super) occurred_ms: u64,
}

/// The system's last pause of an automation, of `events` newest first.
pub(super) fn last_system_pause(
    events: &[crate::automations::LifecycleEvent],
) -> Option<SystemPause> {
    crate::automations::system_pause(events.iter().cloned()).map(|event| SystemPause {
        cause: event.cause,
        occurred_ms: event.occurred_ms,
    })
}

/// What the header's progress says a command in flight is doing.
pub(super) fn progress_label(pending: Pending) -> &'static str {
    match pending {
        Pending::List { .. } => "Loading automations…",
        Pending::Show { .. } => "Loading automation…",
        Pending::Reload => "Loading automation…",
        Pending::Save | Pending::Resave => "Saving automation…",
        Pending::Mutate
        | Pending::CheckFolder(_)
        | Pending::SaveFolder(_)
        | Pending::ResumeFolder(_) => "Updating automation…",
        Pending::History { .. } => "Loading run history…",
        Pending::Lifecycle { .. } => "Loading lifecycle…",
        Pending::ViewRun | Pending::RefreshRun { background: false } => "Loading run…",
        Pending::OpenRun => "Opening agent…",
        // Of the background reads only the automation's own draws progress,
        // when its controls wait for it; the others name themselves should
        // one ever be shown.
        Pending::RefreshList | Pending::RefreshLoadedList(_) => "Refreshing automations…",
        Pending::RefreshAutomation => "Refreshing automation…",
        Pending::PauseCause { .. } | Pending::RefreshLifecycle { .. } => "Loading lifecycle…",
        Pending::RefreshHistory { .. } | Pending::RefreshOlderHistory { .. } => {
            "Refreshing run history…"
        }
        Pending::RefreshRun { background: true } => "Refreshing run…",
        Pending::Decisions { .. } => "Loading decisions…",
    }
}

/// The levels above the current page on one line, then the page itself.
///
/// A level with a press message is a way back to it, drawn unavailable while
/// `busy`; one without cannot be returned to and is plain text. The level at
/// `name` names an automation. It alone gives up width, fading at its end
/// with its full text in a tooltip, so the views and the current page around
/// it always keep their whole labels.
pub(super) fn breadcrumb<'a>(
    parents: impl IntoIterator<Item = (Cow<'a, str>, Option<Action>)>,
    current: &'a str,
    name: Option<usize>,
    busy: bool,
) -> Element<'a, Action> {
    let mut trail = widget::row::with_capacity(5)
        .spacing(space::XXS)
        .align_y(Alignment::Center);
    for (index, (text, action)) in parents.into_iter().enumerate() {
        let named = name == Some(index);
        let crumb: Element<'a, Action> = match action {
            Some(action) => {
                let back = format!("Back to {text}");
                crate::interaction::tooltip(
                    widget::button::custom(crate::ui_controls::fade_text(text))
                        .name(back.clone())
                        .class(crumb_style())
                        .padding([space::XXS, space::XS])
                        .on_press_maybe((!busy).then_some(action)),
                    back,
                )
            }
            None => {
                let crumb = widget::container(
                    crate::ui_controls::fade_text(text.clone())
                        .class(cosmic::theme::Text::Custom(crate::design::muted_text)),
                )
                .padding([space::XXS, space::XS]);
                if named {
                    crate::interaction::tooltip(crumb, text)
                } else {
                    crumb.into()
                }
            }
        };
        trail = trail
            .push(if named {
                crate::ui_controls::shrinkable(crumb)
            } else {
                crumb
            })
            .push(crate::ui_controls::passive_icon(
                crate::ui_controls::Icon::ChevronRight.handle(),
                crate::design::COMPACT_ICON_SIZE,
            ));
    }
    trail.push(crate::ui_controls::fade_text(current)).into()
}

/// A trail level that leads back: quiet until hovered, as a peer view tab
/// is, and visibly unavailable while a command is in flight.
pub(super) fn crumb_style() -> cosmic::theme::Button {
    use cosmic::iced::Background;
    // Focus rings the crumb rather than filling it: a filled crumb reads as
    // the level the trail is on.
    let appearance = |focused: bool, theme: &cosmic::Theme| {
        let keyboard_focused = focused && !crate::interaction::pointer_pressed_last();
        crate::ui_controls::focus_ring(
            widget::button::Style {
                text_color: Some(if keyboard_focused {
                    theme.current_container().component.on.into()
                } else {
                    crate::design::muted_color(theme)
                }),
                ..crate::design::button_style()
            },
            focused,
            theme,
        )
    };
    cosmic::theme::Button::Custom {
        active: Box::new(appearance),
        disabled: Box::new(move |theme| widget::button::Style {
            text_color: Some(crate::design::disabled_color(theme)),
            ..appearance(false, theme)
        }),
        hovered: Box::new(move |focused, theme| {
            let base = appearance(focused, theme);
            widget::button::Style {
                background: base
                    .background
                    .or_else(|| Some(Background::Color(crate::ui_controls::hover_fill(theme)))),
                text_color: Some(theme.current_container().component.on.into()),
                ..base
            }
        }),
        pressed: Box::new(move |focused, theme| widget::button::Style {
            background: Some(Background::Color(crate::ui_controls::pressed_fill(theme))),
            text_color: Some(theme.current_container().component.on.into()),
            ..appearance(focused, theme)
        }),
    }
}

pub(super) fn button(
    label: &'static str,
    action: Action,
    enabled: bool,
) -> Element<'static, Action> {
    let mut button = crate::ui_controls::button::secondary(label);
    if enabled {
        button = button.on_press(action);
    }
    button.into()
}
pub(super) fn button_owned(
    label: String,
    action: Action,
    enabled: bool,
) -> Element<'static, Action> {
    // List and history entries can span several lines. Standard buttons reserve
    // a single-line height, hiding target and scheduling details.
    let mut button = widget::button::custom(crate::design::body(label.clone()))
        .name(label)
        .padding(space::M)
        .class(crate::sidebar::sidebar_button_style(false))
        .height(Length::Shrink);
    if enabled {
        button = button.on_press(action);
    }
    button.width(Length::Fill).into()
}
/// What a foreground read or command in flight is waiting for, as a spinner
/// with its name: the pane's own reads keep it current, so it is not a
/// control.
pub(super) fn progress_indicator(label: &'static str) -> Element<'static, Action> {
    crate::interaction::tooltip(
        widget::container(crate::ui_controls::activity_spinner(
            14.0,
            crate::design::muted_color,
        ))
        .center(Length::Fixed(crate::design::PRIMARY_CONTROL_SIZE)),
        label,
    )
}
/// Names Cancel run by its run, so a press held on it as another run
/// replaces the one shown does not cancel the other.
pub(super) fn cancel_run_id(firing: Uuid) -> widget::Id {
    widget::Id::new(format!("automation.cancel-run-{firing}"))
}
pub fn open_run_agent_id(firing: Uuid) -> widget::Id {
    widget::Id::new(format!("automation.open-run-agent-{firing}"))
}
/// Where the discard question opens: on keeping the draft, since
/// discarding it loses the changes for good.
pub fn draft_dialog_focus_id() -> widget::Id {
    crate::question::Question::DiscardAutomationDraft
        .initial_focus(draft_dialog_keep_id(), draft_dialog_discard_id())
}
/// The control that asks `question`, where the keyboard returns when it is
/// dismissed.
pub fn question_opener_id(question: Question) -> widget::Id {
    widget::Id::new(match question {
        Question::EnableAutomation => "automation.enable",
        Question::RunAutomationNow => "automation.run-now",
        _ => "automation.remove",
    })
}
pub fn confirmation_cancel_id() -> widget::Id {
    widget::Id::new("automation.confirmation.cancel")
}
pub fn confirmation_confirm_id() -> widget::Id {
    widget::Id::new("automation.confirmation.confirm")
}
pub fn draft_dialog_keep_id() -> widget::Id {
    widget::Id::new("dialog.automation-draft.keep")
}
pub fn draft_dialog_discard_id() -> widget::Id {
    widget::Id::new("dialog.automation-draft.discard")
}
/// The editor's first field: what the agent should do.
pub fn draft_editor_focus_id() -> widget::Id {
    widget::Id::new("automation-draft.instructions")
}
/// A field under its `label`, showing `example` while it is empty.
pub(super) fn input<'a>(
    label: &'static str,
    example: impl Into<std::borrow::Cow<'a, str>>,
    value: &'a str,
    field: Field,
) -> Element<'a, Action> {
    let input = crate::ui_controls::field::text(example, value)
        .name(label)
        .on_input(move |value| Action::Field(field, value));
    widget::column::with_children(vec![crate::design::caption(label).into(), input.into()])
        .spacing(space::XS)
        .into()
}
/// Which project a list row's automation belongs to. One an event in every
/// project starts belongs to none: its agent runs in whichever is open.
pub(super) fn scope_label(row: &Summary) -> std::borrow::Cow<'_, str> {
    if row.project_agnostic {
        return "Project-agnostic".into();
    }
    match row.event.as_ref().and_then(When::scope) {
        Some(PromptScope::Everywhere) => "Every project".into(),
        _ => crate::ui_controls::display_path(&row.directory),
    }
}

/// When `milliseconds` falls on the reader's calendar, as `Today at 08:30`.
pub(super) fn moment(calendar: &Calendar, milliseconds: u64) -> String {
    crate::ui_controls::timestamp_ms(milliseconds)
        .map_or_else(|| "Unavailable time".into(), |at| calendar.moment(at))
}

/// When a past `milliseconds` was, as `5 min ago` or `Yesterday at 08:30`.
pub(super) fn ago(calendar: &Calendar, milliseconds: u64) -> String {
    crate::ui_controls::recorded_ms(milliseconds)
        .map_or_else(|| "Unavailable time".into(), |at| calendar.recent(at).text)
}

/// When a schedule next runs, in the reader's time and, when the schedule's
/// zone keeps another clock then, in its own. A zone this computer doesn't
/// know leaves only the reader's time, which the daemon computed.
pub(super) fn next_moment(
    calendar: &Calendar,
    next: &crate::automations::Occurrence,
    zone: Option<&jiff::tz::TimeZone>,
) -> String {
    match (crate::ui_controls::timestamp_ms(next.due_ms), zone) {
        (Some(at), Some(zone)) => calendar.moment_beside(at, zone),
        (Some(at), None) => calendar.moment(at),
        (None, _) => "Unavailable time".into(),
    }
}

/// The moments from `first` to `last` on the reader's calendar.
pub(super) fn span(calendar: &Calendar, first: u64, last: u64) -> String {
    match (
        crate::ui_controls::timestamp_ms(first),
        crate::ui_controls::timestamp_ms(last),
    ) {
        (Some(first), Some(last)) => calendar.span(first, last),
        _ => "Unavailable time".into(),
    }
}

/// A time of day as the app writes one, and as [`parse_time`] reads it.
pub(super) fn clock_time(hour: u8, minute: u8) -> String {
    format!("{hour:02}:{minute:02}")
}

/// The hour and minute of a time of day as people type one: `9`, `9:30`,
/// `09:30`, `9.30`, `21:30`, `9 pm` or `9:30 PM`.
pub(super) fn parse_time(text: &str) -> Option<(u8, u8)> {
    let text = text.trim().to_ascii_lowercase();
    let half = |marks: [&str; 2]| marks.into_iter().find_map(|mark| text.strip_suffix(mark));
    let (clock, afternoon) = if let Some(clock) = half(["am", "a.m."]) {
        (clock, Some(false))
    } else if let Some(clock) = half(["pm", "p.m."]) {
        (clock, Some(true))
    } else {
        (text.as_str(), None)
    };
    let clock = clock.trim_end();
    let (hour, minute) = clock.split_once([':', '.']).unwrap_or((clock, "00"));
    let number = |digits: &str| {
        digits
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| digits.parse::<u8>().ok())
            .flatten()
    };
    // "9:3" could be 9:03 or 9:30.
    let minute = number(minute).filter(|value| minute.len() == 2 && *value < 60)?;
    let hour = number(hour)?;
    let hour = match afternoon {
        None => Some(hour).filter(|hour| *hour < 24),
        Some(afternoon) => (1..=12)
            .contains(&hour)
            .then_some(hour % 12 + if afternoon { 12 } else { 0 }),
    }?;
    Some((hour, minute))
}

/// The longest name suggested from instructions, in characters: about what a
/// row of the automation list shows, and within
/// [`crate::automations::MAX_NAME_BYTES`] whatever they are.
const SUGGESTED_NAME: usize = 40;

/// A name made of `line`, one line of an automation's instructions: its first
/// sentence, without the marks of a Markdown heading or list, cut at a word
/// when it is long. Empty for a line without words.
pub(super) fn name_from(line: &str) -> String {
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = line.trim_start_matches(|mark: char| !mark.is_alphanumeric());
    let sentence = [". ", "? ", "! "]
        .into_iter()
        .filter_map(|end| line.find(end))
        .min()
        .map_or(line, |end| &line[..end]);
    let mut name = String::new();
    for word in sentence.split(' ') {
        if name.chars().count() + word.chars().count() >= SUGGESTED_NAME {
            break;
        }
        if !name.is_empty() {
            name.push(' ');
        }
        name.push_str(word);
    }
    if name.is_empty() {
        name = sentence.chars().take(SUGGESTED_NAME).collect();
    }
    name.retain(|character| !character.is_control());
    name.trim_end_matches(['.', ',', ':', ';', '!']).to_owned()
}

/// A schedule in words, as `Weekdays at 08:30`, naming its zone when that
/// zone's clock differs from the reader's, or when the zone is unknown here:
/// `Weekdays at 08:30 America/New_York`. `zone` is the schedule's, already
/// looked up.
pub fn schedule_description(
    schedule: &crate::automations::Schedule,
    zone: Option<&jiff::tz::TimeZone>,
    calendar: &Calendar,
) -> String {
    let phrase = schedule.pattern.phrase();
    if zone.is_some_and(|zone| !calendar.differs_now(zone)) {
        phrase
    } else {
        format!("{phrase} {}", schedule.timezone)
    }
}

/// What starts an automation's runs, as a person reads it: its schedule in
/// its own timezone, or the event.
pub fn when_description(when: &When, calendar: &Calendar) -> String {
    match when {
        When::Schedule(schedule) => schedule_description(
            schedule,
            jiff::tz::db().get(&schedule.timezone).ok().as_ref(),
            calendar,
        ),
        When::PermissionPrompt { .. }
        | When::PullRequestMerged { .. }
        | When::StewardQueue { .. } => when.event_summary().unwrap_or_default().to_owned(),
        When::External { .. } | When::ShellCommand { .. } => when.trigger_summary(),
    }
}

pub(super) fn firing_state_label(firing: &Firing, calendar: &Calendar) -> String {
    let state = firing.state_label();
    match &firing.skipped_occurrences {
        Some(skipped) if skipped.count == 1 => format!(
            "{state} · 1 occurrence · {}",
            moment(calendar, skipped.last_occurrence_ms),
        ),
        Some(skipped) => format!(
            "{state} · {} occurrences · {}",
            skipped.count,
            span(
                calendar,
                skipped.first_occurrence_ms,
                skipped.last_occurrence_ms
            ),
        ),
        None => state.to_owned(),
    }
}

pub(super) fn provider(index: usize) -> Provider {
    AUTOMATION_PROVIDERS
        .get(index)
        .copied()
        .unwrap_or(Provider::Claude)
}
/// Where `provider` sits among the automation providers. A definition naming
/// another provider fails validation, so it never reaches the editor.
pub(super) fn provider_index(provider: Provider) -> Option<usize> {
    AUTOMATION_PROVIDERS
        .iter()
        .position(|candidate| *candidate == provider)
}
/// Every timezone the schedule can name, read once from the system database.
pub(super) fn timezone_names() -> &'static [String] {
    static NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names = crate::automations::schedule::timezones();
        names.sort_unstable();
        names
    })
}

/// At most `limit` timezones for `query`, which matches any part of a name
/// with spaces for underscores: a city (`vancouver`, `new york`) before a
/// region or a fragment elsewhere in the name.
pub(super) fn timezone_matches(query: &str, limit: usize) -> Vec<&'static str> {
    let query = query.trim().to_lowercase().replace(' ', "_");
    if query.is_empty() {
        return Vec::new();
    }
    let mut matches = timezone_names()
        .iter()
        .filter_map(|name| {
            let lower = name.to_lowercase();
            let city = lower.rsplit('/').next().unwrap_or(&lower);
            let rank = if city.starts_with(&query) {
                0
            } else if lower.starts_with(&query) {
                1
            } else if lower.contains(&query) {
                2
            } else {
                return None;
            };
            Some((rank, name.as_str()))
        })
        .collect::<Vec<_>>();
    matches.sort_unstable();
    matches
        .into_iter()
        .take(limit)
        .map(|(_, name)| name)
        .collect()
}

pub(super) fn optional(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}
