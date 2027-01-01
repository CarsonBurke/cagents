//! What a conversation's provider will run again by itself: a job it
//! repeats on a schedule, one it runs once later, or a wakeup a loop set.
//! Without it a looping chat reads as finished, so the transcript's closing
//! line says when it runs again ("Finished 5 min ago · runs again at
//! 21:47"). The inspector's Scheduled section lists each of them, how often
//! and when it runs and what it asks, where each can be stopped. The composer
//! footer keeps out of it unless the reader asks for its mark in Settings,
//! which then says when it runs next and opens that section.
//!
//! What came due while the agent had exited was missed: it no longer runs
//! by itself, and waits for the reader. The footer always says so, in one
//! compact control that opens the section, where its row offers Run now and
//! Discard.

use super::*;
use chat::{Schedule, ScheduledJob, Wakeup};

/// The footer control that opens the inspector on what is scheduled.
pub(in crate::app::chat_ui) const SCHEDULE_CONTROL: &str = "chat-schedule";
/// The closing line's inline control ("runs again at …") that opens the
/// inspector's Scheduled section.
pub(in crate::app::chat_ui) const CLOSING_SCHEDULE_CONTROL: &str = "chat-closing-schedule";

/// The most of a scheduled prompt a row shows.
const PROMPT_CHARS: usize = 160;

/// What to stop of a conversation's schedule.
pub use chat::schedule::Stop as ScheduleStop;

/// What a schedule that waits for its agent to restart says in place of
/// when it runs; see [`Schedule::paused`].
const PAUSED: &str = "paused";
/// The same, in full.
const PAUSED_FULL: &str = "Paused until the agent restarts";
/// What a missed run's row says in place of when it runs.
const MISSED: &str = "missed";
/// Why Run now waits while the agent has exited.
const RESUME_TO_RUN: &str = "Resume the agent to run it";

use chat::schedule::{ON_TIME_MS, overdue, when};

/// What a recurring job whose cron has no short wording says of how often
/// it runs, when the provider gave no words for it either; the expression
/// itself is shown on demand.
const CUSTOM_CADENCE: &str = "Custom schedule";

/// How often a job runs, in words: "Every 30 min", "Weekdays at 09:00".
/// Its cron is read here, since a provider's wording may be the bare
/// expression; one too irregular to word reads as the provider put it, or
/// as a custom schedule.
fn cadence(job: &ScheduledJob, now: u64) -> String {
    if !job.recurring {
        // A one-time job's cron says which minute it matches, which the
        // provider words as though it repeated.
        return match job.next_at {
            Some(next) => format!("Once at {}", when(next, now)),
            None => "Once".into(),
        };
    }
    crate::automations::schedule::cadence(&job.cron).unwrap_or_else(|| {
        let described = job.description.trim();
        let bare = described.split_whitespace().eq(job.cron.split_whitespace());
        if described.is_empty() || bare {
            CUSTOM_CADENCE.into()
        } else {
            described.to_owned()
        }
    })
}

/// A recurring job's cron expression, for whoever asks how its cadence was
/// worded: "Cron 17,47 * * * *".
fn cron_note(job: &ScheduledJob) -> Option<String> {
    let cron = job.cron.split_whitespace().collect::<Vec<_>>().join(" ");
    (job.recurring && !cron.is_empty()).then(|| format!("Cron {cron}"))
}

fn wakes(wakeup: &Wakeup, now: u64) -> String {
    if wakeup.missed {
        format!("Wakeup missed at {}", when(wakeup.at, now))
    } else if overdue(wakeup.at, now) {
        format!("Wakeup due since {}", when(wakeup.at, now))
    } else {
        format!("Wakes at {}", when(wakeup.at, now))
    }
}

/// When a recurring job runs next, as "next 01:30", or "due since 01:30"
/// once that time has passed without word of its run.
fn next(at: u64, now: u64) -> String {
    if overdue(at, now) {
        format!("due since {}", when(at, now))
    } else {
        format!("next {}", when(at, now))
    }
}

/// When a missed run was due, as "Missed at 01:30".
fn missed_at(at: u64, now: u64) -> String {
    format!("Missed at {}", when(at, now))
}

/// The jobs and wakeup pending at `now` that run by themselves, leaving out
/// what was missed.
fn unmissed(schedule: &Schedule, now: u64) -> (Vec<&ScheduledJob>, Option<&Wakeup>) {
    (
        schedule
            .pending_jobs(now)
            .filter(|job| !job.missed)
            .collect(),
        schedule.pending_wakeup(now).filter(|wakeup| !wakeup.missed),
    )
}

/// When each run that was missed was due: the jobs', then the wakeup's.
fn missed(schedule: &Schedule, now: u64) -> Vec<u64> {
    schedule
        .pending_jobs(now)
        .filter(|job| job.missed)
        .filter_map(|job| job.next_at)
        .chain(
            schedule
                .pending_wakeup(now)
                .filter(|wakeup| wakeup.missed)
                .map(|wakeup| wakeup.at),
        )
        .collect()
}

/// What follows a settled transcript's "Finished 5 min ago" while the
/// provider will run the chat again by itself, so it does not read as done:
/// "runs again at 01:30". `None` with nothing pending that runs by itself.
pub(in crate::app::chat_ui) fn again(schedule: &Schedule, now: u64) -> Option<String> {
    let (jobs, wakeup) = unmissed(schedule, now);
    if jobs.is_empty() && wakeup.is_none() {
        return None;
    }
    if schedule.paused {
        return Some("resumes its schedule once restarted".into());
    }
    Some(match schedule.next_run(now) {
        Some(at) if !overdue(at, now) => format!("runs again at {}", when(at, now)),
        _ => "runs again by itself".into(),
    })
}

/// The footer mark's words: the one thing scheduled and when it next runs,
/// or how many things are and when the first runs, leaving out what was
/// missed, which the footer shows beside it. With only that, when it was
/// due, or how many were missed. `None` with nothing pending.
pub(in crate::app::chat_ui) fn headline(schedule: &Schedule, now: u64) -> Option<String> {
    let (jobs, wakeup) = unmissed(schedule, now);
    let count = jobs.len() + usize::from(wakeup.is_some());
    if count == 0 {
        return match missed(schedule, now).as_slice() {
            [] => None,
            [at] => Some(missed_at(*at, now)),
            several => Some(format!("{} missed", several.len())),
        };
    }
    let next_at = schedule.next_run(now);
    if schedule.paused {
        let what = match (count, jobs.as_slice(), wakeup) {
            (1, [], Some(_)) => "Wakeup".into(),
            (1, [job], None) => cadence(job, now),
            (count, ..) => format!("{count} scheduled"),
        };
        return Some(format!("{what} · {PAUSED}"));
    }
    Some(match (count, jobs.as_slice(), wakeup) {
        (1, [], Some(wakeup)) => wakes(wakeup, now),
        (1, [job], None) if !job.recurring => match job.next_at {
            Some(at) if overdue(at, now) => format!("Once · {}", next(at, now)),
            _ => cadence(job, now),
        },
        (1, [job], None) => match job.next_run(now, schedule.kept) {
            Some(at) => format!("{} · {}", cadence(job, now), next(at, now)),
            None => cadence(job, now),
        },
        (count, ..) => match next_at {
            Some(at) => format!("{count} scheduled · {}", next(at, now)),
            None => format!("{count} scheduled"),
        },
    })
}

/// What a sidebar row says, after "Scheduled:", of the chats in it that the
/// provider will run again by themselves: one job's or wakeup's footer
/// words, else what is scheduled or how many chats are, and when the first
/// runs. `None` when none is.
pub(in crate::app) fn row_headline<'a>(
    schedules: impl IntoIterator<Item = &'a Schedule>,
    now: u64,
) -> Option<String> {
    // What was missed waits for the reader, so it doesn't run by itself.
    let pending = schedules
        .into_iter()
        .filter_map(|schedule| {
            let (jobs, wakeup) = unmissed(schedule, now);
            (!jobs.is_empty() || wakeup.is_some()).then_some((
                schedule,
                jobs.len(),
                wakeup.is_some(),
            ))
        })
        .collect::<Vec<_>>();
    let what = match pending.as_slice() {
        [] => return None,
        [(one, jobs, has_wakeup)] => {
            let wakeups = usize::from(*has_wakeup);
            if *jobs + wakeups == 1 {
                return headline(one, now);
            }
            let count = |n: usize, one: &str, many: &str| match n {
                0 => None,
                1 => Some(format!("1 {one}")),
                n => Some(format!("{n} {many}")),
            };
            [
                count(*jobs, "job", "jobs"),
                count(wakeups, "wakeup", "wakeups"),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" and ")
        }
        several => format!("{} chats", several.len()),
    };
    Some(
        match pending
            .iter()
            .filter_map(|(schedule, _, _)| schedule.next_run(now))
            .min()
        {
            Some(at) => format!("{what} · {}", next(at, now)),
            None if pending.iter().all(|(schedule, _, _)| schedule.paused) => {
                format!("{what} · {PAUSED}")
            }
            None => what,
        },
    )
}

/// The next time after `now` at which what the schedule's mark says changes
/// with no word from the provider: a run comes due, something lapses, a run
/// shown with its date becomes today's, or today's run gains its date as the
/// day ends. `None` when nothing pending will.
pub(in crate::app) fn changes_at(schedule: &Schedule, now: u64) -> Option<u64> {
    let due = |at: u64| at.saturating_add(ON_TIME_MS).saturating_add(1);
    // A paused schedule says nothing of when it runs; it changes only when
    // something lapses.
    let due = |at: u64| (!schedule.paused).then(|| due(at));
    // A run on an earlier day already shows its date and keeps it.
    // What was missed today gains its date as the day ends too.
    let needs_midnight = schedule
        .next_run(now)
        .is_some_and(|at| !schedule.paused && (at > now || same_day(at, now)))
        || missed(schedule, now)
            .into_iter()
            .any(|at| same_day(at, now));
    let midnight = needs_midnight.then(|| next_midnight(now)).flatten();
    schedule
        .pending_jobs(now)
        .flat_map(|job| {
            [
                job.next_run(now, schedule.kept).and_then(due),
                Some(job.pending_until(schedule.kept)),
            ]
        })
        .chain(
            schedule
                .pending_wakeup(now)
                .into_iter()
                .flat_map(|wakeup| [due(wakeup.at), Some(wakeup.pending_until(schedule.kept))]),
        )
        .chain([midnight])
        .flatten()
        .filter(|&at| at > now && at != u64::MAX)
        .min()
}

fn same_day(a: u64, b: u64) -> bool {
    let day = |ms: u64| {
        chat::local_time(i64::try_from(ms / 1000).unwrap_or(i64::MAX))
            .map(|time| (time.year, time.day_of_year))
    };
    day(a) == day(b)
}

