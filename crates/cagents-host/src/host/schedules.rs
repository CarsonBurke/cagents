//! The schedules cagents keeps for native Claude chats: the jobs and wakeup
//! each conversation's agent set with cagents' scheduling tools (see
//! `cagents::agent_execution::schedule`), kept by lineage so they outlive a
//! restart of the provider.
//!
//! The service shows each live conversation its schedule, starts a turn with
//! a job's or wakeup's prompt once it is due and the conversation is idle,
//! and stops whatever the reader asks at once, whatever the agent is doing.
//! A recurring job that comes due while its conversation is busy runs once
//! when it settles; one due while no session of its lineage runs moves on to
//! its next time. A one-time job or wakeup that cannot run within
//! [`chat::schedule::LAPSE_MS`] of its time is dropped, as the conversation
//! shows it.

mod store;

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, Weak},
    thread::JoinHandle,
    time::Duration,
};

use self::store::Store;
use super::{
    agent_execution,
    permission_review::Wake,
    state::{HostLock, SharedHost},
};
use crate::{
    agent_execution::{
        Authority, Lineage,
        schedule::{
            MAX_JOBS, MAX_PROMPT_BYTES, MAX_REASON_BYTES, Outcome, RECURRING_LIFETIME_MS, Request,
            WAKEUP_SECONDS,
        },
    },
    chat::{self, Schedule, ScheduledJob, Wakeup, schedule::Stop},
    model::TerminalId,
};

const FILE_NAME: &str = "schedules.sqlite3";
/// How often it looks again with nothing due, in case a wake was missed.
const IDLE_RECHECK: Duration = Duration::from_secs(60);
/// How often it looks again while something due waits for its conversation,
/// which wakes it as soon as it settles.
const WAITING_RECHECK: Duration = Duration::from_secs(15);
/// How long a conversation that refused a scheduled run or its schedule is
/// left before it is asked again.
const REFUSAL_BACKOFF_MS: u64 = 5_000;
/// The longest cron expression kept; a real one is far shorter.
const MAX_CRON_BYTES: usize = 256;

/// Why a session may not schedule through cagents.
const NOT_NATIVE: &str =
    "Scheduling through cagents works only in a live native Claude chat that cagents started.";

pub(super) fn start(host: &SharedHost) -> Result<Scheduler, String> {
    let directories =
        crate::instance::project_dirs().ok_or("The application data directory is unavailable")?;
    let store = Store::open(&directories.data_dir().join(FILE_NAME))?;
    let schedules = store.load()?;
    let handle = Handle(Arc::new(Inner {
        host: Arc::downgrade(host),
        work: Mutex::new(Work {
            store,
            schedules,
            shown: HashMap::new(),
            refused: HashMap::new(),
            lineages: HashMap::new(),
            held: HashMap::new(),
        }),
        wake: Wake::default(),
    }));
    let owner = handle.clone();
    let thread = std::thread::Builder::new()
        .name("schedules".into())
        .spawn(move || owner.run())
        .map_err(|error| error.to_string())?;
    host.lock().unwrap_or_else(|p| p.into_inner()).schedules = Some(handle.clone());
    Ok(Scheduler {
        handle,
        thread: Some(thread),
    })
}

/// Owns the service's thread; dropping it stops the thread.
pub(super) struct Scheduler {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        if let Some(host) = self.handle.0.host.upgrade() {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state
                .schedules
                .as_ref()
                .is_some_and(|handle| Arc::ptr_eq(&handle.0, &self.handle.0))
            {
                state.schedules = None;
            }
        }
        self.handle.0.wake.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Clone)]
pub(in crate::host) struct Handle(Arc<Inner>);

struct Inner {
    host: Weak<HostLock>,
    work: Mutex<Work>,
    wake: Wake,
}

