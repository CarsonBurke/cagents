//! Work a provider has scheduled to run in a conversation by itself: a job
//! that repeats on a cron schedule or runs once, and a wakeup the agent set
//! for itself. A conversation with any of them pending is not finished, even
//! when no turn runs: the provider starts the next turn when one comes due.
//!
//! A native Claude chat schedules through cagents: its scheduling tools are
//! the daemon's, which keeps each conversation's jobs and wakeup, shows them
//! in the conversation, starts their turns when they come due and stops them
//! when the reader asks, without a word to the agent. The schedule belongs to
//! the conversation's lineage, so it outlives a restart of its provider, and
//! what comes due while the conversation can't run it waits until it can
//! (see [`Schedule::kept`]).
//!
//! A provider that schedules by itself, as an older Claude chat does, is
//! read from its tool results and scheduled turns instead. When it exits,
//! that schedule clears. A new Claude provider can recover durable jobs from
//! the saved schedule of the conversation it resumes.

use serde::{Deserialize, Serialize};

/// How long past its time a one-time job or a wakeup a provider keeps by
/// itself still counts as pending. A fire can start late, behind a running
/// turn; one that never starts sends nothing, so after this the conversation
/// no longer waits for it. What cagents keeps never lapses.
pub const LAPSE_MS: u64 = 10 * 60 * 1000;

/// What the provider will run in this conversation by itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Schedule {
    /// Jobs, in the order they were scheduled.
    pub jobs: Vec<ScheduledJob>,
    /// The single wakeup a self-paced loop has armed.
    pub wakeup: Option<Wakeup>,
    /// Whether it waits for the conversation's agent to restart: cagents
    /// keeps it, but the agent has exited, so nothing runs meanwhile. False
    /// from a source before [`crate::terminal_ipc::OWNED_SCHEDULES`].
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_owned_schedules"
    )]
    pub paused: bool,
    /// Whether cagents keeps it, so a one-time job or wakeup that comes due
    /// while the conversation can't run it waits rather than lapsing; it
    /// goes only when it runs, the reader stops it or the conversation is
    /// closed. One that comes due while the conversation is busy, or while
    /// cagents restarts its agent, runs late as soon as it can. One that
    /// comes due after the agent exited is [missed](Wakeup::missed): a
    /// person who resumes the agent finds it waiting for them to run or
    /// discard it. False for what a provider keeps by itself, and from a
    /// source before [`crate::terminal_ipc::KEPT_SCHEDULES`].
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_kept_schedules"
    )]
    pub kept: bool,
}

/// Omits [`Schedule::paused`] and [`Schedule::kept`] for a recipient from
/// before them.
impl Serialize for Schedule {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

/// Reads [`Schedule::paused`] and [`Schedule::kept`] as false from a source
/// from before them.
impl<'de> Deserialize<'de> for Schedule {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::OWNED_SCHEDULES) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 2));
        }
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::KEPT_SCHEDULES) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 1));
        }
        Self::deserialize(deserializer)
    }
}

/// A prompt the provider runs on a cron schedule.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct ScheduledJob {
    /// The provider's identifier, which deleting the job names.
    pub id: String,
    /// The five-field cron expression, in the provider's local time.
    pub cron: String,
    /// The provider's own wording of the schedule, such as `Every 10
    /// minutes`. Empty when it gave none.
    pub description: String,
    /// What the job asks the agent each time it runs.
    pub prompt: String,
    /// Whether it runs again after it runs; a one-time job is removed once
    /// it has run.
    pub recurring: bool,
    /// Whether the provider saved it to disk, where it outlives the process.
    pub durable: bool,
    /// When it runs next, in Unix milliseconds, if known.
    pub next_at: Option<u64>,
    /// When the job stops by itself, if known: when a recurring job stops
    /// repeating, or the latest a one-time job of unknown time could run.
    pub expires_at: Option<u64>,
    /// Whether this one-time job came due while its agent had exited, so it
    /// runs only when the reader asks; see [`Schedule::kept`]. False from a
    /// source before [`crate::terminal_ipc::KEPT_SCHEDULES`].
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_kept_schedules"
    )]
    pub missed: bool,
}

/// Omits [`ScheduledJob::missed`] for a recipient from before it.
impl Serialize for ScheduledJob {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

/// Reads [`ScheduledJob::missed`] as false from a source from before it.
impl<'de> Deserialize<'de> for ScheduledJob {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::KEPT_SCHEDULES) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 1));
        }
        Self::deserialize(deserializer)
    }
}