/// The first minute of the reader's next local day after `now`.
fn next_midnight(now: u64) -> Option<u64> {
    const HOUR: u64 = 60 * 60_000;
    let time = chat::local_time(i64::try_from(now / 1000).ok()?)?;
    let minutes_left = u64::try_from(24 * 60 - (time.hour * 60 + time.minute)).ok()?;
    let mut at = now - now % 60_000 + minutes_left * 60_000;
    // The wall clock counts a day that gains or loses an hour as 24 hours;
    // settle on the minute the date actually changes.
    for _ in 0..2 {
        if same_day(at, now) {
            at += HOUR;
        } else if at - HOUR > now && !same_day(at - HOUR, now) {
            at -= HOUR;
        }
    }
    Some(at)
}

/// What a Stop asks the agent: there is no way to cancel a provider's job
/// but to ask the agent to. It reads as the reader's request, which it is
/// in the transcript, and names the tool call that does it, so the agent
/// cancels exactly what was chosen.
pub(in crate::app::chat_ui) fn stop_prompt(
    schedule: &Schedule,
    stop: &ScheduleStop,
    now: u64,
) -> Option<String> {
    let job = |job: &ScheduledJob| {
        let runs = if job.recurring {
            if let Some(words) = crate::automations::schedule::cadence(&job.cron) {
                format!("that runs {}", lower_cadence(&words))
            } else {
                let described = job.description.trim();
                let bare = described.split_whitespace().eq(job.cron.split_whitespace());
                if !described.is_empty() && !bare {
                    format!("that runs {}", lower_cadence(described))
                } else {
                    format!("that runs on `{}`", job.cron)
                }
            }
        } else {
            match job.next_at {
                Some(at) => format!("set to run once at {}", when(at, now)),
                None => "set to run once".into(),
            }
        };
        format!("the job {runs} (CronDelete {})", job.id)
    };
    const WAKEUP: &str = "the loop's next wakeup (ScheduleWakeup with stop: true)";
    let items = stop
        .items(schedule, now)
        .iter()
        .filter_map(|item| match item {
            ScheduleStop::Job(id) => schedule
                .pending_jobs(now)
                .find(|known| &known.id == id)
                .map(job),
            ScheduleStop::Wakeup => Some(WAKEUP.to_owned()),
            ScheduleStop::All => None,
        })
        .collect::<Vec<_>>();
    Some(match items.as_slice() {
        [] => return None,
        [one] => format!("Stop {one}, and don't schedule it again."),
        [rest @ .., last] => format!(
            "Stop everything you scheduled, and don't schedule it again: {} and {last}.",
            rest.join(", ")
        ),
    })
}

fn lower_first(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_lowercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Lowercases sentence-leading cadence words (`Every …`, `Weekdays …`,
/// `Weekends …`, `Monthly …`, `On …`) while keeping proper nouns such as
/// weekday abbreviations (`Mon, Wed and Fri …`) capitalized.
fn lower_cadence(text: &str) -> String {
    const LEADING: [&str; 5] = ["Every ", "Weekdays ", "Weekends ", "Monthly ", "On "];
    if LEADING.iter().any(|prefix| text.starts_with(prefix)) {
        lower_first(text)
    } else {
        text.to_owned()
    }
}

/// When something set for `at` runs, from `now`, as a row says it: "in 8
/// min", "in 2 h 5 min", then by its day, "Tomorrow at 09:00"; "now" for a
/// run whose time has just come, and "due" for one that should have run.
fn relative(at: u64, now: u64, calendar: &crate::ui_controls::Calendar) -> String {
    const MINUTE: u64 = 60_000;
    if overdue(at, now) {
        return "due".into();
    }
    // Whole minutes, rounded up, so a run 30 seconds off is "in 1 min".
    let minutes = at.saturating_sub(now).div_ceil(MINUTE);
    match minutes {
        0 => "now".into(),
        1..60 => format!("in {minutes} min"),
        60..1_440 => match minutes % 60 {
            0 => format!("in {} h", minutes / 60),
            rest => format!("in {} h {rest} min", minutes / 60),
        },
        _ => crate::ui_controls::timestamp_ms(at)
            .map_or_else(|| when(at, now), |at| calendar.moment(at)),
    }
}

/// What one scheduled run asks, in a row's words: the prompt's summary, or
/// what a wakeup is for when its prompt only tells the loop to go on.
fn row_title(prompt: &str, reason: Option<&str>) -> String {
    let summary = chat::schedule::prompt_summary(prompt);
    let placeholder = summary != prompt.trim();
    match reason.map(str::trim).filter(|reason| !reason.is_empty()) {
        Some(reason) if placeholder || summary.is_empty() => {
            let mut chars = reason.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect())
                .unwrap_or_default()
        }
        _ => reasoning::one_line(summary).into_owned(),
    }
}

/// The prompt in the agent's words, quoted, when it says more than a row's
/// title does; an autonomous loop's placeholder is said in other words.
fn quoted_prompt(prompt: &str) -> Option<String> {
    let summary = chat::schedule::prompt_summary(prompt);
    if summary != prompt.trim() || summary.is_empty() {
        return None;
    }
    let prompt = summary.replace(['\n', '\r'], " ");
    Some(if prompt.chars().count() > PROMPT_CHARS {
        let cut: String = prompt.chars().take(PROMPT_CHARS - 1).collect();
        format!("“{}…”", cut.trim_end())
    } else {
        format!("“{prompt}”")
    })
}

/// One row of the Scheduled section, before it is drawn.
struct Row {
    stop: ScheduleStop,
    recurring: bool,
    /// When it came due, if it did so while the agent had exited: it waits
    /// for the reader to run or discard it.
    missed: Option<u64>,
    title: String,
    /// When it runs next, as the row says it, with the time in full.
    when: Option<(String, String)>,
    /// What its details say, a line each.
    details: Vec<String>,
    /// The cron expression of a recurring job, shown on demand beside how
    /// often it runs.
    cron: Option<String>,
}

impl Row {
    fn of_job(job: &ScheduledJob, now: u64, calendar: &crate::ui_controls::Calendar) -> Self {
        let next = job.next_at;
        let mut details = vec![cadence(job, now)];
        if let Some(expires) = job.expires_at.filter(|_| job.recurring) {
            details.push(format!("Ends {}", when(expires, now)));
        }
        if job.durable {
            details.push("Saved for later sessions".into());
        }
        details.extend(quoted_prompt(&job.prompt));
        Self {
            stop: ScheduleStop::Job(job.id.clone()),
            recurring: job.recurring,
            missed: job.next_at.filter(|_| job.missed),
            title: Some(row_title(&job.prompt, None))
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| cadence(job, now)),
            when: next.map(|at| Self::when(at, now, calendar, job.missed)),
            details,
            cron: cron_note(job),
        }
    }

    fn of_wakeup(wakeup: &Wakeup, now: u64, calendar: &crate::ui_controls::Calendar) -> Self {
        let mut details = vec![wakes(wakeup, now)];
        let title = row_title(&wakeup.prompt, Some(&wakeup.reason));
        let reason = wakeup.reason.trim();
        if !reason.is_empty() && !title.eq_ignore_ascii_case(reason) {
            details.push(reason.to_owned());
        }
        details.extend(quoted_prompt(&wakeup.prompt));
        Self {
            stop: ScheduleStop::Wakeup,
            recurring: false,
            missed: Some(wakeup.at).filter(|_| wakeup.missed),
            title: if title.is_empty() {
                "Wake the loop".into()
            } else {
                title
            },
            when: Some(Self::when(wakeup.at, now, calendar, wakeup.missed)),
            details,
            cron: None,
        }
    }

    /// When it runs, set for `at`, as its faint text says it and in full;
    /// when it was due if it was `missed`.
    fn when(
        at: u64,
        now: u64,
        calendar: &crate::ui_controls::Calendar,
        missed: bool,
    ) -> (String, String) {
        let full = crate::ui_controls::timestamp_ms(at)
            .map_or_else(|| when(at, now), |at| calendar.full(at));
        if missed {
            return (MISSED.into(), format!("Missed at {full}"));
        }
        (
            relative(at, now, calendar),
            if overdue(at, now) {
                format!("Due since {full}")
            } else {
                format!("Runs {full}")
            },
        )
    }

    /// What the row's faint text says: when it runs next, and that it
    /// repeats.
    fn faint(&self) -> Option<String> {
        match (&self.when, self.recurring) {
            (Some((when, _)), true) => Some(format!("{when} · repeats")),
            (Some((when, _)), false) => Some(when.clone()),
            (None, true) => Some("repeats".into()),
            (None, false) => None,
        }
    }
}

/// The Scheduled section's rows at `now`: each job, then the loop's wakeup.
/// While the schedule is paused, each says so where it would say when it
/// runs.
fn rows(schedule: &Schedule, now: u64) -> Vec<Row> {
    let calendar = crate::ui_controls::Calendar::at_unix_ms(now);
    schedule
        .pending_jobs(now)
        .map(|job| Row::of_job(job, now, &calendar))
        .chain(
            schedule
                .pending_wakeup(now)
                .map(|wakeup| Row::of_wakeup(wakeup, now, &calendar)),
        )
        .map(|mut row| {
            // What was missed says when it was due, paused or not.
            if schedule.paused && row.missed.is_none() {
                row.when = Some((PAUSED.into(), PAUSED_FULL.into()));
                // A wakeup is due only while its loop runs.
                if row.stop == ScheduleStop::Wakeup
                    && let Some(wakes) = row.details.first_mut()
                {
                    *wakes = PAUSED_FULL.into();
                }
            }
            row
        })
        .collect()
}

/// The control ID of the Scheduled section's Stop all.
pub(in crate::app::chat_ui) const STOP_ALL_CONTROL: &str = "chat-schedule-stop-all";

fn stop_key(stop: &ScheduleStop) -> String {
    match stop {
        ScheduleStop::Job(id) => format!("job-{id}"),
        ScheduleStop::Wakeup => "wakeup".into(),
        ScheduleStop::All => "all".into(),
    }
}

/// The control IDs of a scheduled run's row and of its Stop control.
pub(in crate::app::chat_ui) fn schedule_row_control(stop: &ScheduleStop) -> String {
    format!("chat-schedule-{}", stop_key(stop))
}

pub(in crate::app::chat_ui) fn schedule_stop_control(stop: &ScheduleStop) -> String {
    format!("chat-schedule-stop-{}", stop_key(stop))
}

/// The control IDs of a missed run's Run now and Discard on its row.
pub(in crate::app::chat_ui) fn schedule_run_control(stop: &ScheduleStop) -> String {
    format!("chat-schedule-run-{}", stop_key(stop))
}

pub(in crate::app::chat_ui) fn schedule_discard_control(stop: &ScheduleStop) -> String {
    format!("chat-schedule-discard-{}", stop_key(stop))
}

/// The footer control that says what was missed and opens the inspector on
/// it.
pub(in crate::app::chat_ui) const MISSED_CONTROL: &str = "chat-schedule-missed";