struct Work {
    store: Store,
    /// Each lineage's schedule; none is empty.
    schedules: BTreeMap<Lineage, Schedule>,
    /// What each live conversation was last shown, by the actor it was shown
    /// to: a new actor is shown its schedule again.
    shown: HashMap<TerminalId, (chat::runtime::Handle, Schedule)>,
    /// Conversations that refused a run or their schedule, until when they
    /// are left.
    refused: HashMap<TerminalId, u64>,
    /// Each live session's lineage, which never changes once it runs.
    lineages: HashMap<TerminalId, Lineage>,
    /// What the reader stopped while its conversation's turn ran, which that
    /// turn may not schedule again: a loop the reader stops mid-turn would
    /// otherwise set its next wakeup as the turn ends.
    held: HashMap<Lineage, Held>,
}

/// What a turn may not schedule again; see [`Work::held`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Held {
    wakeup: bool,
    jobs: bool,
}

impl Held {
    const STOPPED: &str = "The user stopped what this conversation had scheduled. Don't schedule it \
                           again unless they ask you to.";

    fn of(stop: &Stop) -> Self {
        match stop {
            Stop::Job(_) => Self::default(),
            Stop::Wakeup => Self {
                wakeup: true,
                jobs: false,
            },
            Stop::All => Self {
                wakeup: true,
                jobs: true,
            },
        }
    }

    fn refuses(&self, request: &Request) -> bool {
        match request {
            Request::Wakeup { .. } => self.wakeup,
            Request::Create { .. } => self.jobs,
            Request::Delete { .. } | Request::List | Request::StopWakeup => false,
        }
    }
}

/// A conversation that shows a schedule cagents keeps, and runs it while
/// its provider does.
struct Live {
    id: TerminalId,
    handle: chat::runtime::Handle,
    lineage: Lineage,
    running: bool,
}

/// A run that came due, to start in its conversation.
struct Due {
    lineage: Lineage,
    chat: usize,
    item: Item,
    prompt: String,
}

impl Handle {
    /// Tells the service a conversation started, settled or changed.
    pub(super) fn wake(&self) {
        self.0.wake.notify();
    }

    fn work(&self) -> std::sync::MutexGuard<'_, Work> {
        self.0.work.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn run(&self) {
        loop {
            let Some(observed) = self.0.wake.generation() else {
                return;
            };
            let Some(host) = self.0.host.upgrade() else {
                return;
            };
            let next = match self.tick(&host) {
                Ok(next) => next,
                Err(error) => {
                    tracing::warn!(%error, "scheduled runs could not be checked");
                    WAITING_RECHECK
                }
            };
            drop(host);
            if !self.0.wake.wait(observed, Some(next)) {
                return;
            }
        }
    }

