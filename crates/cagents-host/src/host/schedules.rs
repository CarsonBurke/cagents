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
//! its next time. While this computer has lost its network, or has none yet in
//! the first ten minutes, what is due waits for it, as a wakeup spent on a turn
//! that can't reach its provider would be the last of its loop. Where such a
//! turn fails all the same, because its provider can't be reached or has no
//! room, before the agent set its next wakeup, the one it ran is set again for
//! a little later; see [`Loop`].
//!
//! A one-time job or wakeup never lapses (see [`Schedule::kept`]). One that
//! comes due while its conversation is busy, or while cagents restarts its
//! agent, as the daemon does on an update, runs as soon as the conversation
//! can take it, and its prompt then says when it was due. One that comes due
//! after the agent exited is marked [missed](Wakeup::missed) instead: when
//! the person resumes the agent, it waits for them to run or discard it
//! rather than starting by itself.

mod store;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
    sync::{Arc, Mutex, Weak},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use self::store::{PendingFire, PendingFireStage, Store};
use super::{
    agent_execution,
    model::Cause,
    state::{HostLock, SharedHost},
    torture_fault,
    wake::Wake,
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

pub(super) const FILE_NAME: &str = "schedules.sqlite3";

/// Opens the copy at `path` and reads what a start does.
pub(super) fn try_out(path: &Path) -> Result<(), String> {
    Store::open(path)?.load().map(drop)
}

/// Writes to the copy at `path` as conversations do.
pub(super) fn try_writing(path: &Path) -> Result<(), String> {
    let store = Store::open(path)?;
    let lineages = [TerminalId::new(), TerminalId::new()].map(Lineage);
    for paused in [false, true] {
        let schedule = Schedule {
            wakeup: Some(Wakeup::default()),
            paused,
            kept: true,
            ..Schedule::default()
        };
        for lineage in lineages {
            store.save(lineage, &schedule)?;
        }
        let saved = store.load()?;
        if lineages
            .iter()
            .any(|lineage| saved.get(lineage) != Some(&schedule))
        {
            return Err("a schedule isn't kept as it was saved".into());
        }
    }
    lineages
        .into_iter()
        .try_for_each(|lineage| store.remove(lineage))
}

/// How often it looks again with nothing due, in case a wake was missed.
const IDLE_RECHECK: Duration = Duration::from_secs(60);
/// How often it looks again while something due waits for its conversation,
/// which wakes it as soon as it settles, for a network, which doesn't, or for
/// a schedule to be saved.
const WAITING_RECHECK: Duration = Duration::from_secs(15);
/// How often it looks again while a recovered `$.pending_fire` waits for
/// startup adoption, an in-flight helper input, or a transient query failure.
const PENDING_RECHECK: Duration = Duration::from_secs(1);
/// How long after the service started a computer without a network is taken for
/// one that is still connecting, as after a restart.
const CONNECTING: Duration = Duration::from_secs(10 * 60);
/// How often it tries again to open the kept schedules.
const REOPEN: Duration = Duration::from_secs(30);
/// How long a conversation that refused a scheduled run or its schedule is
/// left before it is asked again.
const REFUSAL_BACKOFF_MS: u64 = 5_000;
/// The longest cron expression kept; a real one is far shorter.
const MAX_CRON_BYTES: usize = 256;

/// How long a scheduled run that was handed to its conversation counts as
/// starting, until the conversation says its turn started.
const FIRING_MS: u64 = 60_000;
/// How long a lineage's agent stays exited before what is due in it is
/// [missed](Wakeup::missed): a moment between its exit and cagents starting
/// it again, which nothing else shows, is not.
const EXITED_MS: u64 = 30_000;
/// Bounded wait when refreshing a retained helper's cached turn state before
/// deciding or applying a schedule hold.
const TURN_REFRESH_TIMEOUT: Duration = Duration::from_millis(250);

/// Why a session may not schedule through cagents.
const NOT_NATIVE: &str =
    "Scheduling through cagents works only in a live native Claude chat that cagents started.";
/// Why a missed run can't run now.
pub(super) const EXITED: &str =
    "This conversation's agent has exited. Resume it to run what it missed.";
/// Why a scheduled run was not handed to its conversation: the reader
/// stopped it after it came due.
const STOPPED_MEANWHILE: &str = "The reader stopped this scheduled run before it started.";

pub(super) fn start(host: &SharedHost) -> Result<Scheduler, String> {
    let started = crate::instance::project_dirs()
        .ok_or_else(|| "The application data directory is unavailable".to_owned())
        .and_then(|directories| start_at(host, &directories.data_dir().join(FILE_NAME)));
    if let Err(error) = &started {
        host.services().set_schedules_failed(Some(error.clone()));
    }
    started
}

/// Starts the service with the schedules kept at `path`. Where they can't be
/// opened, as on a full disk, its thread tries again until they can.
fn start_at(host: &SharedHost, path: &Path) -> Result<Scheduler, String> {
    let wake = Arc::new(Wake::default());
    let opened = Handle::open_with(Arc::downgrade(host), path, wake.clone());
    match &opened {
        Ok(handle) => handle.publish(host),
        Err(error) => {
            tracing::warn!(%error, "scheduled runs wait until their schedules can be opened");
            host.services().set_schedules_failed(Some(error.clone()));
        }
    }
    let mut scheduler = Scheduler {
        host: Arc::downgrade(host),
        wake: wake.clone(),
        thread: None,
    };
    let weak = Arc::downgrade(host);
    let path = path.to_owned();
    // Should this fail, dropping the scheduler takes the service back.
    scheduler.thread = Some(
        std::thread::Builder::new()
            .name("schedules".into())
            .spawn(move || {
                if let Some(handle) = opened.ok().or_else(|| open_later(&weak, &path, &wake)) {
                    handle.run();
                    handle.work().save_again();
                }
            })
            .map_err(|error| error.to_string())?,
    );
    Ok(scheduler)
}

/// Opens the schedules at `path` once that works. `None` once the service or
/// the host stops.
fn open_later(host: &Weak<HostLock>, path: &Path, wake: &Arc<Wake>) -> Option<Handle> {
    loop {
        let observed = wake.generation()?;
        if !wake.wait(observed, Some(REOPEN)) {
            return None;
        }
        let owner = host.upgrade()?;
        match Handle::open_with(host.clone(), path, wake.clone()) {
            Ok(handle) => {
                tracing::info!("the kept schedules could be opened again");
                handle.publish(&owner);
                return Some(handle);
            }
            Err(error) => owner.services().set_schedules_failed(Some(error)),
        }
    }
}

/// Owns the service's thread; dropping it stops the thread.
pub(super) struct Scheduler {
    host: Weak<HostLock>,
    /// The one its handle has, which it may not have opened yet.
    wake: Arc<Wake>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        self.wake.stop();
        // The thread may be opening the schedules, so it ends first.
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(host) = self.host.upgrade() {
            host.services()
                .clear_schedules_if(|handle| Arc::ptr_eq(&handle.0.wake, &self.wake));
        }
    }
}

#[derive(Clone)]
pub(in crate::host) struct Handle(Arc<Inner>);

struct Inner {
    host: Weak<HostLock>,
    work: Mutex<Work>,
    /// Conversations the reader closed, whose schedule goes with them. Only
    /// ever locked alone, so the host may note one under its own lock.
    closed: Mutex<Vec<TerminalId>>,
    wake: Arc<Wake>,
}

struct Work {
    store: Store,
    /// Each lineage's schedule; none is empty.
    schedules: BTreeMap<Lineage, Schedule>,
    /// Durable pre-send intent for surviving `takes_once` retained helpers,
    /// persisted under `$.pending_fire` until delivery settles.
    pending: BTreeMap<Lineage, PendingEntry>,
    /// Lineages whose schedule, or its end, could not be saved yet.
    unsaved: BTreeSet<Lineage>,
    /// What each live conversation was last shown, by the actor it was shown
    /// to: a new actor is shown its schedule again.
    shown: HashMap<TerminalId, (chat::runtime::Handle, Schedule)>,
    /// Conversations that refused a scheduled run, until when none is
    /// started in them.
    run_refused: HashMap<TerminalId, u64>,
    /// Conversations that refused their schedule, until when they are shown
    /// it again.
    show_refused: HashMap<TerminalId, u64>,
    /// Each live session's lineage, which never changes once it runs.
    lineages: HashMap<TerminalId, Lineage>,
    /// Lineages whose scheduled run was handed to their conversation, until
    /// it says the run's turn started; see [`Firing`].
    firing: HashMap<Lineage, Firing>,
    /// The latest turn of each self-paced loop, while it may yet have to be
    /// tried again.
    loops: HashMap<Lineage, Loop>,
    /// What the reader stopped while its conversation's turn ran, which that
    /// turn may not schedule again: a loop the reader stops mid-turn would
    /// otherwise set its next wakeup as the turn ends.
    held: HashMap<Lineage, Held>,
    /// Lineages whose every live conversation's agent has exited, with no
    /// new one starting, since when.
    exited: HashMap<Lineage, u64>,
    /// Whether this computer has had a network since the service started;
    /// see [`Self::lost_network`].
    had_network: bool,
    /// Until when a network is expected on a computer that has had none.
    network_by: Instant,
}

