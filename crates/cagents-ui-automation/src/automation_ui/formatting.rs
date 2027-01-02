//! Schedule descriptions, relative timestamps, timezone matching, and shared controls.

use super::*;
use crate::chat::permission_mode;

/// What is said of an account, after the icon of the provider it signs in to.
pub(super) fn beside_provider<'a, Message: 'a>(
    provider: Provider,
    said: Element<'a, Message>,
) -> Element<'a, Message> {
    let icon = widget::icon(crate::ui_controls::provider_icon(provider))
        .size(crate::design::LEADING_ICON_SIZE);
    widget::row::with_children(vec![
        crate::ui_controls::labelled(icon, provider.label()),
        said,
    ])
    .spacing(space::S)
    .align_y(cosmic::iced::Alignment::Center)
    .into()
}

/// A command as a person agrees to it: every line, with nothing hidden.
pub(super) fn command_in_full(command: &str) -> Cow<'_, str> {
    crate::hidden_text::reveal_command(command).map_or(Cow::Borrowed(command), Cow::Owned)
}

/// How often a command that starts runs is tried, as `Every 5 minutes`.
pub(super) fn every(interval_seconds: u32) -> String {
    let every = lasting(interval_seconds);
    format!("Every {}", every.strip_prefix("1 ").unwrap_or(&every))
}

/// `seconds` in the largest unit that says them whole, as `5 minutes`.
pub(super) fn lasting(seconds: u32) -> String {
    let (count, unit) = match seconds {
        0 => (0, "second"),
        _ if seconds.is_multiple_of(3600) => (seconds / 3600, "hour"),
        _ if seconds.is_multiple_of(60) => (seconds / 60, "minute"),
        _ => (seconds, "second"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural}")
}

/// What an agent of `provider` started with permission `mode` is said to have.
pub fn permission_label(provider: Provider, mode: Option<&str>) -> &str {
    mode.map_or(crate::launch_form::DEFAULT, |mode| {
        permission_mode::spec_label(provider, mode)
    })
}

/// How a recorded change is named in the UI, mapping internal "Precheck" terms
/// to "First command" without changing `LifecycleCause::label` on the wire.
pub(super) fn change_cause_label(cause: crate::automations::LifecycleCause) -> &'static str {
    use crate::automations::LifecycleCause;
    match cause {
        LifecycleCause::PrecheckInterrupted => "First command interrupted",
        LifecycleCause::PrecheckRecovered => "First command cleanup recovered",
        LifecycleCause::PrecheckPaused => "Paused after first command",
        other => other.label(),
    }
}

/// What becomes of runs that come while the one before waits for an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Meanwhile {
    /// An item of the steward queue goes to a run of its own.
    GoesOn,
    MergeWaits,
    RequestWaits,
    Skipped,
}

impl Meanwhile {
    /// For the runs that a trigger of `kind` starts, one of [`KINDS`].
    pub(super) fn of(kind: usize) -> Self {
        match kind {
            STEWARD_QUEUE => Self::GoesOn,
            PULL_REQUEST_MERGED => Self::MergeWaits,
            PERMISSION_PROMPT => Self::RequestWaits,
            _ => Self::Skipped,
        }
    }

