//! What Claude Code will run in the conversation by itself, read from the
//! calls that schedule it and the turns it starts.
//!
//! Claude Code 2.1.325 schedules with four tools, whose structured results
//! (`tool_use_result`) say what it did:
//!
//! - `CronCreate { cron, prompt, recurring, durable? }` answers `{ id,
//!   humanSchedule, recurring, durable, nextFireAt }`. A recurring job expires
//!   seven days after it was made; a one-time job is gone once it has run.
//!   `nextFireAt` carries a fixed per-job jitter on top of the cron time.
//! - `CronDelete { id }` answers `{ id }`.
//! - `CronList {}` answers `{ jobs: [{ id, cron, humanSchedule, prompt,
//!   recurring, durable, nextFireAt }] }`, which is the whole set.
//! - `ScheduleWakeup { delaySeconds, reason, prompt }` answers `{
//!   scheduledFor, .. }`; with `stop: true` it cancels the pending wakeup.
//!
//! A due job or wakeup starts a turn with no user message on the wire: a
//! `command_lifecycle` frame in state `started` names its `wakeup_source`,
//! `schedule_wakeup` for a job and `loop_wakeup` (with `scheduled_for`) for a
//! wakeup. The transcript saves its prompt as a meta user record with
//! `turnOrigin: "scheduled"` and the same UUID as the lifecycle's command.
//!
//! The jobs live in the provider process unless saved as durable. On resume,
//! the project file can establish which durable jobs belong to this session.
//!
//! A chat launched with cagents' scheduling tools in place of these (see
//! `cagents::agent_execution::schedule`) shows the schedule the daemon keeps
//! instead, and marks the prompts it runs with [`fired_notice`].

use crate::agent::background::Task;
use crate::chat::{self, DeliveryKind, Item, ItemContent, Role, Schedule, ScheduledJob, Wakeup};
use cagents::fs_safety::{Root, open_beneath, read_bounded};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
};

pub(super) const CREATE: &str = "CronCreate";
pub(super) const DELETE: &str = "CronDelete";
pub(super) const LIST: &str = "CronList";
pub(super) const WAKEUP: &str = "ScheduleWakeup";

/// How long Claude Code keeps a recurring job before it expires by itself.
const RECURRING_LIFETIME_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// How long before a job's known time a fire may start and still be taken
/// for it: the provider's clock and the daemon's need not agree to the
/// second. A fire that starts after the job's time is taken for it however
/// late it comes.
const FIRE_SLACK_MS: u64 = 90 * 1000;
/// The most calls remembered until their results arrive.
const MAX_CALLS: usize = 32;

/// The summary of the notice that stands for a scheduled job's prompt.
pub(super) const JOB_RAN: &str = "Scheduled run";
/// The summary of the notice that stands for a loop wakeup's prompt.
pub(super) const WAKEUP_RAN: &str = "Scheduled wakeup";

/// Whether `name` is one of the tools that change the schedule.
pub(super) fn schedules(name: &str) -> bool {
    matches!(name, CREATE | DELETE | LIST | WAKEUP)
}

#[derive(Debug, Default)]
pub(super) struct Tracker {
    /// Schedule calls awaiting their result: the call ID, the tool and its
    /// input. Oldest first.
    calls: VecDeque<(String, &'static str, Value)>,
    schedule: Schedule,
    /// How far each job's times sit past its cron times, by job ID.
    jitter: HashMap<String, i64>,
    /// Whether `schedule` changed since it was last taken.
    changed: bool,
    /// The time a test replays a recording at, in place of the clock's.
    #[cfg(test)]
    pub(super) clock: Option<u64>,
}

impl Tracker {
    /// The time now, in Unix milliseconds.
    pub(super) fn now(&self) -> u64 {
        #[cfg(test)]
        if let Some(now) = self.clock {
            return now;
        }
        chat::now_ms().unwrap_or_default()
    }

