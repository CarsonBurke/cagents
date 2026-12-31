//! What starts a bot, as its form has it: a list of triggers, each of them
//! edited in its row.

use super::triggers::{Below, Whole, row};
use super::*;
use crate::automations::{
    MAX_COMMAND_TRIGGER_INTERVAL_SECONDS, MAX_EXTRA_TRIGGERS, MAX_PRECHECK_BYTES,
    MAX_PRECHECK_SECONDS, MIN_COMMAND_TRIGGER_INTERVAL_SECONDS,
};
use crate::interaction::{keyboard_list, keyboard_list_row};
use crate::settings_widgets::{AMOUNT_INPUT_WIDTH, Setting, TEXT_INPUT_WIDTH, field, group};
use crate::steward_ui::MENU_WIDTH;
use crate::ui_controls::{Close, Icon, pointer_moves_focus, popover, popover_item};

/// The order in which [`KINDS`] are offered.
const OFFERED: [usize; KINDS.len()] = [
    SCHEDULE,
    PERMISSION_PROMPT,
    PULL_REQUEST_MERGED,
    NEW_CANDIDATES,
    SHELL_COMMAND_TRIGGER,
    EXTERNAL_TRIGGER,
    STEWARD_QUEUE,
];

/// What only some daemons can start a bot by.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DaemonStarts {
    pub steward_queue: bool,
    pub new_candidates: bool,
}

impl DaemonStarts {
    fn by(self, kind: usize) -> bool {
        match kind {
            STEWARD_QUEUE => self.steward_queue,
            NEW_CANDIDATES => self.new_candidates,
            _ => true,
        }
    }
}

/// Room for a time of day, such as "9:30 a.m.".
const TIME_INPUT_WIDTH: f32 = 96.0;

/// What is typed and chosen of one trigger. Fields of another kind than its
/// own keep what a new one starts with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Typed {
    /// An index into [`KINDS`].
    pub(super) kind: usize,
    /// Where the event that starts it may happen, when one does.
    pub(super) scope: PromptScope,
    /// How many items of the steward queue it works on at once.
    pub(super) at_once: u32,
    pub(super) label: String,
    pub(super) command: String,
    pub(super) interval: String,
    pub(super) timeout: String,
    pub(super) schedule: usize,
    pub(super) weekday: usize,
    pub(super) time: String,
    pub(super) minute: String,
    pub(super) cron: String,
    pub(super) timezone: String,
}

impl Typed {
    /// What a trigger of `kind` starts with.
    pub(super) fn new(kind: usize) -> Self {
        Self {
            kind,
            scope: PromptScope::default(),
            at_once: 1,
            label: String::new(),
            command: String::new(),
            interval: "60".into(),
            timeout: "30".into(),
            schedule: if kind == NEW_CANDIDATES {
                AS_THEY_APPEAR
            } else {
                1
            },
            weekday: 0,
            time: clock_time(9, 0),
            minute: "0".into(),
            cron: "0 9 * * 1-5".into(),
            timezone: crate::automations::schedule::system_timezone()
                .unwrap_or_else(|| "UTC".into()),
        }
    }

    pub(super) fn of(when: &When) -> Self {
        let mut typed = Self::new(triggers::kind(when));
        match when {
            When::PermissionPrompt { scope } | When::PullRequestMerged { scope } => {
                typed.scope = *scope;
            }
            When::StewardQueue { scope, at_once } => {
                typed.scope = *scope;
                typed.at_once = *at_once;
            }
            When::External { label } => typed.label = label.clone().unwrap_or_default(),
            When::ShellCommand {
                command,
                interval_seconds,
                timeout_seconds,
            } => {
                typed.command.clone_from(command);
                typed.interval = interval_seconds.to_string();
                typed.timeout = timeout_seconds.to_string();
            }
            When::Schedule(schedule) => typed.fill_schedule(schedule),
            When::NewCandidates { scope, schedule } => {
                typed.scope = *scope;
                if let Some(schedule) = schedule {
                    typed.fill_schedule(schedule);
                }
            }
        }
        typed
    }