/// A scheduled run handed to its conversation, whose turn may not have
/// started yet: a Stop meanwhile holds that turn too.
#[derive(Debug, Clone)]
struct Firing {
    /// The conversation's [turn count](chat::runtime::Handle::turn_generation)
    /// before the run was handed to it.
    turn: u64,
    since: u64,
    /// The item consumed from disk before handing this run to the provider.
    /// Kept so a `stop()` while handover is in flight still holds the prompt
    /// and prevents a refusal rollback from restoring it.
    claimed: Option<Claimed>,
    /// Whether the provider accepted the handover (`Fired::Ran`), so it can
    /// no longer be rolled back by `Fired::Refused` even while `work.firing`
    /// waits for its turn to start.
    accepted: bool,
    stopped: bool,
}

impl Firing {
    fn matches(&self, stop: &Stop) -> bool {
        self.claimed
            .as_ref()
            .is_some_and(|claimed| claimed.matches(stop))
    }
}

/// In-memory tracking of a persisted [`PendingFire`].
#[derive(Debug, Clone)]
struct PendingEntry {
    fire: PendingFire,
    /// Loaded from `schedules.sqlite3` at startup and awaiting helper
    /// reconciliation. Live entries written by this daemon start `false` so
    /// startup reconciliation never races a live proxy retransmitting an
    /// unacknowledged input.
    recovered: bool,
}

/// What [`Handle::fire`] committed to `schedules.sqlite3` before asking the
/// provider to run it, so a definitive refusal or crash recovery on a
/// surviving `takes_once` helper can put it back unless the reader stopped or
/// deleted it meanwhile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Claimed {
    Wakeup(Wakeup),
    OneShot(ScheduledJob),
    Recurring {
        id: String,
        previous_next_at: Option<u64>,
        advanced_next_at: Option<u64>,
        prompt: String,
    },
}

impl Claimed {
    fn of(before: &Schedule, after: &Schedule, item: &Item) -> Option<Self> {
        match item {
            Item::Wakeup(at) => before
                .wakeup
                .as_ref()
                .filter(|wakeup| wakeup.at == *at)
                .cloned()
                .map(Self::Wakeup),
            Item::Job(id) => {
                let job = before.jobs.iter().find(|job| &job.id == id)?;
                if job.recurring {
                    let advanced_next_at = after
                        .jobs
                        .iter()
                        .find(|after| &after.id == id)
                        .and_then(|after| after.next_at);
                    Some(Self::Recurring {
                        id: job.id.clone(),
                        previous_next_at: job.next_at,
                        advanced_next_at,
                        prompt: job.prompt.clone(),
                    })
                } else {
                    Some(Self::OneShot(job.clone()))
                }
            }
        }
    }

    fn wakeup(&self) -> Option<&Wakeup> {
        match self {
            Self::Wakeup(wakeup) => Some(wakeup),
            Self::OneShot(_) | Self::Recurring { .. } => None,
        }
    }

    fn matches(&self, stop: &Stop) -> bool {
        match (self, stop) {
            (_, Stop::All) => true,
            (Self::Wakeup(_), Stop::Wakeup) => true,
            (Self::OneShot(job), Stop::Job(id)) => &job.id == id,
            (Self::Recurring { id: claimed, .. }, Stop::Job(id)) => claimed == id,
            _ => false,
        }
    }

    fn matches_due(&self, due: &Due) -> bool {
        match (self, &due.item) {
            (Self::Wakeup(wakeup), Item::Wakeup(at)) => {
                wakeup.at == *at && wakeup.prompt == due.prompt
            }
            (Self::OneShot(job), Item::Job(id)) => &job.id == id && job.prompt == due.prompt,
            (
                Self::Recurring {
                    id: claimed,
                    previous_next_at,
                    prompt,
                    ..
                },
                Item::Job(id),
            ) => claimed == id && *previous_next_at == Some(due.at) && prompt == &due.prompt,
            _ => false,
        }
    }

    fn still_present(&self, schedule: Option<&Schedule>) -> bool {
        let Some(schedule) = schedule else {
            return false;
        };
        match self {
            Self::Wakeup(wakeup) => schedule
                .wakeup
                .as_ref()
                .is_some_and(|cur| cur.at == wakeup.at && cur.prompt == wakeup.prompt),
            Self::OneShot(job) => schedule.jobs.iter().any(|cur| cur.id == job.id),
            Self::Recurring {
                id,
                previous_next_at,
                ..
            } => schedule
                .jobs
                .iter()
                .any(|cur| cur.id == *id && cur.next_at == *previous_next_at),
        }
    }

    /// Returns `(Item, at)` if this claimed item is currently present,
    /// unmissed, and due at `now` in `schedule`.
    fn due_item(&self, schedule: &Schedule, now: u64) -> Option<(Item, u64)> {
        match self {
            Self::Wakeup(wakeup) => schedule
                .wakeup
                .as_ref()
                .filter(|cur| {
                    !cur.missed
                        && cur.at == wakeup.at
                        && cur.prompt == wakeup.prompt
                        && cur.at <= now
                })
                .map(|cur| (Item::Wakeup(cur.at), cur.at)),
            Self::OneShot(job) => schedule
                .jobs
                .iter()
                .find(|cur| !cur.missed && cur.id == job.id && cur.prompt == job.prompt)
                .and_then(|cur| cur.next_at.filter(|&at| at <= now))
                .map(|at| (Item::Job(job.id.clone()), at)),
            Self::Recurring {
                id,
                previous_next_at,
                prompt,
                ..
            } => schedule
                .jobs
                .iter()
                .find(|cur| {
                    !cur.missed
                        && cur.id == *id
                        && cur.next_at == *previous_next_at
                        && cur.prompt == *prompt
                })
                .and_then(|cur| cur.next_at.filter(|&at| at <= now))
                .map(|at| (Item::Job(id.clone()), at)),
        }
    }

    fn consume(&self, schedule: &mut Schedule, now: u64) {
        match self {
            Self::Wakeup(wakeup) => {
                if schedule
                    .wakeup
                    .as_ref()
                    .is_some_and(|cur| cur.at == wakeup.at && cur.prompt == wakeup.prompt)
                {
                    schedule.wakeup = None;
                }
            }
            Self::OneShot(job) => {
                schedule.jobs.retain(|existing| existing.id != job.id);
            }
            Self::Recurring {
                id,
                previous_next_at,
                advanced_next_at,
                ..
            } => {
                if let Some(job) = schedule
                    .jobs
                    .iter_mut()
                    .find(|job| job.id == *id && job.next_at == *previous_next_at)
                {
                    job.next_at = advanced_next_at
                        .filter(|&at| at > now)
                        .or_else(|| next_after(&job.cron, now));
                }
            }
        }
    }

    fn stopped_items(&self) -> StoppedItems {
        match self {
            Self::Wakeup(_) => StoppedItems {
                wakeup: true,
                jobs: Vec::new(),
            },
            Self::OneShot(job) => StoppedItems {
                wakeup: false,
                jobs: vec![job.prompt.clone()],
            },
            Self::Recurring { prompt, .. } => StoppedItems {
                wakeup: false,
                jobs: vec![prompt.clone()],
            },
        }
    }

    fn restore(self, schedule: &mut Schedule, now: u64) -> bool {
        match self {
            Self::Wakeup(wakeup) => {
                if schedule.wakeup.is_some() {
                    return false;
                }
                schedule.wakeup = Some(wakeup);
                true
            }
            Self::OneShot(job) => {
                if schedule.jobs.len() >= MAX_JOBS
                    || schedule.jobs.iter().any(|existing| existing.id == job.id)
                {
                    return false;
                }
                schedule.jobs.push(job);
                true
            }
            Self::Recurring {
                id,
                previous_next_at,
                advanced_next_at,
                ..
            } => {
                let Some(job) = schedule.jobs.iter_mut().find(|job| {
                    job.id == id && job.next_at == advanced_next_at && job.pending(now, true)
                }) else {
                    return false;
                };
                job.next_at = previous_next_at;
                true
            }
        }
    }
}

/// A turn that a loop's wakeup started. The agent sets the next wakeup in that
/// turn, so one that its provider cuts short would be the loop's last.
#[derive(Debug, Clone)]
struct Loop {
    /// What the turn was started with.
    wakeup: Wakeup,
    /// The conversation's [turn count](chat::runtime::Handle::turn_generation)
    /// before the wakeup was handed to it.
    after: u64,
    /// How many of the loop's turns in a row its provider cut short.
    failures: u32,
    /// When the wakeup was set for again, once the turn was cut short or its
    /// conversation refused it.
    again: Option<u64>,
}

/// What a turn may not schedule again; see [`Work::held`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Held {
    /// What was stopped while a turn was already running, held through that
    /// turn (`generation <= through`), whoever started it.
    running: Option<HeldTurn>,
    /// What was stopped while a scheduled run was being handed over, held
    /// only for the turn that run starts, never for a turn the person starts.
    starting: Option<HeldStarting>,
}

/// Items stopped while a turn was already running, held through `through`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HeldTurn {
    through: u64,
    items: StoppedItems,
}

/// Which scheduled turn a handover hold applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartingScope {
    /// Waiting for the handed-over scheduled run to start after `after`.
    After(u64),
    /// The handed-over scheduled run started this exact turn.
    Turn(u64),
}