impl Runtime {
    /// The footer's scheduled runs: what was missed, which waits for the
    /// reader, then, when the reader shows it (`mark`), the mark for what
    /// the provider will run by itself. Each opens the inspector on what is
    /// scheduled.
    pub(super) fn schedule_controls(
        &self,
        fit: FooterFit,
        mark: bool,
    ) -> Vec<Element<'_, Message>> {
        let now = chat::now_ms().unwrap_or_default();
        let schedule = &self.snapshot.schedule;
        let missed = rows(schedule, now)
            .into_iter()
            .filter_map(|row| Some((row.missed?, row)))
            .collect::<Vec<_>>();
        let mut controls: Vec<_> = self.missed_control(&missed, now, fit).into_iter().collect();
        let (jobs, wakeup) = unmissed(schedule, now);
        if mark && (!jobs.is_empty() || wakeup.is_some()) {
            controls.extend(self.schedule_control(fit, now));
        }
        controls
    }

    /// What was missed, in the footer, as one compact control: "Missed at
    /// 01:30", or "2 missed". It opens the inspector on their rows, where
    /// each says what it asks beside its Run now and Discard.
    fn missed_control(
        &self,
        missed: &[(u64, Row)],
        now: u64,
        fit: FooterFit,
    ) -> Option<Element<'_, Message>> {
        let (label, name, tip) = match missed {
            [] => return None,
            [(at, row)] => {
                let label = missed_at(*at, now);
                (
                    label.clone(),
                    format!("{label}: {}", row.title),
                    crate::interaction::RichTip::new(row.title.clone()).note(format!(
                        "{label} while the agent had exited. It waits for you to run or \
                         discard it in Scheduled."
                    )),
                )
            }
            several => {
                let label = format!("{} missed", several.len());
                let name = format!("{label} scheduled runs");
                (
                    label,
                    name.clone(),
                    crate::interaction::RichTip::new(name).note(
                        "They came due while the agent had exited. Run or discard each in \
                         Scheduled.",
                    ),
                )
            }
        };
        let anchor = widget::button::custom(
            widget::row::with_children(
                std::iter::once(
                    widget::icon(Icon::Alarm.handle())
                        .size(design::COMPACT_ICON_SIZE)
                        .into(),
                )
                .chain((fit != FooterFit::Tight).then(|| {
                    crate::ui_controls::FadeText::caption(label)
                        .limit(fit.label_limit())
                        .into()
                })),
            )
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center),
        )
        .name(name)
        .id(card_control_id(self.target.card, MISSED_CONTROL))
        .class(crate::ui_controls::control_style(false, None))
        .padding(CONTROL_PADDING)
        .on_press(action(Action::ShowInInspector(
            self.target,
            crate::app::context_sections::Section::Scheduled,
        )));
        Some(crate::interaction::tooltip_above(anchor, tip))
    }

    /// The closing line's way to what its "runs again" means: the words
    /// themselves act as a quiet inline control that opens the inspector's
    /// Scheduled section, reachable by pointer, keyboard and screen reader.
    pub(super) fn closing_schedule_control(&self, again: String) -> Element<'static, Message> {
        let label = design::transcript(again.replace(['\n', '\r'], " "))
            .class(cosmic::theme::Text::Custom(design::timeline_text))
            .wrapping(iced::widget::text::Wrapping::None);
        let button = widget::button::custom(label)
            .name(format!("{again}, show what is scheduled"))
            .id(card_control_id(self.target.card, CLOSING_SCHEDULE_CONTROL))
            .class(crate::ui_controls::control_style(false, None))
            .padding(Padding::from([0.0, 4.0]))
            .on_press(action(Action::ShowInInspector(
                self.target,
                crate::app::context_sections::Section::Scheduled,
            )));
        crate::interaction::tooltip_above(button, "Show what is scheduled")
    }

    /// A missed run's Run now and Discard, on its row. Both act at once,
    /// without a word to the agent: Run now starts it as soon as the agent
    /// is idle, which waits while the agent has exited, and Discard drops
    /// it.
    fn missed_actions(&self, row: &Row) -> [Element<'_, Message>; 2] {
        let target = self.target;
        let now = chat::now_ms().unwrap_or_default();
        let reachable = self.can_stop_scheduled() && !self.schedule_stopping(&row.stop, now);
        let exited = self.snapshot.schedule.paused;
        let running = self
            .commands
            .repeats(&chat::Command::RunMissed(row.stop.clone()));
        let can_run = reachable && !exited && !running;
        // A caption keeps its own ink, so one that can't be pressed is
        // dimmed here, where the button's disabled style can't reach it.
        let button = |label: &'static str, enabled: bool| {
            let caption = design::caption(label);
            let caption = if enabled {
                caption
            } else {
                caption.class(cosmic::theme::Text::Custom(|theme| {
                    cosmic::iced::widget::text::Style {
                        color: Some(design::disabled_color(theme)),
                        ..Default::default()
                    }
                }))
            };
            widget::button::custom(caption)
                .class(crate::ui_controls::control_style(false, None))
                .padding(CONTROL_PADDING)
        };
        let run = button("Run now", can_run)
            .name(format!("Run {} now", row.title))
            .id(card_control_id(
                target.card,
                &schedule_run_control(&row.stop),
            ))
            .on_press_maybe(can_run.then(|| action(Action::RunMissed(target, row.stop.clone()))));
        let discard = button("Discard", reachable)
            .name(format!("Discard {}", row.title))
            .id(card_control_id(
                target.card,
                &schedule_discard_control(&row.stop),
            ))
            .on_press_maybe(
                reachable.then(|| action(Action::StopScheduled(target, row.stop.clone()))),
            );
        [
            crate::interaction::tooltip_above(
                run,
                crate::interaction::RichTip::new(format!("Run {} now", row.title)).note(
                    if exited {
                        RESUME_TO_RUN
                    } else {
                        "Starts as soon as the agent is idle"
                    },
                ),
            ),
            crate::interaction::tooltip_above(
                discard,
                crate::interaction::RichTip::new(format!("Discard {}", row.title))
                    .note("Removes it without running it"),
            ),
        ]
    }

    /// The footer mark for what the provider will run by itself, which
    /// opens the inspector on what is scheduled; nothing when nothing is.
    fn schedule_control(&self, fit: FooterFit, now: u64) -> Option<Element<'_, Message>> {
        let schedule = &self.snapshot.schedule;
        let headline = headline(schedule, now)?;
        let target = self.target;
        let named = fit != FooterFit::Tight;
        let anchor = widget::button::custom(
            widget::row::with_children(
                std::iter::once(
                    widget::icon(Icon::Repeat.handle())
                        .size(design::COMPACT_ICON_SIZE)
                        .into(),
                )
                .chain(named.then(|| {
                    crate::ui_controls::FadeText::caption(headline.clone())
                        .limit(fit.label_limit())
                        .into()
                })),
            )
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center),
        )
        .name(format!("Scheduled: {headline}"))
        .id(card_control_id(target.card, SCHEDULE_CONTROL))
        .class(crate::ui_controls::control_style(false, None))
        .padding(CONTROL_PADDING)
        .on_press(action(Action::ShowInInspector(
            target,
            crate::app::context_sections::Section::Scheduled,
        )));
        Some(crate::interaction::tooltip_above(
            anchor,
            crate::interaction::RichTip::new(headline).note(if schedule.paused {
                "Paused until the agent restarts. Shows what's scheduled in the inspector, \
                 where each can be stopped."
            } else {
                "Claude runs this chat again by itself. Shows what's scheduled in the \
                 inspector, where each can be stopped."
            }),
        ))
    }

    /// Whether the inspector has scheduled work to list at `now`: what the
    /// provider scheduled, or an automation related to the conversation.
    pub(in crate::app) fn lists_schedule(&self, now: u64) -> bool {
        self.snapshot.schedule.pending(now) || !self.activity.automations.is_empty()
    }

    /// The automations related to this conversation, as reported by the daemon.
    pub(in crate::app) fn related_automations(&self) -> &[crate::automations::RelatedAutomation] {
        &self.activity.automations
    }

    /// How many things the Scheduled section lists at `now`, and what they
    /// are: the provider's scheduled runs, then the related automations,
    /// whether or not they will run.
    pub(in crate::app) fn scheduled_listed(&self, now: u64) -> (usize, String) {
        let runs = self.scheduled_count(now);
        let automations = self.activity.automations.len();
        let what = [
            (runs > 0).then(|| {
                format!(
                    "{runs} scheduled {}",
                    if runs == 1 { "run" } else { "runs" }
                )
            }),
            (automations > 0).then(|| format!("{automations} {}", automations_noun(automations))),
        ];
        (
            runs + automations,
            what.into_iter().flatten().collect::<Vec<_>>().join(" and "),
        )
    }

    /// Whether an automation the Scheduled section lists says when it runs
    /// next, as a time that reads differently as the clock moves.
    pub(in crate::app) fn lists_automation_due(&self) -> bool {
        self.activity.automations.iter().any(|automation| {
            automation.enabled && !under_way(automation) && automation.next.is_some()
        })
    }

    /// How many jobs and wakeups the provider has scheduled at `now`.
    pub(in crate::app) fn scheduled_count(&self, now: u64) -> usize {
        let schedule = &self.snapshot.schedule;
        schedule.pending_jobs(now).count() + usize::from(schedule.pending_wakeup(now).is_some())
    }

    /// Whether `stop` was asked for and what it names is still shown. cagents
    /// drops what it keeps at once; an agent asked to cancel its provider's
    /// own schedule has until its turn ends, when Stop is offered again.
    fn schedule_stopping(&self, stop: &ScheduleStop, now: u64) -> bool {
        (self.snapshot.capabilities.stops_schedule || self.turn_under_way())
            && stop
                .items(&self.snapshot.schedule, now)
                .iter()
                .all(|item| self.schedule_stops.contains(item))
    }

    /// Whether Stop can be pressed: where cagents keeps the schedule, at any
    /// time the daemon can be reached, whatever the agent is doing; otherwise
    /// while the agent can be asked to.
    fn can_stop_scheduled(&self) -> bool {
        if self.snapshot.capabilities.stops_schedule {
            !self.disconnected && !self.closed_elsewhere
        } else {
            self.composer_available(false)
        }
    }

    /// The Scheduled section's Stop all, on its header, while more than one
    /// thing is scheduled and not all of them are already stopping.
    pub(in crate::app) fn schedule_stop_all(&self, now: u64) -> Option<Element<'_, Message>> {
        if self.scheduled_count(now) < 2 || self.schedule_stopping(&ScheduleStop::All, now) {
            return None;
        }
        let target = self.target;
        let button = widget::button::custom(design::caption("Stop all"))
            .name("Stop all scheduled runs")
            .id(card_control_id(target.card, STOP_ALL_CONTROL))
            .class(crate::ui_controls::control_style(false, None))
            .padding(CONTROL_PADDING)
            .on_press_maybe(
                self.can_stop_scheduled()
                    .then(|| action(Action::StopScheduled(target, ScheduleStop::All))),
            );
        let tip = crate::interaction::RichTip::new("Stop all scheduled runs");
        Some(crate::interaction::tooltip(
            button,
            if self.snapshot.capabilities.stops_schedule {
                tip
            } else {
                tip.note("Asks Claude to cancel each one")
            },
        ))
    }

    /// The Scheduled section's rows: what each run asks, and when it runs
    /// next. Pressing one shows its details beneath it; a row offers Stop
    /// over its end while the pointer is on it or it has focus, and says it
    /// is stopping once asked, until the provider drops it. One that was
    /// missed offers Run now and Discard instead, at all times.
    pub(in crate::app) fn scheduled_view(&self, now: u64) -> Element<'_, Message> {
        let target = self.target;
        let available = self.can_stop_scheduled();
        let owned = self.snapshot.capabilities.stops_schedule;
        let rows = rows(&self.snapshot.schedule, now);
        let mut children: Vec<([u8; 32], Element<'_, Message>)> =
            Vec::with_capacity(2 * rows.len());
        for row in rows {
            let key = stop_key(&row.stop);
            let stopping = self.schedule_stopping(&row.stop, now);
            let open = self.schedule_shown.as_ref() == Some(&row.stop);
            let faint = row.faint();
            let mut name = row.title.clone();
            if let Some((_, full)) = &row.when {
                name.push_str(", ");
                name.push_str(&lower_first(full));
            }
            if row.recurring {
                name.push_str(", repeats");
            }
            if stopping {
                name.push_str(", stopping");
            }
            // Pressing the row shows or hides its details, which its
            // selected look alone tells only the eye.
            name.push_str(if open {
                ", details shown"
            } else {
                ", details hidden"
            });
            let title = crate::ui_controls::fade_text(row.title.clone());
            let cadence_tip = |cadence: &str| {
                let tip = crate::interaction::RichTip::new(cadence.to_owned());
                match &row.cron {
                    Some(cron) => tip.note(cron.clone()),
                    None => tip,
                }
            };
            let title: Element<'_, Message> = match row.details.first() {
                Some(cadence) => crate::interaction::tooltip(title, cadence_tip(cadence)),
                None => title.into(),
            };
            let label = match (faint, &row.when) {
                (Some(faint), Some((_, full))) => crate::ui_controls::trailing(
                    title,
                    crate::interaction::tooltip(
                        crate::ui_controls::FadeText::caption(faint),
                        full.clone(),
                    ),
                    space::S,
                ),
                (Some(faint), None) => crate::ui_controls::trailing(
                    title,
                    crate::ui_controls::FadeText::caption(faint),
                    space::S,
                ),
                (None, _) => title,
            };
            let accessible_description = match (row.details.first(), &row.cron) {
                (Some(cadence), Some(cron)) => Some(format!("{cadence} · {cron}")),
                (None, Some(cron)) => Some(cron.clone()),
                (Some(cadence), None) => Some(cadence.clone()),
                (None, None) => None,
            };
            let mut list_row = crate::ui_controls::list_row(None, "")
                .label(label)
                .icon_element(crate::ui_controls::passive_icon(
                    if row.recurring {
                        Icon::Repeat
                    } else {
                        Icon::Alarm
                    },
                    design::ROW_ICON_SIZE,
                ))
                .name(name)
                .description_maybe(accessible_description)
                .id(card_control_id(
                    target.card,
                    &schedule_row_control(&row.stop),
                ))
                .selected(open)
                .dense()
                .on_press(action(Action::ScheduleShown(
                    target,
                    (!open).then(|| row.stop.clone()),
                )));
            let region = crate::ui_controls::hover_reveal::Region::new();
            // What was missed offers what to do with it at all times.
            let hovers = !stopping && row.missed.is_none();
            if stopping {
                list_row = list_row.marks(
                    design::caption("Stopping…")
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .wrapping(iced::widget::text::Wrapping::None),
                );
            } else if row.missed.is_some() {
                list_row = list_row.marks(
                    widget::row::with_children(self.missed_actions(&row))
                        .spacing(step::GAP_XS)
                        .align_y(Alignment::Center),
                );
            } else {
                list_row = list_row.hover_actions(
                    crate::ui_controls::icon_button(Icon::Stop, {
                        let tip = crate::interaction::RichTip::new(format!("Stop {}", row.title));
                        if owned {
                            tip
                        } else {
                            tip.note("Asks Claude to cancel it")
                        }
                    })
                    .dense()
                    .id(card_control_id(
                        target.card,
                        &schedule_stop_control(&row.stop),
                    ))
                    .on_press_maybe(
                        available.then(|| action(Action::StopScheduled(target, row.stop.clone()))),
                    ),
                    &region,
                    crate::app::pane_inspector::inspector_ground,
                );
            }
            let list_row: Element<'_, Message> = list_row.into();
            let list_row = if hovers {
                crate::ui_controls::hover_reveal::region(list_row, &region)
            } else {
                list_row
            };
            let hash = |part: &[u8]| -> [u8; 32] {
                *blake3::Hasher::new()
                    .update(part)
                    .update(key.as_bytes())
                    .finalize()
                    .as_bytes()
            };
            children.push((hash(b"row\0"), list_row));
            if open {
                let cadence = row.details.first().cloned();
                let lines: Vec<Element<'_, Message>> = row
                    .when
                    .iter()
                    .map(|(_, full)| full.clone())
                    .chain(row.details)
                    .map(|line| {
                        // How often it runs gives its cron on hover.
                        let tip = (Some(&line) == cadence.as_ref() && row.cron.is_some())
                            .then(|| cadence_tip(&line));
                        let line = design::caption(line)
                            .class(cosmic::theme::Text::Custom(design::muted_text));
                        match tip {
                            Some(tip) => crate::interaction::tooltip(line, tip),
                            None => line.width(Length::Fill).into(),
                        }
                    })
                    .collect();
                children.push((
                    hash(b"details\0"),
                    widget::container(widget::column::with_children(lines).spacing(space::XXS))
                        .padding(
                            Padding::ZERO
                                .left(design::list::label_offset())
                                .right(design::list::INSET)
                                .bottom(space::XS),
                        )
                        .width(Length::Fill)
                        .into(),
                ));
            }
        }
        let calendar = crate::ui_controls::Calendar::at_unix_ms(now);
        let automations = &self.activity.automations;
        let listed = if self.automations_unfolded {
            automations.len()
        } else {
            automations.len().min(AUTOMATIONS_LISTED)
        };
        let key = |part: &[u8]| {
            *blake3::Hasher::new()
                .update(b"automation\0")
                .update(part)
                .finalize()
                .as_bytes()
        };
        children.extend(automations[..listed].iter().map(|automation| {
            (
                key(automation.id.as_bytes()),
                self.automation_row(automation, now, &calendar),
            )
        }));
        let hidden = automations.len() - listed;
        if let Some(next) = automations.get(listed) {
            children.push((
                key(b"more"),
                crate::ui_controls::list_row(None, format!("Show {hidden} more"))
                    .icon_element(crate::ui_controls::passive_icon(
                        Icon::ChevronDown,
                        design::COMPACT_ICON_SIZE,
                    ))
                    .name(format!("Show {hidden} more {}", automations_noun(hidden)))
                    .id(card_control_id(self.target.card, AUTOMATIONS_MORE_CONTROL))
                    .dense()
                    .on_press(action(Action::AutomationsMore(
                        self.target,
                        card_control_id(self.target.card, &automation_row_control(next.id)),
                    )))
                    .into(),
            ));
        } else if self.activity.automations_truncated {
            // The daemon lists a bounded number; the rest are found where
            // every automation is.
            children.push((
                key(b"elsewhere"),
                crate::ui_controls::list_row(None, "More under Bots")
                    .icon_element(crate::ui_controls::passive_icon(
                        Icon::ChevronRight,
                        design::COMPACT_ICON_SIZE,
                    ))
                    .name("More related bots, opens Bots")
                    .id(card_control_id(
                        self.target.card,
                        AUTOMATIONS_ELSEWHERE_CONTROL,
                    ))
                    .dense()
                    .on_press(action(Action::OpenAutomations(self.target)))
                    .into(),
            ));
        }
        widget::container(crate::interaction::keyed_list_rows_with_spacing(
            children,
            space::XXS,
        ))
        .padding(design::list::scroll_padding(space::XS))
        .width(Length::Fill)
        .into()
    }
}