    fn fill_schedule(&mut self, schedule: &Schedule) {
        self.timezone.clone_from(&schedule.timezone);
        match &schedule.pattern {
            SchedulePattern::Hourly { minute } => {
                self.schedule = 0;
                self.minute = minute.to_string();
            }
            SchedulePattern::Daily { hour, minute } => {
                self.schedule = 1;
                self.time = clock_time(*hour, *minute);
            }
            SchedulePattern::Weekdays { hour, minute } => {
                self.schedule = 2;
                self.time = clock_time(*hour, *minute);
            }
            SchedulePattern::Weekly {
                weekday,
                hour,
                minute,
            } => {
                self.schedule = 3;
                self.weekday = usize::from(*weekday).saturating_sub(1);
                self.time = clock_time(*hour, *minute);
            }
            SchedulePattern::Cron { expression } => {
                self.schedule = 4;
                self.cron.clone_from(expression);
            }
        }
    }

    /// Which of [`SCHEDULES`] it can come by, as they are offered.
    fn comes(&self) -> &'static [usize] {
        match self.kind {
            SCHEDULE => &[0, 1, 2, 3, 4],
            NEW_CANDIDATES => &[AS_THEY_APPEAR, 0, 1, 2, 3, 4],
            _ => &[],
        }
    }

    /// Whether events of projects start it, so that whose do is to be chosen.
    pub(super) fn watches(&self) -> bool {
        watches(self.kind)
    }

    /// The trigger this says, in place of `saved`, or what it still lacks.
    pub(super) fn when(&self, saved: Option<&When>) -> Result<When, String> {
        Ok(match self.kind {
            PERMISSION_PROMPT => When::PermissionPrompt { scope: self.scope },
            PULL_REQUEST_MERGED => When::PullRequestMerged { scope: self.scope },
            EXTERNAL_TRIGGER => When::External {
                label: optional(&self.label),
            },
            SHELL_COMMAND_TRIGGER => self.shell_command()?,
            STEWARD_QUEUE => When::StewardQueue {
                scope: self.scope,
                at_once: self.at_once,
            },
            NEW_CANDIDATES => When::NewCandidates {
                scope: self.scope,
                schedule: (self.schedule != AS_THEY_APPEAR)
                    .then(|| self.schedule(saved))
                    .transpose()?,
            },
            _ => When::Schedule(self.schedule(saved)?),
        })
    }

    fn shell_command(&self) -> Result<When, String> {
        if self.command.trim().is_empty() {
            return Err("Enter the trigger command".into());
        }
        if self.command.len() > MAX_PRECHECK_BYTES || self.command.contains('\0') {
            return Err(format!(
                "The trigger command must fit in {MAX_PRECHECK_BYTES} bytes, without NUL characters"
            ));
        }
        let interval_seconds = self.interval_seconds().ok_or_else(|| {
            format!(
                "Enter how often to run the command, from {MIN_COMMAND_TRIGGER_INTERVAL_SECONDS} to {MAX_COMMAND_TRIGGER_INTERVAL_SECONDS} seconds"
            )
        })?;
        let timeout_seconds = self.timeout.trim().parse::<u32>().ok();
        let timeout_seconds = timeout_seconds
            .filter(|seconds| (1..=MAX_PRECHECK_SECONDS).contains(seconds))
            .ok_or_else(|| {
                format!(
                    "Enter how long the command may take, from 1 to {MAX_PRECHECK_SECONDS} seconds"
                )
            })?;
        Ok(When::ShellCommand {
            command: self.command.clone(),
            interval_seconds,
            timeout_seconds,
        })
    }

    fn interval_seconds(&self) -> Option<u32> {
        let allowed = MIN_COMMAND_TRIGGER_INTERVAL_SECONDS..=MAX_COMMAND_TRIGGER_INTERVAL_SECONDS;
        let typed = self.interval.trim().parse::<u32>().ok();
        typed.filter(|seconds| allowed.contains(seconds))
    }

    /// The schedule as entered, with a timezone the database knows. The daemon
    /// checks the same again when saving. `saved` is what it was read from.
    fn schedule(&self, saved: Option<&When>) -> Result<Schedule, String> {
        let time =
            || parse_time(&self.time).ok_or("Enter a time, such as 9:30 or 21:30".to_owned());
        let pattern = match self.schedule {
            0 => SchedulePattern::Hourly {
                minute: self
                    .minute
                    .trim()
                    .parse::<u8>()
                    .ok()
                    .filter(|minute| *minute < 60)
                    .ok_or("Enter how many minutes past the hour, from 0 to 59")?,
            },
            1 => {
                let (hour, minute) = time()?;
                SchedulePattern::Daily { hour, minute }
            }
            2 => {
                let (hour, minute) = time()?;
                SchedulePattern::Weekdays { hour, minute }
            }
            3 => {
                let (hour, minute) = time()?;
                SchedulePattern::Weekly {
                    weekday: self.weekday as u8 + 1,
                    hour,
                    minute,
                }
            }
            _ => SchedulePattern::Cron {
                expression: self.cron.clone(),
            },
        };
        pattern.expression()?;
        let typed = self.timezone.trim();
        // The daemon resolves the zone the same way, ignoring case; the saved
        // name is the database's own spelling of it, except that the saved
        // automation's zone keeps its stored spelling so an unchanged zone is
        // not a material edit.
        let zone = jiff::tz::db()
            .get(typed)
            .map_err(|_| format!("Choose a timezone from the list; {typed:?} is not one"))?;
        let saved = saved.and_then(|saved| match saved {
            When::Schedule(schedule) => Some(schedule),
            When::NewCandidates { schedule, .. } => schedule.as_ref(),
            _ => None,
        });
        let timezone = match saved.map(|schedule| &schedule.timezone) {
            Some(saved) if saved.trim().eq_ignore_ascii_case(typed) => saved.clone(),
            _ => zone.iana_name().unwrap_or(typed).into(),
        };
        Ok(Schedule { pattern, timezone })
    }

    /// When the schedule as entered runs next, or why it cannot run.
    pub(super) fn next_run(&self, calendar: &Calendar) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        self.schedule(None)
            .and_then(|schedule| {
                let compiled = crate::automations::schedule::Compiled::new(&schedule)?;
                let next = compiled.next_after(now)?;
                Ok(moment(calendar, next.due_ms))
            })
            .map_or_else(|error| error, |next| format!("Next run: {next}"))
    }

    /// What its row says of it while its fields are closed.
    fn summary(&self, calendar: &Calendar) -> String {
        match self.kind {
            SHELL_COMMAND_TRIGGER => self
                .interval_seconds()
                .map_or_else(|| "Every few seconds".into(), every),
            _ if self.schedule == AS_THEY_APPEAR => SCHEDULES[AS_THEY_APPEAR].to_owned(),
            _ => self.schedule(None).map_or_else(
                |_| SCHEDULES[self.schedule].to_owned(),
                |schedule| shown_schedule(&schedule, calendar),
            ),
        }
    }
}