    /// Loads the legacy project store used by Claude Code 2.1.325. CronList
    /// can list tasks that were made by another session in the same directory,
    /// so only a record naming this exact session establishes ownership.
    pub(super) fn restore_durable(&mut self, cwd: &Path, session: &str) {
        let now = self.now();
        for job in durable_jobs(cwd, session, now).unwrap_or_default() {
            if self.schedule.jobs.iter().any(|known| known.id == job.id) {
                continue;
            }
            self.schedule.jobs.push(job);
            self.changed = true;
        }
    }

    /// Remembers a schedule call until its result arrives.
    pub(super) fn call(&mut self, id: &str, name: &str, input: &Value) {
        let tool = match name {
            CREATE => CREATE,
            DELETE => DELETE,
            LIST => LIST,
            WAKEUP => WAKEUP,
            _ => return,
        };
        if self.calls.iter().any(|(known, ..)| known == id) {
            return;
        }
        self.calls.push_back((id.to_owned(), tool, input.clone()));
        while self.calls.len() > MAX_CALLS {
            self.calls.pop_front();
        }
    }

    /// Applies the result of the call `id`, if it is a schedule call, from
    /// its structured result or, without one, the text it `said`.
    pub(super) fn result(
        &mut self,
        id: &str,
        failed: bool,
        structured: &Value,
        said: &str,
        now: u64,
        conversation: Option<(&Path, &str)>,
    ) {
        let Some(index) = self.calls.iter().position(|(known, ..)| known == id) else {
            return;
        };
        let (_, tool, input) = self.calls.remove(index).expect("position is in range");
        if failed {
            return;
        }
        match tool {
            CREATE => self.created(&input, structured, said, now),
            DELETE => {
                let job = structured["id"].as_str().or_else(|| input["id"].as_str());
                if let Some(job) = job {
                    self.remove(job);
                }
            }
            LIST => self.listed(structured, now, conversation),
            WAKEUP => {
                if input["stop"].as_bool() == Some(true)
                    || structured["stopped"].as_bool() == Some(true)
                {
                    self.set_wakeup(None);
                } else {
                    let at = structured["scheduledFor"]
                        .as_f64()
                        .map(|at| at as u64)
                        .or_else(|| {
                            let delay = input["delaySeconds"].as_f64()?;
                            Some(now.saturating_add((delay.max(0.0) * 1000.0) as u64))
                        });
                    if let Some(at) = at {
                        self.set_wakeup(Some(Wakeup {
                            at,
                            reason: text(&input["reason"]),
                            prompt: text(&input["prompt"]),
                            missed: false,
                        }));
                    }
                }
            }
            _ => {}
        }
        self.prune(now);
    }