/// When a self-paced loop will next wake the agent, and why.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Wakeup {
    /// Unix milliseconds the wakeup is set for.
    pub at: u64,
    /// The agent's one-line reason, such as `watching CI run`.
    pub reason: String,
    /// What the wakeup asks the agent.
    pub prompt: String,
    /// Whether it came due while its agent had exited, so it runs only when
    /// the reader asks; see [`Schedule::kept`]. False from a source before
    /// [`crate::terminal_ipc::KEPT_SCHEDULES`].
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_kept_schedules"
    )]
    pub missed: bool,
}

/// Omits [`Wakeup::missed`] for a recipient from before it.
impl Serialize for Wakeup {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

/// Reads [`Wakeup::missed`] as false from a source from before it.
impl<'de> Deserialize<'de> for Wakeup {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::KEPT_SCHEDULES) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 1));
        }
        Self::deserialize(deserializer)
    }
}

/// What to stop of a conversation's schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stop {
    /// The job with this ID.
    Job(String),
    /// The loop's wakeup.
    Wakeup,
    /// Every job and the wakeup.
    All,
}

impl Stop {
    /// Whether this is still scheduled at `now`.
    pub fn scheduled(&self, schedule: &Schedule, now: u64) -> bool {
        match self {
            Self::Job(id) => schedule.pending_jobs(now).any(|job| &job.id == id),
            Self::Wakeup => schedule.pending_wakeup(now).is_some(),
            Self::All => schedule.pending(now),
        }
    }

    /// The jobs and wakeup this names, as they are scheduled at `now`.
    pub fn items(&self, schedule: &Schedule, now: u64) -> Vec<Self> {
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

    /// Removes what this names from `schedule`, and says whether anything
    /// was there to remove.
    pub fn apply(&self, schedule: &mut Schedule) -> bool {
        let before = schedule.jobs.len() + usize::from(schedule.wakeup.is_some());
        match self {
            Self::Job(id) => schedule.jobs.retain(|job| &job.id != id),
            Self::Wakeup => schedule.wakeup = None,
            Self::All => *schedule = Schedule::default(),
        }
        schedule.jobs.len() + usize::from(schedule.wakeup.is_some()) != before
    }
}

/// What started a turn cagents ran on schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fired {
    Job,
    Wakeup,
}

/// The first bytes of the ID of a prompt cagents ran on schedule, which tell
/// it apart from the person's own prompts wherever the provider echoes or
/// saves it.
const FIRED_MARK: [u8; 4] = *b"cAgS";

impl Fired {
    /// A new ID for the prompt of a turn this starts: a UUID of the custom
    /// version that carries [`FIRED_MARK`] and what fired, and is otherwise
    /// random.
    pub fn new_id(self) -> uuid::Uuid {
        let mut bytes = *uuid::Uuid::new_v4().as_bytes();
        bytes[..4].copy_from_slice(&FIRED_MARK);
        bytes[4] = match self {
            Self::Job => 0,
            Self::Wakeup => 1,
        };
        uuid::Builder::from_custom_bytes(bytes).into_uuid()
    }

    /// What fired the prompt whose ID is `id`, if cagents ran it on
    /// schedule.
    pub fn of_id(id: &str) -> Option<Self> {
        let id = uuid::Uuid::try_parse(id).ok()?;
        if id.get_version() != Some(uuid::Version::Custom) {
            return None;
        }
        let bytes = id.as_bytes();
        if bytes[..4] != FIRED_MARK {
            return None;
        }
        match bytes[4] {
            0 => Some(Self::Job),
            1 => Some(Self::Wakeup),
            _ => None,
        }
    }
}

/// How often a five-field cron expression runs, in words, for its common
/// shapes: `Every 10 minutes`, `Every day at 9:05 AM`, `Weekdays at 9:00
/// AM`. Any other expression is given as it is.
pub fn describe(cron: &str) -> String {
    describe_common(cron).unwrap_or_else(|| cron.trim().to_owned())
}