/// Items stopped while a scheduled run was being handed over.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HeldStarting {
    scope: StartingScope,
    items: StoppedItems,
}

/// What the reader stopped: the wakeup, and the stopped jobs by what they ask,
/// so the turn may still schedule something else the reader asks for meanwhile.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StoppedItems {
    /// Whether the loop's wakeup was stopped.
    wakeup: bool,
    /// What the stopped jobs asked.
    jobs: Vec<String>,
}

impl StoppedItems {
    fn of(stop: &Stop, schedule: &Schedule) -> Self {
        let jobs = schedule
            .jobs
            .iter()
            .filter(|job| match stop {
                Stop::Job(id) => &job.id == id,
                Stop::Wakeup => false,
                Stop::All => true,
            })
            .map(|job| job.prompt.clone())
            .collect();
        Self {
            wakeup: matches!(stop, Stop::Wakeup | Stop::All),
            jobs,
        }
    }

    fn is_empty(&self) -> bool {
        !self.wakeup && self.jobs.is_empty()
    }

    fn add(&mut self, other: Self) {
        self.wakeup |= other.wakeup;
        for prompt in other.jobs {
            if !self.jobs.contains(&prompt) {
                self.jobs.push(prompt);
            }
        }
    }

    fn refuses(&self, request: &Request) -> bool {
        match request {
            Request::Wakeup { .. } => self.wakeup,
            Request::Create { prompt, .. } => self.jobs.iter().any(|held| held == prompt.trim()),
            Request::Delete { .. } | Request::List | Request::StopWakeup => false,
        }
    }
}

impl Held {
    const STOPPED: &str = "The user stopped what this conversation had scheduled. Don't schedule it \
                           again unless they ask you to.";

    fn is_empty(&self) -> bool {
        self.running.is_none() && self.starting.is_none()
    }

    /// Holds `items` for a turn that was already running (`through`).
    fn add_running(&mut self, through: u64, items: StoppedItems) {
        match &mut self.running {
            Some(kept) if kept.through < through => {
                *kept = HeldTurn { through, items };
            }
            Some(kept) if kept.through == through => kept.items.add(items),
            Some(_) => {}
            None => self.running = Some(HeldTurn { through, items }),
        }
    }

    /// Holds `items` for a scheduled run being handed over after turn `after`.
    fn add_starting(&mut self, after: u64, items: StoppedItems) {
        match &mut self.starting {
            Some(kept) if kept.scope == StartingScope::After(after) => kept.items.add(items),
            slot => {
                *slot = Some(HeldStarting {
                    scope: StartingScope::After(after),
                    items,
                });
            }
        }
    }

    /// Binds a handover hold started after `after` to the scheduled turn that
    /// began (`turn.scheduled != Some(false)`).
    fn confirm_started(&mut self, after: u64, turn: chat::runtime::TurnState) {
        if let Some(starting) = &mut self.starting
            && starting.scope == StartingScope::After(after)
            && turn.scheduled != Some(false)
        {
            starting.scope = StartingScope::Turn(turn.generation);
        }
    }

    /// Releases a handover hold for a run started after `after` that never ran.
    fn release_starting(&mut self, after: u64) {
        if self
            .starting
            .as_ref()
            .is_some_and(|starting| starting.scope == StartingScope::After(after))
        {
            self.starting = None;
        }
    }

    /// Drops parts of this hold that no longer apply at `turn`.
    fn prune(&mut self, turn: chat::runtime::TurnState, still_firing: bool) {
        if self
            .running
            .as_ref()
            .is_some_and(|running| turn.generation > running.through)
        {
            self.running = None;
        }
        let keep_starting = match self.starting.as_ref().map(|starting| starting.scope) {
            Some(StartingScope::After(_)) => still_firing,
            Some(StartingScope::Turn(scheduled_turn)) => {
                turn.generation == scheduled_turn && turn.scheduled != Some(false)
            }
            None => false,
        };
        if !keep_starting {
            self.starting = None;
        }
    }

    /// Whether it refuses `request` made during `turn`.
    fn refuses(&self, request: &Request, turn: chat::runtime::TurnState) -> bool {
        if self.running.as_ref().is_some_and(|running| {
            turn.generation <= running.through && running.items.refuses(request)
        }) {
            return true;
        }
        self.starting.as_ref().is_some_and(|starting| {
            let applies = match starting.scope {
                StartingScope::After(after) => match turn.scheduled {
                    Some(true) => turn.generation > after,
                    Some(false) => false,
                    // A retained helper predating `scheduled_turn` cannot
                    // tell its own turn from the person's; limit the hold to
                    // the next turn only.
                    None => turn.generation == after.saturating_add(1),
                },
                StartingScope::Turn(scheduled_turn) => {
                    turn.generation == scheduled_turn && turn.scheduled != Some(false)
                }
            };
            applies && starting.items.refuses(request)
        })
    }
}

/// A conversation that shows a schedule cagents keeps, and runs it while
/// its provider does.
struct Live {
    id: TerminalId,
    handle: chat::runtime::Handle,
    lineage: Lineage,
    running: bool,
    /// Whether cagents is starting or handing over its agent, which may
    /// leave it [`Self::running`] no longer meanwhile.
    starting: bool,
}

/// A run that came due, to start in its conversation.
struct Due {
    lineage: Lineage,
    chat: usize,
    item: Item,
    /// When it came due.
    at: u64,
    /// What it asks, as it was scheduled.
    prompt: String,
}

impl Handle {
    /// The service for `host`, with the schedules kept at `path`, before its
    /// thread runs.
    #[cfg(test)]
    fn open(host: &SharedHost, path: &Path) -> Result<Self, String> {
        Self::open_with(Arc::downgrade(host), path, Arc::default())
    }

    /// [`Self::open`] with the `wake` its thread waits on.
    fn open_with(host: Weak<HostLock>, path: &Path, wake: Arc<Wake>) -> Result<Self, String> {
        let (store, loaded) = super::damaged::open_or_repair(
            path,
            |_, _| Ok(()),
            |path| {
                let store = Store::open(path)?;
                let loaded = store.load_with_pending()?;
                Ok::<_, String>((store, loaded))
            },
        )?;
        let pending = loaded
            .pending
            .into_iter()
            .map(|(lineage, fire)| {
                (
                    lineage,
                    PendingEntry {
                        fire,
                        recovered: true,
                    },
                )
            })
            .collect();
        Ok(Self(Arc::new(Inner {
            host,
            work: Mutex::new(Work {
                store,
                schedules: loaded.schedules,
                pending,
                unsaved: BTreeSet::new(),
                shown: HashMap::new(),
                run_refused: HashMap::new(),
                show_refused: HashMap::new(),
                lineages: HashMap::new(),
                firing: HashMap::new(),
                loops: HashMap::new(),
                held: HashMap::new(),
                exited: HashMap::new(),
                had_network: false,
                network_by: Instant::now() + CONNECTING,
            }),
            closed: Mutex::new(Vec::new()),
            wake,
        })))
    }

    /// Makes it `host`'s service.
    fn publish(&self, host: &SharedHost) {
        host.services().set_schedules(Some(self.clone()));
        host.services().set_schedules_failed(None);
    }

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
    #[cfg(test)]
    fn live(&self, host: &SharedHost) -> Result<Vec<Live>, String> {
        self.live_with_startup(host).map(|(live, _)| live)
    }

    /// As [`Self::live`], together with whether startup adoption or any chat
    /// transition may still bring a surviving retained helper into `chats`.
    fn live_with_startup(&self, host: &SharedHost) -> Result<(Vec<Live>, bool), String> {
        // Sample `taking_up` before locking `host`: if `taking_up::again`
        // finishes adopting a helper in between, we safely defer rather than
        // misclassifying it as absent.
        let taking_up = host.lifecycle().taking_up();
        let taking_up_native = !taking_up.is_open()
            || (!taking_up.has_everything()
                && taking_up
                    .still_returning(host)
                    .iter()
                    .any(|(kind, _)| *kind == crate::daemon::holder_registry::Kind::Native));
        let (chats, any_starting): (Vec<(TerminalId, chat::runtime::Handle, bool)>, bool) = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            #[cfg(target_os = "linux")]
            let linux_starting =
                state.workspace_reopening || !state.workspace_deferred_native.is_empty();
            #[cfg(not(target_os = "linux"))]
            let linux_starting = false;
            let any_starting = taking_up_native
                || state.startup_recovery().is_some()
                || !state.chat_spawning.is_empty()
                || !state.native_actor_startups.is_empty()
                || !state.chat_handoffs.is_empty()
                || linux_starting;
            let chats = state
                .chats
                .iter()
                .filter(|(_, record)| record.handle().stops_schedule())
                .map(|(id, record)| {
                    let starting = state.chat_spawning.contains_key(id)
                        || state.native_actor_startups.contains_key(id)
                        || state.chat_handoffs.contains_key(id);
                    (*id, record.handle(), starting)
                })
                .collect();
            (chats, any_starting)
        };
        let unknown: Vec<TerminalId> = {
            let work = self.work();
            chats
                .iter()
                .map(|(id, ..)| *id)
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
            .filter_map(|(id, handle, starting)| {
                Some(Live {
                    id,
                    lineage: *work.lineages.get(&id)?,
                    running: !handle.is_completed(),
                    starting,
                    handle,
                })
            })
            .collect();
        work.lineages
            .retain(|id, _| live.iter().any(|chat| chat.id == *id));
        Ok((live, any_starting))
    }