/// Whether events of projects start a trigger of `kind`.
fn watches(kind: usize) -> bool {
    matches!(
        kind,
        PERMISSION_PROMPT | PULL_REQUEST_MERGED | STEWARD_QUEUE | NEW_CANDIDATES
    )
}

/// One trigger in the form.
#[derive(Debug, Clone)]
pub(super) struct TriggerDraft {
    /// Its own as saved, or one that no trigger of the bot had.
    pub(super) id: TriggerId,
    pub(super) typed: Typed,
    /// Whether the fields beneath its row show.
    open: bool,
    /// Zones suggested for the typed timezone, or `None` once it resolves;
    /// recomputed when the timezone changes rather than on every redraw.
    timezone_matches: Option<Vec<&'static str>>,
}

/// What a person changes about one trigger in the form.
#[derive(Debug, Clone)]
pub enum TriggerEdit {
    /// Shows or hides its fields.
    Open(bool),
    /// Whose events start it: those of one of [`Draft::projects`], by the first
    /// target listed for it, or of every project.
    Scope(Option<usize>),
    /// How many items it works on at once, less one.
    AtOnce(usize),
    Schedule(usize),
    Weekday(usize),
    Time(String),
    Minute(String),
    Cron(String),
    Timezone(String),
    Label(String),
    Command(String),
    Interval(String),
    Timeout(String),
    Remove,
}

impl TriggerDraft {
    pub(super) fn new(id: TriggerId, typed: Typed) -> Self {
        let mut draft = Self {
            id,
            typed,
            open: false,
            timezone_matches: None,
        };
        draft.refresh_timezone_matches();
        draft
    }