    /// The conversations that schedule through cagents, including those
    /// whose provider has exited, which still show their schedule.
    fn live(&self, host: &SharedHost) -> Result<Vec<Live>, String> {
        let chats: Vec<(TerminalId, chat::runtime::Handle)> = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            state
                .chats
                .iter()
                .filter(|(_, record)| record.handle.stops_schedule())
                .map(|(id, record)| (*id, record.handle.clone()))
                .collect()
        };
        let unknown: Vec<TerminalId> = {
            let work = self.work();
            chats
                .iter()
                .map(|(id, _)| *id)
                .filter(|id| !work.lineages.contains_key(id))
                .collect()
        };
        let found = if unknown.is_empty() {
            BTreeMap::new()
        } else {
            agent_execution::registry(host)?
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .session_lineages(unknown)?
        };
        let mut work = self.work();
        work.lineages.extend(found);
        let live: Vec<Live> = chats
            .into_iter()
            .filter_map(|(id, handle)| {
                Some(Live {
                    id,
                    lineage: *work.lineages.get(&id)?,
                    running: !handle.is_completed(),
                    handle,
                })
            })
            .collect();
        work.lineages
            .retain(|id, _| live.iter().any(|chat| chat.id == *id));
        Ok(live)
    }

    /// Drops what lapsed, runs what is due, and shows each live conversation
    /// its schedule. Returns how long to wait before looking again.
    ///
    /// Actors are sent commands without the service's lock, which a Stop and
    /// an agent's tool call take: one slow actor holds up neither.
    fn tick(&self, host: &SharedHost) -> Result<Duration, String> {
        let live = self.live(host)?;
        let now = chat::now_ms().ok_or("The system clock is outside the supported range")?;
        let due = self.settle(&live, now);
        for due in due {
            let chat = &live[due.chat];
            let fired = fire(host, chat, &due);
            let mut work = self.work();
            match fired {
                Fired::Ran => {
                    // What the reader stopped meanwhile stays stopped.
                    if let Some(mut schedule) = work.schedules.get(&due.lineage).cloned() {
                        ran(&mut schedule, &due.item, now);
                        work.save(due.lineage, schedule);
                    }
                }
                Fired::Waits => {}
                Fired::Refused(error) => {
                    tracing::debug!(chat = %chat.id, %error, "a conversation refused a scheduled run");
                    work.refused.insert(chat.id, now + REFUSAL_BACKOFF_MS);
                }
            }
        }
        self.show(&live, now);
        let work = self.work();
        let mut next = IDLE_RECHECK;
        for schedule in work.schedules.values() {
            let at = schedule
                .jobs
                .iter()
                .filter_map(|job| job.next_at)
                .chain(schedule.wakeup.as_ref().map(|wakeup| wakeup.at))
                .min();
            if let Some(at) = at {
                let wait = if at <= now {
                    WAITING_RECHECK
                } else {
                    Duration::from_millis(at - now)
                };
                next = next.min(wait);
            }
        }
        if !work.refused.is_empty() {
            next = next.min(Duration::from_millis(REFUSAL_BACKOFF_MS));
        }
        Ok(next)
    }

    /// Drops what lapsed and moves on what came due with no session to run
    /// it, and returns what is due in a running conversation, one run a
    /// lineage.
    fn settle(&self, live: &[Live], now: u64) -> Vec<Due> {
        let mut work = self.work();
        let work = &mut *work;
        work.refused.retain(|_, until| *until > now);
        work.shown
            .retain(|id, _| live.iter().any(|chat| chat.id == *id));
        // A turn that has ended may schedule again.
        work.held.retain(|lineage, _| {
            live.iter()
                .any(|chat| chat.running && chat.lineage == *lineage && !chat.handle.is_idle())
        });
        let mut runs = Vec::new();
        let lineages: Vec<Lineage> = work.schedules.keys().copied().collect();
        for lineage in lineages {
            let mut schedule = work.schedules[&lineage].clone();
            prune(&mut schedule, now);
            match live
                .iter()
                .position(|chat| chat.running && chat.lineage == lineage)
            {
                Some(index) if !work.refused.contains_key(&live[index].id) => {
                    if let Some(item) = due(&schedule, now) {
                        let prompt = item.prompt(&schedule).unwrap_or_default().to_owned();
                        runs.push(Due {
                            lineage,
                            chat: index,
                            item,
                            prompt,
                        });
                    }
                }
                Some(_) => {}
                // Nothing runs while no session does; a recurring job
                // carries on from its next time.
                None => roll_forward(&mut schedule, now),
            }
            work.save(lineage, schedule);
        }
        runs
    }

    /// Shows each live conversation its schedule where it was not yet shown
    /// it.
    fn show(&self, live: &[Live], now: u64) {
        let pending: Vec<(usize, Schedule)> = {
            let work = self.work();
            live.iter()
                .enumerate()
                .filter(|(_, chat)| !work.refused.contains_key(&chat.id))
                .filter_map(|(index, chat)| {
                    let desired = work
                        .schedules
                        .get(&chat.lineage)
                        .cloned()
                        .unwrap_or_default();
                    let shown = work
                        .shown
                        .get(&chat.id)
                        .filter(|(handle, _)| handle.same_actor(&chat.handle))
                        .map(|(_, shown)| shown);
                    (shown.unwrap_or(&Schedule::default()) != &desired).then_some((index, desired))
                })
                .collect()
        };
        for (index, desired) in pending {
            let chat = &live[index];
            // An exited conversation takes no commands; its actor shows the
            // schedule directly.
            let shown = (!chat.running && chat.handle.show_settled_schedule(desired.clone()))
                || chat
                    .handle
                    .try_command(chat::Command::ShowSchedule(desired.clone()))
                    .inspect_err(|error| {
                        tracing::debug!(chat = %chat.id, ?error, "a conversation refused its schedule");
                    })
                    .is_ok();
            let mut work = self.work();
            if shown {
                work.shown.insert(chat.id, (chat.handle.clone(), desired));
            } else {
                work.refused.insert(chat.id, now + REFUSAL_BACKOFF_MS);
            }
        }
    }

    /// Carries out a scheduling tool's call for `lineage`.
    fn carry_out(&self, lineage: Lineage, request: Request) -> Result<Outcome, String> {
        let now = chat::now_ms().ok_or("The system clock is outside the supported range")?;
        let mut work = self.work();
        if work
            .held
            .get(&lineage)
            .is_some_and(|held| held.refuses(&request))
        {
            return Err(Held::STOPPED.into());
        }
        let mut schedule = work.schedules.get(&lineage).cloned().unwrap_or_default();
        prune(&mut schedule, now);
        let outcome = apply(&mut schedule, request, now)?;
        work.save(lineage, schedule);
        drop(work);
        self.wake();
        Ok(outcome)
    }

    /// Stops what `stop` names of `lineage`'s schedule. While a turn runs
    /// (`busy`), it may not schedule again what was stopped.
    fn stop(&self, lineage: Lineage, stop: &Stop, busy: bool) {
        let mut work = self.work();
        if let Some(mut schedule) = work.schedules.get(&lineage).cloned()
            && stop.apply(&mut schedule)
        {
            work.save(lineage, schedule);
        }
        let held = Held::of(stop);
        if busy && held != Held::default() {
            let kept = work.held.entry(lineage).or_default();
            kept.wakeup |= held.wakeup;
            kept.jobs |= held.jobs;
        }
        drop(work);
        self.wake();
    }
}