fn describe_common(cron: &str) -> Option<String> {
    let fields: Vec<&str> = cron.split_whitespace().collect();
    let [minute, hour, day, month, weekday] = fields.as_slice() else {
        return None;
    };
    let number = |field: &str, max: u32| field.parse::<u32>().ok().filter(|value| *value <= max);
    let step = |field: &str| {
        field
            .strip_prefix("*/")
            .and_then(|step| step.parse::<u32>().ok())
    };
    if (*day, *month) != ("*", "*") {
        return None;
    }
    let clock = |hour: u32, minute: u32| {
        let (twelve, half) = match hour {
            0 => (12, "AM"),
            1..=11 => (hour, "AM"),
            12 => (12, "PM"),
            _ => (hour - 12, "PM"),
        };
        format!("{twelve}:{minute:02} {half}")
    };
    match (*minute, *hour, *weekday) {
        ("*", "*", "*") => Some("Every minute".into()),
        (minute, "*", "*") if step(minute).is_some() => match step(minute)? {
            0 => None,
            1 => Some("Every minute".into()),
            n => Some(format!("Every {n} minutes")),
        },
        (minute, "*", "*") => Some(match number(minute, 59)? {
            0 => "Every hour".into(),
            at => format!("Every hour at :{at:02}"),
        }),
        (minute, hour, "*") if step(hour).is_some() => {
            let at = number(minute, 59)?;
            let every = match step(hour)? {
                0 => return None,
                1 => "Every hour".to_owned(),
                n => format!("Every {n} hours"),
            };
            Some(if at == 0 {
                every
            } else {
                format!("{every} at :{at:02}")
            })
        }
        (minute, hour, weekday) => {
            let at = clock(number(hour, 23)?, number(minute, 59)?);
            const DAYS: [&str; 7] = [
                "Sunday",
                "Monday",
                "Tuesday",
                "Wednesday",
                "Thursday",
                "Friday",
                "Saturday",
            ];
            match weekday {
                "*" => Some(format!("Every day at {at}")),
                "1-5" => Some(format!("Weekdays at {at}")),
                day => Some(format!(
                    "Every {} at {at}",
                    DAYS[number(day, 7)? as usize % 7]
                )),
            }
        }
    }
}

/// Prompts Claude Code resolves to its own autonomous-loop instructions.
const AUTONOMOUS_PROMPTS: [&str; 2] = ["<<autonomous-loop>>", "<<autonomous-loop-dynamic>>"];

/// Whether `prompt` is one of Claude Code's autonomous-loop placeholders,
/// which only its own scheduler expands into instructions.
pub fn autonomous(prompt: &str) -> bool {
    AUTONOMOUS_PROMPTS.contains(&prompt.trim())
}

/// What a scheduled prompt asks, as a reader would put it: an autonomous
/// loop's placeholder stands for instructions the reader never wrote.
pub fn prompt_summary(prompt: &str) -> &str {
    let prompt = prompt.trim();
    if AUTONOMOUS_PROMPTS.contains(&prompt) {
        "Continue the task on its own"
    } else {
        prompt
    }
}

/// How long past its time a run still reads as on time: a fire starts a
/// little after its time, and a clock shows only minutes.
pub const ON_TIME_MS: u64 = 60_000;

/// Whether something set for `at` should have run by `now`.
pub fn overdue(at: u64, now: u64) -> bool {
    at.saturating_add(ON_TIME_MS) < now
}

/// A time on the reader's clock, with its day when it is not today's.
pub fn when(at: u64, now: u64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let local = |ms: u64| super::local_time(i64::try_from(ms / 1000).unwrap_or(i64::MAX));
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

/// What cagents writes after a prompt it runs late, around when it was due.
const LATE_NOTE: [&str; 2] = ["(This scheduled run was due ", " ago.)"];

/// `prompt` as cagents runs it at `now`, when it was due at `due`: one that
/// runs late says, after a blank line, when it was due, such as `(This
/// scheduled run was due at 14:05, 3 hours ago.)`.
///
/// The note comes last so that `/loop`, which reads it as part of what it
/// loops on, still starts the prompt. Any other slash command, and an
/// autonomous loop's placeholder, are run as they are: the note would
/// become their arguments, or stop the placeholder from being recognized.
pub fn run_prompt(prompt: &str, due: u64, now: u64) -> String {
    let late = now.saturating_sub(due);
    if late <= ON_TIME_MS || !takes_note(prompt) {
        return prompt.to_owned();
    }
    let clock =
        super::local_time(i64::try_from(due / 1000).unwrap_or(i64::MAX)).map(|time| time.clock());
    format!("{prompt}\n\n{}", late_note(clock, late))
}

/// The note of a run `late` milliseconds late that was due at `clock` on
/// the local clock, or that gives how late alone without it.
fn late_note(clock: Option<String>, late: u64) -> String {
    let ago = ago(late);
    let [before, after] = LATE_NOTE;
    match clock {
        Some(clock) => format!("{before}at {clock}, {ago}{after}"),
        None => format!("{before}{ago}{after}"),
    }
}

/// Whether a late run of `prompt` says when it was due; see [`run_prompt`].
fn takes_note(prompt: &str) -> bool {
    let prompt = prompt.trim_start();
    match prompt.strip_prefix('/') {
        Some(command) => command
            .strip_prefix("loop")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace)),
        None => !autonomous(prompt),
    }
}

