//! The composer footer's mark for a conversation the provider will run again
//! by itself: a job it repeats on a schedule, one it runs once later, or a
//! wakeup a loop set. Without it a looping chat reads as finished. The mark
//! says when it runs next and opens what is scheduled, where each can be
//! stopped.

use super::*;
use chat::{Schedule, ScheduledJob, Wakeup};

/// The footer control that opens what is scheduled.
pub(in crate::app::chat_ui) const SCHEDULE_CONTROL: &str = "chat-schedule";

/// The most of a scheduled prompt a row shows.
const PROMPT_CHARS: usize = 160;

/// What to stop of a conversation's schedule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScheduleStop {
    Job(String),
    Wakeup,
    All,
}

impl ScheduleStop {
    /// Whether this is still scheduled at `now`.
    pub(in crate::app::chat_ui) fn scheduled(&self, schedule: &Schedule, now: u64) -> bool {
        match self {
            Self::Job(id) => schedule.pending_jobs(now).any(|job| &job.id == id),
            Self::Wakeup => schedule.pending_wakeup(now).is_some(),
            Self::All => schedule.pending(now),
        }
    }

    /// The jobs and wakeup this names, as they are scheduled at `now`.
    pub(in crate::app::chat_ui) fn items(&self, schedule: &Schedule, now: u64) -> Vec<Self> {
        match self {
            Self::All => schedule
                .pending_jobs(now)
                .map(|job| Self::Job(job.id.clone()))
                .chain(schedule.pending_wakeup(now).map(|_| Self::Wakeup))
                .collect(),
            stop => stop
                .scheduled(schedule, now)
                .then(|| stop.clone())
                .into_iter()
                .collect(),
        }
    }
}

/// How long past its time a run reads as coming up rather than late: a fire
/// starts a little after its time, and the clock only shows minutes.
const ON_TIME_MS: u64 = 60_000;

/// Whether something set for `at` should have run by `now`.
fn overdue(at: u64, now: u64) -> bool {
    at.saturating_add(ON_TIME_MS) < now
}

/// A time on the reader's clock, with its day when it is not today's.
fn when(at: u64, now: u64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let local = |ms: u64| chat::local_time(i64::try_from(ms / 1000).unwrap_or(i64::MAX));
    match (local(at), local(now)) {
        (Some(time), Some(today))
            if (time.year, time.day_of_year) != (today.year, today.day_of_year) =>
        {
            format!("{} {} {}", MONTHS[time.month], time.day, time.clock())
        }
        (Some(time), _) => time.clock(),
        (None, _) => String::new(),
    }
}

/// How often a job runs, as the provider put it.
fn cadence(job: &ScheduledJob, now: u64) -> String {
    if !job.recurring {
        // A one-time job's cron says which minute it matches, which the
        // provider words as though it repeated.
        return match job.next_at {
            Some(next) => format!("Once at {}", when(next, now)),
            None => "Once".into(),
        };
    }
    if job.description.is_empty() {
        format!("Repeats ({})", job.cron)
    } else {
        job.description.clone()
    }
}