    fn created(&mut self, input: &Value, structured: &Value, result: &str, now: u64) {
        let Some(id) = structured["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .or_else(|| created_id(result))
        else {
            return;
        };
        let recurring = structured["recurring"]
            .as_bool()
            .or_else(|| input["recurring"].as_bool())
            .unwrap_or(true);
        let cron = text(&input["cron"]);
        let next_at = millis(&structured["nextFireAt"]);
        // The time Claude Code gave is a cron time plus the job's jitter, so
        // the cron time at or before it is the base.
        if recurring
            && let Some(next) = next_at
            && let Some(base) = previous_cron_time(&cron, next)
        {
            self.jitter.insert(id.to_owned(), next as i64 - base as i64);
        }
        let job = ScheduledJob {
            id: id.to_owned(),
            cron,
            description: text(&structured["humanSchedule"]),
            prompt: text(&input["prompt"]),
            recurring,
            durable: structured["durable"]
                .as_bool()
                .or_else(|| input["durable"].as_bool())
                .unwrap_or(false),
            next_at,
            expires_at: (recurring || next_at.is_none())
                .then(|| now.saturating_add(RECURRING_LIFETIME_MS)),
            missed: false,
        };
        self.schedule.jobs.retain(|known| known.id != job.id);
        self.schedule.jobs.push(job);
        self.changed = true;
    }

    /// Takes a full listing as the set of jobs, keeping what only their
    /// creation said: when a recurring job expires. A job never seen created
    /// expires no later than a lifetime from now.
    fn listed(&mut self, structured: &Value, now: u64, conversation: Option<(&Path, &str)>) {
        let Some(listed) = structured["jobs"].as_array() else {
            return;
        };
        // CronList on Claude 2.1.325 can see another conversation's durable
        // jobs in this project. Its result can even omit the durable flag.
        let foreign = conversation
            .filter(|_| !listed.is_empty())
            .map_or_else(HashSet::new, |(cwd, session)| foreign_jobs(cwd, session));
        let jobs = listed
            .iter()
            .filter_map(|job| {
                let id = job["id"].as_str().filter(|id| !id.is_empty())?;
                if foreign.contains(id) && job["durable"] != false {
                    return None;
                }
                let known = self.schedule.jobs.iter().find(|known| known.id == id);
                let recurring = job["recurring"].as_bool().unwrap_or(true);
                let cron = text(&job["cron"]);
                let next_at = millis(&job["nextFireAt"]);
                // The listed time is a cron time plus the job's jitter, so
                // the cron time at or before it is the base.
                if let Some(next) = next_at
                    && !self.jitter.contains_key(id)
                    && let Some(base) = previous_cron_time(&cron, next)
                {
                    self.jitter.insert(id.to_owned(), next as i64 - base as i64);
                }
                Some(ScheduledJob {
                    id: id.to_owned(),
                    cron,
                    description: text(&job["humanSchedule"]),
                    prompt: text(&job["prompt"]),
                    recurring,
                    durable: job["durable"]
                        .as_bool()
                        .unwrap_or_else(|| known.is_some_and(|known| known.durable)),
                    expires_at: known.and_then(|known| known.expires_at).or_else(|| {
                        (recurring || next_at.is_none())
                            .then(|| now.saturating_add(RECURRING_LIFETIME_MS))
                    }),
                    missed: false,
                    next_at,
                })
            })
            .collect::<Vec<_>>();
        self.jitter
            .retain(|id, _| jobs.iter().any(|job| &job.id == id));
        if jobs != self.schedule.jobs {
            self.schedule.jobs = jobs;
            self.changed = true;
        }
    }

    /// Notes that Claude Code started a turn of its own as `frame`, a
    /// `command_lifecycle` frame, says, and returns the notice that marks it
    /// in the transcript: a scheduled prompt is not the person's message.
    pub(super) fn fired(&mut self, frame: &Value, now: u64) -> Option<Item> {
        if frame["state"].as_str() != Some("started") {
            return None;
        }
        let command = frame["command_uuid"].as_str()?;
        let (summary, body) = match frame["wakeup_source"].as_str()? {
            "loop_wakeup" => {
                let scheduled_for = millis(&frame["scheduled_for"]);
                // A turn may have armed a newer wakeup while this fire
                // waited; that one is still pending.
                let fired = self
                    .schedule
                    .wakeup
                    .as_ref()
                    .is_some_and(|wakeup| scheduled_for.is_none_or(|at| at == wakeup.at));
                let body = if fired {
                    let wakeup = self.schedule.wakeup.take().expect("checked above");
                    self.changed = true;
                    wakeup.prompt
                } else {
                    String::new()
                };
                (WAKEUP_RAN, body)
            }
            _ => (JOB_RAN, self.job_fired(now).unwrap_or_default()),
        };
        self.prune(now);
        Some(notice(command, summary, body))
    }

    /// Takes the job due soonest at `now` as the one that fired: a one-time
    /// job is gone, and a recurring one moves to its next time. Returns its
    /// prompt.
    fn job_fired(&mut self, now: u64) -> Option<String> {
        let index = self
            .schedule
            .jobs
            .iter()
            .enumerate()
            .filter(|(_, job)| {
                job.next_at
                    .is_some_and(|next| next <= now.saturating_add(FIRE_SLACK_MS))
            })
            .min_by_key(|(_, job)| job.next_at)
            .map(|(index, _)| index)?;
        self.changed = true;
        let job = &mut self.schedule.jobs[index];
        let prompt = job.prompt.clone();
        if !job.recurring {
            let id = self.schedule.jobs.remove(index).id;
            self.jitter.remove(&id);
            return Some(prompt);
        }
        let jitter = self.jitter.get(&job.id).copied().unwrap_or(0);
        let mut next = job.next_at;
        // Later fires of the same job come at its later cron times, with the
        // same jitter; skip any a busy provider let pass.
        for _ in 0..1024 {
            let Some(current) = next else { break };
            let base = (current as i64 - jitter).max(0) as u64;
            next = next_after(&job.cron, base).map(|base| (base as i64 + jitter).max(0) as u64);
            if next.is_none_or(|next| next > now) {
                break;
            }
        }
        job.next_at = next;
        Some(prompt)
    }

    /// The process that kept this schedule ends at `now`. Returns what it
    /// had yet to run.
    pub(super) fn process_ended(&mut self, now: u64) -> Schedule {
        self.prune(now);
        self.calls.clear();
        self.jitter.clear();
        let ended = std::mem::take(&mut self.schedule);
        self.changed |= !ended.jobs.is_empty() || ended.wakeup.is_some();
        ended
    }

    /// The schedule, if it changed since it was last taken.
    pub(super) fn take_change(&mut self) -> Option<Schedule> {
        std::mem::take(&mut self.changed).then(|| self.schedule.clone())
    }

    fn remove(&mut self, id: &str) {
        let before = self.schedule.jobs.len();
        self.schedule.jobs.retain(|job| job.id != id);
        self.jitter.remove(id);
        self.changed |= self.schedule.jobs.len() != before;
    }

    fn set_wakeup(&mut self, wakeup: Option<Wakeup>) {
        if self.schedule.wakeup != wakeup {
            self.schedule.wakeup = wakeup;
            self.changed = true;
        }
    }

    /// Drops what can no longer start a turn: what the provider keeps by
    /// itself lapses.
    fn prune(&mut self, now: u64) {
        let before = self.schedule.clone();
        self.schedule.jobs.retain(|job| job.pending(now, false));
        if self
            .schedule
            .wakeup
            .as_ref()
            .is_some_and(|wakeup| !wakeup.pending(now, false))
        {
            self.schedule.wakeup = None;
        }
        if self.schedule != before {
            let jobs = &self.schedule.jobs;
            self.jitter
                .retain(|id, _| jobs.iter().any(|job| &job.id == id));
            self.changed = true;
        }
    }
}

/// Each prompt of `schedule` the jobs `wanted` names and its wakeup run, with
/// when, in a line.
pub(super) fn described(
    schedule: &Schedule,
    now: u64,
    wanted: impl Fn(&ScheduledJob) -> bool,
) -> Vec<String> {
    let line = |when: String, prompt: &str| {
        let prompt = Task::new(None, prompt, false).label;
        match (when.is_empty(), prompt.is_empty()) {
            (false, false) => format!("{when}: {prompt}"),
            (true, false) => prompt,
            (false, true) => when,
            (true, true) => "A prompt".into(),
        }
    };
    let at = |at: u64| chat::schedule::when(at, now);
    schedule
        .jobs
        .iter()
        .filter(|job| wanted(job))
        .map(|job| {
            let when = if !job.description.is_empty() {
                job.description.clone()
            } else if job.recurring {
                cagents::automations::schedule::cadence(&job.cron)
                    .unwrap_or_else(|| job.cron.trim().to_owned())
            } else {
                job.next_at.map(at).unwrap_or_default()
            };
            line(when, &job.prompt)
        })
        .chain(schedule.wakeup.iter().map(|wakeup| {
            let what = if wakeup.reason.is_empty() {
                &wakeup.prompt
            } else {
                &wakeup.reason
            };
            line(at(wakeup.at), what)
        }))
        .collect()
}

fn durable_tasks(cwd: &Path) -> Option<Vec<Value>> {
    #[derive(Deserialize)]
    struct Store {
        tasks: Vec<Value>,
    }

    // Claude limits the number of jobs. Cap the bytes as the project owns
    // this path and a replacement may be larger or a special file.
    const MAX_BYTES: u64 = 1024 * 1024;
    if !cwd.is_absolute() {
        return None;
    }
    let root = Root::open(cwd).ok()?;
    let mut file = open_beneath(&root, Path::new(".claude/scheduled_tasks.json")).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let bytes = read_bounded(&mut file, MAX_BYTES).ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    Some(serde_json::from_slice::<Store>(&bytes).ok()?.tasks)
}

fn saved_owner(task: &Value) -> Option<(&Path, &str)> {
    let project = Path::new(task["createdInProject"].as_str()?);
    let session = task["createdBySessionId"].as_str()?;
    (project.is_absolute() && uuid::Uuid::parse_str(session).is_ok()).then_some((project, session))
}

fn saved_id(task: &Value) -> Option<&str> {
    let id = task["id"].as_str()?;
    (id.len() == 8 && id.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(id)
}

fn foreign_jobs(cwd: &Path, session: &str) -> HashSet<String> {
    durable_tasks(cwd)
        .unwrap_or_default()
        .iter()
        .filter_map(|task| {
            if saved_owner(task)? == (cwd, session) {
                return None;
            }
            saved_id(task).map(str::to_owned)
        })
        .collect()
}

fn durable_jobs(cwd: &Path, session: &str, now: u64) -> Option<Vec<ScheduledJob>> {
    let jobs = durable_tasks(cwd)?
        .iter()
        .filter_map(|task| {
            if saved_owner(task)? != (cwd, session) {
                return None;
            }
            let id = saved_id(task)?;
            let created = task["createdAt"]
                .as_u64()
                .filter(|created| *created <= now)?;
            let cron = task["cron"].as_str()?;
            let recurring = task["recurring"].as_bool().unwrap_or(false);
            let first = next_after(cron, created)?;
            let (next_at, expires_at) = if recurring {
                // The file carries no jitter or nextFireAt. CronList can
                // supply the exact next run once the provider reports it.
                (None, created.saturating_add(RECURRING_LIFETIME_MS))
            } else {
                // A one-shot is only due once. An elapsed cron time from
                // before this process started is not pending on resume.
                (Some(first), first)
            };
            (expires_at > now).then(|| ScheduledJob {
                id: id.into(),
                cron: cron.into(),
                description: String::new(),
                prompt: text(&task["prompt"]),
                recurring,
                durable: true,
                next_at,
                expires_at: recurring.then_some(expires_at),
                missed: false,
            })
        })
        .collect();
    Some(jobs)
}

/// The notice that stands in the transcript for a prompt Claude Code ran on
/// schedule, under the ID of its record: `{uuid}:0`, as a delivery read from
/// the transcript is. It opens the run's turn as the person's message would,
/// and as the saved record does when the chat is reopened.
pub(super) fn notice(record: &str, summary: &str, prompt: String) -> Item {
    Item {
        id: format!("{record}:0"),
        role: Role::User,
        content: ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: summary.into(),
            body: chat::schedule::prompt_summary(&prompt).to_owned(),
        },
        started_at: None,
        at: None,
    }
}

/// Whether `frame` is the prompt of a run the transcript saved as started on
/// schedule, naming what woke it.
pub(super) fn recorded_run(frame: &Value) -> bool {
    frame["turnOrigin"].as_str() == Some("scheduled") && frame["wakeupSource"].is_string()
}

/// The notice for a prompt the transcript saved as run on schedule, if
/// `frame` is one. Only a record that names what woke it has one, as only a
/// run whose `command_lifecycle` names it does live; Claude Code also saves
/// other prompts of its own as `scheduled`.
pub(super) fn recorded_notice(frame: &Value, prompt: Option<String>) -> Option<ItemContent> {
    if !recorded_run(frame) {
        return None;
    }
    let summary = match frame["wakeupSource"].as_str()? {
        "loop_wakeup" => WAKEUP_RAN,
        _ => JOB_RAN,
    };
    let prompt = prompt.unwrap_or_default();
    Some(ItemContent::Delivery {
        kind: DeliveryKind::Notice,
        from: String::new(),
        sender: String::new(),
        summary: summary.into(),
        body: chat::schedule::prompt_summary(&prompt).to_owned(),
    })
}

/// The notice for a prompt cagents ran on schedule, if `frame` is one: live,
/// echoed or saved, its ID says so and what fired it.
pub(super) fn fired_notice(frame: &Value, prompt: Option<String>) -> Option<ItemContent> {
    let summary = match chat::schedule::Fired::of_id(frame["uuid"].as_str()?)? {
        chat::schedule::Fired::Job => JOB_RAN,
        chat::schedule::Fired::Wakeup => WAKEUP_RAN,
    };
    let prompt = prompt.unwrap_or_default();
    Some(ItemContent::Delivery {
        kind: DeliveryKind::Notice,
        from: String::new(),
        sender: String::new(),
        summary: summary.into(),
        body: chat::schedule::prompt_summary(&prompt).to_owned(),
    })
}

/// The job ID a `CronCreate` result's text names, as in `Scheduled recurring
/// job 4cdd16d5 (Every 10 minutes)` or `Scheduled one-shot task 6b88664b`.
fn created_id(result: &str) -> Option<&str> {
    let rest = result.trim_start().strip_prefix("Scheduled ")?;
    let (_, rest) = rest
        .split_once(" job ")
        .or_else(|| rest.split_once(" task "))?;
    let id = rest.split_whitespace().next()?;
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric())).then_some(id)
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().trim().to_owned()
}