    /// Suggestions for the typed timezone; none once it names a zone.
    fn refresh_timezone_matches(&mut self) {
        let query = self.typed.timezone.trim();
        self.timezone_matches = jiff::tz::db()
            .get(query)
            .is_err()
            .then(|| timezone_matches(query, 6));
    }

    /// Whether it has fields to show beneath its row.
    fn opens(&self) -> bool {
        matches!(
            self.typed.kind,
            SCHEDULE | SHELL_COMMAND_TRIGGER | NEW_CANDIDATES
        )
    }

    fn part_id(&self, part: &str) -> widget::Id {
        widget::Id::new(format!("automation.form.trigger.{}.{part}", self.id))
    }

    /// The control the keyboard goes to in it: where it is written, or where
    /// what it still lacks is.
    fn first_id(&self) -> widget::Id {
        self.part_id(match self.typed.kind {
            SCHEDULE => self.schedule_part(),
            SHELL_COMMAND_TRIGGER => "command",
            EXTERNAL_TRIGGER => "label",
            _ => "scope",
        })
    }

    /// Where its schedule is written.
    fn schedule_part(&self) -> &'static str {
        match self.typed.schedule {
            0 => "minute",
            4 => "cron",
            _ => "time",
        }
    }

    fn remove_id(&self) -> widget::Id {
        self.part_id("remove")
    }
}

/// What opens the menu of triggers to add, on the page and in the form.
pub(super) fn add_trigger_id() -> widget::Id {
    widget::Id::new("automation.trigger.add")
}

/// That menu's content.
pub(super) fn add_trigger_menu_id() -> widget::Id {
    widget::Id::new("automation.trigger.add.menu")
}

/// Which of [`KINDS`] a bot that `kinds` start may be given too. An event of
/// the app starts it once.
pub(super) fn offered(kinds: &[usize], starts: DaemonStarts) -> impl Iterator<Item = usize> {
    OFFERED
        .into_iter()
        .filter(move |kind| starts.by(*kind))
        .filter(move |kind| !(watches(*kind) && kinds.contains(kind)))
}

/// The row that gives a bot started by `kinds` another trigger: none once it
/// has as many as it can.
pub(super) fn add_trigger<'a>(
    kinds: &[usize],
    starts: DaemonStarts,
    open: bool,
    busy: bool,
) -> Option<Element<'a, Action>> {
    if kinds.len() > MAX_EXTRA_TRIGGERS {
        return None;
    }
    let id = add_trigger_id();
    let anchor = crate::ui_controls::button::quiet("Add trigger")
        .icon(Icon::Plus)
        .outdent()
        .id(id.clone())
        .on_press_maybe((!busy).then_some(Action::TriggerMenu(!open)));
    let menu = (open && !busy).then(|| {
        let choices = offered(kinds, starts).map(|kind| {
            let (icon, name) = KINDS[kind];
            keyboard_list_row(popover_item(
                icon.handle(),
                name,
                "",
                Action::AddTrigger(kind),
            ))
        });
        widget::container(pointer_moves_focus(keyboard_list(
            widget::column::with_children(choices.collect::<Vec<_>>()).width(MENU_WIDTH),
            true,
        )))
        .id(add_trigger_menu_id())
        .into()
    });
    Some(popover(
        anchor,
        menu,
        widget::popover::Position::Bottom,
        Close::new(Action::TriggerMenu(false), id, Action::DismissMenu),
    ))
}

/// The triggers of `definition`, as they are typed.
pub(super) fn drafts(definition: &Definition) -> Vec<TriggerDraft> {
    let triggers = definition.triggers();
    triggers
        .map(|(id, when)| TriggerDraft::new(id, Typed::of(when)))
        .collect()
}

impl Draft {
    pub(super) fn trigger_kinds(&self) -> Vec<usize> {
        self.triggers.iter().map(|one| one.typed.kind).collect()
    }

    /// Whether a trigger of `kind` starts any of its runs.
    pub(super) fn starts_on(&self, kind: usize) -> bool {
        self.triggers.iter().any(|one| one.typed.kind == kind)
    }

    /// Shows the triggers of `definition`.
    pub(super) fn fill_triggers(&mut self, definition: &Definition) {
        let last = definition.last_trigger_id();
        self.last_trigger_id = self.last_trigger_id.max(last);
        self.triggers = drafts(definition);
    }