    /// Of a bot whose runs come by any of `each`.
    pub(super) fn said(each: impl IntoIterator<Item = Self>) -> &'static str {
        let mut each = each.into_iter();
        let first = each.next().unwrap_or(Self::Skipped);
        if each.any(|other| other != first) {
            return "and later runs wait or are skipped until then";
        }
        match first {
            Self::GoesOn => "while other items go on",
            Self::MergeWaits => "and later merges wait until then",
            Self::RequestWaits => "and later requests wait until then",
            Self::Skipped => "and later runs are skipped until then",
        }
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
        format!("{allows}. A run that has to ask waits for your answer, {meanwhile}.")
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
        Pending::List { .. } => "Loading bots…",
        Pending::Show { .. } => "Loading bot…",
        Pending::Reload => "Loading bot…",
        Pending::Save | Pending::Resave | Pending::CheckSave | Pending::ChooseDevices => {
            "Saving bot…"
        }
        Pending::EnableSaved { .. } => "Turning on bot…",
        Pending::AnswerWaiting => "Checking waiting prompts…",
        Pending::Mutate
        | Pending::Turn { .. }
        | Pending::CheckTriggers { .. }
        | Pending::EditTriggers { .. }
        | Pending::CheckTimeLimit
        | Pending::SaveTimeLimit
        | Pending::CheckFolder(_)
        | Pending::SaveFolder(_)
        | Pending::ResumeFolder(_) => "Updating bot…",
        Pending::LoadForTimeLimit { .. } => "Loading bot…",
        Pending::History { .. } => "Loading run history…",
        Pending::Lifecycle { .. } => "Loading changes…",
        Pending::ViewRun(_) | Pending::RefreshRun { background: false } => "Loading run…",
        Pending::OpenRun => "Opening agent…",
        // Of the background reads only the automation's own draws progress,
        // when its controls wait for it; the others name themselves should
        // one ever be shown.
        Pending::RefreshList | Pending::RefreshLoadedList(_) => "Refreshing bots…",
        Pending::RefreshAutomation => "Refreshing bot…",
        Pending::PauseCause { .. } | Pending::RefreshLifecycle { .. } | Pending::Agreed { .. } => {
            "Loading changes…"
        }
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
/// What reads a run again that couldn't be read.
pub fn retry_run_button_id() -> widget::Id {
    widget::Id::new("automation.retry-run")
}
/// The control that asks whether to remove an automation, where the keyboard
/// returns when that is dismissed.
pub fn remove_opener_id() -> widget::Id {
    widget::Id::new("automation.remove")
}
/// What turns the open automation on or off.
pub fn enable_button_id() -> widget::Id {
    widget::Id::new("automation.enable")
}
/// What runs the open automation by hand.
pub fn run_button_id() -> widget::Id {
    widget::Id::new("automation.run-now")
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
/// The input of one of the form's `Stop it after … seconds` rows.
pub(super) fn timeout_input_id(field: Field) -> widget::Id {
    widget::Id::new(match field {
        Field::TriggerTimeout => "automation-draft.trigger-timeout",
        Field::Timeout => "automation-draft.timeout",
        _ => "automation-draft.timeout-other",
    })
}
/// The input of the inline time limit form offered where a command timed out.
pub(super) fn time_limit_input_id() -> widget::Id {
    widget::Id::new("automation.time-limit.input")
}
/// The button that opens the inline time limit editor for a timed-out command.
pub(super) fn time_limit_opener_id(target: TimeLimitTarget) -> widget::Id {
    widget::Id::new(match target {
        TimeLimitTarget::Trigger(index) => format!("automation.time-limit.change-trigger-{index}"),
        TimeLimitTarget::Precheck => "automation.time-limit.change-precheck".to_owned(),
    })
}

pub(super) fn time_limit_editor<'a>(form: &'a TimeLimitForm, busy: bool) -> Element<'a, Action> {
    let mut input = crate::ui_controls::field::text("30", &form.value)
        .name("Stop it after, seconds")
        .id(time_limit_input_id())
        .on_input_maybe((!busy).then_some(Action::TimeLimitInput));
    if !busy {
        input = input.on_submit(|_| Action::SaveTimeLimit);
    }
    let row = widget::row::with_children([
        crate::design::body("Stop it after").into(),
        crate::settings_widgets::amount(input, "seconds"),
        crate::ui_controls::button::primary("Save")
            .on_press_maybe((!busy).then_some(Action::SaveTimeLimit))
            .into(),
        crate::ui_controls::button::secondary("Cancel")
            .on_press_maybe((!busy).then_some(Action::CloseTimeLimit))
            .into(),
    ])
    .spacing(space::S)
    .align_y(Alignment::Center)
    .wrap();
    widget::column::with_capacity(2)
        .spacing(space::XS)
        .push(row)
        .push_maybe(form.error.as_deref().map(crate::design::failure))
        .into()
}

