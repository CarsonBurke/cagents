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
    format!("Wakes at {}", when(wakeup.at, now))
}

/// The footer mark's words: the one thing scheduled and when it next runs,
/// or how many things are and when the first runs. `None` with nothing
/// pending.
pub(in crate::app::chat_ui) fn headline(schedule: &Schedule, now: u64) -> Option<String> {
    let jobs = schedule.pending_jobs(now).collect::<Vec<_>>();
    let wakeup = schedule.pending_wakeup(now);
    let count = jobs.len() + usize::from(wakeup.is_some());
    let next = schedule.next_run(now).map(|next| when(next, now));
    Some(match (count, jobs.as_slice(), wakeup) {
        (0, ..) => return None,
        (1, [], Some(wakeup)) => wakes(wakeup, now),
        (1, [job], None) if !job.recurring => cadence(job, now),
        (1, [job], None) => match job.next_run(now) {
            Some(next) => format!("{} · next {}", cadence(job, now), when(next, now)),
            None => cadence(job, now),
        },
        (count, ..) => match next {
            Some(next) => format!("{count} scheduled · next {next}"),
            None => format!("{count} scheduled"),
        },
    })
}

/// What a Stop asks the agent, in words it acts on: there is no way to
/// cancel a provider's job but to ask the agent to.
pub(in crate::app::chat_ui) fn stop_prompt(
    schedule: &Schedule,
    stop: &ScheduleStop,
    now: u64,
) -> Option<String> {
    let job = |job: &ScheduledJob| {
        format!(
            "Cancel the scheduled job {} ({}) with CronDelete.",
            job.id,
            cadence(job, now).to_lowercase()
        )
    };
    const WAKEUP: &str = "End the loop: call ScheduleWakeup with stop: true.";
    let steps = match stop {
        ScheduleStop::Job(id) => vec![job(schedule.pending_jobs(now).find(|job| &job.id == id)?)],
        ScheduleStop::Wakeup => {
            schedule.pending_wakeup(now)?;
            vec![WAKEUP.to_owned()]
        }
        ScheduleStop::All => schedule
            .pending_jobs(now)
            .map(job)
            .chain(schedule.pending_wakeup(now).map(|_| WAKEUP.to_owned()))
            .collect(),
    };
    if steps.is_empty() {
        return None;
    }
    Some(format!(
        "Stop what you scheduled: {} Don't schedule it again.",
        steps.join(" ")
    ))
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
        // A stop asked of the schedule as it still is, while the turn that
        // is to carry it out has yet to end: once it ends with the work
        // still scheduled, Stop is offered again.
        let asked = self
            .schedule_stops
            .as_ref()
            .filter(|(asked, _)| asked == schedule && self.turn_under_way())
            .map(|(_, stops)| stops.as_slice())
            .unwrap_or_default();
        let stopping =
            |stop: &ScheduleStop| asked.contains(stop) || asked.contains(&ScheduleStop::All);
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
        let prompt = |prompt: &str| -> String {
            let prompt = chat::schedule::prompt_summary(prompt).replace(['\n', '\r'], " ");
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
                && let Some(next) = job.next_run(now)
            {
                detail.push(format!("Next {}", when(next, now)));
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
                job("x", true, None),
            ],
            wakeup: Some(Wakeup {
                at: now + MINUTE,
                ..Default::default()
            }),
        };
        let one = stop_prompt(&schedule, &ScheduleStop::Job("4cdd16d5".into()), now).unwrap();
        assert_eq!(
            one,
            "Stop what you scheduled: Cancel the scheduled job 4cdd16d5 (every 10 minutes) with \
             CronDelete. Don't schedule it again."
        );
        let all = stop_prompt(&schedule, &ScheduleStop::All, now).unwrap();
        assert!(all.contains("4cdd16d5") && all.contains(" x ") && all.contains("stop: true"));
        assert_eq!(
            stop_prompt(&schedule, &ScheduleStop::Job("gone".into()), now),
            None
        );
    }
}