impl Runtime {
    /// An automation related to the conversation, after what the provider
    /// scheduled: its name, then whether it runs now, cannot run, is
    /// paused, or when it runs next, with the exact time on hover. Pressed,
    /// it opens in the Automations pane, where it is paused, resumed and
    /// edited.
    fn automation_row<'a>(
        &'a self,
        automation: &'a crate::automations::RelatedAutomation,
        now: u64,
        calendar: &crate::ui_controls::Calendar,
    ) -> Element<'a, Message> {
        let state = AutomationState::of(automation, now, calendar);
        let relation = match automation.relation {
            crate::automations::Relation::Requested => "Asked for in this chat",
            crate::automations::Relation::RunsHere => "Runs in this chat",
            crate::automations::Relation::Channel => "Runs in this channel",
        };
        let mut about = vec![relation.to_owned()];
        if let Some(last) = automation.last_state {
            about.push(format!("Last run: {}", last_run(last)));
        }
        about.push("Opens under Bots".to_owned());
        let shown = crate::hidden_text::shown_line(&automation.name);
        let title = crate::interaction::tooltip(
            Element::from(crate::ui_controls::fade_text(shown.clone())),
            about.join("\n"),
        );
        let faint = crate::interaction::tooltip(
            crate::ui_controls::FadeText::caption(state.faint.clone()),
            state.full.clone(),
        );
        let name = format!(
            "{shown}, bot, {}, {}, opens under Bots",
            lower_first(relation),
            lower_first(&state.full),
        );
        let row = crate::ui_controls::list_row(None, "")
            .label(crate::ui_controls::trailing(title, faint, space::S))
            .icon_element(crate::ui_controls::passive_icon(
                state.icon,
                design::ROW_ICON_SIZE,
            ))
            .name(name)
            .id(card_control_id(
                self.target.card,
                &automation_row_control(automation.id),
            ))
            .dense()
            .on_press(action(Action::OpenAutomation(self.target, automation.id)));
        super::super::agents::opens_elsewhere(row.into())
    }
}

/// How many related automations the Scheduled section lists before the
/// rest wait behind a "Show more" row, so that a channel's many do not push
/// the inspector's other sections out of reach.
const AUTOMATIONS_LISTED: usize = 5;

/// The control IDs of the Scheduled section's row that lists the rest of
/// its automations, and of the one that opens Automations for those the
/// daemon left out.
pub(in crate::app::chat_ui) const AUTOMATIONS_MORE_CONTROL: &str = "chat-automations-more";
pub(in crate::app::chat_ui) const AUTOMATIONS_ELSEWHERE_CONTROL: &str =
    "chat-automations-elsewhere";

fn automations_noun(count: usize) -> &'static str {
    if count == 1 { "bot" } else { "bots" }
}

/// The control ID of an automation's row in the Scheduled section.
pub(in crate::app::chat_ui) fn automation_row_control(id: uuid::Uuid) -> String {
    format!("chat-automation-{id}")
}

/// Whether a run of `automation` is under way or waits. One that is over can
/// still be held, until its chat closes or the person has dealt with it.
fn under_way(automation: &crate::automations::RelatedAutomation) -> bool {
    automation.active_firing.is_some()
        && automation
            .last_state
            .is_none_or(crate::automations::FiringState::is_active)
}