    /// The trigger `id` as it was saved.
    pub(super) fn saved_trigger(&self, id: TriggerId) -> Option<&When> {
        self.saved.as_deref()?.trigger(id)
    }

    /// Each trigger, or what the first one that can't be saved lacks, and which
    /// that is.
    pub(super) fn whens(&self) -> Result<Vec<(TriggerId, When)>, (Option<TriggerId>, String)> {
        if self.triggers.is_empty() {
            return Err((None, "Add a trigger".into()));
        }
        let mut whens: Vec<(TriggerId, When)> = Vec::with_capacity(self.triggers.len());
        for one in &self.triggers {
            if one.typed.watches()
                && one.typed.scope == PromptScope::Project
                && self.project().is_none()
            {
                return Err((Some(one.id), "Choose a project".into()));
            }
            let when = one
                .typed
                .when(self.saved_trigger(one.id))
                .map_err(|lack| (Some(one.id), lack))?;
            let unchanged = |id, when| self.saved_trigger(id) == Some(when);
            // Two saved that way stay so.
            let repeats = whens.iter().any(|(id, other)| {
                (*other == when || one.typed.watches() && triggers::kind(other) == one.typed.kind)
                    && !(unchanged(*id, other) && unchanged(one.id, &when))
            });
            if repeats {
                return Err((Some(one.id), REPEATS_TRIGGER.into()));
            }
            whens.push((one.id, when));
        }
        Ok(whens)
    }

    /// Where the keyboard goes for what `error` says a trigger lacks, which is
    /// shown for that; none if it is about something else.
    pub(super) fn show_lack(&mut self, error: &str) -> Option<widget::Id> {
        let (id, _) = self.whens().err().filter(|(_, lack)| lack == error)?;
        let Some(id) = id else {
            return Some(add_trigger_id());
        };
        let one = self.triggers.iter_mut().find(|one| one.id == id)?;
        one.open = one.opens();
        Some(match one.typed.kind {
            // Its other fields may be what is wrong.
            SHELL_COMMAND_TRIGGER if !one.typed.command.trim().is_empty() => {
                one.part_id(if one.typed.interval_seconds().is_none() {
                    "interval"
                } else {
                    "timeout"
                })
            }
            NEW_CANDIDATES if one.typed.when(None).is_err_and(|lack| lack == error) => {
                one.part_id(one.schedule_part())
            }
            _ => one.first_id(),
        })
    }

    /// Adds a trigger of `kind` and returns where it is written.
    pub(super) fn add_trigger(&mut self, kind: usize) -> Option<widget::Id> {
        if self.triggers.len() > MAX_EXTRA_TRIGGERS
            || watches(kind) && self.starts_on(kind)
            || kind >= KINDS.len()
        {
            return None;
        }
        let id = self.last_trigger_id.checked_add(1)?;
        self.last_trigger_id = id;
        let mut typed = Typed::new(kind);
        if watches(kind) && !self.project_agnostic {
            typed.scope = PromptScope::Project;
        }
        let mut one = TriggerDraft::new(id, typed);
        one.open = one.opens();
        let first = one.first_id();
        self.triggers.push(one);
        Some(first)
    }

    /// Where the trigger of `kind` that it has already is written.
    pub(super) fn trigger_of(&self, kind: usize) -> Option<widget::Id> {
        let one = self.triggers.iter().find(|one| one.typed.kind == kind)?;
        Some(one.first_id())
    }

