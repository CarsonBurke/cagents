//! Work a provider has scheduled to run in a conversation by itself: a job
//! that repeats on a cron schedule or runs once, and a wakeup the agent set
//! for itself. A conversation with any of them pending is not finished, even
//! when no turn runs: the provider starts the next turn when one comes due.
//!
//! The daemon tracks live tool results and scheduled turns. When the provider
//! exits, the live schedule clears. A new Claude provider can recover durable
//! jobs from the saved schedule of the conversation it resumes.

use serde::{Deserialize, Serialize};

/// How long past its time a one-time job or a wakeup still counts as pending.
/// A fire can start late, behind a running turn; one that never starts sends
/// nothing, so after this the conversation no longer waits for it.
pub const LAPSE_MS: u64 = 10 * 60 * 1000;

/// What the provider will run in this conversation by itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    /// Jobs, in the order they were scheduled.
    pub jobs: Vec<ScheduledJob>,
    /// The single wakeup a self-paced loop has armed.
    pub wakeup: Option<Wakeup>,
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

/// Prompts Claude Code resolves to its own autonomous-loop instructions.
const AUTONOMOUS_PROMPTS: [&str; 2] = ["<<autonomous-loop>>", "<<autonomous-loop-dynamic>>"];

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

    /// The earliest known time anything pending at `now` runs.
    pub fn next_run(&self, now: u64) -> Option<u64> {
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
        };
        assert_eq!(schedule.next_run(0), Some(20 * MINUTE));
        assert_eq!(schedule.pending_until(), Some(30 * MINUTE + LAPSE_MS));
        assert!(schedule.pending(30 * MINUTE));
        assert!(!schedule.pending(30 * MINUTE + LAPSE_MS));
        assert_eq!(Schedule::default().pending_until(), None);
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
    fn an_autonomous_loop_reads_as_carrying_on() {
        assert_eq!(
            prompt_summary(" <<autonomous-loop-dynamic>>"),
            "Continue the task on its own"
        );
        assert_eq!(prompt_summary("check CI"), "check CI");
    }
}