/// How an automation stands for its row: its glyph, what its faint text
/// says, and that said in full for its hover.
struct AutomationState {
    icon: Icon,
    faint: String,
    full: String,
}

impl AutomationState {
    fn of(
        automation: &crate::automations::RelatedAutomation,
        now: u64,
        calendar: &crate::ui_controls::Calendar,
    ) -> Self {
        use crate::automations::FiringState;
        if under_way(automation) {
            return match automation.last_state {
                Some(state @ FiringState::Waiting) => Self {
                    icon: Icon::AgentWaiting,
                    faint: lower_first(state.label()),
                    full: state.label().into(),
                },
                // About to start, or kept from going on, for want of usage
                // say: the reply tells neither which nor why.
                Some(state @ FiringState::Accepted) => Self {
                    icon: Icon::AgentBackground,
                    faint: lower_first(state.label()),
                    full: format!(
                        "{}; open it to see if it waits for something",
                        state.label()
                    ),
                },
                Some(state @ FiringState::Prechecking) => Self {
                    icon: Icon::AgentWorking,
                    faint: lower_first(state.label()),
                    full: state.label().into(),
                },
                _ => Self {
                    icon: Icon::AgentWorking,
                    faint: "running".into(),
                    full: "Running now".into(),
                },
            };
        }
        // Paused by the person is what they would look for; why it could not
        // run otherwise matters once it is resumed.
        if !automation.enabled {
            return Self {
                icon: Icon::Repeat,
                faint: "paused".into(),
                full: match &automation.blocked {
                    // The system paused it over a run it still holds.
                    Some(blocked) if automation.active_firing.is_some() => {
                        format!("Paused: {blocked}")
                    }
                    _ => "Paused".into(),
                },
            };
        }
        if let Some(blocked) = &automation.blocked {
            return Self {
                icon: Icon::Warning,
                faint: "can't run".into(),
                full: format!("Can't run: {blocked}"),
            };
        }
        match &automation.next {
            Some(next) => {
                let (faint, full) = Row::when(next.due_ms, now, calendar, false);
                Self {
                    icon: Icon::Repeat,
                    faint,
                    full,
                }
            }
            None => Self {
                icon: Icon::Repeat,
                faint: "no set time".into(),
                full: "Starts on an event, not at a set time".into(),
            },
        }
    }
}