    /// Does `edit` to the trigger `id`, and returns where the keyboard goes if
    /// what had it is gone.
    pub(super) fn edit_trigger(&mut self, id: TriggerId, edit: TriggerEdit) -> Option<widget::Id> {
        let at = self.triggers.iter().position(|one| one.id == id)?;
        if let TriggerEdit::Remove = edit {
            self.triggers.remove(at);
            // The one that took its place, or the last one.
            let next = self.triggers.get(at).or(self.triggers.last());
            return Some(next.map_or_else(add_trigger_id, TriggerDraft::remove_id));
        }
        if let TriggerEdit::Scope(project) = edit {
            self.choose_scope(at, project);
            return None;
        }
        let one = &mut self.triggers[at];
        let typed = &mut one.typed;
        match edit {
            TriggerEdit::Open(open) => one.open = open,
            TriggerEdit::AtOnce(index) if index < MAX_AT_ONCE as usize => {
                typed.at_once = index as u32 + 1;
            }
            TriggerEdit::Schedule(index) if typed.comes().contains(&index) => {
                typed.schedule = index;
            }
            TriggerEdit::Weekday(index) if index < WEEKDAYS.len() => typed.weekday = index,
            TriggerEdit::AtOnce(_) | TriggerEdit::Schedule(_) | TriggerEdit::Weekday(_) => {}
            TriggerEdit::Time(value) => typed.time = value,
            TriggerEdit::Minute(value) => typed.minute = value,
            TriggerEdit::Cron(value) => typed.cron = value,
            TriggerEdit::Timezone(value) => {
                typed.timezone = value;
                one.refresh_timezone_matches();
            }
            TriggerEdit::Label(value) => typed.label = value,
            TriggerEdit::Command(value) => typed.command = value,
            TriggerEdit::Interval(value) => typed.interval = value,
            TriggerEdit::Timeout(value) => typed.timeout = value,
            TriggerEdit::Scope(_) | TriggerEdit::Remove => {}
        }
        None
    }

    /// Has the trigger in place `at` started by events of `project`, which the
    /// bot then works in, or of every project.
    fn choose_scope(&mut self, at: usize, project: Option<usize>) {
        match project {
            Some(index) if self.projects().contains(&index) => {
                self.triggers[at].typed.scope = PromptScope::Project;
                self.choose_project(Some(index));
            }
            Some(_) => {}
            None => {
                self.triggers[at].typed.scope = PromptScope::Everywhere;
                // Where one without work runs isn't shown, so it is the folder
                // it was saved with, or its own.
                if self.only_answers_prompts() {
                    match self.kept_checkout.filter(|_| self.gone_checkout.is_none()) {
                        Some(kept) => self.target = Some(kept),
                        None => self.project_agnostic = true,
                    }
                }
            }
        }
    }

    /// Whether the default it shows lacks triggers that were saved.
    fn drops_triggers(&self) -> bool {
        let kept = |id| self.triggers.iter().any(|one| one.id == id);
        let saved = self.saved.as_deref().filter(|_| self.restores);
        saved.is_some_and(|saved| saved.triggers().any(|(id, _)| !kept(id)))
    }