    /// Whether the retained helper can still be queried authoritatively for
    /// `taken_and_pending`. Separated from `is_completed()` so a reachable
    /// helper whose provider exited can still settle `taken` (preventing
    /// double-fire on resume) or restore untaken `Sending` items as missed.
    fn retained_reachable(handle: &chat::runtime::Handle) -> bool {
        !handle.is_close_only()
            && !handle.is_read_only_history()
            && !handle.lost_helper()
            && !handle.is_out_of_reach()
            && handle.continuity_loss().is_none()
    }

    fn matches_recovered_pending(work: &Work, lineage: Lineage, expected: &PendingFire) -> bool {
        work.pending.get(&lineage).is_some_and(|entry| {
            entry.recovered
                && entry.fire.stage == expected.stage
                && entry.fire.actor_instance == expected.actor_instance
                && entry.fire.once_name == expected.once_name
        })
    }

    /// Reconciles recovered `$.pending_fire` records loaded at startup against
    /// surviving `takes_once` retained helpers. Returns whether any entry
    /// remains deferred and needs a bounded recheck.
    fn reconcile_pending(&self, live: &[Live], any_starting: bool, now: u64) -> bool {
        let candidates: Vec<(Lineage, PendingFire)> = {
            let work = self.work();
            work.pending
                .iter()
                .filter(|(_, entry)| entry.recovered)
                .map(|(&lineage, entry)| (lineage, entry.fire.clone()))
                .collect()
        };
        if candidates.is_empty() {
            return false;
        }
        let mut deferred = false;
        for (lineage, pending) in candidates {
            let matching = live.iter().find(|chat| {
                chat.lineage == lineage
                    && chat.handle.surviving_once_actor() == Some(pending.actor_instance)
            });
            let Some(chat) = matching else {
                let lineage_starting = any_starting
                    || live
                        .iter()
                        .any(|chat| chat.lineage == lineage && chat.starting);
                if lineage_starting {
                    deferred = true;
                    continue;
                }
                // Startup adoption is complete and the helper that owned this
                // pending fire is gone or replaced. Fail closed: never restore
                // `Sending`; clear `pending_fire` (for `Retrying`, the restored
                // schedule remains intact).
                let mut work = self.work();
                if Self::matches_recovered_pending(&work, lineage, &pending) {
                    let schedule = work.schedules.get(&lineage).cloned().unwrap_or_default();
                    if let Err(error) = work.commit_fire(lineage, schedule, None) {
                        tracing::warn!(%lineage, %error, "cannot clear orphaned pending_fire");
                        deferred = true;
                    }
                }
                continue;
            };
            if !Self::retained_reachable(&chat.handle) {
                let mut work = self.work();
                if Self::matches_recovered_pending(&work, lineage, &pending) {
                    let schedule = work.schedules.get(&lineage).cloned().unwrap_or_default();
                    if let Err(error) = work.commit_fire(lineage, schedule, None) {
                        tracing::warn!(%lineage, %error, "cannot clear unhealthy pending_fire");
                        deferred = true;
                    }
                }
                continue;
            }
            // Query the helper without holding `work` or `host` locks.
            let query = chat.handle.taken_and_pending(&[pending.once_name.clone()]);
            match query {
                Err(error) => {
                    if !Self::retained_reachable(&chat.handle) || chat.handle.is_completed() {
                        let mut work = self.work();
                        if Self::matches_recovered_pending(&work, lineage, &pending) {
                            let schedule =
                                work.schedules.get(&lineage).cloned().unwrap_or_default();
                            if let Err(save_error) = work.commit_fire(lineage, schedule, None) {
                                tracing::warn!(
                                    %lineage,
                                    error = %save_error,
                                    "cannot clear pending_fire after helper loss"
                                );
                                deferred = true;
                            }
                        }
                    } else {
                        tracing::debug!(
                            %lineage,
                            %error,
                            "deferring pending_fire recovery until helper answers"
                        );
                        deferred = true;
                    }
                }
                Ok((taken, in_flight)) => {
                    if taken.contains(&pending.once_name) {
                        let mut work = self.work();
                        if Self::matches_recovered_pending(&work, lineage, &pending) {
                            let mut schedule =
                                work.schedules.get(&lineage).cloned().unwrap_or_default();
                            if pending.stage == PendingFireStage::Retrying {
                                pending.claimed.consume(&mut schedule, now);
                            }
                            if let Err(error) = work.commit_fire(lineage, schedule, None) {
                                tracing::warn!(
                                    %lineage,
                                    %error,
                                    "cannot clear taken pending_fire"
                                );
                                deferred = true;
                            }
                        }
                    } else if in_flight.contains(&pending.once_name) {
                        deferred = true;
                    } else {
                        refresh_turn_state(&chat.handle);
                        if !Self::retained_reachable(&chat.handle) {
                            let mut work = self.work();
                            if Self::matches_recovered_pending(&work, lineage, &pending) {
                                let schedule =
                                    work.schedules.get(&lineage).cloned().unwrap_or_default();
                                if let Err(error) = work.commit_fire(lineage, schedule, None) {
                                    tracing::warn!(
                                        %lineage,
                                        %error,
                                        "cannot clear pending_fire for degraded helper"
                                    );
                                    deferred = true;
                                }
                            }
                            continue;
                        }
                        let completed = chat.handle.is_completed();
                        let mut work = self.work();
                        if !Self::matches_recovered_pending(&work, lineage, &pending) {
                            continue;
                        }
                        match pending.stage {
                            PendingFireStage::Sending => {
                                let mut schedule =
                                    work.schedules.get(&lineage).cloned().unwrap_or_default();
                                let next_pending =
                                    if pending.claimed.clone().restore(&mut schedule, now) {
                                        (!completed).then_some(PendingFire {
                                            stage: PendingFireStage::Retrying,
                                            ..pending
                                        })
                                    } else {
                                        None
                                    };
                                if let Err(error) =
                                    work.commit_fire(lineage, schedule, next_pending)
                                {
                                    tracing::warn!(
                                        %lineage,
                                        %error,
                                        "cannot restore untaken pending_fire"
                                    );
                                    deferred = true;
                                }
                            }
                            PendingFireStage::Retrying => {
                                if !completed
                                    && pending.claimed.still_present(work.schedules.get(&lineage))
                                {
                                    if let Some(entry) = work.pending.get_mut(&lineage) {
                                        entry.recovered = false;
                                    }
                                } else {
                                    let schedule =
                                        work.schedules.get(&lineage).cloned().unwrap_or_default();
                                    if let Err(error) = work.commit_fire(lineage, schedule, None) {
                                        tracing::warn!(
                                            %lineage,
                                            %error,
                                            "cannot clear stale retrying pending_fire"
                                        );
                                        deferred = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        deferred
    }

    /// Drops what lapsed, runs what is due, and shows each live conversation
    /// its schedule. Returns how long to wait before looking again.
    ///
    /// Actors are sent commands without the service's lock, which a Stop and
    /// an agent's tool call take: one slow actor holds up neither.
    fn tick(&self, host: &SharedHost) -> Result<Duration, String> {
        self.look(host, agent_execution::continuation::network::may_connect())
    }

    /// As [`Self::tick`], while this computer `may_connect` or not.
    fn look(&self, host: &SharedHost, may_connect: bool) -> Result<Duration, String> {
        self.work().save_again();
        let offline = self.work().lost_network(may_connect);
        // Taken before what is live: a close removes its conversation before
        // noting it, so no conversation noted here is still seen running.
        let closed = std::mem::take(&mut *self.0.closed.lock().unwrap_or_else(|p| p.into_inner()));
        let (live, any_starting) = self
            .live_with_startup(host)
            .inspect_err(|_| self.reclose(&closed))?;
        let now = chat::now_ms().ok_or("The system clock is outside the supported range")?;
        self.forget_closed(host, &live, closed)?;
        let pending_deferred = self.reconcile_pending(&live, any_starting, now);
        self.take_up_loops(host, &live, now);
        let due = self.settle(&live, now);
        for due in due {
            let chat = &live[due.chat];
            let fired = if offline {
                Fired::Waits
            } else {
                self.fire(host, chat, &due, now)
            };
            if matches!(fired, Fired::Ran { .. }) {
                refresh_turn_state(&chat.handle);
                torture_fault::hit(torture_fault::SCHEDULE_AFTER_FIRE_BEFORE_SAVE);
            }
            let mut work = self.work();
            match fired {
                Fired::Ran {
                    confirmed,
                    once_name,
                } => {
                    // The claim was already committed to disk before handing
                    // the run to the provider, so a crash here cannot double it.
                    if confirmed && let Some(name) = once_name.as_deref() {
                        work.clear_pending_matching(due.lineage, name);
                    }
                    if let Some(firing) = work.firing.get_mut(&due.lineage) {
                        firing.accepted = true;
                        let firing_turn = firing.turn;
                        let turn = chat.handle.turn_state();
                        if turn.generation > firing_turn && turn.scheduled != Some(false) {
                            work.firing.remove(&due.lineage);
                            if !confirmed && let Some(name) = once_name.as_deref() {
                                work.clear_pending_matching(due.lineage, name);
                            }
                            if let Some(held) = work.held.get_mut(&due.lineage) {
                                held.confirm_started(firing_turn, turn);
                                if held.is_empty() {
                                    work.held.remove(&due.lineage);
                                }
                            }
                        }
                    }
                }
                Fired::Waits | Fired::Stopped => {}
                Fired::Refused {
                    error,
                    handed_over,
                    once_name,
                    reused_once_name,
                } => {
                    tracing::debug!(chat = %chat.id, %error, "a conversation refused a scheduled run");
                    if handed_over && let Some(firing) = work.firing.remove(&due.lineage) {
                        let mut restored = false;
                        let mut schedule = work
                            .schedules
                            .get(&due.lineage)
                            .cloned()
                            .unwrap_or_default();
                        if !firing.stopped
                            && let Some(claimed) = firing.claimed
                        {
                            restored =
                                claimed.restore(&mut schedule, chat::now_ms().unwrap_or(now));
                        }
                        let pending_changed = if let Some(name) = once_name.as_deref()
                            && let std::collections::btree_map::Entry::Occupied(mut slot) =
                                work.pending.entry(due.lineage)
                            && !slot.get().recovered
                            && slot.get().fire.once_name == name
                        {
                            if restored && reused_once_name {
                                slot.get_mut().fire.stage = PendingFireStage::Retrying;
                            } else {
                                slot.remove();
                            }
                            true
                        } else {
                            false
                        };
                        if restored || pending_changed {
                            work.save_with_change(due.lineage, schedule, pending_changed);
                        }
                        if restored
                            && let Item::Wakeup(at) = due.item
                            && let Some(turn) = work.loops.get_mut(&due.lineage)
                        {
                            // Still set for when it was, and handed over again.
                            turn.again = Some(at);
                        }
                        if let Some(held) = work.held.get_mut(&due.lineage) {
                            // A Stop meanwhile held the run's turn, which won't come.
                            held.release_starting(firing.turn);
                            if held.is_empty() {
                                work.held.remove(&due.lineage);
                            }
                        }
                    }
                    work.run_refused.insert(chat.id, now + REFUSAL_BACKOFF_MS);
                }
            }
        }
        self.show(&live, now);
        let work = self.work();
        let mut next = IDLE_RECHECK;
        for (lineage, schedule) in &work.schedules {
            let running = live
                .iter()
                .any(|chat| chat.running && chat.lineage == *lineage);
            let Some(at) = unmissed(schedule).min() else {
                continue;
            };
            let wait = if at > now {
                Duration::from_millis(at - now)
            } else if running {
                WAITING_RECHECK
            } else if let Some(since) = work.exited.get(lineage) {
                // What is due is missed once the agent stays exited.
                Duration::from_millis((since + EXITED_MS).saturating_sub(now))
            } else {
                // What waits for an agent cagents is starting runs once it
                // is back, which wakes this.
                continue;
            };
            next = next.min(wait);
        }
        if !work.run_refused.is_empty() || !work.show_refused.is_empty() {
            next = next.min(Duration::from_millis(REFUSAL_BACKOFF_MS));
        }
        if !work.firing.is_empty() || !work.unsaved.is_empty() {
            next = next.min(WAITING_RECHECK);
        }
        if pending_deferred || work.pending.values().any(|entry| entry.recovered) {
            next = next.min(PENDING_RECHECK);
        }
        Ok(next)
    }

    /// Drops the schedule of each conversation in `closed`, which the
    /// reader closed since, unless another session of its lineage still
    /// runs.
    fn forget_closed(
        &self,
        host: &SharedHost,
        live: &[Live],
        closed: Vec<TerminalId>,
    ) -> Result<(), String> {
        if closed.is_empty() {
            return Ok(());
        }
        let mut lineages = Vec::with_capacity(closed.len());
        for &chat in &closed {
            let known = self.work().lineages.get(&chat).copied();
            match known.map_or_else(|| lineage(host, chat), Ok) {
                Ok(lineage) => lineages.push(lineage),
                Err(error) => {
                    // All of them are tried again on the next look.
                    self.reclose(&closed);
                    return Err(error);
                }
            }
        }
        let mut work = self.work();
        for lineage in lineages {
            if live.iter().any(|chat| chat.lineage == lineage) {
                continue;
            }
            let pending_cleared = work.pending.remove(&lineage).is_some();
            work.save_with_change(lineage, Schedule::default(), pending_cleared);
            work.firing.remove(&lineage);
            work.held.remove(&lineage);
            work.loops.remove(&lineage);
        }
        Ok(())
    }

    /// Sets the wakeup of each loop again whose turn its provider cut short
    /// before the agent set the next one.
    fn take_up_loops(&self, host: &SharedHost, live: &[Live], now: u64) {
        if self.work().loops.is_empty() {
            return;
        }
        // Read before the service's lock is taken, as in `fire`.
        let presentation = host.chat_presentation();
        let providers: HashMap<_, _> = live
            .iter()
            .filter_map(|chat| Some((chat.id, presentation.provider(chat.id)?)))
            .collect();
        let mut work = self.work();
        let Work {
            schedules,
            firing,
            loops,
            ..
        } = &mut *work;
        let mut again = Vec::new();
        loops.retain(|lineage, turn| {
            let next = schedules
                .get(lineage)
                .and_then(|schedule| schedule.wakeup.as_ref());
            if turn.again.is_some() {
                // Waits to be handed over, which begins another turn.
                return next.is_some_and(|wakeup| Some(wakeup.at) == turn.again);
            }
            let Some(chat) = live
                .iter()
                .find(|chat| chat.running && chat.lineage == *lineage)
            else {
                return false;
            };
            let state = chat.handle.turn_state();
            if state.generation <= turn.after || state.scheduled == Some(false) {
                return firing.contains_key(lineage);
            }
            // What a turn that went on met on its way is no reason to run it
            // again: only its outcome says that it failed.
            let failed = match state.outcome {
                None => return true,
                Some(outcome) => outcome == crate::notifications::Kind::Failed,
            };
            if !failed || next.is_some() {
                return false;
            }
            // Its error can follow the rest of what ended it.
            let Some(failure) = chat.handle.failure().filter(|_| !state.running) else {
                return true;
            };
            turn.failures += 1;
            let Some(wait) = providers
                .get(&chat.id)
                .and_then(|provider| Cause::of_failure(*provider, &failure))
                .and_then(|cause| cause.tried_again_after(turn.failures))
            else {
                return false;
            };
            let at = now.saturating_add(wait);
            tracing::info!(%lineage, failures = turn.failures, "a loop's turn was cut short; it is tried again");
            turn.again = Some(at);
            again.push((
                *lineage,
                Wakeup {
                    at,
                    ..turn.wakeup.clone()
                },
            ));
            true
        });
        for (lineage, wakeup) in again {
            let mut schedule = work.schedules.get(&lineage).cloned().unwrap_or_default();
            schedule.wakeup = Some(wakeup);
            work.save(lineage, schedule);
        }
    }

    /// Notes `closed` again, for the next look.
    fn reclose(&self, closed: &[TerminalId]) {
        self.0
            .closed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend(closed);
    }

    /// Notes that the reader closed `chat`'s conversation; see
    /// [`Self::forget_closed`].
    fn closed(&self, chat: TerminalId) {
        self.0
            .closed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(chat);
        self.wake();
    }

    /// Drops what expired, moves on each recurring job that came due with no
    /// session to run it, marks what came due after its agent exited missed,
    /// and returns what is due in a running conversation, one run a lineage.
    fn settle(&self, live: &[Live], now: u64) -> Vec<Due> {
        let mut work = self.work();
        let work = &mut *work;
        work.run_refused.retain(|_, until| *until > now);
        work.show_refused.retain(|_, until| *until > now);
        work.shown
            .retain(|id, _| live.iter().any(|chat| chat.id == *id));
        let running = |lineage: &Lineage| {
            live.iter()
                .find(|chat| chat.running && chat.lineage == *lineage)
        };
        // A run whose turn started, or that its conversation never started,
        // is no longer starting.
        let mut ended_firing = Vec::new();
        work.firing.retain(|&lineage, firing| {
            let Some(chat) = running(&lineage) else {
                ended_firing.push((lineage, firing.turn, None));
                return false;
            };
            let turn = chat.handle.turn_state();
            if turn.generation > firing.turn && turn.scheduled != Some(false) {
                ended_firing.push((lineage, firing.turn, Some(turn)));
                return false;
            }
            if now.saturating_sub(firing.since) >= FIRING_MS {
                ended_firing.push((lineage, firing.turn, None));
                return false;
            }
            true
        });
        for (lineage, after, started) in ended_firing {
            let mut clear_pending = false;
            if let Some(entry) = work.pending.get_mut(&lineage)
                && !entry.recovered
                && entry.fire.stage == PendingFireStage::Sending
            {
                if started.is_some() {
                    clear_pending = true;
                } else {
                    // The handover window ended without observing a turn start
                    // (e.g. an `Unacknowledged` fire timed out or its chat
                    // stopped). Reconcile it via `taken_and_pending` on the
                    // next pass instead of leaking a live `Sending` row.
                    entry.recovered = true;
                }
            }
            if clear_pending {
                work.pending.remove(&lineage);
                work.persist(lineage);
            }
            if let Some(held) = work.held.get_mut(&lineage) {
                match started {
                    Some(turn) => held.confirm_started(after, turn),
                    None => held.release_starting(after),
                }
            }
        }
        // A later turn may schedule again.
        let firing = &work.firing;
        work.held.retain(|lineage, held| {
            let Some(chat) = running(lineage) else {
                return false;
            };
            held.prune(chat.handle.turn_state(), firing.contains_key(lineage));
            !held.is_empty()
        });
        // A lineage's agent has exited while it has a live conversation, none
        // runs and cagents starts none.
        let schedules = &work.schedules;
        work.exited
            .retain(|lineage, _| schedules.contains_key(lineage));
        for lineage in schedules.keys() {
            let mut chats = live
                .iter()
                .filter(|chat| chat.lineage == *lineage)
                .peekable();
            let exited =
                chats.peek().is_some() && chats.all(|chat| !chat.running && !chat.starting);
            if exited {
                work.exited.entry(*lineage).or_insert(now);
            } else {
                work.exited.remove(lineage);
            }
        }
        let mut runs = Vec::new();
        let lineages: Vec<Lineage> = work.schedules.keys().copied().collect();
        for lineage in lineages {
            if work.pending.get(&lineage).is_some_and(|entry| {
                entry.recovered
                    || (entry.fire.stage == PendingFireStage::Sending
                        && work.firing.contains_key(&lineage))
            }) {
                continue;
            }
            let mut schedule = work.schedules[&lineage].clone();
            prune(&mut schedule, now);
            if work
                .exited
                .get(&lineage)
                .is_some_and(|since| since + EXITED_MS <= now)
            {
                miss(&mut schedule, now);
            }
            match live
                .iter()
                .position(|chat| chat.running && chat.lineage == lineage)
            {
                Some(index) if !work.run_refused.contains_key(&live[index].id) => {
                    // When a live `Retrying` entry targets this exact surviving
                    // helper, prioritize its item ahead of any other due item
                    // (such as an older item un-missed via `run_missed`) so its
                    // preserved `once_name` is never overwritten before retry.
                    let retrying_same_actor = work.pending.get(&lineage).filter(|entry| {
                        !entry.recovered
                            && entry.fire.stage == PendingFireStage::Retrying
                            && live[index].handle.surviving_once_actor()
                                == Some(entry.fire.actor_instance)
                            && entry.fire.claimed.still_present(Some(&schedule))
                    });
                    let chosen = match retrying_same_actor {
                        Some(entry) => entry.fire.claimed.due_item(&schedule, now),
                        None => due(&schedule, now),
                    };
                    if let Some((item, at)) = chosen {
                        let prompt = item.prompt(&schedule).unwrap_or_default().to_owned();
                        runs.push(Due {
                            lineage,
                            chat: index,
                            item,
                            at,
                            prompt,
                        });
                    }
                }
                Some(_) => {}
                // Nothing runs while no session does; a recurring job
                // carries on from its next time.
                None => roll_forward(&mut schedule, now),
            }
            let stale_retrying = work.pending.get(&lineage).is_some_and(|entry| {
                !entry.recovered
                    && entry.fire.stage == PendingFireStage::Retrying
                    && !entry.fire.claimed.still_present(Some(&schedule))
            });
            if stale_retrying {
                work.pending.remove(&lineage);
            }
            work.save_with_change(lineage, schedule, stale_retrying);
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
                .filter(|(_, chat)| !work.show_refused.contains_key(&chat.id))
                .filter_map(|(index, chat)| {
                    let mut desired = work
                        .schedules
                        .get(&chat.lineage)
                        .cloned()
                        .unwrap_or_default();
                    // Nothing runs until the agent does again.
                    desired.paused = !chat.running && !desired.is_empty();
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
                work.show_refused.insert(chat.id, now + REFUSAL_BACKOFF_MS);
            }
        }
    }

    /// Carries out a scheduling tool's call for `lineage`, made during the
    /// conversation's current turn.
    fn carry_out(
        &self,
        lineage: Lineage,
        request: Request,
        handle: &chat::runtime::Handle,
    ) -> Result<Outcome, String> {
        let now = chat::now_ms().ok_or("The system clock is outside the supported range")?;
        let request = without_late_note(request);
        let mut refreshed = false;
        let mut work = loop {
            let work = self.work();
            let needs_refresh = work.held.contains_key(&lineage)
                || (matches!(request, Request::Delete { .. } | Request::StopWakeup)
                    && work
                        .firing
                        .get(&lineage)
                        .is_some_and(|firing| !firing.stopped && !firing.accepted));
            if refreshed || !needs_refresh {
                break work;
            }
            drop(work);
            refresh_turn_state(handle);
            refreshed = true;
        };
        let turn = handle.turn_state();
        if work
            .held
            .get(&lineage)
            .is_some_and(|held| held.refuses(&request, turn))
        {
            return Err(Held::STOPPED.into());
        }
        let mut schedule = work.schedules.get(&lineage).cloned().unwrap_or_default();
        prune(&mut schedule, now);
        let paces = matches!(request, Request::Wakeup { .. } | Request::StopWakeup);
        let stops_claimed = match &request {
            Request::Delete { id } => Some(Stop::Job(id.clone())),
            Request::Wakeup { .. } | Request::StopWakeup => Some(Stop::Wakeup),
            Request::Create { .. } | Request::List => None,
        };
        let in_handover = |firing: &Firing| {
            !firing.stopped
                && !firing.accepted
                && (turn.generation <= firing.turn || turn.scheduled == Some(false))
        };
        let mut outcome = match apply(&mut schedule, request, now) {
            Ok(outcome) => outcome,
            Err(error) => {
                if let Some(stop @ Stop::Job(id)) = &stops_claimed
                    && (work
                        .firing
                        .get(&lineage)
                        .is_some_and(|firing| in_handover(firing) && firing.matches(stop))
                        || work.pending.get(&lineage).is_some_and(|entry| {
                            entry.recovered
                                && entry.fire.stage == PendingFireStage::Sending
                                && entry.fire.claimed.matches(stop)
                        }))
                {
                    Outcome::Deleted { id: id.clone() }
                } else {
                    return Err(error);
                }
            }
        };
        if let Outcome::WakeupStopped { pending } = &mut outcome
            && !*pending
            && (work
                .firing
                .get(&lineage)
                .is_some_and(|firing| in_handover(firing) && firing.matches(&Stop::Wakeup))
                || work.pending.get(&lineage).is_some_and(|entry| {
                    entry.recovered
                        && entry.fire.stage == PendingFireStage::Sending
                        && entry.fire.claimed.matches(&Stop::Wakeup)
                }))
        {
            *pending = true;
        }
        let mut pending_cleared = false;
        if let Some(stop) = stops_claimed {
            if let Some(firing) = work.firing.get_mut(&lineage)
                && firing.matches(&stop)
            {
                firing.stopped = true;
            }
            if work
                .pending
                .get(&lineage)
                .is_some_and(|entry| entry.fire.claimed.matches(&stop))
            {
                work.pending.remove(&lineage);
                pending_cleared = true;
            }
        }
        if paces {
            // The agent said how its loop goes on.
            work.loops.remove(&lineage);
        }
        work.save_with_change(lineage, schedule, pending_cleared);
        drop(work);
        self.wake();
        Ok(outcome)
    }

    /// Stops what `stop` names of `lineage`'s schedule. The turn running in
    /// `handle`, or one a scheduled run is starting, may not schedule again
    /// what was stopped.
    fn stop(&self, lineage: Lineage, stop: &Stop, handle: Option<&chat::runtime::Handle>) {
        if let Some(handle) = handle {
            refresh_turn_state(handle);
        }
        let mut work = self.work();
        let schedule = work.schedules.get(&lineage).cloned().unwrap_or_default();
        let mut items = StoppedItems::of(stop, &schedule);
        if let Some(firing) = work.firing.get_mut(&lineage)
            && !firing.stopped
            && let Some(claimed) = &firing.claimed
            && claimed.matches(stop)
        {
            firing.stopped = true;
            items.add(claimed.stopped_items());
        }
        let pending_cleared = if let Some(entry) = work.pending.get(&lineage)
            && entry.fire.claimed.matches(stop)
        {
            items.add(entry.fire.claimed.stopped_items());
            work.pending.remove(&lineage);
            true
        } else {
            false
        };
        if !items.is_empty() {
            let running = handle
                .map(chat::runtime::Handle::turn_state)
                .filter(|turn| turn.running)
                .map(|turn| turn.generation);
            let firing = work.firing.get(&lineage).map(|firing| firing.turn);
            if running.is_some() || firing.is_some() {
                let held = work.held.entry(lineage).or_default();
                if let Some(through) = running {
                    held.add_running(through, items.clone());
                }
                if let Some(after) = firing {
                    held.add_starting(after, items);
                }
            }
        }
        if matches!(stop, Stop::Wakeup | Stop::All) {
            work.loops.remove(&lineage);
        }
        let mut stopped = schedule;
        let schedule_changed = stop.apply(&mut stopped);
        if schedule_changed || pending_cleared {
            work.save_with_change(lineage, stopped, pending_cleared);
        }
        drop(work);
        self.wake();
    }

    /// Lets what `run` names of what `lineage` missed run as soon as its
    /// conversation can take it.
    fn run_missed(&self, lineage: Lineage, run: &Stop) {
        let mut work = self.work();
        let mut schedule = work.schedules.get(&lineage).cloned().unwrap_or_default();
        for job in &mut schedule.jobs {
            if matches!(run, Stop::All) || matches!(run, Stop::Job(id) if *id == job.id) {
                job.missed = false;
            }
        }
        if let Some(wakeup) = schedule
            .wakeup
            .as_mut()
            .filter(|_| matches!(run, Stop::Wakeup | Stop::All))
        {
            wakeup.missed = false;
        }
        work.save(lineage, schedule);
        // A pass that read the conversation before its agent was resumed
        // would otherwise find it exited long enough to miss this again.
        work.exited.remove(&lineage);
        drop(work);
        self.wake();
    }

    /// Starts `due`'s turn in `chat` if the conversation can take it now,
    /// as the courier would start a message's: idle, with nothing the
    /// person queued or is about to send, no usage limit, and nothing one
    /// stopped that is about to go on. It is handed over only while still
    /// scheduled, and counts as starting until its turn does; see
    /// [`Work::firing`].
    fn fire(&self, host: &SharedHost, chat: &Live, due: &Due, now: u64) -> Fired {
        if !chat.handle.takes_courier() {
            return Fired::Waits;
        }
        if host.held_followups().is_held(chat.id) {
            return Fired::Waits;
        }
        let control = host.control_gate().clone();
        let Some(provider) = host.chat_presentation().provider(chat.id) else {
            return Fired::Waits;
        };
        if agent_execution::usage_limited(host, provider, &chat.handle, now) {
            return Fired::Waits;
        }
        // What the limit stopped comes first, once usage is back.
        if agent_execution::continuation::goes_on_soon(host, chat.lineage, now) {
            return Fired::Waits;
        }
        // Never wait behind shutdown's writer, which may be joining this
        // thread.
        let Some(_control) = control.try_shared() else {
            return Fired::Refused {
                error: "cagents is changing control".into(),
                handed_over: false,
                once_name: None,
                reused_once_name: false,
            };
        };
        // A confirmed update holds new work until it is installed; the
        // successor runs what came due meanwhile.
        if super::client::ensure_control_open(host).is_err()
            || agent_execution::mailbox::defers_for_update(host)
        {
            return Fired::Refused {
                error: "cagents takes no new work now".into(),
                handed_over: false,
                once_name: None,
                reused_once_name: false,
            };
        }
        let command = chat::Command::RunScheduled {
            prompt: chat::schedule::run_prompt(&due.prompt, due.at, now),
            wakeup: matches!(due.item, Item::Wakeup(_)),
        };
        let surviving_actor = chat.handle.surviving_once_actor();
        let mut handed_over = false;
        let mut stopped_meanwhile = false;
        let mut waits_for_retrying = false;
        let mut sent_once_name: Option<String> = None;
        let mut reused_once_name = false;
        let submitted = agent_execution::submit_work(Some(host), chat.id, &chat.handle, || {
            let once_name = {
                let mut work = self.work();
                let Some(before) = work
                    .schedules
                    .get(&due.lineage)
                    .cloned()
                    .filter(|schedule| due.item.prompt(schedule) == Some(due.prompt.as_str()))
                else {
                    stopped_meanwhile = true;
                    return Err(chat::runtime::Rejection::Refused(STOPPED_MEANWHILE.into()));
                };
                if work.pending.get(&due.lineage).is_some_and(|entry| {
                    !entry.recovered
                        && entry.fire.stage == PendingFireStage::Retrying
                        && surviving_actor == Some(entry.fire.actor_instance)
                        && entry.fire.claimed.still_present(Some(&before))
                        && !entry.fire.claimed.matches_due(due)
                }) {
                    waits_for_retrying = true;
                    return Err(chat::runtime::Rejection::Refused(
                        "A recovered scheduled run must retry first".into(),
                    ));
                }
                let mut after = before.clone();
                ran(&mut after, &due.item, now);
                let claimed = Claimed::of(&before, &after, &due.item);
                let mut reused = false;
                let pending =
                    surviving_actor
                        .zip(claimed.as_ref())
                        .map(|(actor_instance, claimed)| {
                            let existing = work
                                .pending
                                .get(&due.lineage)
                                .filter(|entry| {
                                    !entry.recovered
                                        && entry.fire.stage == PendingFireStage::Retrying
                                        && entry.fire.actor_instance == actor_instance
                                        && entry.fire.claimed.matches_due(due)
                                })
                                .map(|entry| entry.fire.once_name.clone());
                            let once_name = match existing {
                                Some(name) => {
                                    reused = true;
                                    name
                                }
                                None => format!("sched:{}", uuid::Uuid::new_v4()),
                            };
                            PendingFire {
                                stage: PendingFireStage::Sending,
                                claimed: claimed.clone(),
                                actor_instance,
                                once_name,
                            }
                        });
                let once_name = pending.as_ref().map(|pending| pending.once_name.clone());
                // Commit the consumed/advanced schedule (and pre-send intent
                // for surviving `takes_once` helpers) before handing the
                // command to the provider: a crash after delivery cannot fire
                // the same occurrence twice, and a crash before delivery to a
                // surviving helper recovers it exactly once via
                // `taken_and_pending`.
                work.commit_fire(due.lineage, after, pending).map_err(|error| {
                    tracing::warn!(lineage = %due.lineage, %error, "a schedule claim could not be saved before firing");
                    chat::runtime::Rejection::Refused(error)
                })?;
                let turn = chat.handle.turn_generation();
                handed_over = true;
                sent_once_name = once_name.clone();
                reused_once_name = reused;
                work.loop_turn(due, turn, claimed.as_ref().and_then(Claimed::wakeup));
                if let Some(previous) = work.firing.insert(
                    due.lineage,
                    Firing {
                        turn,
                        since: now,
                        claimed,
                        accepted: false,
                        stopped: false,
                    },
                ) && let Some(held) = work.held.get_mut(&due.lineage)
                {
                    // A fresh handover replaces any stale prior handover hold.
                    held.release_starting(previous.turn);
                    if held.is_empty() {
                        work.held.remove(&due.lineage);
                    }
                }
                once_name
            };
            chat.handle.try_command_once(command, once_name)
        });
        match submitted {
            Ok(()) => Fired::Ran {
                confirmed: true,
                once_name: sent_once_name,
            },
            Err(chat::runtime::Rejection::Refused(reason))
                if sent_once_name.is_some() && reason == chat::runtime::ALREADY_TAKEN =>
            {
                Fired::Ran {
                    confirmed: true,
                    once_name: sent_once_name,
                }
            }
            Err(chat::runtime::Rejection::Refused(_)) if stopped_meanwhile => Fired::Stopped,
            Err(chat::runtime::Rejection::Refused(_)) if waits_for_retrying => Fired::Waits,
            Err(chat::runtime::Rejection::Refused(error)) => Fired::Refused {
                error,
                handed_over,
                once_name: sent_once_name,
                reused_once_name,
            },
            Err(chat::runtime::Rejection::Unacknowledged(error)) => {
                tracing::warn!(chat = %chat.id, %error, "a scheduled run may not have started");
                Fired::Ran {
                    confirmed: false,
                    once_name: sent_once_name,
                }
            }
        }
    }
}

impl Work {
    /// Whether this computer lost the network it had, or may still be
    /// connecting. One that never has any may run its agents on a model of its
    /// own, which needs none.
    fn lost_network(&mut self, may_connect: bool) -> bool {
        self.had_network |= may_connect;
        !may_connect && (self.had_network || Instant::now() < self.network_by)
    }

    /// Notes that `due` is handed over after turn `after` of its conversation;
    /// see [`Self::loops`].
    fn loop_turn(&mut self, due: &Due, after: u64, wakeup: Option<&Wakeup>) {
        let Item::Wakeup(at) = due.item else {
            // A job's turn between two of the loop's leaves what is set again.
            self.loops
                .retain(|lineage, turn| *lineage != due.lineage || turn.again.is_some());
            return;
        };
        let last = self.loops.remove(&due.lineage);
        let Some(wakeup) = wakeup.cloned() else {
            return;
        };
        let failures = last
            .filter(|last| last.again == Some(at))
            .map_or(0, |last| last.failures);
        self.loops.insert(
            due.lineage,
            Loop {
                wakeup,
                after,
                failures,
                again: None,
            },
        );
    }

    /// Commits `schedule` and optional `pending` to `schedules.sqlite3` before
    /// updating in-memory state. Leaves in-memory state unchanged on storage
    /// failure.
    fn commit_fire(
        &mut self,
        lineage: Lineage,
        mut schedule: Schedule,
        pending: Option<PendingFire>,
    ) -> Result<(), String> {
        schedule.kept = !schedule.is_empty();
        let stored_schedule = (!schedule.is_empty()).then_some(&schedule);
        self.store
            .save_with_pending(lineage, stored_schedule, pending.as_ref())?;
        if schedule.is_empty() {
            self.schedules.remove(&lineage);
        } else {
            self.schedules.insert(lineage, schedule);
        }
        match pending {
            Some(fire) => {
                self.pending.insert(
                    lineage,
                    PendingEntry {
                        fire,
                        recovered: false,
                    },
                );
            }
            None => {
                self.pending.remove(&lineage);
            }
        }
        self.unsaved.remove(&lineage);
        Ok(())
    }

    /// Keeps `schedule` as `lineage`'s and saves it if it changed. One that
    /// cannot be saved is still kept, so a run never starts twice; see
    /// [`Self::save_again`].
    fn save(&mut self, lineage: Lineage, schedule: Schedule) {
        self.save_with_change(lineage, schedule, false);
    }

    /// As [`Self::save`], also persisting when `force_write` indicates the
    /// lineage's `pending` entry changed independently of `schedule`.
    fn save_with_change(&mut self, lineage: Lineage, mut schedule: Schedule, force_write: bool) {
        schedule.kept = !schedule.is_empty();
        let empty = Schedule::default();
        let schedule_changed = self.schedules.get(&lineage).unwrap_or(&empty) != &schedule;
        if !schedule_changed && !force_write {
            return;
        }
        if schedule_changed {
            if schedule.is_empty() {
                self.schedules.remove(&lineage);
            } else {
                self.schedules.insert(lineage, schedule);
            }
        }
        self.persist(lineage);
    }

    /// Clears a live `PendingFire` for `lineage` matching `once_name` and
    /// persists the updated row.
    fn clear_pending_matching(&mut self, lineage: Lineage, once_name: &str) {
        if self
            .pending
            .get(&lineage)
            .is_some_and(|entry| !entry.recovered && entry.fire.once_name == once_name)
        {
            self.pending.remove(&lineage);
            self.persist(lineage);
        }
    }

    fn persist(&mut self, lineage: Lineage) {
        match self.write(lineage) {
            Ok(()) => {
                self.unsaved.remove(&lineage);
            }
            Err(error) => {
                if self.unsaved.insert(lineage) {
                    tracing::warn!(%lineage, %error, "a schedule could not be saved");
                }
            }
        }
    }

    /// Saves what could not be saved before. Until then a restart would
    /// bring back what was stopped, and run again what ran.
    fn save_again(&mut self) {
        for lineage in std::mem::take(&mut self.unsaved) {
            if let Err(error) = self.write(lineage) {
                tracing::debug!(%lineage, %error, "a schedule still can't be saved");
                self.unsaved.insert(lineage);
            }
        }
    }

    /// Makes the store agree with what is kept for `lineage`.
    fn write(&self, lineage: Lineage) -> Result<(), String> {
        self.store.save_with_pending(
            lineage,
            self.schedules.get(&lineage),
            self.pending.get(&lineage).map(|entry| &entry.fire),
        )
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
    let (service, handle) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(handle) = state
            .chats
            .get(&chat)
            .map(|record| record.handle())
            .filter(|handle| !handle.is_completed() && handle.stops_schedule())
        else {
            return Err(NOT_NATIVE.into());
        };
        (service(host, "Scheduling through cagents")?, handle)
    };
    service.carry_out(lineage(host, chat)?, request, &handle)
}

/// Stops what the reader chose of `chat`'s schedule.
pub(super) fn stop(host: &SharedHost, chat: TerminalId, stop: &Stop) -> Result<(), String> {
    let (service, handle) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let handle = state.chats.get(&chat).map(|record| record.handle());
        (service(host, "Stopping scheduled runs")?, handle)
    };
    service.stop(lineage(host, chat)?, stop, handle.as_ref());
    Ok(())
}

/// Refreshes a retained helper's cached turn state before reading
/// [`chat::runtime::Handle::turn_state`], so a turn started or settled in the
/// helper is seen at once. No-op for local actors.
fn refresh_turn_state(handle: &chat::runtime::Handle) {
    let _ = handle.refresh_retained_state_until(Instant::now() + TURN_REFRESH_TIMEOUT);
}

/// Runs what the reader chose of what `chat`'s agent missed while it had
/// exited, as soon as the conversation can take it.
pub(super) fn run_missed(host: &SharedHost, chat: TerminalId, run: &Stop) -> Result<(), String> {
    let service = service(host, "Running a missed scheduled run")?;
    service.run_missed(lineage(host, chat)?, run);
    Ok(())
}

/// Notes that the reader closed `chat`'s conversation for good: its
/// schedule goes with it, unless another session of its lineage runs.
pub(super) fn closed(host: &SharedHost, chat: TerminalId) {
    if let Some(service) = host.services().schedules() {
        service.closed(chat);
    }
}

/// The schedules service, or why `what` is unavailable without it.
fn service(host: &SharedHost, what: &str) -> Result<Handle, String> {
    match host.services().schedules_state() {
        (Some(service), _) => Ok(service),
        (None, Some(error)) => Err(format!(
            "{what} is unavailable: cagents could not open its schedules ({error}). It keeps \
             trying."
        )),
        (None, None) => Err(format!(
            "{what} is unavailable while cagents starts or stops."
        )),
    }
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

/// When each job and the wakeup of `schedule` runs by itself: what was
/// missed waits for the reader.
fn unmissed(schedule: &Schedule) -> impl Iterator<Item = u64> + '_ {
    schedule
        .jobs
        .iter()
        .filter(|job| !job.missed)
        .filter_map(|job| job.next_at)
        .chain(
            schedule
                .wakeup
                .iter()
                .filter(|wakeup| !wakeup.missed)
                .map(|wakeup| wakeup.at),
        )
}

/// What of `schedule` is due at `now` and runs by itself, the earliest
/// first, and when it came due.
fn due(schedule: &Schedule, now: u64) -> Option<(Item, u64)> {
    let job = schedule
        .jobs
        .iter()
        .filter(|job| !job.missed)
        .filter_map(|job| Some((job.next_at.filter(|at| *at <= now)?, job)))
        .min_by_key(|(at, _)| *at);
    let wakeup = schedule
        .wakeup
        .as_ref()
        .filter(|wakeup| !wakeup.missed)
        .map(|wakeup| wakeup.at)
        .filter(|at| *at <= now);
    match (job, wakeup) {
        (Some((at, _)), Some(wakeup)) if wakeup <= at => Some((Item::Wakeup(wakeup), wakeup)),
        (Some((at, job)), _) => Some((Item::Job(job.id.clone()), at)),
        (None, Some(wakeup)) => Some((Item::Wakeup(wakeup), wakeup)),
        (None, None) => None,
    }
}

/// What became of a scheduled run.
enum Fired {
    /// The conversation took it, or may have: it never runs twice.
    /// `confirmed` is false on `Rejection::Unacknowledged`, where a retained
    /// `PendingFire` stays on disk until the turn starts or a restart
    /// reconciles it.
    Ran {
        confirmed: bool,
        once_name: Option<String>,
    },
    /// The conversation can't take it yet; it runs once it can.
    Waits,
    /// The reader stopped it after it came due, before it was handed over.
    Stopped,
    /// The conversation or the daemon refused it before it could start.
    /// `handed_over` is true only when `fire` recorded a new `Work::firing`
    /// entry for this attempt.
    Refused {
        error: String,
        handed_over: bool,
        once_name: Option<String>,
        reused_once_name: bool,
    },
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

/// Marks each one-time job and the wakeup that came due by `now` missed,
/// while the agent has exited.
fn miss(schedule: &mut Schedule, now: u64) {
    for job in &mut schedule.jobs {
        if !job.recurring && job.next_at.is_some_and(|at| at <= now) {
            job.missed = true;
        }
    }
    if let Some(wakeup) = schedule.wakeup.as_mut().filter(|wakeup| wakeup.at <= now) {
        wakeup.missed = true;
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

/// Drops what can no longer run at `now`: a recurring job that expired. A
/// one-time job and the wakeup wait for their conversation.
fn prune(schedule: &mut Schedule, now: u64) {
    schedule
        .jobs
        .retain(|job| job.pending(now, true) && job.next_at.is_some());
}

/// `request` without the note of a late run that its prompt may have copied
/// from the prompt it was run with; see [`chat::schedule::run_prompt`].
fn without_late_note(request: Request) -> Request {
    let unnoted = |prompt: String| chat::schedule::without_late_note(&prompt).to_owned();
    match request {
        Request::Create {
            cron,
            prompt,
            recurring,
        } => Request::Create {
            cron,
            prompt: unnoted(prompt),
            recurring,
        },
        Request::Wakeup {
            seconds,
            reason,
            prompt,
        } => Request::Wakeup {
            seconds,
            reason,
            prompt: unnoted(prompt),
        },
        request => request,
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
            // A one-time job's cron would be worded as though it repeated.
            let words = recurring
                .then(|| crate::automations::schedule::cadence(&cron))
                .flatten();
            let job = ScheduledJob {
                id: new_id(schedule),
                description: words.unwrap_or_else(|| cron.clone()),
                cron,
                prompt,
                recurring,
                durable: false,
                next_at: Some(next),
                expires_at: recurring.then(|| now.saturating_add(RECURRING_LIFETIME_MS)),
                missed: false,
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
                missed: false,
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
