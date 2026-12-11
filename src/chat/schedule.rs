//! Work a provider has scheduled to run in a conversation by itself: a job
//! that repeats on a cron schedule or runs once, and a wakeup the agent set
//! for itself. A conversation with any of them pending is not finished, even
//! when no turn runs: the provider starts the next turn when one comes due.
//!
//! A native Claude chat schedules through cagents: its scheduling tools are
//! the daemon's, which keeps each conversation's jobs and wakeup, shows them
//! in the conversation, starts their turns when they come due and stops them
//! when the reader asks, without a word to the agent. The schedule belongs to
//! the conversation's lineage, so it outlives a restart of its provider.
//!
//! A provider that schedules by itself, as an older Claude chat does, is
//! read from its tool results and scheduled turns instead. When it exits,
//! that schedule clears. A new Claude provider can recover durable jobs from
//! the saved schedule of the conversation it resumes.

use serde::{Deserialize, Serialize};

/// How long past its time a one-time job or a wakeup still counts as pending.
/// A fire can start late, behind a running turn; one that never starts sends
/// nothing, so after this the conversation no longer waits for it.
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
}

/// Omits [`Schedule::paused`] for a recipient from before it.
impl Serialize for Schedule {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

/// Reads [`Schedule::paused`] as false from a source from before it.
impl<'de> Deserialize<'de> for Schedule {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::OWNED_SCHEDULES) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 1));
        }
        Self::deserialize(deserializer)
    }
}

/// A prompt the provider runs on a cron schedule.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
}

/// When a self-paced loop will next wake the agent, and why.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wakeup {
    /// Unix milliseconds the wakeup is set for.
    pub at: u64,
    /// The agent's one-line reason, such as `watching CI run`.
    pub reason: String,
    /// What the wakeup asks the agent.
    pub prompt: String,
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

impl ScheduledJob {
    /// Until when the job may still start a turn: a recurring job until it
    /// expires, a one-time job a little past its time. `u64::MAX` when
    /// neither is known.
    pub fn pending_until(&self) -> u64 {
        let lapses = (!self.recurring)
            .then_some(self.next_at)
            .flatten()
            .map(|next| next.saturating_add(LAPSE_MS));
        lapses.or(self.expires_at).unwrap_or(u64::MAX)
    }

    /// Whether the job may still start a turn at `now`.
    pub fn pending(&self, now: u64) -> bool {
        now < self.pending_until()
    }

    /// When it next runs at or after `now`, if known.
    pub fn next_run(&self, now: u64) -> Option<u64> {
        self.next_at.filter(|_| self.pending(now))
    }
}

impl Wakeup {
    pub fn pending_until(&self) -> u64 {
        self.at.saturating_add(LAPSE_MS)
    }

    pub fn pending(&self, now: u64) -> bool {
        now < self.pending_until()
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
                ..Default::default()
            }),
            paused: self.paused,
        }
    }

    /// The jobs that may still start a turn at `now`.
    pub fn pending_jobs(&self, now: u64) -> impl Iterator<Item = &ScheduledJob> {
        self.jobs.iter().filter(move |job| job.pending(now))
    }

    /// The wakeup, while it may still start a turn at `now`.
    pub fn pending_wakeup(&self, now: u64) -> Option<&Wakeup> {
        self.wakeup.as_ref().filter(|wakeup| wakeup.pending(now))
    }

    /// Whether anything may still start a turn at `now`.
    pub fn pending(&self, now: u64) -> bool {
        self.pending_jobs(now).next().is_some() || self.pending_wakeup(now).is_some()
    }

    /// Until when something may still start a turn, if anything is
    /// scheduled. Whoever keeps the provider running for it can stop waiting
    /// then.
    pub fn pending_until(&self) -> Option<u64> {
        self.jobs
            .iter()
            .map(ScheduledJob::pending_until)
            .chain(self.wakeup.as_ref().map(Wakeup::pending_until))
            .max()
    }

    /// The earliest known time anything pending at `now` runs; none while
    /// it is [paused](Self::paused).
    pub fn next_run(&self, now: u64) -> Option<u64> {
        if self.paused {
            return None;
        }
        self.pending_jobs(now)
            .filter_map(|job| job.next_run(now))
            .chain(self.pending_wakeup(now).map(|wakeup| wakeup.at))
            .min()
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
        assert!(job.pending(99 * MINUTE));
        assert!(!job.pending(100 * MINUTE));
        assert_eq!(job.next_run(5 * MINUTE), Some(10 * MINUTE));
    }

    #[test]
    fn a_one_time_job_lapses_a_while_after_its_time() {
        let job = job(false, Some(10 * MINUTE), None);
        assert!(job.pending(10 * MINUTE + LAPSE_MS - 1));
        assert!(!job.pending(10 * MINUTE + LAPSE_MS));
        // Without a time, the bound the tracker gave it.
        let unknown = ScheduledJob {
            next_at: None,
            expires_at: Some(100 * MINUTE),
            ..job
        };
        assert!(!unknown.pending(100 * MINUTE));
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