/// Unix milliseconds Claude Code may write with a fraction.
fn millis(value: &Value) -> Option<u64> {
    value
        .as_f64()
        .filter(|at| at.is_finite() && *at >= 0.0)
        .map(|at| at as u64)
}

fn parse(cron: &str) -> Option<croner::Cron> {
    croner::parser::CronParser::builder()
        .seconds(croner::parser::Seconds::Disallowed)
        .build()
        .parse(cron)
        .ok()
}

/// The first time strictly after `after_ms` that `cron` names, read in local
/// time as Claude Code reads it.
fn next_after(cron: &str, after_ms: u64) -> Option<u64> {
    occurrence(cron, after_ms, |cron, at| {
        cron.find_next_occurrence(at, false)
    })
}

/// The last time at or before `at_ms` that `cron` names.
fn previous_cron_time(cron: &str, at_ms: u64) -> Option<u64> {
    occurrence(cron, at_ms, |cron, at| {
        cron.find_previous_occurrence(at, true)
    })
}

fn occurrence(
    cron: &str,
    from_ms: u64,
    find: impl FnOnce(&croner::Cron, &jiff::Zoned) -> Result<jiff::Zoned, croner::errors::CronError>,
) -> Option<u64> {
    let cron = parse(cron)?;
    let from = jiff::Timestamp::from_millisecond(i64::try_from(from_ms).ok()?)
        .ok()?
        .to_zoned(jiff::tz::TimeZone::system());
    u64::try_from(find(&cron, &from).ok()?.timestamp().as_millisecond()).ok()
}

#[cfg(test)]
mod tests;