impl Work {
    /// Keeps `schedule` as `lineage`'s and saves it if it changed. One that
    /// cannot be saved is still kept, so a run never starts twice; it is
    /// saved with the next change.
    fn save(&mut self, lineage: Lineage, schedule: Schedule) {
        let empty = Schedule::default();
        if self.schedules.get(&lineage).unwrap_or(&empty) == &schedule {
            return;
        }
        let saved = if schedule.is_empty() {
            self.schedules.remove(&lineage);
            self.store.remove(lineage)
        } else {
            let saved = self.store.save(lineage, &schedule);
            self.schedules.insert(lineage, schedule);
            saved
        };
        if let Err(error) = saved {
            tracing::warn!(%lineage, %error, "a schedule could not be saved");
        }
    }
}

/// Carries out a scheduling tool's call for the session `authority` names.
pub(super) fn request(
    host: &SharedHost,
    authority: &Authority,
    request: Request,
) -> Result<Outcome, String> {
    let (_, session) =
        agent_execution::checked_caller(host, authority).map_err(|error| error.to_string())?;
    let chat = session.ok_or(NOT_NATIVE)?;
    let service = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let owned = state
            .chats
            .get(&chat)
            .is_some_and(|record| !record.handle.is_completed() && record.handle.stops_schedule());
        if !owned {
            return Err(NOT_NATIVE.into());
        }
        state
            .schedules
            .clone()
            .ok_or("Scheduling is unavailable while cagents starts or stops.")?
    };
    service.carry_out(lineage(host, chat)?, request)
}

/// Stops what the reader chose of `chat`'s schedule.
pub(super) fn stop(host: &SharedHost, chat: TerminalId, stop: &Stop) -> Result<(), String> {
    let (service, busy) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let busy = state
            .chats
            .get(&chat)
            .is_some_and(|record| !record.handle.is_completed() && !record.handle.is_idle());
        let service = state
            .schedules
            .clone()
            .ok_or("Scheduled runs can't be stopped while cagents starts or stops.")?;
        (service, busy)
    };
    service.stop(lineage(host, chat)?, stop, busy);
    Ok(())
}

fn lineage(host: &SharedHost, chat: TerminalId) -> Result<Lineage, String> {
    Ok(agent_execution::registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .session_lineage(chat)?
        .unwrap_or(Lineage(chat)))
}

/// A job or the wakeup of a schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
    Job(String),
    /// The wakeup set for this time, which a later one replaces.
    Wakeup(u64),
}