    /// Its triggers, each edited in its row, and what adds another.
    pub(super) fn triggers_section<'a>(
        &'a self,
        starts: DaemonStarts,
        menu_open: bool,
        calendar: &Calendar,
    ) -> Element<'a, Action> {
        let mut rows: Vec<Setting<'a, Action>> = self
            .triggers
            .iter()
            .map(|one| self.trigger_row(one, calendar))
            .collect();
        rows.extend(
            add_trigger(&self.trigger_kinds(), starts, menu_open, false)
                .map(|add| field("Add trigger", "", add).label_in_control().stacked()),
        );
        // Its own row says so while a permission prompt still starts it.
        let devices = self.drops_devices().filter(|_| !self.answers_prompts());
        // The person took none of the other triggers away here.
        let detail = match (self.drops_triggers(), devices) {
            (false, devices) => devices.unwrap_or_default(),
            (true, None) => "Saving removes its other triggers.",
            (true, Some(_)) => {
                "Saving removes its other triggers, and it no longer answers your other devices."
            }
        };
        group("Triggers", detail, rows)
            .view("", "")
            .unwrap_or_else(|| widget::Space::new().into())
    }

    fn trigger_row<'a>(
        &'a self,
        one: &'a TriggerDraft,
        calendar: &Calendar,
    ) -> Setting<'a, Action> {
        let id = one.id;
        let typed = &one.typed;
        let edit = move |edit| Action::EditTrigger(id, edit);
        let mut controls: Vec<Element<'a, Action>> = Vec::with_capacity(4);
        let mut note: Cow<'a, str> = Cow::Borrowed("");
        let mut failure = None;
        if typed.watches() {
            controls.push(self.scope_select(one));
        }
        match typed.kind {
            PERMISSION_PROMPT => {
                if let Some(drops) = self.drops_devices() {
                    note = drops.into();
                } else if let Some(devices) = self.devices_control() {
                    controls.push(devices.control);
                    note = devices.note.into();
                    failure = devices.failure;
                }
            }
            PULL_REQUEST_MERGED => {
                note = "Counts only pull requests from your worktrees.".into();
            }
            STEWARD_QUEUE => controls.push(
                crate::ui_controls::field::select(
                    (1..=MAX_AT_ONCE)
                        .map(|count| format!("{count} at once"))
                        .collect::<Vec<_>>(),
                    (1..=MAX_AT_ONCE).position(|count| count == typed.at_once),
                    move |index| edit(TriggerEdit::AtOnce(index)),
                )
                .quiet()
                .name("At once")
                .into(),
            ),
            EXTERNAL_TRIGGER => {
                controls.push(
                    crate::ui_controls::field::text("Label (optional)", &typed.label)
                        .name("Label")
                        .id(one.part_id("label"))
                        .on_input(move |value| edit(TriggerEdit::Label(value)))
                        .width(Length::Fixed(LABEL_WIDTH))
                        .into(),
                );
                controls.extend(self.base.map(|(bot, _)| copy_trigger_command(bot)));
            }
            _ => {
                if typed.kind == NEW_CANDIDATES {
                    note = "Each run is told only the new ones.".into();
                }
                let summary = typed.summary(calendar);
                controls.push(
                    crate::ui_controls::button::disclosure(summary.clone(), summary, one.open)
                        .id(one.part_id("open"))
                        .on_press(edit(TriggerEdit::Open(!one.open)))
                        .into(),
                );
            }
        }
        controls.push(
            crate::ui_controls::icon_button(Icon::Close, "Remove trigger")
                .id(one.remove_id())
                .on_press(edit(TriggerEdit::Remove))
                .into(),
        );
        let below = if one.open {
            Below::Fields(match typed.kind {
                SHELL_COMMAND_TRIGGER => one.command_fields(),
                _ => one.schedule_fields(calendar),
            })
        } else if typed.kind == SHELL_COMMAND_TRIGGER && !typed.command.trim().is_empty() {
            // Its fields have all of it.
            let whole = Whole {
                open: false,
                toggle: edit(TriggerEdit::Open(true)),
            };
            Below::Command(command_in_full(&typed.command), whole)
        } else {
            Below::Nothing
        };
        row(typed.kind, controls, below, note).error(failure)
    }

    /// Whose events start `one`.
    fn scope_select<'a>(&'a self, one: &TriggerDraft) -> Element<'a, Action> {
        let id = one.id;
        let (mut names, mut projects) = (vec!["Every project".to_owned()], vec![None]);
        for (name, index) in self.project_names() {
            names.push(name);
            projects.push(Some(index));
        }
        let chosen = match one.typed.scope {
            PromptScope::Everywhere => Some(0),
            PromptScope::Project => self.project().and_then(|project| {
                projects
                    .iter()
                    .position(|offered| *offered == Some(project))
            }),
        };
        crate::ui_controls::field::select(names, chosen, move |choice| {
            Action::EditTrigger(id, TriggerEdit::Scope(projects[choice]))
        })
        .asks("Choose a project")
        .quiet()
        .id(one.part_id("scope"))
        .name("Projects")
        .into()
    }
}

/// Room for the label of a trigger that a script starts.
const LABEL_WIDTH: f32 = 180.0;

/// Copies the command that starts `bot`.
pub(super) fn copy_trigger_command<'a>(bot: Uuid) -> Element<'a, Action> {
    crate::ui_controls::icon_button(Icon::Copy, "Copy the command that starts it")
        .on_press(Action::CopyTriggerCommand(bot))
        .into()
}