/// Whether `said` is a trigger note reporting that the command was stopped
/// for taking too long (including notes from earlier daemons).
pub(super) fn is_command_timeout_note(said: &str) -> bool {
    said.starts_with("Its command was stopped because it took longer than ")
        || said.starts_with("Its command took longer than ")
}

/// Displays a trigger command timeout note clearly, normalizing earlier
/// daemons' wording.
pub(super) fn normalize_command_timeout_note(said: &str) -> Cow<'_, str> {
    if let Some(rest) = said.strip_prefix("Its command took longer than ") {
        Cow::Owned(format!(
            "Its command was stopped because it took longer than {rest}"
        ))
    } else {
        Cow::Borrowed(said)
    }
}

/// If `diagnostic` reports that a run's first command was stopped for taking
/// too long, returns a clear human-facing explanation preserving any command
/// output lines after the first line.
pub(super) fn precheck_timeout_diagnostic(
    diagnostic: &str,
    timeout_seconds: u32,
) -> Option<String> {
    let (first, rest) = diagnostic
        .split_once('\n')
        .map_or((diagnostic, None), |(first, rest)| (first, Some(rest)));
    let summary = if first.starts_with("Its first command was stopped because it took longer than ")
    {
        first.to_owned()
    } else if first.starts_with("operation timed out after ")
        || first == "Precheck exceeded its deadline"
    {
        let unit = if timeout_seconds == 1 {
            "second"
        } else {
            "seconds"
        };
        format!(
            "Its first command was stopped because it took longer than {timeout_seconds} {unit}."
        )
    } else {
        return None;
    };
    Some(match rest {
        Some(rest) if !rest.is_empty() => format!("{summary}\n{rest}"),
        _ => summary,
    })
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
    let state = cagents_ui_kit::bot::run_label(firing);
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
/// This computer's timezone, which new schedules are in. Where the computer
/// has a clock but no name for it, as when `/etc/localtime` is a copied file,
/// this is a timezone that keeps the same clock.
pub(super) fn own_timezone() -> String {
    static LIKE_IT: std::sync::LazyLock<Option<String>> =
        std::sync::LazyLock::new(|| named_like(&jiff::tz::TimeZone::system()));
    crate::automations::schedule::system_timezone()
        .or_else(|| LIKE_IT.clone())
        .unwrap_or_else(|| "UTC".into())
}

/// A named timezone that keeps the clock of `zone`: UTC if it does, or the
/// first there is.
pub(super) fn named_like(zone: &jiff::tz::TimeZone) -> Option<String> {
    let now = jiff::Timestamp::now();
    let clock = coming_year(zone, now);
    let database = jiff::tz::db();
    std::iter::once("UTC".to_owned())
        .chain(database.available().map(|name| name.as_str().to_owned()))
        .find(|name| {
            database
                .get(name)
                .is_ok_and(|named| coming_year(&named, now) == clock)
        })
}

/// How far the clock of `zone` is from UTC at `now`, and each change to that
/// through the coming year.
fn coming_year(
    zone: &jiff::tz::TimeZone,
    now: jiff::Timestamp,
) -> (jiff::tz::Offset, Vec<(jiff::Timestamp, jiff::tz::Offset)>) {
    let year = jiff::SignedDuration::from_hours(366 * 24);
    let changes = zone
        .following(now)
        .map(|change| (change.timestamp(), change.offset()))
        .take_while(|(at, _)| at.duration_since(now) <= year)
        .collect();
    (zone.to_offset(now), changes)
}

/// Whether the timezones named `one` and `other` keep the same clock from now
/// through the coming year, as those of Toronto and New York do. One this
/// computer doesn't know keeps another.
pub(super) fn same_clock(one: &str, other: &str) -> bool {
    let now = jiff::Timestamp::now();
    let clock = |name: &str| {
        let zone = jiff::tz::db().get(name.trim()).ok()?;
        Some(coming_year(&zone, now))
    };
    clock(one).is_some_and(|one| clock(other) == Some(one))
}

pub(super) fn optional(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}