fn wakes(wakeup: &Wakeup, now: u64) -> String {
    if overdue(wakeup.at, now) {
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

/// What follows a settled transcript's "Finished 5 min ago" while the
/// provider will run the chat again by itself, so it does not read as done:
/// "runs again at 01:30". `None` with nothing pending.
pub(in crate::app::chat_ui) fn again(schedule: &Schedule, now: u64) -> Option<String> {
    if !schedule.pending(now) {
        return None;
    }
    Some(match schedule.next_run(now) {
        Some(at) if !overdue(at, now) => format!("runs again at {}", when(at, now)),
        _ => "runs again by itself".into(),
    })
}

/// The footer mark's words: the one thing scheduled and when it next runs,
/// or how many things are and when the first runs. `None` with nothing
/// pending.
pub(in crate::app::chat_ui) fn headline(schedule: &Schedule, now: u64) -> Option<String> {
    let jobs = schedule.pending_jobs(now).collect::<Vec<_>>();
    let wakeup = schedule.pending_wakeup(now);
    let count = jobs.len() + usize::from(wakeup.is_some());
    let next_at = schedule.next_run(now);
    Some(match (count, jobs.as_slice(), wakeup) {
        (0, ..) => return None,
        (1, [], Some(wakeup)) => wakes(wakeup, now),
        (1, [job], None) if !job.recurring => cadence(job, now),
        (1, [job], None) => match job.next_run(now) {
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
    let pending = schedules
        .into_iter()
        .filter(|schedule| schedule.pending(now))
        .collect::<Vec<_>>();
    let what = match pending.as_slice() {
        [] => return None,
        [one] => {
            let jobs = one.pending_jobs(now).count();
            let wakeups = usize::from(one.pending_wakeup(now).is_some());
            if jobs + wakeups == 1 {
                return headline(one, now);
            }
            let count = |n: usize, one: &str, many: &str| match n {
                0 => None,
                1 => Some(format!("1 {one}")),
                n => Some(format!("{n} {many}")),
            };
            [
                count(jobs, "job", "jobs"),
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
            .filter_map(|schedule| schedule.next_run(now))
            .min()
        {
            Some(at) => format!("{what} · {}", next(at, now)),
            None => what,
        },
    )
}

/// The next time after `now` at which what the schedule's mark says changes
/// with no word from the provider: a run comes due, something lapses, or a
/// run shown with its date becomes today's. `None` when nothing pending will.
pub(in crate::app) fn changes_at(schedule: &Schedule, now: u64) -> Option<u64> {
    let due = |at: u64| at.saturating_add(ON_TIME_MS).saturating_add(1);
    let today = schedule
        .next_run(now)
        .filter(|&at| !same_day(at, now))
        .and_then(|_| next_midnight(now));
    schedule
        .pending_jobs(now)
        .flat_map(|job| [job.next_run(now).map(due), Some(job.pending_until())])
        .chain(
            schedule
                .pending_wakeup(now)
                .into_iter()
                .flat_map(|wakeup| [Some(due(wakeup.at)), Some(wakeup.pending_until())]),
        )
        .chain([today])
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
        let runs = if job.recurring && !job.description.is_empty() {
            format!("that runs {}", lower_first(&job.description))
        } else if job.recurring {
            format!("that runs on `{}`", job.cron)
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

impl Runtime {
    /// The footer mark for what the provider will run by itself, with what
    /// is scheduled above it while open; nothing when nothing is.
    pub(super) fn schedule_control<'a>(&'a self, fit: FooterFit) -> Option<Element<'a, Message>> {
        let now = chat::now_ms().unwrap_or_default();
        let schedule = &self.snapshot.schedule;
        let headline = headline(schedule, now)?;
        let target = self.target;
        let open = self.schedule_details;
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
        .class(crate::ui_controls::control_style(open, None))
        .padding(CONTROL_PADDING)
        .on_press(action(Action::ScheduleDetails(target, !open)));
        let anchor = crate::interaction::tooltip_above(
            anchor,
            crate::interaction::RichTip::new(headline).note(
                "Claude runs this chat again by itself. Open to see or stop what's scheduled.",
            ),
        );
        Some(crate::ui_controls::popover(
            anchor,
            open.then(|| self.schedule_details(schedule, now)),
            widget::popover::Position::Top,
            self.picker_close(SCHEDULE_CONTROL, Action::ScheduleDetails(target, false)),
        ))
    }

    fn schedule_details<'a>(&'a self, schedule: &'a Schedule, now: u64) -> Element<'a, Message> {
        let target = self.target;
        // A stop asked while the turn that is to carry it out has yet to
        // end: once it ends with the work still scheduled, Stop is offered
        // again.
        let under_way = self.turn_under_way();
        let stopping = |stop: &ScheduleStop| {
            under_way
                && stop
                    .items(schedule, now)
                    .iter()
                    .all(|item| self.schedule_stops.contains(item))
        };
        let row = |title: String, lines: Vec<String>, stop: ScheduleStop| -> Element<'a, Message> {
            let mut text = vec![design::body(title).into()];
            text.extend(
                lines
                    .into_iter()
                    .filter(|line| !line.is_empty())
                    .map(|line| {
                        design::caption(line)
                            .class(cosmic::theme::Text::Custom(design::muted_text))
                            .into()
                    }),
            );
            let control: Element<'a, Message> = if stopping(&stop) {
                footer_cell(
                    design::caption("Stopping…")
                        .class(cosmic::theme::Text::Custom(design::muted_text)),
                )
            } else {
                widget::button::custom(design::caption("Stop"))
                    .class(crate::ui_controls::control_style(false, None))
                    .padding(CONTROL_PADDING)
                    .on_press(action(Action::StopScheduled(target, stop)))
                    .into()
            };
            widget::row::with_children(vec![
                widget::column::with_children(text)
                    .spacing(1)
                    .width(Length::Fill)
                    .into(),
                control,
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Start)
            .into()
        };
        // The prompt in the agent's words, quoted; an autonomous loop's
        // placeholder is said in other words, which are not quoted.
        let prompt = |prompt: &str| -> String {
            let summary = chat::schedule::prompt_summary(prompt);
            if summary != prompt.trim() {
                return summary.to_owned();
            }
            let prompt = summary.replace(['\n', '\r'], " ");
            if prompt.chars().count() > PROMPT_CHARS {
                let cut: String = prompt.chars().take(PROMPT_CHARS - 1).collect();
                format!("“{}…”", cut.trim_end())
            } else if prompt.is_empty() {
                prompt
            } else {
                format!("“{prompt}”")
            }
        };
        let mut rows: Vec<Element<'a, Message>> = Vec::new();
        for job in schedule.pending_jobs(now) {
            let mut detail = Vec::new();
            if job.recurring
                && let Some(at) = job.next_run(now)
            {
                detail.push(next(at, now));
            }
            if let Some(expires) = job.expires_at.filter(|_| job.recurring) {
                detail.push(format!("ends {}", when(expires, now)));
            }
            if job.durable {
                detail.push("saved for later sessions".into());
            }
            let mut detail = detail.join(" · ");
            if let Some(first) = detail.get(..1) {
                detail = first.to_uppercase() + &detail[1..];
            }
            rows.push(row(
                cadence(job, now),
                vec![prompt(&job.prompt), detail],
                ScheduleStop::Job(job.id.clone()),
            ));
        }
        if let Some(wakeup) = schedule.pending_wakeup(now) {
            rows.push(row(
                wakes(wakeup, now),
                vec![wakeup.reason.clone(), prompt(&wakeup.prompt)],
                ScheduleStop::Wakeup,
            ));
        }
        let several = rows.len() > 1;
        let mut content: Vec<Element<'a, Message>> = vec![
            widget::row::with_children(vec![
                design::heading("Scheduled").width(Length::Fill).into(),
                crate::ui_controls::icon_button(
                    Icon::Close,
                    crate::interaction::RichTip::new("Close").shortcut("Escape"),
                )
                .on_press(action(Action::ScheduleDetails(target, false)))
                .into(),
            ])
            .align_y(Alignment::Center)
            .into(),
            design::caption(
                "Claude starts these turns by itself while it runs. Stop asks Claude to cancel one.",
            )
            .class(cosmic::theme::Text::Custom(design::muted_text))
            .into(),
        ];
        content.push(widget::column::with_children(rows).spacing(space::S).into());
        if several && !stopping(&ScheduleStop::All) {
            content.push(
                widget::button::custom(design::caption("Stop all"))
                    .class(crate::ui_controls::control_style(false, None))
                    .padding(CONTROL_PADDING)
                    .on_press(action(Action::StopScheduled(target, ScheduleStop::All)))
                    .into(),
            );
        }
        widget::column::with_children(content)
            .spacing(space::S)
            .padding(space::XS)
            .width(design::MODEL_POPUP_WIDTH)
            .into()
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
        };
        assert_eq!(headline(&Schedule::default(), now), None);
        // Times today are only the clock; the next ten minutes may cross
        // midnight, in which case the day joins them.
        let label = headline(&one, now).unwrap();
        assert!(label.starts_with("Every 10 minutes · next "), "{label}");
        assert!(label.ends_with(&time), "{label}");
        let once = Schedule {
            jobs: vec![job("b", false, Some(next))],
            wakeup: None,
        };
        assert!(headline(&once, now).unwrap().starts_with("Once at "));
        let both = Schedule {
            jobs: vec![job("a", true, Some(next))],
            wakeup: Some(Wakeup {
                at: now + MINUTE,
                reason: "watching CI".into(),
                prompt: String::new(),
            }),
        };
        let label = headline(&both, now).unwrap();
        assert!(label.starts_with("2 scheduled · next "), "{label}");
        assert!(label.ends_with(&chat::clock_label(now + MINUTE)), "{label}");
        let wakeup = Schedule {
            jobs: Vec::new(),
            wakeup: both.wakeup.clone(),
        };
        assert!(headline(&wakeup, now).unwrap().starts_with("Wakes at "));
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
        };
        assert_eq!(headline(&expired, now), None);
        assert_eq!(stop_prompt(&expired, &ScheduleStop::All, now), None);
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
            ],
            wakeup: Some(Wakeup {
                at: now + MINUTE,
                ..Default::default()
            }),
        };
        let one = stop_prompt(&schedule, &ScheduleStop::Job("4cdd16d5".into()), now).unwrap();
        assert_eq!(
            one,
            "Stop the job that runs every 10 minutes (CronDelete 4cdd16d5), and don't schedule \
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
             every 10 minutes (CronDelete 4cdd16d5), the job that runs on `*/10 * * * *` \
             (CronDelete x) and the loop's next wakeup (ScheduleWakeup with stop: true)."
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
        };
        let label = headline(&late, now).unwrap();
        assert!(
            label.starts_with("Every 10 minutes · due since "),
            "{label}"
        );
        assert_eq!(again(&late, now).as_deref(), Some("runs again by itself"));
        let soon = Schedule {
            jobs: vec![job("a", true, Some(now + 5 * MINUTE))],
            wakeup: None,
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
        };
        let sooner = Schedule {
            jobs: Vec::new(),
            wakeup: Some(Wakeup {
                at: now + MINUTE,
                ..Default::default()
            }),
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
        let now = chat::now_ms().unwrap();
        let wakeup = Schedule {
            jobs: Vec::new(),
            wakeup: Some(Wakeup {
                at: now + MINUTE,
                ..Default::default()
            }),
        };
        let due = changes_at(&wakeup, now).unwrap();
        assert_eq!(due, now + MINUTE + ON_TIME_MS + 1);
        assert!(wakes(wakeup.wakeup.as_ref().unwrap(), due - 1).starts_with("Wakes at "));
        assert!(wakes(wakeup.wakeup.as_ref().unwrap(), due).starts_with("Wakeup due since "));
        let lapses = changes_at(&wakeup, due).unwrap();
        assert_eq!(lapses, now + MINUTE + chat::schedule::LAPSE_MS);
        assert_eq!(headline(&wakeup, lapses), None);
        assert_eq!(changes_at(&wakeup, lapses), None);
        // A recurring job changes as its run comes due, then as it expires.
        let recurring = Schedule {
            jobs: vec![job("a", true, Some(now + MINUTE))],
            wakeup: None,
        };
        assert_eq!(
            changes_at(&recurring, now),
            Some(now + MINUTE + ON_TIME_MS + 1)
        );
        assert_eq!(
            changes_at(&recurring, now + 3 * MINUTE),
            recurring.jobs[0].expires_at
        );
        // A run shown with its date is shown without it from midnight on.
        let tomorrow = Schedule {
            jobs: Vec::new(),
            wakeup: Some(Wakeup {
                at: now + 30 * 60 * MINUTE,
                ..Default::default()
            }),
        };
        let midnight = changes_at(&tomorrow, now).unwrap();
        assert!(midnight > now && midnight <= now + 24 * 60 * MINUTE);
        assert!(!same_day(midnight - MINUTE, midnight));
        assert_eq!(midnight % MINUTE, 0);
    }
}