impl TriggerDraft {
    /// A value typed at the end of its row.
    fn typed_field<'a>(
        &self,
        part: &'static str,
        (label, detail): (&'static str, String),
        example: &'static str,
        value: &'a str,
        width: f32,
        edit: fn(String) -> TriggerEdit,
    ) -> Setting<'a, Action> {
        let id = self.id;
        field(
            label,
            detail,
            crate::ui_controls::field::text(example, value)
                .name(label)
                .id(self.part_id(part))
                .on_input(move |value| Action::EditTrigger(id, edit(value)))
                .width(Length::Fixed(width))
                .into(),
        )
    }

    /// How many seconds something takes.
    fn seconds_field<'a>(
        &self,
        part: &'static str,
        label: &'static str,
        example: &'static str,
        value: &'a str,
        edit: fn(String) -> TriggerEdit,
    ) -> Setting<'a, Action> {
        let id = self.id;
        field(
            label,
            "",
            crate::settings_widgets::amount(
                crate::ui_controls::field::text(example, value)
                    .name(format!("{label}, seconds"))
                    .id(self.part_id(part))
                    .on_input(move |value| Action::EditTrigger(id, edit(value))),
                "seconds",
            ),
        )
    }

    /// Which command it runs, and how often.
    fn command_fields(&self) -> Vec<Setting<'_, Action>> {
        let typed = &self.typed;
        let id = self.id;
        let mut rows = vec![field(
            "Command",
            "Each time it exits with 0, a run starts and is given its output.",
            crate::ui_controls::field::text("e.g. ./check-inbox --unread", &typed.command)
                .name("Command")
                .keeps_lines()
                .id(self.part_id("command"))
                .on_input(move |value| Action::EditTrigger(id, TriggerEdit::Command(value)))
                .width(Length::Fixed(TEXT_INPUT_WIDTH))
                .into(),
        )];
        rows.extend(written_out(crate::hidden_text::reveal_command(
            &typed.command,
        )));
        rows.push(self.seconds_field(
            "interval",
            "Check every",
            "60",
            &typed.interval,
            TriggerEdit::Interval,
        ));
        rows.push(self.seconds_field(
            "timeout",
            "Stop it after",
            "30",
            &typed.timeout,
            TriggerEdit::Timeout,
        ));
        rows
    }

    /// When it comes.
    fn schedule_fields(&self, calendar: &Calendar) -> Vec<Setting<'_, Action>> {
        let id = self.id;
        let typed = &self.typed;
        let comes = typed.comes();
        let mut rows = vec![select_row(
            if typed.kind == NEW_CANDIDATES {
                "Runs"
            } else {
                "Repeats"
            },
            "",
            comes.iter().map(|index| SCHEDULES[*index]).collect(),
            comes.iter().position(|index| *index == typed.schedule),
            move |choice| Action::EditTrigger(id, TriggerEdit::Schedule(comes[choice])),
        )];
        if typed.schedule == AS_THEY_APPEAR {
            return rows;
        }
        if typed.schedule == 3 {
            rows.push(select_row(
                "Day",
                "",
                WEEKDAYS.to_vec(),
                Some(typed.weekday),
                move |index| Action::EditTrigger(id, TriggerEdit::Weekday(index)),
            ));
        }
        let next = typed.next_run(calendar);
        rows.push(match typed.schedule {
            0 => self.typed_field(
                "minute",
                ("Minutes past the hour", next),
                "0",
                &typed.minute,
                AMOUNT_INPUT_WIDTH,
                TriggerEdit::Minute,
            ),
            4 => self.typed_field(
                "cron",
                ("Cron", next),
                "0 9 * * 1-5",
                &typed.cron,
                TEXT_INPUT_WIDTH,
                TriggerEdit::Cron,
            ),
            _ => self.typed_field(
                "time",
                ("Time", next),
                "9:30",
                &typed.time,
                TIME_INPUT_WIDTH,
                TriggerEdit::Time,
            ),
        });
        rows.push(field("Timezone", "", self.timezone_picker()));
        rows
    }

    /// The timezone is typed to search the system's zones; a match fills it.
    fn timezone_picker(&self) -> Element<'_, Action> {
        let id = self.id;
        let choose = move |zone| Action::EditTrigger(id, TriggerEdit::Timezone(zone));
        let mut column = widget::column::with_children(vec![
            crate::ui_controls::field::search("City or region", &self.typed.timezone)
                .name("Timezone")
                .id(self.part_id("timezone"))
                .on_input(choose)
                .into(),
        ])
        .spacing(space::XS)
        .width(TEXT_INPUT_WIDTH);
        if let Some(matches) = &self.timezone_matches {
            if matches.is_empty() && !self.typed.timezone.trim().is_empty() {
                column = column.push(crate::design::description(
                    "No timezone matches this search.",
                ));
            }
            for name in matches.iter().copied() {
                column = column.push(
                    widget::button::custom(crate::design::body(name))
                        .class(crate::ui_controls::control_style(false, None))
                        .width(Length::Fill)
                        .on_press(choose(name.to_owned())),
                );
            }
        }
        column.into()
    }
}