/// How long ago something `late` milliseconds past was due, in the largest
/// whole unit: `3 minutes`, `1 hour`, `2 days`.
pub(crate) fn ago(late: u64) -> String {
    const MINUTE: u64 = 60_000;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    let (count, unit) = match late {
        ..HOUR => (late / MINUTE, "minute"),
        HOUR..DAY => (late / HOUR, "hour"),
        _ => (late / DAY, "day"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural}")
}

/// `prompt`, trimmed, without any note [`run_prompt`] added to a late run,
/// which an agent scheduling the same work again may copy from the prompt it
/// was run with, perhaps more than once.
pub fn without_late_note(prompt: &str) -> &str {
    let [before, after] = LATE_NOTE;
    let mut prompt = prompt.trim();
    while let Some((rest, _)) = prompt
        .strip_suffix(after)
        .and_then(|rest| rest.rsplit_once(before))
        .filter(|(_, when)| !when.contains(['\n', '(', ')']))
    {
        prompt = rest.trim_end();
    }
    prompt
}

impl ScheduledJob {
    /// Until when the job may still start a turn: a recurring job until it
    /// expires, a one-time job until it runs if it is [`Schedule::kept`]
    /// (`kept`), else a little past its time. `u64::MAX` when none of these
    /// is known.
    pub fn pending_until(&self, kept: bool) -> u64 {
        let lapses = (!self.recurring)
            .then_some(self.next_at)
            .flatten()
            .map(|next| lapse(next, kept));
        lapses.or(self.expires_at).unwrap_or(u64::MAX)
    }

    /// Whether the job is still scheduled at `now`, though it may wait for
    /// the reader if it was [missed](Self::missed).
    pub fn pending(&self, now: u64, kept: bool) -> bool {
        now < self.pending_until(kept)
    }

    /// When it next runs by itself at or after `now`, if known: never once
    /// it was missed.
    pub fn next_run(&self, now: u64, kept: bool) -> Option<u64> {
        self.next_at
            .filter(|_| !self.missed && self.pending(now, kept))
    }
}

impl Wakeup {
    /// Until when the wakeup may still start a turn: until it runs if it is
    /// [`Schedule::kept`] (`kept`), else a little past its time.
    pub fn pending_until(&self, kept: bool) -> u64 {
        lapse(self.at, kept)
    }

    /// Whether it is still set at `now`, though it may wait for the reader
    /// if it was [missed](Self::missed).
    pub fn pending(&self, now: u64, kept: bool) -> bool {
        now < self.pending_until(kept)
    }
}

/// When something set for `at` lapses; never if cagents keeps it.
fn lapse(at: u64, kept: bool) -> u64 {
    if kept {
        u64::MAX
    } else {
        at.saturating_add(LAPSE_MS)
    }
}

impl Schedule {
    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty() && self.wakeup.is_none()
    }

    /// The schedule without what each job and wakeup asks: when and how
    /// often things run, which is all a surface that does not show the
    /// conversation says of it. Every subscriber is sent this, so it leaves
    /// out the prompts, which can be long.
    pub fn outline(&self) -> Self {
        Self {
            jobs: self
                .jobs
                .iter()
                .map(|job| ScheduledJob {
                    prompt: String::new(),
                    ..job.clone()
                })
                .collect(),
            wakeup: self.wakeup.as_ref().map(|wakeup| Wakeup {
                at: wakeup.at,
                missed: wakeup.missed,
                ..Default::default()
            }),
            paused: self.paused,
            kept: self.kept,
        }
    }

    /// The jobs that may still start a turn at `now`.
    pub fn pending_jobs(&self, now: u64) -> impl Iterator<Item = &ScheduledJob> {
        self.jobs
            .iter()
            .filter(move |job| job.pending(now, self.kept))
    }

    /// The wakeup, while it may still start a turn at `now`.
    pub fn pending_wakeup(&self, now: u64) -> Option<&Wakeup> {
        self.wakeup
            .as_ref()
            .filter(|wakeup| wakeup.pending(now, self.kept))
    }

    /// Whether anything may still start a turn at `now`.
    pub fn pending(&self, now: u64) -> bool {
        self.pending_jobs(now).next().is_some() || self.pending_wakeup(now).is_some()
    }

    /// Until when something may still start a turn by itself, if anything
    /// can. Whoever keeps the provider running for it can stop waiting then.
    /// What was [missed](Wakeup::missed) waits for the reader instead.
    pub fn pending_until(&self) -> Option<u64> {
        self.jobs
            .iter()
            .filter(|job| !job.missed)
            .map(|job| job.pending_until(self.kept))
            .chain(
                self.wakeup
                    .as_ref()
                    .filter(|wakeup| !wakeup.missed)
                    .map(|wakeup| wakeup.pending_until(self.kept)),
            )
            .max()
    }

    /// The earliest known time anything pending at `now` runs by itself;
    /// none while it is [paused](Self::paused).
    pub fn next_run(&self, now: u64) -> Option<u64> {
        if self.paused {
            return None;
        }
        self.pending_jobs(now)
            .filter_map(|job| job.next_run(now, self.kept))
            .chain(
                self.pending_wakeup(now)
                    .filter(|wakeup| !wakeup.missed)
                    .map(|wakeup| wakeup.at),
            )
            .min()
    }

    /// Whether anything waits for the reader to run or discard it because
    /// it came due while the agent had exited.
    pub fn missed(&self) -> bool {
        self.jobs.iter().any(|job| job.missed)
            || self.wakeup.as_ref().is_some_and(|wakeup| wakeup.missed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: u64 = 60_000;

    fn job(recurring: bool, next_at: Option<u64>, expires_at: Option<u64>) -> ScheduledJob {
        ScheduledJob {
            id: "a".into(),
            cron: "*/10 * * * *".into(),
            recurring,
            next_at,
            expires_at,
            ..Default::default()
        }
    }

    #[test]
    fn a_recurring_job_is_pending_until_it_expires() {
        let job = job(true, Some(10 * MINUTE), Some(100 * MINUTE));
        for kept in [false, true] {
            assert!(job.pending(99 * MINUTE, kept));
            assert!(!job.pending(100 * MINUTE, kept));
            assert_eq!(job.next_run(5 * MINUTE, kept), Some(10 * MINUTE));
        }
    }

    #[test]
    fn a_one_time_job_lapses_a_while_after_its_time() {
        let job = job(false, Some(10 * MINUTE), None);
        assert!(job.pending(10 * MINUTE + LAPSE_MS - 1, false));
        assert!(!job.pending(10 * MINUTE + LAPSE_MS, false));
        // Without a time, the bound the tracker gave it.
        let unknown = ScheduledJob {
            next_at: None,
            expires_at: Some(100 * MINUTE),
            ..job
        };
        assert!(!unknown.pending(100 * MINUTE, false));
    }

    /// What cagents keeps waits for its conversation however late it is,
    /// and the schedule waits for it.
    #[test]
    fn what_cagents_keeps_never_lapses() {
        let schedule = Schedule {
            jobs: vec![job(false, Some(10 * MINUTE), None)],
            wakeup: Some(Wakeup {
                at: 20 * MINUTE,
                ..Default::default()
            }),
            kept: true,
            ..Default::default()
        };
        let late = 1000 * MINUTE + LAPSE_MS;
        assert_eq!(schedule.pending_jobs(late).count(), 1);
        assert!(schedule.pending_wakeup(late).is_some());
        assert_eq!(schedule.next_run(late), Some(10 * MINUTE));
        assert_eq!(schedule.pending_until(), Some(u64::MAX));
        assert!(schedule.outline().kept);
        // What its provider keeps lapses as before.
        let lapsing = Schedule {
            kept: false,
            ..schedule
        };
        assert!(!lapsing.pending(late));
    }

    /// A plain prompt or `/loop` that starts late says, after what it asks,
    /// when it was due; an agent copying that note into what it schedules
    /// next drops it, however often it was copied.
    #[test]
    fn a_late_run_says_when_it_was_due() {
        let due = crate::chat::now_ms().unwrap();
        assert_eq!(
            run_prompt("/loop check CI", due, due + ON_TIME_MS),
            "/loop check CI"
        );
        let clock = crate::chat::clock_label(due);
        let late = run_prompt("/loop check CI", due, due + 5 * MINUTE);
        assert_eq!(
            late,
            format!("/loop check CI\n\n(This scheduled run was due at {clock}, 5 minutes ago.)")
        );
        assert_eq!(without_late_note(&late), "/loop check CI");
        assert!(
            run_prompt("check CI", due, due + 61 * MINUTE)
                .ends_with(&format!("due at {clock}, 1 hour ago.)"))
        );
        let days = run_prompt("check CI", due, due + 50 * 60 * MINUTE);
        assert!(days.ends_with(&format!("due at {clock}, 2 days ago.)")));
        // Copied twice, with the agent's own spacing around it.
        let copied = format!("  {}\n\n{}\n", late, &days["check CI".len()..].trim());
        assert_eq!(without_late_note(&copied), "/loop check CI");
        // Without a local clock it gives how late alone.
        let unclocked = late_note(None, 10 * MINUTE);
        assert_eq!(unclocked, "(This scheduled run was due 10 minutes ago.)");
        assert_eq!(
            without_late_note(&format!("check CI\n\n{unclocked}")),
            "check CI"
        );
        // Anything else is left as it is, but for its spacing.
        for prompt in [
            "check CI",
            "say (This scheduled run was due at noon\nand then) ago.)",
        ] {
            assert_eq!(without_late_note(&format!(" {prompt}\n")), prompt);
        }
    }

    /// Another slash command would read the note as its arguments, and an
    /// autonomous loop's placeholder would no longer be recognized.
    #[test]
    fn only_a_plain_prompt_or_loop_says_it_is_late() {
        let late = |prompt: &str| run_prompt(prompt, 0, 30 * MINUTE) != prompt;
        for prompt in ["check CI", "/loop", "/loop 5m check CI", " /loop\tcheck"] {
            assert!(late(prompt), "{prompt:?}");
        }
        for prompt in [
            "/review 12",
            "/loops",
            "/compact",
            "<<autonomous-loop>>",
            "<<autonomous-loop-dynamic>>",
        ] {
            assert!(!late(prompt), "{prompt:?}");
        }
    }

    /// What came due while its agent had exited waits for the reader: it
    /// is still scheduled, and can be stopped, but nothing waits on it to
    /// run by itself.
    #[test]
    fn what_was_missed_waits_for_the_reader() {
        let schedule = Schedule {
            jobs: vec![ScheduledJob {
                missed: true,
                ..job(false, Some(10 * MINUTE), None)
            }],
            wakeup: Some(Wakeup {
                at: 20 * MINUTE,
                missed: true,
                ..Default::default()
            }),
            kept: true,
            ..Default::default()
        };
        let now = 30 * MINUTE;
        assert!(schedule.missed());
        assert_eq!(schedule.pending_jobs(now).count(), 1);
        assert!(schedule.pending_wakeup(now).is_some());
        assert!(Stop::Wakeup.scheduled(&schedule, now));
        assert_eq!(schedule.next_run(now), None);
        assert_eq!(schedule.pending_until(), None);
        assert!(schedule.outline().wakeup.unwrap().missed);
        assert!(!Schedule::default().missed());
    }

    #[test]
    fn the_schedule_waits_for_its_latest_pending_work_and_runs_its_earliest() {
        let schedule = Schedule {
            jobs: vec![job(false, Some(30 * MINUTE), None)],
            wakeup: Some(Wakeup {
                at: 20 * MINUTE,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(schedule.next_run(0), Some(20 * MINUTE));
        assert_eq!(schedule.pending_until(), Some(30 * MINUTE + LAPSE_MS));
        assert!(schedule.pending(30 * MINUTE));
        assert!(!schedule.pending(30 * MINUTE + LAPSE_MS));
        assert_eq!(Schedule::default().pending_until(), None);
        // Nothing runs while it waits for its agent, though it is pending.
        let paused = Schedule {
            paused: true,
            ..schedule
        };
        assert_eq!(paused.next_run(0), None);
        assert!(paused.pending(0));
        assert!(paused.outline().paused);
    }

    #[test]
    fn an_outline_keeps_when_things_run_and_drops_what_they_ask() {
        let schedule = Schedule {
            jobs: vec![ScheduledJob {
                description: "Every 10 minutes".into(),
                prompt: "check CI".into(),
                ..job(true, Some(10 * MINUTE), Some(100 * MINUTE))
            }],
            wakeup: Some(Wakeup {
                at: 20 * MINUTE,
                reason: "watching CI run".into(),
                prompt: "<<autonomous-loop-dynamic>>".into(),
                missed: false,
            }),
            ..Default::default()
        };
        let outline = schedule.outline();
        assert_eq!(outline.jobs[0].prompt, "");
        assert_eq!(outline.wakeup.as_ref().unwrap().reason, "");
        assert_eq!(outline.wakeup.as_ref().unwrap().prompt, "");
        assert_eq!(
            outline.jobs[0],
            ScheduledJob {
                prompt: String::new(),
                ..schedule.jobs[0].clone()
            }
        );
        // What a row says of it is what the whole schedule says.
        assert_eq!(outline.next_run(0), schedule.next_run(0));
        assert_eq!(outline.pending_until(), schedule.pending_until());
    }

    #[test]
    fn a_stop_removes_what_it_names() {
        let mut schedule = Schedule {
            jobs: vec![job(true, Some(MINUTE), None), {
                let mut other = job(false, Some(MINUTE), None);
                other.id = "b".into();
                other
            }],
            wakeup: Some(Wakeup {
                at: MINUTE,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            Stop::All.items(&schedule, 0),
            [Stop::Job("a".into()), Stop::Job("b".into()), Stop::Wakeup]
        );
        assert!(Stop::Job("a".into()).apply(&mut schedule));
        assert!(!Stop::Job("a".into()).apply(&mut schedule));
        assert!(Stop::Wakeup.apply(&mut schedule));
        assert!(!Stop::Wakeup.apply(&mut schedule));
        assert!(Stop::All.apply(&mut schedule));
        assert!(schedule.is_empty());
    }

    #[test]
    fn a_fired_prompt_id_says_what_fired_it_and_no_other_id_does() {
        for fired in [Fired::Job, Fired::Wakeup] {
            let id = fired.new_id();
            assert_eq!(Fired::of_id(&id.to_string()), Some(fired));
            assert_ne!(id, fired.new_id());
        }
        assert_eq!(Fired::of_id(&uuid::Uuid::new_v4().to_string()), None);
        assert_eq!(Fired::of_id("not a uuid"), None);
        // Another custom UUID is not one.
        let other = uuid::Builder::from_custom_bytes([7; 16]).into_uuid();
        assert_eq!(Fired::of_id(&other.to_string()), None);
    }

    #[test]
    fn common_cron_shapes_read_in_words() {
        for (cron, words) in [
            ("* * * * *", "Every minute"),
            ("*/1 * * * *", "Every minute"),
            ("*/10 * * * *", "Every 10 minutes"),
            ("0 * * * *", "Every hour"),
            ("7 * * * *", "Every hour at :07"),
            ("0 */2 * * *", "Every 2 hours"),
            ("15 */3 * * *", "Every 3 hours at :15"),
            ("5 9 * * *", "Every day at 9:05 AM"),
            ("0 0 * * *", "Every day at 12:00 AM"),
            ("30 13 * * 1-5", "Weekdays at 1:30 PM"),
            ("0 12 * * 1", "Every Monday at 12:00 PM"),
            ("0 12 * * 7", "Every Sunday at 12:00 PM"),
            ("0 12 1 * *", "0 12 1 * *"),
            ("*/0 * * * *", "*/0 * * * *"),
            ("61 * * * *", "61 * * * *"),
            ("1,2 * * * *", "1,2 * * * *"),
        ] {
            assert_eq!(describe(cron), words, "{cron}");
        }
    }

    #[test]
    fn an_autonomous_loop_reads_as_carrying_on() {
        assert_eq!(
            prompt_summary(" <<autonomous-loop-dynamic>>"),
            "Continue the task on its own"
        );
        assert_eq!(prompt_summary("check CI"), "check CI");
    }
}