impl Item {
    /// What it asks, while `schedule` still has it.
    fn prompt<'a>(&self, schedule: &'a Schedule) -> Option<&'a str> {
        match self {
            Self::Job(id) => schedule
                .jobs
                .iter()
                .find(|job| &job.id == id)
                .map(|job| job.prompt.as_str()),
            Self::Wakeup(at) => schedule
                .wakeup
                .as_ref()
                .filter(|wakeup| wakeup.at == *at)
                .map(|wakeup| wakeup.prompt.as_str()),
        }
    }
}

/// What of `schedule` is due at `now`, the earliest first.
fn due(schedule: &Schedule, now: u64) -> Option<Item> {
    let job = schedule
        .jobs
        .iter()
        .filter_map(|job| Some((job.next_at.filter(|at| *at <= now)?, job)))
        .min_by_key(|(at, _)| *at);
    let wakeup = schedule
        .wakeup
        .as_ref()
        .map(|wakeup| wakeup.at)
        .filter(|at| *at <= now);
    match (job, wakeup) {
        (Some((at, _)), Some(wakeup)) if wakeup <= at => Some(Item::Wakeup(wakeup)),
        (Some((_, job)), _) => Some(Item::Job(job.id.clone())),
        (None, Some(wakeup)) => Some(Item::Wakeup(wakeup)),
        (None, None) => None,
    }
}

/// What became of a scheduled run.
enum Fired {
    /// The conversation took it, or may have: it never runs twice.
    Ran,
    /// The conversation can't take it yet; it runs once it can.
    Waits,
    /// The conversation or the daemon refused it before it could start.
    Refused(String),
}

/// Starts `due`'s turn in `chat` if the conversation can take it now, as
/// the courier would start a message's: idle, with nothing the person
/// queued or is about to send, and no usage limit.
fn fire(host: &SharedHost, chat: &Live, due: &Due) -> Fired {
    if !chat.handle.takes_courier() {
        return Fired::Waits;
    }
    let (control, held, provider) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        (
            state.control_gate.clone(),
            state.held_followups.contains_key(&chat.id),
            state
                .chats
                .get(&chat.id)
                .map(|record| record.session.launch.provider),
        )
    };
    let Some(provider) = provider else {
        return Fired::Waits;
    };
    if held || agent_execution::usage_limited(provider, &chat.handle, chat::now_ms().unwrap_or(0)) {
        return Fired::Waits;
    }
    // Never wait behind shutdown's writer, which may be joining this thread.
    let Some(_control) = control.try_shared() else {
        return Fired::Refused("cagents is changing control".into());
    };
    // A confirmed update holds new work until it is installed; the successor
    // runs what came due meanwhile.
    if super::client::ensure_control_open(host).is_err()
        || agent_execution::mailbox::defers_for_update(host)
    {
        return Fired::Refused("cagents takes no new work now".into());
    }
    let command = chat::Command::RunScheduled {
        prompt: due.prompt.clone(),
        wakeup: matches!(due.item, Item::Wakeup(_)),
    };
    match agent_execution::submit_work(Some(host), chat.id, &chat.handle, || {
        chat.handle.try_command(command)
    }) {
        Ok(()) => Fired::Ran,
        Err(chat::runtime::Rejection::Refused(error)) => Fired::Refused(error),
        Err(chat::runtime::Rejection::Unacknowledged(error)) => {
            tracing::warn!(chat = %chat.id, %error, "a scheduled run may not have started");
            Fired::Ran
        }
    }
}

/// Notes that `item` ran at `now`: a one-time job and the wakeup are done,
/// and a recurring job moves to its next time. One that was stopped or
/// replaced meanwhile is left as it is.
fn ran(schedule: &mut Schedule, item: &Item, now: u64) {
    match item {
        Item::Wakeup(at) => {
            if schedule
                .wakeup
                .as_ref()
                .is_some_and(|wakeup| wakeup.at == *at)
            {
                schedule.wakeup = None;
            }
        }
        Item::Job(id) => {
            let Some(index) = schedule.jobs.iter().position(|job| &job.id == id) else {
                return;
            };
            if schedule.jobs[index].recurring {
                let job = &mut schedule.jobs[index];
                job.next_at = next_after(&job.cron, now);
            } else {
                schedule.jobs.remove(index);
            }
        }
    }
}