/// How an automation's last run went, as its row's hover says.
fn last_run(state: crate::automations::FiringState) -> &'static str {
    use crate::automations::FiringState;
    match state {
        FiringState::Prechecking => "checking",
        FiringState::Accepted => "queued",
        FiringState::Running => "running",
        FiringState::Waiting => "waiting for input",
        FiringState::Succeeded => "finished",
        FiringState::Failed => "failed",
        FiringState::Skipped => "skipped",
        FiringState::Cancelled => "cancelled",
        FiringState::Interrupted => "outcome unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: u64 = 60_000;

    fn job(id: &str, recurring: bool, next_at: Option<u64>) -> ScheduledJob {
        ScheduledJob {
            id: id.into(),
            cron: "*/10 * * * *".into(),
            description: "Every 10 minutes".into(),
            prompt: "check on the lead".into(),
            recurring,
            next_at,
            expires_at: recurring.then(|| chat::now_ms().unwrap() + 7 * 24 * 60 * MINUTE),
            ..Default::default()
        }
    }

    #[test]
    fn the_mark_says_what_runs_and_when() {
        let now = chat::now_ms().unwrap();
        let next = now + 10 * MINUTE;
        let time = chat::clock_label(next);
        let one = Schedule {
            jobs: vec![job("a", true, Some(next))],
            wakeup: None,
            ..Default::default()
        };
        assert_eq!(headline(&Schedule::default(), now), None);
        // Times today are only the clock; the next ten minutes may cross
        // midnight, in which case the day joins them.
        let label = headline(&one, now).unwrap();
        assert!(label.starts_with("Every 10 min · next "), "{label}");
        assert!(label.ends_with(&time), "{label}");
        let once = Schedule {
            jobs: vec![job("b", false, Some(next))],
            wakeup: None,
            ..Default::default()
        };
        assert!(headline(&once, now).unwrap().starts_with("Once at "));
        let both = Schedule {
            jobs: vec![job("a", true, Some(next))],
            wakeup: Some(Wakeup {
                at: now + MINUTE,
                reason: "watching CI".into(),
                prompt: String::new(),
                missed: false,
            }),
            ..Default::default()
        };
        let label = headline(&both, now).unwrap();
        assert!(label.starts_with("2 scheduled · next "), "{label}");
        assert!(label.ends_with(&chat::clock_label(now + MINUTE)), "{label}");
        let wakeup = Schedule {
            jobs: Vec::new(),
            wakeup: both.wakeup.clone(),
            ..Default::default()
        };
        assert!(headline(&wakeup, now).unwrap().starts_with("Wakes at "));
    }

    /// While the agent is away nothing runs, so nothing says when it does:
    /// the footer, the finished caption, the sidebar and each row say it is
    /// paused.
    #[test]
    fn a_paused_schedule_says_so_in_place_of_when_it_runs() {
        let now = chat::now_ms().unwrap();
        let next = now + 10 * MINUTE;
        let paused = |jobs: Vec<ScheduledJob>, wakeup: Option<Wakeup>| Schedule {
            jobs,
            wakeup,
            paused: true,
            kept: true,
        };
        let wakeup = Wakeup {
            at: now + MINUTE,
            reason: "watching CI".into(),
            prompt: "/loop check CI".into(),
            missed: false,
        };
        let one = paused(vec![job("a", true, Some(next))], None);
        assert_eq!(
            headline(&one, now).as_deref(),
            Some("Every 10 min · paused")
        );
        assert_eq!(
            headline(&paused(Vec::new(), Some(wakeup.clone())), now).as_deref(),
            Some("Wakeup · paused")
        );
        let both = paused(vec![job("a", true, Some(next))], Some(wakeup.clone()));
        assert_eq!(
            headline(&both, now).as_deref(),
            Some("2 scheduled · paused")
        );
        assert_eq!(
            row_headline([&both], now).as_deref(),
            Some("1 job and 1 wakeup · paused")
        );
        assert_eq!(
            again(&both, now).as_deref(),
            Some("resumes its schedule once restarted")
        );
        // What cagents keeps never lapses, so only the recurring job's end
        // changes what it says before the agent is back.
        assert_eq!(changes_at(&both, now), both.jobs[0].expires_at);
        for row in rows(&both, now) {
            assert_eq!(
                row.faint()
                    .as_deref()
                    .map(|faint| faint.split(" · ").next()),
                Some(Some("paused"))
            );
            assert_eq!(
                row.when.as_ref().map(|(_, full)| full.as_str()),
                Some(PAUSED_FULL)
            );
        }
        let [_, wakes] = rows(&both, now).try_into().ok().unwrap();
        assert_eq!(wakes.details.first().map(String::as_str), Some(PAUSED_FULL));
        // Once its agent runs again, it says when as before.
        let running = Schedule {
            paused: false,
            ..both
        };
        assert!(
            headline(&running, now)
                .unwrap()
                .starts_with("2 scheduled · next ")
        );
    }

    #[test]
    fn what_has_lapsed_is_not_shown() {
        let now = chat::now_ms().unwrap();
        let expired = Schedule {
            jobs: vec![ScheduledJob {
                expires_at: Some(now - 1),
                ..job("a", true, Some(now - MINUTE))
            }],
            wakeup: Some(Wakeup {
                at: now - chat::schedule::LAPSE_MS - 1,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(headline(&expired, now), None);
        assert_eq!(stop_prompt(&expired, &ScheduleStop::All, now), None);
        // A wakeup cagents keeps waits for its conversation, however late,
        // and says since when.
        let kept = Schedule {
            kept: true,
            ..expired
        };
        let wakeup = kept.wakeup.as_ref().unwrap();
        assert_eq!(
            headline(&kept, now),
            Some(format!("Wakeup due since {}", when(wakeup.at, now)))
        );
    }

    #[test]
    fn stop_asks_the_agent_to_cancel_exactly_what_was_chosen() {
        let now = chat::now_ms().unwrap();
        let schedule = Schedule {
            jobs: vec![
                job("4cdd16d5", true, Some(now + MINUTE)),
                ScheduledJob {
                    description: String::new(),
                    ..job("x", true, None)
                },
                ScheduledJob {
                    cron: "0 9 31 * *".into(),
                    description: String::new(),
                    ..job("custom", true, None)
                },
            ],
            wakeup: Some(Wakeup {
                at: now + MINUTE,
                ..Default::default()
            }),
            ..Default::default()
        };
        let one = stop_prompt(&schedule, &ScheduleStop::Job("4cdd16d5".into()), now).unwrap();
        assert_eq!(
            one,
            "Stop the job that runs every 10 min (CronDelete 4cdd16d5), and don't schedule \
             it again."
        );
        // Even when the provider gave no wording, a common cron reads in words
        // while still naming the exact CronDelete ID for the agent.
        assert_eq!(
            stop_prompt(&schedule, &ScheduleStop::Job("x".into()), now).unwrap(),
            "Stop the job that runs every 10 min (CronDelete x), and don't schedule it again."
        );
        // A custom cron with no short wording still names the raw expression.
        assert_eq!(
            stop_prompt(&schedule, &ScheduleStop::Job("custom".into()), now).unwrap(),
            "Stop the job that runs on `0 9 31 * *` (CronDelete custom), and don't schedule \
             it again."
        );
        assert_eq!(
            stop_prompt(&schedule, &ScheduleStop::Wakeup, now).unwrap(),
            "Stop the loop's next wakeup (ScheduleWakeup with stop: true), and don't schedule \
             it again."
        );
        assert_eq!(
            stop_prompt(&schedule, &ScheduleStop::All, now).unwrap(),
            "Stop everything you scheduled, and don't schedule it again: the job that runs \
             every 10 min (CronDelete 4cdd16d5), the job that runs every 10 min (CronDelete x), \
             the job that runs on `0 9 31 * *` (CronDelete custom) and the loop's next wakeup \
             (ScheduleWakeup with stop: true)."
        );
        assert_eq!(
            stop_prompt(&schedule, &ScheduleStop::Job("gone".into()), now),
            None
        );
    }

    /// Stop all asks for each thing scheduled when it was pressed, so each
    /// row goes on saying it is stopping while the others are cancelled.
    #[test]
    fn stop_all_names_each_thing_scheduled() {
        let now = chat::now_ms().unwrap();
        let mut schedule = Schedule {
            jobs: vec![job("a", true, Some(now + MINUTE))],
            wakeup: Some(Wakeup {
                at: now + MINUTE,
                ..Default::default()
            }),
            ..Default::default()
        };
        let asked = ScheduleStop::All.items(&schedule, now);
        assert_eq!(asked, [ScheduleStop::Job("a".into()), ScheduleStop::Wakeup]);
        schedule.jobs.clear();
        assert!(!asked[0].scheduled(&schedule, now));
        assert!(asked[1].scheduled(&schedule, now));
        assert_eq!(
            ScheduleStop::All.items(&schedule, now),
            [ScheduleStop::Wakeup]
        );
    }

    /// A time that passed without word of its run is not "next".
    #[test]
    fn a_time_gone_by_reads_as_due() {
        let now = chat::now_ms().unwrap();
        let late = Schedule {
            jobs: vec![job("a", true, Some(now - 5 * MINUTE))],
            wakeup: None,
            ..Default::default()
        };
        let label = headline(&late, now).unwrap();
        assert!(label.starts_with("Every 10 min · due since "), "{label}");
        assert_eq!(again(&late, now).as_deref(), Some("runs again by itself"));
        let soon = Schedule {
            jobs: vec![job("a", true, Some(now + 5 * MINUTE))],
            wakeup: None,
            ..Default::default()
        };
        assert_eq!(
            again(&soon, now),
            Some(format!("runs again at {}", when(now + 5 * MINUTE, now)))
        );
        assert_eq!(again(&Schedule::default(), now), None);
    }

    /// A sidebar row says one chat's footer words, or counts the chats.
    #[test]
    fn a_row_says_what_runs_or_how_many_chats_do() {
        let now = chat::now_ms().unwrap();
        let soon = Schedule {
            jobs: vec![job("a", true, Some(now + 10 * MINUTE))],
            wakeup: None,
            ..Default::default()
        };
        let sooner = Schedule {
            jobs: Vec::new(),
            wakeup: Some(Wakeup {
                at: now + MINUTE,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(row_headline([&Schedule::default()], now), None);
        assert_eq!(
            row_headline([&Schedule::default(), &soon], now),
            headline(&soon, now)
        );
        assert_eq!(
            row_headline([&soon, &sooner], now),
            Some(format!("2 chats · next {}", when(now + MINUTE, now)))
        );
        // One chat with several things scheduled names them, as "Scheduled:
        // 2 scheduled" would not.
        let both = Schedule {
            jobs: vec![
                soon.jobs[0].clone(),
                job("b", true, Some(now + 20 * MINUTE)),
            ],
            wakeup: sooner.wakeup.clone(),
            ..Default::default()
        };
        assert_eq!(
            row_headline([&both], now),
            Some(format!(
                "2 jobs and 1 wakeup · next {}",
                when(now + MINUTE, now)
            ))
        );
    }

    /// The row's mark is projected ahead of time, so it is projected again
    /// when a run comes due and when the work lapses.
    #[test]
    fn a_mark_changes_when_a_run_comes_due_or_lapses() {
        // Local noon, so nothing below crosses a day unless it means to.
        let now = next_midnight(1_781_524_800_000).unwrap() + 12 * 60 * MINUTE;
        let wakeup = Schedule {
            jobs: Vec::new(),
            wakeup: Some(Wakeup {
                at: now + MINUTE,
                ..Default::default()
            }),
            ..Default::default()
        };
        let due = changes_at(&wakeup, now).unwrap();
        assert_eq!(due, now + MINUTE + ON_TIME_MS + 1);
        assert!(wakes(wakeup.wakeup.as_ref().unwrap(), due - 1).starts_with("Wakes at "));
        assert!(wakes(wakeup.wakeup.as_ref().unwrap(), due).starts_with("Wakeup due since "));
        let lapses = changes_at(&wakeup, due).unwrap();
        assert_eq!(lapses, now + MINUTE + chat::schedule::LAPSE_MS);
        assert_eq!(headline(&wakeup, lapses), None);
        assert_eq!(changes_at(&wakeup, lapses), None);
        // A recurring job changes as its run comes due...
        let expires_at = now + 7 * 24 * 60 * MINUTE;
        let recurring = |next_at| Schedule {
            jobs: vec![ScheduledJob {
                expires_at: Some(expires_at),
                ..job("a", true, Some(next_at))
            }],
            wakeup: None,
            ..Default::default()
        };
        let due_today = recurring(now + MINUTE);
        assert_eq!(
            changes_at(&due_today, now),
            Some(now + MINUTE + ON_TIME_MS + 1)
        );
        // ...then, while it is overdue, as the day ends and its time gains
        // its date...
        let midnight = next_midnight(now).unwrap();
        assert_eq!(changes_at(&due_today, now + 3 * MINUTE), Some(midnight));
        assert_ne!(
            headline(&due_today, midnight - 1),
            headline(&due_today, midnight)
        );
        // ...which it keeps until the job expires, as does a run that came
        // due just before midnight.
        assert_eq!(changes_at(&due_today, midnight), Some(expires_at));
        let overnight = recurring(midnight - MINUTE);
        assert_eq!(
            changes_at(&overnight, midnight + 2 * MINUTE),
            Some(expires_at)
        );
        assert_eq!(
            headline(&overnight, midnight + 2 * MINUTE),
            headline(&overnight, expires_at - 1)
        );
        // A run shown with its date is shown without it from midnight on.
        let tomorrow = Schedule {
            jobs: Vec::new(),
            wakeup: Some(Wakeup {
                at: now + 30 * 60 * MINUTE,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(changes_at(&tomorrow, now), Some(midnight));
        assert!(midnight > now && midnight <= now + 24 * 60 * MINUTE);
        assert!(!same_day(midnight - MINUTE, midnight));
        assert_eq!(midnight % MINUTE, 0);
    }

    #[test]
    fn a_row_says_how_soon_it_runs() {
        let now = 1_000 * 24 * 60 * MINUTE;
        let calendar = crate::ui_controls::Calendar::at_unix_ms(now);
        for (at, said) in [
            (now, "now"),
            (now + 30_000, "in 1 min"),
            (now + 8 * MINUTE, "in 8 min"),
            (now + 60 * MINUTE, "in 1 h"),
            (now + 125 * MINUTE, "in 2 h 5 min"),
            (now - 5 * MINUTE, "due"),
        ] {
            assert_eq!(relative(at, now, &calendar), said, "{at}");
        }
        // A day or more off, it says the day.
        let later = relative(now + 3 * 24 * 60 * MINUTE, now, &calendar);
        assert!(!later.starts_with("in "), "{later}");
    }

    /// Each row says what the run asks, a loop's wakeup what it wakes for,
    /// and only then when it runs and that it repeats.
    #[test]
    fn each_row_says_what_it_asks_then_when() {
        let now = chat::now_ms().unwrap();
        let schedule = Schedule {
            jobs: vec![
                job("a", true, Some(now + 10 * MINUTE)),
                ScheduledJob {
                    prompt: String::new(),
                    ..job("b", false, Some(now + 20 * MINUTE))
                },
            ],
            wakeup: Some(Wakeup {
                at: now + 5 * MINUTE,
                reason: "watching CI run".into(),
                prompt: "<<autonomous-loop-dynamic>>".into(),
                missed: false,
            }),
            ..Default::default()
        };
        let rows = rows(&schedule, now);
        let said: Vec<_> = rows
            .iter()
            .map(|row| (row.title.as_str(), row.faint()))
            .collect();
        // A job that asks nothing in words goes by its cadence.
        let once = cadence(&schedule.jobs[1], now);
        assert_eq!(
            said,
            [
                ("check on the lead", Some("in 10 min · repeats".to_owned())),
                (once.as_str(), Some("in 20 min".to_owned())),
                ("Watching CI run", Some("in 5 min".to_owned())),
            ]
        );
        // The details say the rest: the cadence first, and the prompt in
        // the agent's words when the title does not already.
        assert_eq!(rows[0].details[0], cadence(&schedule.jobs[0], now));
        assert!(rows[0].details.contains(&"“check on the lead”".to_owned()));
        assert!(rows[2].details.iter().all(|line| !line.contains("<<")));
    }

    /// The buttons `runtime`'s Scheduled section and its header mount,
    /// by control ID and accessible name.
    fn mounted(runtime: &Runtime, now: u64) -> Vec<(String, String)> {
        let controls: Vec<String> = ScheduleStop::All
            .items(&runtime.snapshot.schedule, now)
            .iter()
            .flat_map(|stop| [schedule_row_control(stop), schedule_stop_control(stop)])
            .chain([STOP_ALL_CONTROL.to_owned()])
            .chain(
                runtime
                    .activity
                    .automations
                    .iter()
                    .map(|automation| automation_row_control(automation.id)),
            )
            .chain([
                AUTOMATIONS_MORE_CONTROL.to_owned(),
                AUTOMATIONS_ELSEWHERE_CONTROL.to_owned(),
            ])
            .collect();
        let elements = [
            Some(runtime.scheduled_view(now)),
            runtime.schedule_stop_all(now),
        ]
        .into_iter()
        .flatten()
        .collect();
        mounted_in(runtime, elements, &controls)
            .into_iter()
            .map(|(control, name, _)| (control, name))
            .collect()
    }

    /// Which of `controls` `elements` lay out in a narrow inspector, each
    /// with its accessible name and whether it is disabled.
    fn mounted_in(
        runtime: &Runtime,
        elements: Vec<Element<'_, Message>>,
        controls: &[String],
    ) -> Vec<(String, String, bool)> {
        use cosmic::iced::advanced::{Layout, layout, widget::Tree};
        let renderer = crate::app::tests::headless_renderer();
        let card = runtime.target.card;
        let mut buttons = Vec::new();
        for mut element in elements {
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(320.0, 2_000.0)),
            );
            let accessible = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                iced::mouse::Cursor::Unavailable,
            );
            for node in accessible.root().iter().chain(accessible.children()) {
                let iced_accessibility::A11yId::Widget(id) = node.id() else {
                    continue;
                };
                if let Some(control) = controls
                    .iter()
                    .find(|control| card_control_id(card, control) == *id)
                {
                    buttons.push((
                        control.clone(),
                        node.node().label().unwrap_or_default().to_owned(),
                        node.node().is_disabled(),
                    ));
                }
            }
        }
        buttons
    }

    /// What came due while the agent had exited no longer reads as running
    /// by itself: the footer says when it was due, in one control that opens
    /// its row, which offers Run now and Discard. Run now waits for the
    /// agent to be resumed; Discard does not.
    #[test]
    fn what_was_missed_offers_run_now_and_discard() {
        let now = chat::now_ms().unwrap();
        let due = now - 30 * MINUTE;
        let schedule = Schedule {
            jobs: vec![job("a", true, Some(now + 10 * MINUTE))],
            wakeup: Some(Wakeup {
                at: due,
                reason: "watching CI".into(),
                prompt: "check CI".into(),
                missed: true,
            }),
            kept: true,
            ..Default::default()
        };
        // The mark says what still runs by itself; the footer shows what
        // was missed beside it.
        let label = headline(&schedule, now).unwrap();
        assert!(label.starts_with("Every 10 min · next "), "{label}");
        let only = Schedule {
            jobs: Vec::new(),
            ..schedule.clone()
        };
        assert_eq!(
            headline(&only, now),
            Some(format!("Missed at {}", when(due, now)))
        );
        assert_eq!(again(&only, now), None);
        let two = Schedule {
            jobs: vec![ScheduledJob {
                missed: true,
                ..job("b", false, Some(due))
            }],
            ..only.clone()
        };
        assert_eq!(headline(&two, now).as_deref(), Some("2 missed"));
        // A sidebar row says only what runs by itself.
        assert_eq!(row_headline([&only, &two], now), None);
        assert_eq!(row_headline([&schedule, &two], now), Some(label.clone()));

        let (mut runtime, _handle) = super::super::prepared_runtime_for_test(&[]);
        let snapshot = Arc::make_mut(&mut runtime.snapshot);
        snapshot.schedule = schedule;
        snapshot.capabilities.stops_schedule = true;
        let wakeup = ScheduleStop::Wakeup;
        let actions = [
            schedule_run_control(&wakeup),
            schedule_discard_control(&wakeup),
        ];
        let footer_controls = [
            MISSED_CONTROL.to_owned(),
            SCHEDULE_CONTROL.to_owned(),
            actions[0].clone(),
            actions[1].clone(),
        ];
        let footer = |runtime: &Runtime, mark: bool| {
            mounted_in(
                runtime,
                runtime.schedule_controls(FooterFit::Wide, mark),
                &footer_controls,
            )
            .into_iter()
            .map(|(control, name, _)| (control, name))
            .collect::<Vec<_>>()
        };
        let row =
            |runtime: &Runtime| mounted_in(runtime, vec![runtime.scheduled_view(now)], &actions);
        // The footer says only that a run was missed, whether or not it
        // shows the mark for what still runs by itself.
        let missed_name = format!("Missed at {}: check CI", when(due, now));
        assert_eq!(
            footer(&runtime, false),
            [(MISSED_CONTROL.to_owned(), missed_name.clone())]
        );
        assert_eq!(
            footer(&runtime, true),
            [
                (MISSED_CONTROL.to_owned(), missed_name),
                (SCHEDULE_CONTROL.to_owned(), format!("Scheduled: {label}")),
            ]
        );
        let [run, discard] = actions.clone();
        assert_eq!(
            row(&runtime),
            [
                (run.clone(), "Run check CI now".to_owned(), false),
                (discard.clone(), "Discard check CI".to_owned(), false),
            ]
        );
        let shown = rows(&runtime.snapshot.schedule, now);
        assert_eq!(shown[1].missed, Some(due));
        assert_eq!(shown[1].faint().as_deref(), Some(MISSED));

        // While the agent has exited, Run now waits for it to be resumed.
        Arc::make_mut(&mut runtime.snapshot).schedule.paused = true;
        assert_eq!(
            row(&runtime)
                .into_iter()
                .map(|(_, _, disabled)| disabled)
                .collect::<Vec<_>>(),
            [true, false]
        );
        assert!(rows(&runtime.snapshot.schedule, now)[1].missed.is_some());

        // Several missed read as how many; their rows each keep their own
        // Run now and Discard.
        let snapshot = Arc::make_mut(&mut runtime.snapshot);
        snapshot.schedule = two;
        snapshot.schedule.paused = false;
        assert_eq!(
            footer(&runtime, true),
            [(
                MISSED_CONTROL.to_owned(),
                "2 missed scheduled runs".to_owned()
            )]
        );
        assert_eq!(row(&runtime).len(), 2);
    }

    /// The footer keeps out of what runs by itself unless the reader shows
    /// its mark; the transcript's closing line says when it runs again
    /// either way.
    #[test]
    fn the_footer_shows_the_schedule_only_when_asked() {
        let now = chat::now_ms().unwrap();
        let next = now + 10 * MINUTE;
        let (mut runtime, _handle) = super::super::prepared_runtime_for_test(&[]);
        Arc::make_mut(&mut runtime.snapshot).schedule = Schedule {
            jobs: vec![job("a", true, Some(next))],
            kept: true,
            ..Default::default()
        };
        assert!(runtime.schedule_controls(FooterFit::Wide, false).is_empty());
        let controls = [SCHEDULE_CONTROL.to_owned()];
        let shown = mounted_in(
            &runtime,
            runtime.schedule_controls(FooterFit::Wide, true),
            &controls,
        );
        assert_eq!(shown.len(), 1);
        assert!(
            shown[0].1.starts_with("Scheduled: Every 10 min · next "),
            "{shown:?}"
        );
        assert_eq!(
            again(&runtime.snapshot.schedule, now),
            Some(format!("runs again at {}", when(next, now)))
        );
    }

    /// How often a job runs is read from its cron, since the provider's
    /// own words may be the bare expression; the expression is kept for
    /// whoever asks.
    #[test]
    fn a_cadence_is_said_in_words_with_its_cron_on_demand() {
        let now = chat::now_ms().unwrap();
        let with = |cron: &str, description: &str| ScheduledJob {
            cron: cron.into(),
            description: description.into(),
            ..job("a", true, Some(now + MINUTE))
        };
        // The provider gave the expression itself as its words.
        let loop_job = with("17,47 * * * *", "17,47 * * * *");
        assert_eq!(cadence(&loop_job, now), "Every 30 min");
        assert_eq!(cron_note(&loop_job).as_deref(), Some("Cron 17,47 * * * *"));
        assert_eq!(cadence(&with("0 9 * * 1-5", ""), now), "Weekdays at 09:00");
        assert_eq!(
            cadence(&with("0 9 1,15 * *", ""), now),
            "Monthly on the 1st and 15th at 09:00"
        );
        // Too irregular to word: the provider's own words, if it gave any
        // other than the expression, else a custom schedule.
        assert_eq!(
            cadence(&with("0 9 31 * *", "End of long months"), now),
            "End of long months"
        );
        assert_eq!(
            cadence(&with("0 9 31 * *", " 0 9  31 * * "), now),
            CUSTOM_CADENCE
        );
        assert_eq!(cadence(&with("0 9 31 * *", ""), now), CUSTOM_CADENCE);
        let rows = rows(
            &Schedule {
                jobs: vec![with("0 9 31 * *", "")],
                ..Default::default()
            },
            now,
        );
        assert_eq!(rows[0].details[0], CUSTOM_CADENCE);
        assert_eq!(rows[0].cron.as_deref(), Some("Cron 0 9 31 * *"));
        // A one-time job says when, and has no cadence to explain.
        let once = ScheduledJob {
            recurring: false,
            ..with("30 14 16 12 *", "")
        };
        assert!(cadence(&once, now).starts_with("Once at "));
        assert_eq!(cron_note(&once), None);
    }

    #[test]
    fn scheduled_row_exposes_raw_cron_in_accessible_description() {
        use super::super::test_support::{a11y_nodes, laid_out};
        use cosmic::iced::{Size, advanced::Layout, mouse};

        let now = chat::now_ms().unwrap();
        let (mut runtime, _handle) = super::super::prepared_runtime_for_test(&[]);
        Arc::make_mut(&mut runtime.snapshot).schedule = Schedule {
            jobs: vec![ScheduledJob {
                cron: "17,47 * * * *".into(),
                description: "17,47 * * * *".into(),
                ..job("loop", true, Some(now + 10 * MINUTE))
            }],
            kept: true,
            ..Default::default()
        };
        let mut view = runtime.scheduled_view(now);
        let renderer = crate::app::tests::headless_renderer();
        let (tree, layout) = laid_out(&mut view, &renderer, Size::new(320.0, 240.0));
        let nodes =
            view.as_widget()
                .a11y_nodes(Layout::new(&layout), &tree, mouse::Cursor::Unavailable);
        let row_description = a11y_nodes(&nodes)
            .find_map(|node| {
                node.node()
                    .description()
                    .filter(|desc| desc.contains("Cron 17,47 * * * *"))
                    .map(str::to_owned)
            })
            .expect("scheduled row accessible description with raw cron");
        assert!(
            row_description.contains("Every 30 min"),
            "{row_description}"
        );
    }

    /// A one-time job that could not run on time says since when it is due,
    /// as a wakeup does.
    #[test]
    fn a_late_one_time_job_says_since_when_it_is_due() {
        let now = chat::now_ms().unwrap();
        let due = now - 20 * MINUTE;
        let late = Schedule {
            jobs: vec![job("a", false, Some(due))],
            kept: true,
            ..Default::default()
        };
        assert_eq!(
            headline(&late, now),
            Some(format!("Once · due since {}", when(due, now)))
        );
    }

    /// Each row offers Stop until it is asked to stop, then says it is
    /// stopping until the provider drops it or the turn ends without doing
    /// so; Stop all goes once there is one thing left, or all are stopping.
    #[test]
    fn a_row_asked_to_stop_says_so_until_the_provider_drops_it() {
        let now = chat::now_ms().unwrap();
        let (mut runtime, _handle) = super::super::prepared_runtime_for_test(&[]);
        Arc::make_mut(&mut runtime.snapshot).schedule = Schedule {
            jobs: vec![job("a", true, Some(now + 10 * MINUTE))],
            wakeup: Some(Wakeup {
                at: now + 5 * MINUTE,
                reason: "watching CI run".into(),
                prompt: String::new(),
                missed: false,
            }),
            ..Default::default()
        };
        let job = ScheduleStop::Job("a".into());
        let buttons = mounted(&runtime, now);
        let has = |buttons: &[(String, String)], control: String| {
            buttons.iter().any(|(id, _)| *id == control)
        };
        assert!(has(&buttons, schedule_stop_control(&job)), "{buttons:?}");
        assert!(has(&buttons, STOP_ALL_CONTROL.to_owned()), "{buttons:?}");
        let (_, name) = buttons
            .iter()
            .find(|(id, _)| *id == schedule_row_control(&job))
            .unwrap();
        assert!(name.starts_with("check on the lead, runs "), "{name}");
        assert!(name.ends_with(", repeats, details hidden"), "{name}");

        // Its details shown, it says so.
        runtime.schedule_shown = Some(job.clone());
        let buttons = mounted(&runtime, now);
        let (_, name) = buttons
            .iter()
            .find(|(id, _)| *id == schedule_row_control(&job))
            .unwrap();
        assert!(name.ends_with(", repeats, details shown"), "{name}");
        runtime.schedule_shown = None;

        // Asked while the turn that carries it out is under way.
        runtime.schedule_stops.push(job.clone());
        Arc::make_mut(&mut runtime.snapshot).busy = true;
        let buttons = mounted(&runtime, now);
        assert!(!has(&buttons, schedule_stop_control(&job)), "{buttons:?}");
        assert!(has(&buttons, schedule_stop_control(&ScheduleStop::Wakeup)));
        let (_, name) = buttons
            .iter()
            .find(|(id, _)| *id == schedule_row_control(&job))
            .unwrap();
        assert!(name.ends_with(", stopping, details hidden"), "{name}");
        assert!(
            has(&buttons, STOP_ALL_CONTROL.to_owned()),
            "one is left to stop"
        );

        runtime.schedule_stops.push(ScheduleStop::Wakeup);
        assert!(runtime.schedule_stop_all(now).is_none(), "all are stopping");
        // The turn ended with them still scheduled: Stop is offered again.
        Arc::make_mut(&mut runtime.snapshot).busy = false;
        let buttons = mounted(&runtime, now);
        assert!(has(&buttons, schedule_stop_control(&job)), "{buttons:?}");
        // With one thing scheduled, its row's Stop is all there is.
        Arc::make_mut(&mut runtime.snapshot).schedule.wakeup = None;
        assert!(runtime.schedule_stop_all(now).is_none());
        assert_eq!(runtime.scheduled_count(now), 1);
    }

    /// Where cagents keeps the schedule, Stop works whatever the agent is
    /// doing, and a stopped row says so until the schedule drops it, which
    /// no turn ending changes.
    #[test]
    fn a_schedule_cagents_keeps_stops_at_any_time() {
        let now = chat::now_ms().unwrap();
        let (mut runtime, _handle) = super::super::prepared_runtime_for_test(&[]);
        let snapshot = Arc::make_mut(&mut runtime.snapshot);
        snapshot.schedule = Schedule {
            jobs: vec![job("a", true, Some(now + 10 * MINUTE))],
            wakeup: None,
            ..Default::default()
        };
        snapshot.busy = true;
        snapshot.exited = true;
        assert!(!runtime.can_stop_scheduled(), "the agent can't be asked");
        Arc::make_mut(&mut runtime.snapshot)
            .capabilities
            .stops_schedule = true;
        assert!(runtime.can_stop_scheduled(), "busy and exited");
        runtime.disconnected = true;
        assert!(!runtime.can_stop_scheduled(), "the daemon can't be reached");
        runtime.disconnected = false;

        let job = ScheduleStop::Job("a".into());
        runtime.schedule_stops.push(job.clone());
        Arc::make_mut(&mut runtime.snapshot).busy = false;
        let buttons = mounted(&runtime, now);
        assert!(
            !buttons
                .iter()
                .any(|(id, _)| *id == schedule_stop_control(&job)),
            "{buttons:?}"
        );
        let (_, name) = buttons
            .iter()
            .find(|(id, _)| *id == schedule_row_control(&job))
            .unwrap();
        assert!(name.ends_with(", stopping, details hidden"), "{name}");
    }

    fn automation(
        name: &str,
        relation: crate::automations::Relation,
        enabled: bool,
        next: Option<u64>,
        blocked: Option<&str>,
    ) -> crate::automations::RelatedAutomation {
        crate::automations::RelatedAutomation {
            id: uuid::Uuid::new_v4(),
            revision: 1,
            name: name.into(),
            enabled,
            next: next.map(|due_ms| crate::automations::Occurrence {
                due_ms,
                local: String::new(),
            }),
            active_firing: None,
            last_state: None,
            blocked: blocked.map(str::to_owned),
            relation,
        }
    }

    /// Automations related to the conversation follow what the provider
    /// scheduled, each saying how it relates and when it runs, or why not;
    /// the section counts them, while Stop all stays with the provider's.
    #[test]
    fn related_automations_follow_what_the_provider_scheduled() {
        use crate::automations::Relation;
        let now = chat::now_ms().unwrap();
        let (mut runtime, _handle) = super::super::prepared_runtime_for_test(&[]);
        assert!(!runtime.lists_schedule(now));
        let automations = vec![
            automation(
                "Nightly triage",
                Relation::Requested,
                true,
                Some(now + 6 * MINUTE),
                None,
            ),
            automation(
                "Weekly report",
                Relation::Channel,
                false,
                Some(now + 60 * MINUTE),
                None,
            ),
            automation(
                "Deploy check",
                Relation::RunsHere,
                true,
                None,
                Some("Its account signed out"),
            ),
        ];
        runtime.set_activity(Arc::new(crate::app::chat_activity::Listing {
            automations,
            ..Default::default()
        }));
        assert!(
            runtime.lists_schedule(now),
            "an automation alone shows the section"
        );
        assert_eq!(runtime.scheduled_listed(now), (3, "3 bots".to_owned()));
        assert!(runtime.lists_automation_due());
        assert!(
            runtime.schedule_stop_all(now).is_none(),
            "nothing the provider scheduled"
        );
        let buttons = mounted(&runtime, now);
        let name = |index: usize| {
            let id = automation_row_control(runtime.activity.automations[index].id);
            buttons
                .iter()
                .find(|(control, _)| *control == id)
                .map(|(_, name)| name.clone())
                .unwrap_or_else(|| panic!("{buttons:?}"))
        };
        let nightly = name(0);
        assert!(
            nightly.starts_with("Nightly triage, bot, asked for in this chat, runs "),
            "{nightly}"
        );
        assert!(nightly.ends_with(", opens under Bots"), "{nightly}");
        assert!(
            name(1).contains(", runs in this channel, paused,"),
            "{}",
            name(1)
        );
        assert!(
            name(2).contains("can't run: Its account signed out"),
            "{}",
            name(2)
        );
    }

    #[test]
    fn a_related_automations_name_writes_out_what_it_hides() {
        let now = chat::now_ms().unwrap();
        let (mut runtime, _handle) = super::super::prepared_runtime_for_test(&[]);
        let relation = crate::automations::Relation::Channel;
        let automations = vec![automation(
            "Deploy\u{202e}kcehc",
            relation,
            false,
            None,
            None,
        )];
        runtime.set_activity(Arc::new(crate::app::chat_activity::Listing {
            automations,
            ..Default::default()
        }));
        let id = automation_row_control(runtime.activity.automations[0].id);
        let buttons = mounted(&runtime, now);
        let (_, name) = buttons.iter().find(|(control, _)| *control == id).unwrap();
        assert!(name.starts_with(r"Deploy\u{202e}kcehc, bot, "), "{name}");
    }

    /// A held run says how it stands, and one that is over leaves the row to
    /// say what comes next, or that the person has to act.
    #[test]
    fn a_held_run_is_running_only_while_it_runs() {
        use crate::automations::{FiringState, Relation};
        let now = chat::now_ms().unwrap();
        let (mut runtime, _handle) = super::super::prepared_runtime_for_test(&[]);
        let held = |state: FiringState, enabled: bool, blocked: Option<&str>| {
            let mut held = automation(
                "Nightly triage",
                Relation::RunsHere,
                enabled,
                enabled.then_some(now + 6 * MINUTE),
                blocked,
            );
            held.active_firing = Some(uuid::Uuid::new_v4());
            held.last_state = Some(state);
            held
        };
        let mut says = |row: crate::automations::RelatedAutomation| {
            let id = automation_row_control(row.id);
            runtime.set_activity(Arc::new(crate::app::chat_activity::Listing {
                automations: vec![row],
                ..Default::default()
            }));
            let due = runtime.lists_automation_due();
            let (_, name) = mounted(&runtime, now)
                .into_iter()
                .find(|(control, _)| *control == id)
                .unwrap();
            let name = name
                .strip_prefix("Nightly triage, bot, runs in this chat, ")
                .and_then(|name| name.strip_suffix(", opens under Bots"))
                .unwrap()
                .to_owned();
            (name, due)
        };
        for (state, expected) in [
            (FiringState::Running, "running now"),
            (FiringState::Waiting, "waiting for input"),
            (
                FiringState::Accepted,
                "queued; open it to see if it waits for something",
            ),
            (FiringState::Prechecking, "checking"),
        ] {
            assert_eq!(says(held(state, true, None)), (expected.into(), false));
        }
        // Over, and only its chat is still to close.
        let (name, due) = says(held(FiringState::Succeeded, true, None));
        assert!(name.starts_with("runs "), "{name}");
        assert!(due, "it says when it runs next");
        // Cut off, which pauses it until the person has seen to its agent.
        let cut_off = held(
            FiringState::Interrupted,
            false,
            Some("Its last run was cut off"),
        );
        assert_eq!(
            says(cut_off),
            ("paused: Its last run was cut off".into(), false)
        );
    }

    /// "Show more" pressed with a key is gone after that, and leaves the
    /// keyboard on the first bot it listed.
    #[test]
    fn show_more_hands_the_keyboard_to_the_first_bot_it_lists() {
        use crate::app::{chat_ui::test_support::mounted_chat, tests::Keyboard};
        use crate::automations::Relation;
        let (mut app, target, _handle) = mounted_chat(&[]);
        let automations: Vec<_> = (0..AUTOMATIONS_LISTED + 2)
            .map(|index| {
                automation(
                    &format!("Check {index}"),
                    Relation::Channel,
                    true,
                    None,
                    None,
                )
            })
            .collect();
        let first = automation_row_control(automations[AUTOMATIONS_LISTED].id);
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.set_activity(Arc::new(crate::app::chat_activity::Listing {
            automations,
            ..Default::default()
        }));
        // Wide enough for the inspector to be beside the pane.
        drop(app.workspace.resize_viewport(1600.0));
        app.open_pane_inspector_now(target.card);
        let mut window = Keyboard::new(&mut app);
        window.focus(&card_control_id(target.card, AUTOMATIONS_MORE_CONTROL));
        window.press(keyboard::key::Named::Enter);
        assert_eq!(window.focused(), Some(card_control_id(target.card, &first)));
    }

    /// A channel's many automations wait behind one row, past the first
    /// few, and those the daemon left out are found under Bots; a
    /// paused one says so before why it could not run.
    #[test]
    fn many_related_automations_fold_behind_one_row() {
        use crate::automations::Relation;
        let now = chat::now_ms().unwrap();
        let (mut runtime, _handle) = super::super::prepared_runtime_for_test(&[]);
        let mut automations: Vec<_> = (0..AUTOMATIONS_LISTED + 2)
            .map(|index| {
                automation(
                    &format!("Check {index}"),
                    Relation::Channel,
                    true,
                    Some(now + MINUTE),
                    None,
                )
            })
            .collect();
        automations[0].enabled = false;
        automations[0].blocked = Some("Its account signed out".into());
        runtime.set_activity(Arc::new(crate::app::chat_activity::Listing {
            automations,
            automations_truncated: true,
            ..Default::default()
        }));
        let more = AUTOMATIONS_MORE_CONTROL.to_owned();
        let elsewhere = AUTOMATIONS_ELSEWHERE_CONTROL.to_owned();
        let buttons = mounted(&runtime, now);
        let rows = |buttons: &[(String, String)]| {
            buttons
                .iter()
                .filter(|(control, _)| control.starts_with("chat-automation-"))
                .count()
        };
        assert_eq!(rows(&buttons), AUTOMATIONS_LISTED);
        let shown = buttons.iter().find(|(control, _)| *control == more);
        assert_eq!(
            shown.map(|(_, name)| name.as_str()),
            Some("Show 2 more bots")
        );
        assert!(!buttons.iter().any(|(control, _)| *control == elsewhere));
        assert!(
            buttons
                .iter()
                .any(|(_, name)| name.starts_with("Check 0, ") && name.contains(", paused, ")),
            "{buttons:?}"
        );

        runtime.automations_unfolded = true;
        let buttons = mounted(&runtime, now);
        assert_eq!(rows(&buttons), AUTOMATIONS_LISTED + 2);
        assert!(!buttons.iter().any(|(control, _)| *control == more));
        assert!(
            buttons.iter().any(|(control, _)| *control == elsewhere),
            "the rest are under Bots"
        );
    }
}