/// Moves each recurring job that came due to its next time after `now`.
fn roll_forward(schedule: &mut Schedule, now: u64) {
    for job in &mut schedule.jobs {
        if job.recurring && job.next_at.is_some_and(|at| at <= now) {
            job.next_at = next_after(&job.cron, now);
        }
    }
}

/// Drops what can no longer run at `now`.
fn prune(schedule: &mut Schedule, now: u64) {
    schedule
        .jobs
        .retain(|job| job.pending(now) && job.next_at.is_some());
    if schedule
        .wakeup
        .as_ref()
        .is_some_and(|wakeup| !wakeup.pending(now))
    {
        schedule.wakeup = None;
    }
}

fn next_after(cron: &str, after: u64) -> Option<u64> {
    crate::automations::schedule::Compiled::local(cron)
        .and_then(|compiled| compiled.next_after(after))
        .map(|occurrence| occurrence.due_ms)
        .ok()
}

/// Carries out `request` on `schedule` at `now`.
fn apply(schedule: &mut Schedule, request: Request, now: u64) -> Result<Outcome, String> {
    match request {
        Request::Create {
            cron,
            prompt,
            recurring,
        } => {
            let cron = bounded(cron, MAX_CRON_BYTES, "cron")?;
            let cron = cron.split_whitespace().collect::<Vec<_>>().join(" ");
            if cron.split(' ').count() != 5 {
                return Err(format!(
                    "Invalid cron expression {cron:?}: use five fields, minute hour \
                     day-of-month month day-of-week."
                ));
            }
            let prompt = bounded(prompt, MAX_PROMPT_BYTES, "prompt")?;
            if schedule.jobs.len() >= MAX_JOBS {
                return Err(format!(
                    "Too many scheduled jobs (at most {MAX_JOBS}). Cancel one first."
                ));
            }
            let next = crate::automations::schedule::Compiled::local(&cron)?
                .next_after(now)
                .map_err(|error| {
                    format!("Cron expression {cron:?} matches no time in the future: {error}")
                })?
                .due_ms;
            let job = ScheduledJob {
                id: new_id(schedule),
                description: chat::schedule::describe(&cron),
                cron,
                prompt,
                recurring,
                durable: false,
                next_at: Some(next),
                expires_at: recurring.then(|| now.saturating_add(RECURRING_LIFETIME_MS)),
            };
            schedule.jobs.push(job.clone());
            Ok(Outcome::Created(job))
        }
        Request::Delete { id } => {
            if Stop::Job(id.clone()).apply(schedule) {
                Ok(Outcome::Deleted { id })
            } else {
                Err(format!("No scheduled job with id '{id}'"))
            }
        }
        Request::List => Ok(Outcome::Listed(schedule.clone())),
        Request::Wakeup {
            seconds,
            reason,
            prompt,
        } => {
            let delay = seconds.clamp(*WAKEUP_SECONDS.start(), *WAKEUP_SECONDS.end());
            let wakeup = Wakeup {
                at: now.saturating_add(delay * 1000),
                reason: bounded(reason, MAX_REASON_BYTES, "reason")?,
                prompt: bounded(prompt, MAX_PROMPT_BYTES, "prompt")?,
            };
            schedule.wakeup = Some(wakeup.clone());
            Ok(Outcome::Woken {
                wakeup,
                requested: seconds,
            })
        }
        Request::StopWakeup => Ok(Outcome::WakeupStopped {
            pending: Stop::Wakeup.apply(schedule),
        }),
    }
}

fn bounded(text: String, limit: usize, name: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err(format!("`{name}` is required."));
    }
    if text.len() > limit {
        return Err(format!("`{name}` is longer than {limit} bytes."));
    }
    Ok(text.to_owned())
}

/// A job ID no job in `schedule` has: eight hexadecimal digits, as Claude
/// Code's are.
fn new_id(schedule: &Schedule) -> String {
    loop {
        let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_owned();
        if !schedule.jobs.iter().any(|job| job.id == id) {
            return id;
        }
    }
}

#[cfg(test)]
mod tests;
