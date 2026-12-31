//! One sleeping coordinator owns schedule deadlines and bounded precheck
//! observations. Provider execution stays in the shared execution service.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use rustix::fs as rfs;
use uuid::Uuid;

use super::{
    notification_event, notifications,
    precheck::worker::{
        LaunchError, Request, Status, Worker, is_retirement_staging_name, open_precheck_census,
        reclaim_retirement_staging,
    },
    schedule::Compiled,
    service, sign_in_notices,
};
use crate::{
    automations::{
        AWAITING_RETRY, Automation, Firing, FiringState, SessionMode, SkipReason, StartProblem,
        Trigger, TriggerId, When,
        new_candidates::{self, NewCandidate},
    },
    host::{
        agent_execution::{self, continuation::Routed},
        chat::Availability,
        model::{
            AccountRoute, AutomationsChanged, Claimed, Registry, SlotRetry, Started,
            UnlaunchedPrecheck,
            automation_candidates::{Given, Watcher},
            automation_merges::Listener,
            steward_queue::Steward,
        },
        state::{HostLock, SharedHost},
        torture_fault,
    },
    prompt_data::{Prompt, clipped},
};

#[derive(Default)]
struct WakeState {
    generation: u64,
    stopped: bool,
    history_retry: Option<Instant>,
}

/// Why an automation that goes on in the same chat stops after its provider
/// exited in the middle of two runs of it in a row, and what to do.
const EXITED_AGAIN: &str = "Its provider ended in the middle of two runs in a row, so its chat may be what stops it. End the chat, then turn the automation on again. Its next run starts a new chat.";

#[derive(Default)]
struct Wake {
    state: Mutex<WakeState>,
    changed: Condvar,
}

impl Wake {
    fn notify(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.generation = state.generation.wrapping_add(1);
        self.changed.notify_all();
    }
    fn wait(&self, observed: u64, timeout: Option<Duration>) -> bool {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let state = match timeout {
            Some(timeout) => {
                self.changed
                    .wait_timeout_while(state, timeout, |s| !s.stopped && s.generation == observed)
                    .unwrap_or_else(|p| p.into_inner())
                    .0
            }
            None => self
                .changed
                .wait_while(state, |s| !s.stopped && s.generation == observed)
                .unwrap_or_else(|p| p.into_inner()),
        };
        !state.stopped
    }
}

struct Inner {
    host: Weak<HostLock>,
    registry: agent_execution::SharedRegistry,
    root: PathBuf,
    wake: Wake,
    workers: Mutex<BTreeMap<Uuid, Worker>>,
    // A claim made off the scheduler thread becomes durable before its
    // launch (precheck worker or accepted run dispatch) completes. Only this
    // daemon's exact in-flight launches defer recovery and unsent retry.
    launching: Mutex<BTreeSet<Uuid>>,
    // One lazy startup census catches receipts left after a committed result
    // followed by daemon loss. Each wake visits at most 32 entries.
    cleanup: Mutex<Option<rfs::Dir>>,
    // Only transactionally pending source edges are transferred. Original
    // journal receipts stay owned until exact source acknowledgement succeeds.
    attention: Mutex<AttentionTransfer>,
    // The independent no-run lifecycle transfer owns its original receipt.
    notifications: Mutex<notifications::Transfer>,
    sign_in_notices: Mutex<sign_in_notices::Transfer>,
    // When each firing waiting for an agent slot next asks for it on the
    // timer. The firing is the durable part: a daemon that restarts finds it
    // and starts afresh.
    slots: Mutex<BTreeMap<Uuid, SlotBackoff>>,
    // The runs that could not start, with nothing sent, by run. As with
    // `slots`, a daemon that restarts finds the runs and starts afresh.
    unsent: Mutex<BTreeMap<crate::model::RunId, Unsent>>,
    // The idle agents whose provider couldn't be stopped when they outlived
    // their reuse time, already reported, so each is reported once.
    unretired: Mutex<BTreeSet<crate::model::AgentId>>,
    // Each `(bot_id, execution_revision, trigger_index)` shell command trigger
    // of the bots that are on, and of others whose output no run took up.
    command_triggers: Mutex<CommandTriggers>,
    // Where those are kept for the next daemon. Held while it is written, and
    // never taken under `command_triggers`.
    trigger_file: Mutex<Option<TriggerFile>>,
    // Currently executing shell command triggers (bounded by
    // MAX_CONCURRENT_PRECHECKS) with per-trigger cancel flags and thread handles.
    command_in_flight: Mutex<CommandTriggersInFlight>,
}

/// A bot, its execution revision and which of its triggers it is.
type CommandTriggerKey = (Uuid, u64, TriggerId);
type CommandTriggers = BTreeMap<CommandTriggerKey, CommandTrigger>;

/// The shortest interval whose checks are each written down. A daemon that
/// restarts simply checks the more frequent ones again.
const REMEMBERED_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// How long after a run ended the same output starts another: what it lists may
/// have come during that run, or the run may have failed. Doubles with each run
/// that changed nothing, up to [`UNCHANGED_WAIT_MOST`].
const UNCHANGED_WAIT: Duration = Duration::from_secs(5 * 60);
const UNCHANGED_WAIT_MOST: Duration = Duration::from_secs(60 * 60);

/// How many runs a command starts one soon after another before it rests for
/// [`REST`] after each. Each [`REST`] without a run takes one off the count.
const RUNS_IN_A_ROW: u32 = 5;
const REST: Duration = Duration::from_secs(5 * 60);
const RESTS: &str =
    "It started several runs in a row, so its next check is 5 minutes after the last run ended.";
/// What the bot says while output has no run, with why.
const WAITS: &str = "What it found waits for a run to start.";
const MAY_BE_LOST: &str = "The run that was given what it found was cut off, and may not have used it. Open that run to see what it was.";
const WAITS_FOR_RUN: &str = "What it found waits for the run under way to end.";
const WAITS_FOR_DAEMON: &str = "What it found waits until cagents has finished updating.";
const WAITS_FOR_BOT: &str = "It holds what its command found before it was paused, and starts a run with it when turned on.";

/// A command's intervals and waits count time the computer spends asleep.
/// Read the boot clock alongside an ordinary instant. The latter keeps the
/// checks going even when the boot clock can't be read on either occasion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TriggerTime {
    boot: Option<Duration>,
    awake: Instant,
}

impl TriggerTime {
    fn now() -> Self {
        Self {
            boot: crate::process::clock::since_boot().ok(),
            awake: Instant::now(),
        }
    }

    fn after(self, wait: Duration) -> Self {
        let Some(awake) = self.awake.checked_add(wait) else {
            // A wait from a damaged file is due now.
            return self;
        };
        Self {
            boot: self.boot.and_then(|up| up.checked_add(wait)),
            awake,
        }
    }

    fn since(self, earlier: Self) -> Duration {
        match (self.boot, earlier.boot) {
            (Some(now), Some(then)) => now.saturating_sub(then),
            _ => self.awake.saturating_duration_since(earlier.awake),
        }
    }

    fn later(self, other: Self) -> Self {
        if self.since(other).is_zero() {
            other
        } else {
            self
        }
    }
}

/// A shell command trigger between its checks.
struct CommandTrigger {
    due: TriggerTime,
    /// What `due` is the time of, once its bot was seen to have it.
    checks: Option<Checks>,
    started: Option<StartedRun>,
    in_a_row: u32,
    /// Whether its command was started and hasn't been heard of since. A daemon
    /// that ends meanwhile leaves that check to the next one.
    checking: bool,
    /// Since when no run of its own has counted against `in_a_row`.
    quiet_since: Option<TriggerTime>,
    /// Why it starts nothing, for its bot to say.
    note: Option<String>,
    /// What its command found, until a run takes it up: the command may have
    /// taken it from where it was, so it isn't run again before that.
    held: Option<Held>,
    /// While the same command still prints exactly what the person gave up.
    discarded: Option<Discarded>,
}

/// A trigger command with its times, and where it runs. It stays due when it was
/// for as long as these stay. The revision they are from can't say, as history
/// keeps only those that something ran under.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Checks {
    trigger: When,
    directory: PathBuf,
}

/// The command of a trigger, and where it runs. What it found belongs to its
/// bot for as long as these stay, whatever else of the bot changes.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct TriggerCommand {
    command: String,
    directory: PathBuf,
}

/// Remember the command and the digest of its full output, never the text
/// the person discarded. A fault or a nonzero exit says nothing new.
struct Discarded {
    from: TriggerCommand,
    digest: blake3::Hash,
}

impl Discarded {
    fn matches(&self, from: &TriggerCommand, output: &TriggerOutput) -> bool {
        self.from == *from && self.digest == output.digest
    }
}

/// Output of a trigger command that no run has taken up.
#[derive(Clone)]
struct Held {
    /// Which item the person can discard. Two commands may print the same
    /// thing, and asking again for a run may change its request.
    found: Uuid,
    /// What its run is asked for with, so that asking again starts no second.
    request: Uuid,
    /// The run claimed with that, until it is known whether it took this up.
    run: Option<Uuid>,
    output: TriggerOutput,
    from: TriggerCommand,
    source: String,
    refusals: u32,
    retry: TriggerTime,
}

impl Held {
    const FIRST: Duration = Duration::from_secs(5);
    const LONGEST: Duration = Duration::from_secs(5 * 60);

    fn new(output: TriggerOutput, from: TriggerCommand, source: String, now: TriggerTime) -> Self {
        let request = Uuid::new_v4();
        Self {
            found: request,
            request,
            run: None,
            output,
            from,
            source,
            refusals: 0,
            retry: now,
        }
    }

    fn refused(&mut self, now: TriggerTime) {
        self.retry = now.after(
            Self::FIRST
                .saturating_mul(1 << self.refusals.min(16))
                .min(Self::LONGEST),
        );
        self.refusals = self.refusals.saturating_add(1);
    }

    /// As [`Self::refused`], where asking left a failed run in the history, so
    /// it is asked for as seldom as output that hasn't changed.
    fn failed(&mut self, now: TriggerTime) {
        self.retry = now.after(
            UNCHANGED_WAIT
                .saturating_mul(1 << self.refusals.min(16))
                .min(UNCHANGED_WAIT_MOST),
        );
        self.refusals = self.refusals.saturating_add(1);
    }
}

/// A worker can claim only the item it started with, under that very
/// trigger and revision. A retry or an edit may have replaced it.
fn still_held(
    timers: &mut CommandTriggers,
    key: CommandTriggerKey,
    request: Uuid,
) -> Option<&mut Held> {
    timers
        .get_mut(&key)?
        .held
        .as_mut()
        .filter(|held| held.request == request)
}

/// The trigger whose output is asked for with `request`, wherever it is now.
fn holding(timers: &mut CommandTriggers, request: Uuid) -> Option<&mut CommandTrigger> {
    timers.values_mut().find(|trigger| {
        trigger
            .held
            .as_ref()
            .is_some_and(|held| held.request == request)
    })
}

/// What became of the run that held output was asked for with.
enum Asked {
    /// Nothing was sent to its agent yet.
    UnderWay(Uuid),
    /// An agent has the output, or a person gave it up. None is a run that has
    /// left the history.
    TakenUp(Option<Uuid>),
    /// It was cut off, and nobody can tell whether an agent has the output.
    Unsure(Uuid),
    /// It ended with nothing sent.
    Unsent { why: String, failed: bool },
}

fn waits_because(why: &str) -> String {
    format!("{WAITS} {why}").trim_end().to_owned()
}

/// The last run that a trigger command started.
struct StartedRun {
    run: Uuid,
    /// Of the output that started it.
    digest: blake3::Hash,
    /// How many runs before it the same output started.
    repeats: u32,
    /// When it was first seen to be over.
    ended: Option<TriggerTime>,
}

impl StartedRun {
    /// Whether its output may start another run, though it hasn't changed.
    fn may_repeat(&self, now: TriggerTime) -> bool {
        let wait = UNCHANGED_WAIT
            .saturating_mul(2_u32.saturating_pow(self.repeats))
            .min(UNCHANGED_WAIT_MOST);
        self.ended.is_some_and(|ended| now.since(ended) >= wait)
    }
}

impl CommandTrigger {
    fn new(due: TriggerTime) -> Self {
        Self {
            due,
            checks: None,
            started: None,
            in_a_row: 0,
            checking: false,
            quiet_since: None,
            note: None,
            held: None,
            discarded: None,
        }
    }

    /// An earlier revision or a late file read mustn't restore output
    /// the person has since discarded.
    fn gave_up(&self, held: &Held) -> bool {
        self.discarded
            .as_ref()
            .is_some_and(|discarded| discarded.matches(&held.from, &held.output))
    }

    /// A discard read late still applies unless something else has taken
    /// its place. A run that has already claimed the item gets to keep it.
    fn carry_discard(&mut self, discarded: Discarded) {
        if self.discarded.is_some() {
            return;
        }
        if let Some(held) = &self.held {
            if held.run.is_some() || !discarded.matches(&held.from, &held.output) {
                return;
            }
            self.held = None;
            self.note = None;
        } else if self.started.is_some() {
            return;
        }
        self.discarded = Some(discarded);
    }

    /// Takes up which run its bot has under way, if any.
    fn seen_with(&mut self, active: Option<Uuid>, now: TriggerTime) {
        if let Some(started) = &mut self.started {
            if active == Some(started.run) {
                // Its bot was read before it began.
                if started.ended.take().is_some() {
                    self.quiet_since = None;
                    self.note = None;
                }
            } else if active.is_none() && started.ended.is_none() {
                started.ended = Some(now);
                self.quiet_since = Some(now);
                // The command isn't even run while it rests, so that one that
                // takes what it prints from somewhere loses nothing.
                if self.in_a_row >= RUNS_IN_A_ROW {
                    self.due = self.due.later(now.after(REST));
                    self.note = Some(RESTS.into());
                }
            }
        }
        while self.in_a_row > 0
            && let Some(since) = &mut self.quiet_since
            && now.since(*since) >= REST
        {
            *since = since.after(REST);
            self.in_a_row -= 1;
        }
    }

    /// The run that `output` started already.
    fn started_by(&self, output: &TriggerOutput) -> Option<Uuid> {
        self.started
            .as_ref()
            .filter(|started| started.digest == output.digest)
            .map(|started| started.run)
    }

    /// Takes up what a check found, and says whether to start a run. `skipped`
    /// is whether the run that the same output started was skipped, which
    /// leaves the output as new as it was.
    fn checked(
        &mut self,
        from: &TriggerCommand,
        found: &Result<TriggerOutput, TriggerFailure>,
        skipped: bool,
        now: TriggerTime,
    ) -> bool {
        let lost = self.note.take().filter(|note| note == MAY_BE_LOST);
        if skipped {
            // It was no run, so nothing waits or rests on its account.
            self.started = None;
            self.in_a_row = self.in_a_row.saturating_sub(1);
        }
        match found {
            Ok(output) => {
                if self
                    .discarded
                    .as_ref()
                    .is_some_and(|discarded| discarded.matches(from, output))
                {
                    return false;
                }
                self.discarded = None;
                let waits = self.started.as_ref().is_some_and(|started| {
                    started.digest == output.digest && !started.may_repeat(now)
                });
                if waits {
                    self.note = Some("Its output hasn't changed since the last run.".into());
                }
                !waits
            }
            Err(failure) => {
                self.note = failure.fault();
                if self.note.is_none() {
                    // That is said until another run starts.
                    self.note = lost;
                    // It says that there is nothing to do, so the same output
                    // is news again. A check that couldn't be made doesn't tell.
                    if matches!(failure, TriggerFailure::Exited(_)) {
                        self.started = None;
                    }
                }
                false
            }
        }
    }

    /// Settles what it holds by what became of the run asked for with it.
    fn settle(&mut self, asked: Asked, now: TriggerTime) {
        let Some(held) = &mut self.held else {
            return;
        };
        match asked {
            Asked::UnderWay(run) => {
                held.run = Some(run);
                self.note = None;
            }
            Asked::TakenUp(Some(run)) => self.taken_up(run),
            Asked::Unsure(run) => {
                self.taken_up(run);
                self.note = Some(MAY_BE_LOST.into());
            }
            Asked::TakenUp(None) => {
                self.held = None;
                self.note = None;
            }
            Asked::Unsent { why, failed } => {
                // That request is spent.
                held.request = Uuid::new_v4();
                held.run = None;
                if failed {
                    held.failed(now);
                } else {
                    held.refused(now);
                }
                self.note = Some(waits_because(&why));
            }
        }
    }

    /// `run` has what it held.
    fn taken_up(&mut self, run: Uuid) {
        if let Some(held) = self.held.take() {
            self.note = None;
            self.started(run, held.output.digest);
        }
    }

    /// `output` started `run`.
    fn started(&mut self, run: Uuid, digest: blake3::Hash) {
        let repeats = self
            .started
            .as_ref()
            .filter(|before| before.digest == digest)
            .map_or(0, |before| before.repeats.saturating_add(1));
        self.in_a_row = self.in_a_row.saturating_add(1).min(RUNS_IN_A_ROW);
        self.quiet_since = None;
        self.started = Some(StartedRun {
            run,
            digest,
            repeats,
            ended: None,
        });
    }
}

/// What a trigger command that succeeded wrote.
#[derive(Debug, Clone)]
struct TriggerOutput {
    /// As much of it as a run is told.
    text: String,
    /// Of all of it, so that something new past what a run is told counts.
    digest: blake3::Hash,
}

/// Why a trigger command didn't succeed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TriggerFailure {
    /// Mostly how it says that there is nothing to do.
    Exited(i32),
    Killed,
    TimedOut(u64),
    Folder,
    NotRun,
    /// The daemon is stopping, or the bot was paused or changed.
    Stopped,
}

impl TriggerFailure {
    /// What is wrong, as its bot says it, unless nothing clearly is.
    fn fault(&self) -> Option<String> {
        Some(match self {
            Self::Exited(126) => "Its command can't be run (exit code 126).".into(),
            Self::Exited(127) => "Its command wasn't found (exit code 127).".into(),
            // How a shell says that a signal ended what it ran.
            Self::Killed | Self::Exited(129..=192) => "Its command was ended by a signal.".into(),
            Self::TimedOut(seconds) => {
                format!("Its command took longer than {seconds} seconds.")
            }
            Self::Folder => "Its folder can't be opened, or was replaced.".into(),
            Self::NotRun => "Its command couldn't be started.".into(),
            Self::Exited(_) | Self::Stopped => return None,
        })
    }
}

#[derive(Default)]
struct CommandTriggersInFlight {
    active: BTreeMap<CommandTriggerKey, Arc<AtomicBool>>,
    threads: Vec<JoinHandle<()>>,
}

impl CommandTriggersInFlight {
    fn prune_finished(&mut self) {
        let mut remaining = Vec::with_capacity(self.threads.len());
        for handle in self.threads.drain(..) {
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                remaining.push(handle);
            }
        }
        self.threads = remaining;
    }

    fn cancel_all(&mut self) {
        for flag in self.active.values() {
            flag.store(true, Ordering::Release);
        }
    }

    fn cancel_except(&mut self, live: &BTreeSet<CommandTriggerKey>) {
        for (key, flag) in &self.active {
            if !live.contains(key) {
                flag.store(true, Ordering::Release);
            }
        }
    }

    fn take_threads(&mut self) -> Vec<JoinHandle<()>> {
        std::mem::take(&mut self.threads)
    }
}

/// RAII drop guard that removes an in-flight shell command trigger entry even
/// on early return or thread panic.
struct CommandTriggerGuard {
    inner: Arc<Inner>,
    key: CommandTriggerKey,
    cancel: Arc<AtomicBool>,
}

impl Drop for CommandTriggerGuard {
    fn drop(&mut self) {
        let mut in_flight = self
            .inner
            .command_in_flight
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if in_flight
            .active
            .get(&self.key)
            .is_some_and(|existing| Arc::ptr_eq(existing, &self.cancel))
        {
            in_flight.active.remove(&self.key);
        }
    }
}

/// When a firing refused for the agent concurrency limit asks again without
/// being told a slot is free. A run that ends wakes the scheduler, which
/// then starts the firing at once; this timer is for what frees a slot
/// without a wake, such as a raised limit. Its delay doubles with each
/// refusal, so a long wait costs few transactions.
#[derive(Clone, Copy)]
struct SlotBackoff {
    refusals: u32,
    retry: Instant,
    failed: bool,
}

impl SlotBackoff {
    const FIRST: Duration = Duration::from_secs(2);
    const LONGEST: Duration = Duration::from_secs(60);

    fn refused(previous: Option<Self>, now: Instant) -> Self {
        let refusals = previous.map_or(1, |backoff| backoff.refusals.saturating_add(1));
        Self {
            refusals,
            retry: now + Self::delay(refusals),
            failed: false,
        }
    }

    fn delay(refusals: u32) -> Duration {
        Self::FIRST
            .saturating_mul(1 << refusals.saturating_sub(1).min(16))
            .min(Self::LONGEST)
    }
}

/// When a run that could not start is tried again. Nothing of it was sent, so
/// trying again repeats nothing.
#[derive(Clone, Copy)]
struct Unsent {
    failures: usize,
    retry: Instant,
    /// Handed to its agent. Found unsent after that, it failed once more.
    starting: bool,
}

impl Unsent {
    /// What stops an agent from starting mostly passes within a minute; what
    /// hasn't after these needs a person, who then sees the run fail once.
    const DELAYS: [Duration; 4] = [
        Duration::from_secs(15),
        Duration::from_secs(60),
        Duration::from_secs(5 * 60),
        Duration::from_secs(15 * 60),
    ];
    /// How soon to ask again for a conversation that has other work.
    const BUSY: Duration = Duration::from_secs(60);

    /// The run failed to start, or outlived the daemon that would have
    /// started it. `None` once it has been tried often enough.
    fn failed(previous: Option<Self>, now: Instant) -> Option<Self> {
        let failures = previous.map_or(0, |unsent| unsent.failures);
        Some(Self {
            failures: failures + 1,
            retry: now + *Self::DELAYS.get(failures)?,
            starting: false,
        })
    }
}

#[derive(Clone)]
pub(in crate::host) struct Handle(Arc<Inner>);

struct PendingLaunch<'a> {
    inner: &'a Inner,
    firing: Uuid,
}

impl Drop for PendingLaunch<'_> {
    fn drop(&mut self) {
        self.inner
            .launching
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.firing);
    }
}

pub(in crate::host) struct Broker {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
    /// Tells windows when automations change, for as long as this broker runs.
    _notices: Option<super::changes::Notices>,
}

/// Has windows read again what the triggers of bots say. None of it is in the
/// database, whose commits would tell them.
fn tell_windows(host: &SharedHost) {
    host.watchers()
        .notify_window_watchers(crate::terminal_ipc::ServerMessage::AutomationsChanged);
}

/// How often the scheduler rechecks while it holds an active firing or a
/// precheck worker, whose retries no other event announces.
const OWNED_WORK_RECHECK: Duration = Duration::from_secs(60);

/// How often to check for a sleep or a clock change while waiting on a timer.
const RECHECK_CLOCK: Duration = Duration::from_secs(60);

fn warn_slot_retry(firing: Uuid, error: &str) {
    let diagnostic: String = error
        .chars()
        .flat_map(char::escape_default)
        .take(512)
        .collect();
    tracing::warn!(%firing, error = %diagnostic, "cannot start an automation firing that waits for an agent slot");
}

fn warn_history_maintenance(error: &str) {
    let diagnostic: String = error
        .chars()
        .flat_map(char::escape_default)
        .take(512)
        .collect();
    tracing::warn!(error = %diagnostic, "automation history maintenance is temporarily unavailable");
}

impl Broker {
    pub(super) fn start(host: &SharedHost, root: PathBuf) -> Result<Self, String> {
        let cleanup = open_precheck_census(&root).map_err(|error| error.to_string())?;
        let registry = agent_execution::registry(host)?;
        let database = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .path()
            .to_owned();
        let changed = AutomationsChanged::for_database(&database);
        let notices = super::changes::Notices::start(Arc::downgrade(host), changed, database)
            .inspect_err(|error| {
                tracing::warn!(%error, "windows will not see automations change until they are read again");
            })
            .ok();
        // Registry admission already succeeded. Optional history housekeeping
        // must not prevent durable delivery or normal coordinator startup.
        let now = service::now()?;
        if let Err(error) = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .maintain_automation_history(now)
        {
            warn_history_maintenance(&error);
        }
        let trigger_file = root.with_file_name(trigger_file::NAME);
        let (trigger_file, command_triggers) =
            TriggerFile::open(trigger_file, TriggerTime::now(), service::now()?);
        let handle = Handle(Arc::new(Inner {
            host: Arc::downgrade(host),
            registry,
            root,
            wake: Wake::default(),
            workers: Mutex::new(BTreeMap::new()),
            launching: Mutex::default(),
            cleanup: Mutex::new(Some(cleanup)),
            attention: Mutex::default(),
            notifications: Mutex::default(),
            sign_in_notices: Mutex::default(),
            slots: Mutex::default(),
            unsent: Mutex::default(),
            unretired: Mutex::default(),
            command_triggers: Mutex::new(command_triggers),
            trigger_file: Mutex::new(Some(trigger_file)),
            command_in_flight: Mutex::default(),
        }));
        let owner = handle.clone();
        let thread = std::thread::Builder::new()
            .name("automation-scheduler".into())
            .spawn(move || owner.run())
            .map_err(|e| e.to_string())?;
        Ok(Self {
            handle,
            thread: Some(thread),
            _notices: notices,
        })
    }
    pub(super) fn handle(&self) -> Handle {
        self.handle.clone()
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.handle
            .0
            .wake
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stopped = true;
        self.handle.0.wake.changed.notify_all();
        let trigger_threads = {
            let mut in_flight = self
                .handle
                .0
                .command_in_flight
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            in_flight.cancel_all();
            in_flight.take_threads()
        };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let remaining_threads = {
            let mut in_flight = self
                .handle
                .0
                .command_in_flight
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            in_flight.cancel_all();
            in_flight.take_threads()
        };
        for thread in trigger_threads.into_iter().chain(remaining_threads) {
            let _ = thread.join();
        }
        // Dedicated precheck owners retain their deadline after daemon exit;
        // dropping a controller is not evidence that shell descendants ended.
    }
}

/// Starts an accepted run: in `directory`, the automation's own as it was just
/// confirmed to be, unless the run is about work in another one, which is
/// opened and checked as for any agent. One that goes on in a chat a person
/// used waits until nothing is under way there, unless somebody waits for its
/// answer to a prompt.
fn dispatch_run(
    host: &SharedHost,
    definition: &crate::automations::Definition,
    trigger: &Trigger,
    accepted: crate::agent_execution::Accepted,
    directory: Arc<std::fs::File>,
) -> Result<(), String> {
    let registry = agent_execution::registry(host)?;
    let person_used = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .run_puts_chat_back(&accepted.agent, accepted.run.id)?
        .is_some();
    if person_used {
        use crate::agent_execution::Start;
        return match agent_execution::start(host, &accepted) {
            Ok(Start::Queued { .. }) if trigger.answers_prompts() => {
                Err(agent_execution::CONVERSATION_BUSY.into())
            }
            Ok(Start::Queued { .. }) => registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .unsent_run_says(accepted.run.id, agent_execution::CONVERSATION_BUSY),
            Ok(Start::Sent { .. }) => Ok(()),
            Err(error) => {
                // One it ended says so itself, and one it left is tried again.
                let left = registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .agent_run_is_queued(accepted.run.id)?;
                tracing::warn!(run = %accepted.run.id, %error, left, "an automation's run did not go on in its chat");
                Ok(())
            }
        };
    }
    if accepted.agent.spec.target.directory == definition.agent.target.directory {
        agent_execution::dispatch_accepted_in_directory(host, accepted, directory)
    } else {
        agent_execution::dispatch_accepted(host, accepted)
    }
}

impl Handle {
    pub(super) fn wake(&self) {
        self.0.wake.notify();
    }

    /// Called by the management dispatcher while it holds shared control admission.
    pub(super) fn cancel(&self, id: Uuid, firing: Uuid) -> Result<(), String> {
        let host = self.0.host.upgrade().ok_or("The daemon is stopping")?;
        let detail = {
            let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
            let automation = registry.automation(id)?;
            let detail = registry.automation_run_detail(firing)?;
            if !automation.holds(firing) || detail.firing.automation != id {
                return Err("This firing no longer owns the automation".into());
            }
            detail
        };
        let result = if let Some(run) = detail.run {
            agent_execution::cancel_agent_run_under_control(&host, &run)
        } else {
            self.0
                .registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .cancel_unstarted_automation_firing(id, firing, service::now()?)
                .map(|_| ())
        };
        self.wake();
        result
    }

    pub(super) fn run_now(
        &self,
        id: Uuid,
        revision: u64,
        request: Uuid,
        confirmed: bool,
        shown_command: Option<u64>,
        external: Option<crate::automations::ExternalTrigger>,
    ) -> Result<Firing, service::Error> {
        self.run_now_inner(
            id,
            revision,
            request,
            confirmed,
            shown_command,
            None,
            external,
        )
    }

    /// `own_trigger` is the bot's own trigger whose command starts the run,
    /// which takes its output without an external trigger, and for which nobody
    /// was shown a saved command.
    #[allow(clippy::too_many_arguments)]
    fn run_now_inner(
        &self,
        id: Uuid,
        revision: u64,
        request: Uuid,
        confirmed: bool,
        shown_command: Option<u64>,
        own_trigger: Option<TriggerId>,
        external: Option<crate::automations::ExternalTrigger>,
    ) -> Result<Firing, service::Error> {
        if !confirmed {
            return Err(
                "Confirm this automation's target, account and permissions before running it"
                    .into(),
            );
        }
        if let Some(ref payload) = external {
            payload.validate()?;
        }
        if let Some(previous) = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .previous_manual_automation_firing(id, revision, request)?
        {
            return Ok(previous);
        }
        let host = self.0.host.upgrade().ok_or("The daemon is stopping")?;
        // A run started now would be a new turn a confirmed update has to
        // wait for or interrupt, as a person's new agent launch would.
        if agent_execution::mailbox::defers_for_update(&host) {
            return Err(service::Error::UpdateInProgress);
        }
        let (automation, identity) = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_for_start(id)?;
        if automation.execution_revision != revision {
            return Err("The automation changed before this run was confirmed".into());
        }
        let require_enabled = external.is_some();
        if require_enabled {
            if !automation.enabled {
                return Err("This bot is paused; resume it before triggering".into());
            }
            if !automation.definition.starts_without_app_event() {
                return Err(
                    "This bot is driven by an app event and does not accept external trigger input"
                        .into(),
                );
            }
            if own_trigger.is_none()
                && let Some(external) = &external
                && !automation.definition.accepts_external_trigger(external)
            {
                return Err(
                    "This bot has no external trigger, so it takes no input or source from `cagents bot trigger`. Add an external trigger to it first"
                        .into(),
                );
            }
        } else if !automation.definition.starts_without_app_event() {
            return Err(
                match automation.definition.all_triggers().collect::<Vec<_>>()[..] {
                    [When::PermissionPrompt { .. }] => {
                        "This automation runs when an agent asks for permission, not by hand"
                    }
                    [When::PullRequestMerged { .. }] => {
                        "This automation runs when a worktree's pull request merges, not by hand"
                    }
                    [When::StewardQueue { .. }] => {
                        "This automation runs when something is in the steward queue, not by hand"
                    }
                    [When::NewCandidates { .. }] => "This bot runs for new candidates, not by hand",
                    _ => "This automation runs when one of its triggers starts it, not by hand",
                }
                .into(),
            );
        }
        service::validate_target(&host, &automation.definition, &identity)?;
        agent_execution::selected_account(&automation.definition.agent)?;
        self.retire_expired_reuse(&host, Some(id));
        let by =
            own_trigger.or_else(|| external_trigger(&automation.definition, external.as_ref()));
        let started = Started::by(Trigger::Manual { request }, by);
        let routed = self.route(&host, id, &started.trigger, None, None, false);
        let (trigger_input, trigger_source) = format_external_trigger(external.as_ref());
        // One that names no source still wasn't started by hand.
        let trigger_source =
            trigger_source.or_else(|| external.is_some().then(|| "cagents bot trigger".into()));
        let (claim, launching) = self.claim_manual_with(
            id,
            revision,
            started,
            automation.next,
            confirmed,
            shown_command,
            own_trigger.map(|by| (by, request)),
            trigger_input.as_deref(),
            trigger_source.as_deref(),
            require_enabled,
            &routed.route,
            service::now()?,
        )?;
        routed.accepted(claim.accepted.as_ref());
        let firing = claim.firing.clone();
        let result = self.launch(&host, claim);
        drop(launching);
        self.wake();
        result?;
        self.0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_firing(firing.id)
            .map_err(Into::into)
    }

    /// Starts a run of `id`, an automation that answers permission prompts by
    /// its trigger `by`, told about `prompts` of them by `input`, after its own
    /// prompt. Those of the linked computer `device` get a conversation of their
    /// own. The caller, a prompt-answering thread, holds shared control admission.
    pub(super) fn fire_on_prompts(
        &self,
        id: Uuid,
        execution_revision: u64,
        by: Option<TriggerId>,
        prompts: u32,
        input: &str,
        device: Option<&str>,
    ) -> Result<Firing, String> {
        let trigger = Trigger::PermissionPrompts {
            request: Uuid::new_v4(),
            prompts,
        };
        let started = Started::by(trigger, by);
        let firing = self.fire_on_event(id, execution_revision, started, input, None, device)?;
        self.0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_firing(firing)
    }

    /// Starts a run of the automation `listener`, which a merge starts, told
    /// about `merge` after its own prompt. The caller, the merge-watching thread,
    /// holds shared control admission.
    pub(super) fn fire_on_merge(
        &self,
        listener: &Listener,
        merge: &crate::automations::merges::Merge,
    ) -> Result<(), String> {
        let started = Started::by(merge.trigger(Uuid::new_v4()), Some(listener.trigger));
        let revision = listener.execution_revision;
        self.fire_on_event(listener.id, revision, started, &merge.input(), None, None)
            .map(drop)
    }

    /// Starts a run of the automation `steward`, which works through the steward
    /// queue, about the item waiting there as `attempt`. The caller, the
    /// thread above, holds shared control admission.
    pub(super) fn fire_on_steward(
        &self,
        steward: &Steward,
        attempt: Uuid,
        work: &crate::candidates::steward::Work,
    ) -> Result<(), String> {
        let trigger = Trigger::StewardQueue {
            attempt,
            work: work.label(),
            pull_request: work.pull_request.clone(),
            mode: work.mode,
        };
        let input = serde_json::to_string(work).map_err(|error| error.to_string())?;
        let started = Started::by(trigger, Some(steward.trigger));
        let revision = steward.execution_revision;
        let project = Some(work.project.as_path());
        self.fire_on_event(steward.id, revision, started, &input, project, None)
            .map(drop)
    }

    /// Starts a run of the bot of `watcher`, told of `candidates`, which `given`
    /// names for what the trigger remembers. The caller, the thread above, holds
    /// shared control admission.
    pub(super) fn fire_on_candidates(
        &self,
        watcher: &Watcher,
        candidates: &[NewCandidate],
        given: Given,
    ) -> Result<(), String> {
        let host = self.0.host.upgrade().ok_or("The daemon is stopping")?;
        if agent_execution::mailbox::defers_for_update(&host) {
            return Err(agent_execution::NEW_WORK_HELD.into());
        }
        self.retire_expired_reuse(&host, Some(watcher.id));
        let trigger = Trigger::Manual {
            request: Uuid::new_v4(),
        };
        let routed = self.route(&host, watcher.id, &trigger, None, None, false);
        let started = Started {
            candidates: Some(given),
            ..Started::by(trigger, Some(watcher.trigger))
        };
        let (claim, launching) = self.claim_manual_with(
            watcher.id,
            watcher.execution_revision,
            started,
            None,
            true,
            None,
            None,
            Some(&new_candidates::input(candidates)),
            Some(&new_candidates::source(candidates.len())),
            true,
            &routed.route,
            service::now()?,
        )?;
        routed.accepted(claim.accepted.as_ref());
        let result = self.launch(&host, claim);
        drop(launching);
        self.wake();
        result
    }

    /// Starts a run and returns its firing. `project` is where it works, if
    /// not in the automation's own, and `source` whose event it is, if not
    /// this computer's.
    fn fire_on_event(
        &self,
        id: Uuid,
        execution_revision: u64,
        started: Started,
        input: &str,
        project: Option<&Path>,
        source: Option<&str>,
    ) -> Result<Uuid, String> {
        let host = self.0.host.upgrade().ok_or("The daemon is stopping")?;
        if agent_execution::mailbox::defers_for_update(&host) {
            return Err(agent_execution::NEW_WORK_HELD.into());
        }
        // The scheduler closes an agent that outlived its reuse time when it
        // wakes; an event can arrive first, as after the computer sleeps.
        self.retire_expired_reuse(&host, Some(id));
        let apart = source.is_some();
        let routed = self.route(&host, id, &started.trigger, project, None, apart);
        let route = &routed.route;
        let (claim, launching) =
            self.claim_on_event(id, execution_revision, started, input, source, route)?;
        routed.accepted(claim.accepted.as_ref());
        let firing = claim.firing.id;
        let result = self.launch(&host, claim);
        drop(launching);
        self.wake();
        result.map(|()| firing)
    }

    fn claim_on_event(
        &self,
        id: Uuid,
        execution_revision: u64,
        started: Started,
        input: &str,
        source: Option<&str>,
        route: &AccountRoute,
    ) -> Result<(Claimed, Option<PendingLaunch<'_>>), String> {
        let now = service::now()?;
        self.claim_off_schedule(|registry| {
            registry.claim_automation_triggered(
                id,
                execution_revision,
                None,
                started,
                None,
                false,
                Some(input),
                source,
                false,
                route,
                now,
            )
        })
    }

    /// Stops the idle agents that outlived their automation's reuse time,
    /// or only `only`'s, before a run would claim one; see
    /// [`service::retire_expired_reuse`]. Returns how soon to look again.
    /// The caller holds shared control admission.
    fn retire_expired_reuse(&self, host: &SharedHost, only: Option<Uuid>) -> Option<Duration> {
        let (now, done) = match service::now().and_then(|now| {
            service::retire_expired_reuse(host, &self.0.registry, only, now).map(|done| (now, done))
        }) {
            Ok(done) => done,
            Err(error) => {
                tracing::warn!(%error, "cannot check automations' reuse times");
                return Some(OWNED_WORK_RECHECK);
            }
        };
        let mut unretired = self.0.unretired.lock().unwrap_or_else(|p| p.into_inner());
        // A full pass forgets the agents it has since stopped or let go, so
        // a later failure for one is reported again.
        if only.is_none() {
            unretired.retain(|agent| done.failed.iter().any(|(failed, _)| failed == agent));
        }
        for (agent, error) in &done.failed {
            if unretired.insert(*agent) {
                tracing::warn!(
                    %agent,
                    %error,
                    "an automation's idle agent outlived its reuse time but couldn't be stopped; it is reused until it can be"
                );
            }
        }
        // Like a schedule, a reuse time is wall-clock: look again at least
        // once a minute, so a suspend or clock change is noticed.
        [
            done.next.map(|due| {
                Duration::from_millis(due.saturating_sub(now).max(50)).min(Duration::from_secs(60))
            }),
            done.settling.then_some(Duration::from_secs(1)),
            (done.held || !done.failed.is_empty()).then_some(OWNED_WORK_RECHECK),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// The account a new agent of automation `id` starts on, or why it can't
    /// start: its directory and account are checked before a firing is
    /// accepted, so one refused leaves no agent or channel behind. Reads both,
    /// so no registry lock is held. What else can't be read is left to the
    /// launch, which says what is wrong with it. A run that works in another
    /// `project` than the automation's own takes the account chosen for that.
    /// `trigger` starts it, and `firing` is the run's, once claimed. One kept
    /// `apart` never goes on in the chat the automation reuses.
    fn route(
        &self,
        host: &SharedHost,
        id: Uuid,
        trigger: &Trigger,
        project: Option<&Path>,
        firing: Option<&Firing>,
        apart: bool,
    ) -> Routed {
        let automation = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_for_start(id);
        automation
            .and_then(|(mut automation, identity)| {
                let definition = &automation.definition;
                if let Err((why, problem)) = service::target_to_start(host, definition, &identity)
                    .and_then(|_| {
                        agent_execution::selected_account(&definition.agent)
                            .map_err(|why| (why, StartProblem::Account))
                    })
                {
                    return Ok(Routed::to(AccountRoute::Refused(why, problem)));
                }
                // One that was accepted, and is to be sent again, may go to
                // another account.
                let kept = automation
                    .reuse_agent
                    .filter(|_| definition.session_mode == SessionMode::Reuse && !apart)
                    .filter(|_| firing.is_none_or(|firing| firing.run.is_none()));
                if let Some(kept) = kept {
                    let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
                    let agent = registry.agent(kept)?;
                    // A new one needs an account that can take the work.
                    let leaves = registry.run_leaves_chat(&automation, &agent)?;
                    drop(registry);
                    if !agent.closed
                        && !leaves
                        && let Some(account) = agent.spec.account.clone()
                    {
                        return Ok(Routed::to(agent_execution::continuation::kept(
                            host,
                            &agent.spec,
                            account,
                        )));
                    }
                }
                let definition = &mut automation.definition;
                if let Some(project) = project {
                    definition.agent.target.repository = project.to_owned();
                }
                let firing = firing.map(|firing| firing.id);
                agent_execution::continuation::route(host, definition, trigger, firing)
            })
            .unwrap_or_else(|error| {
                tracing::debug!(%id, %error, "cannot tell whether an automation's account can take its work");
                Routed::to(AccountRoute::Saved)
            })
    }

    /// [`Self::route`] for a run already claimed.
    fn route_firing(&self, host: &SharedHost, firing: &Firing) -> Routed {
        let project = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .steward_project(firing);
        match project {
            Ok(project) => self.route(
                host,
                firing.automation,
                &firing.trigger,
                project.as_deref(),
                Some(firing),
                firing.asked_by().is_some(),
            ),
            Err(error) => {
                tracing::debug!(firing = %firing.id, %error, "cannot tell which project's account a run takes");
                Routed::to(AccountRoute::Saved)
            }
        }
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn claim_manual(
        &self,
        id: Uuid,
        revision: u64,
        request: Uuid,
        next: Option<crate::automations::Occurrence>,
        confirmed: bool,
        shown_command: Option<u64>,
        input: Option<&str>,
        trigger_source: Option<&str>,
        route: &AccountRoute,
        now: u64,
    ) -> Result<(Claimed, Option<PendingLaunch<'_>>), String> {
        self.claim_manual_with(
            id,
            revision,
            Trigger::Manual { request }.into(),
            next,
            confirmed,
            shown_command,
            None,
            input,
            trigger_source,
            false,
            route,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn claim_manual_with(
        &self,
        id: Uuid,
        revision: u64,
        started: Started,
        next: Option<crate::automations::Occurrence>,
        confirmed: bool,
        shown_command: Option<u64>,
        command_request: Option<(TriggerId, Uuid)>,
        input: Option<&str>,
        trigger_source: Option<&str>,
        require_enabled: bool,
        route: &AccountRoute,
        now: u64,
    ) -> Result<(Claimed, Option<PendingLaunch<'_>>), String> {
        self.claim_off_schedule(|registry| {
            // Discard takes the registry first too. A worker may have
            // copied the output long before it reached this claim.
            if let Some((by, request)) = command_request {
                let mut timers = self
                    .0
                    .command_triggers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if still_held(&mut timers, (id, revision, by), request).is_none() {
                    return Err("The trigger no longer holds that output.".into());
                }
            } else {
                registry.require_shown_command(id, shown_command)?;
            }
            let claim = registry.claim_automation_triggered(
                id,
                revision,
                None,
                started,
                next,
                confirmed,
                input,
                trigger_source,
                require_enabled,
                route,
                now,
            )?;
            // Publish the claim before releasing the registry, without
            // holding the timers over the database write.
            if let Some((by, request)) = command_request {
                let mut timers = self
                    .0
                    .command_triggers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if let Some(held) = still_held(&mut timers, (id, revision, by), request) {
                    held.run = Some(claim.firing.id);
                }
            }
            Ok(claim)
        })
    }

    /// When the last run of `bot` started, as its commands are told.
    fn last_run(&self, bot: Uuid) -> Option<String> {
        let started_ms = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .last_automation_start(bot)
            .unwrap_or_else(|error| {
                tracing::warn!(%bot, %error, "cannot tell when a bot last ran");
                None
            })?;
        jiff::Timestamp::from_second(i64::try_from(started_ms / 1000).ok()?)
            .ok()
            .map(|time| time.to_string())
    }

    /// Polls enabled bots with `When::ShellCommand` triggers on their configured
    /// intervals. Each due command runs in a bounded background thread with a
    /// strict timeout; exit 0 wakes the bot with stdout as its trigger payload.
    /// Output that hasn't changed waits before it does so again, and a command
    /// whose output is always new rests after several runs, so that one that
    /// always succeeds doesn't start runs back to back without end.
    fn poll_command_triggers(&self, host: &SharedHost) -> Option<Duration> {
        struct DueTrigger {
            key: CommandTriggerKey,
            overdue: Duration,
            interval: Duration,
            /// Whether its last output still waits for a run.
            holds: bool,
            timeout: Duration,
            bot_id: Uuid,
            directory: PathBuf,
            target_identity: super::target::Identity,
            command: String,
        }

        let bots = match self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .enabled_command_trigger_automations()
        {
            Ok(bots) => bots,
            Err(error) => {
                tracing::warn!(%error, "cannot read command-triggered bots");
                return None;
            }
        };
        self.read_triggers_again();
        let mut told = self.settle_held();
        self.carry_triggers();
        let now = TriggerTime::now();
        let mut live_keys = BTreeSet::new();
        let mut due_candidates = Vec::new();
        let mut next_delay: Option<Duration> = None;
        {
            let mut timers = self
                .0
                .command_triggers
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for (bot, target_identity) in bots {
                for (id, trigger) in bot.definition.triggers() {
                    let crate::automations::When::ShellCommand {
                        command,
                        interval_seconds,
                        timeout_seconds,
                    } = trigger
                    else {
                        continue;
                    };
                    let key = (bot.id, bot.execution_revision, id);
                    live_keys.insert(key);
                    let interval = Duration::from_secs(u64::from(*interval_seconds));
                    let timer = timers
                        .entry(key)
                        .or_insert_with(|| CommandTrigger::new(now));
                    let directory = &bot.definition.agent.target.directory;
                    if !timer.checks.as_ref().is_some_and(|checks| {
                        checks.trigger == *trigger && checks.directory == *directory
                    }) {
                        timer.checks = Some(Checks {
                            trigger: trigger.clone(),
                            directory: directory.clone(),
                        });
                    }
                    let noted = timer.note.clone();
                    timer.seen_with(bot.active_firing, now);
                    if let Some(active) = bot.active_firing
                        && let Some(held) = &timer.held
                        && held.run != Some(active)
                    {
                        timer.note = Some(WAITS_FOR_RUN.into());
                    }
                    told |= timer.note != noted;
                    let holds = timer.held.is_some();
                    let due = timer.held.as_ref().map_or(timer.due, |held| held.retry);
                    let wait = due.since(now);
                    if !wait.is_zero() {
                        next_delay = Some(next_delay.map_or(wait, |d| d.min(wait)));
                        continue;
                    }
                    // An active run's end will wake the scheduler.
                    if bot.active_firing.is_some() {
                        continue;
                    }
                    due_candidates.push(DueTrigger {
                        key,
                        overdue: now.since(due),
                        interval,
                        holds,
                        timeout: Duration::from_secs(u64::from(*timeout_seconds)),
                        bot_id: bot.id,
                        directory: bot.definition.agent.target.directory.clone(),
                        target_identity: target_identity.clone(),
                        command: command.clone(),
                    });
                }
            }
        }
        if told {
            tell_windows(host);
        }

        // Cancel any in-flight trigger whose bot was paused, deleted, or edited,
        // and reap already-finished thread handles so they do not accumulate.
        {
            let mut in_flight = self
                .0
                .command_in_flight
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            in_flight.prune_finished();
            in_flight.cancel_except(&live_keys);
        }

        // Sort oldest due triggers first so more than MAX_CONCURRENT_PRECHECKS
        // triggers do not starve later bots.
        due_candidates
            .sort_by_key(|candidate| (std::cmp::Reverse(candidate.overdue), candidate.key));

        for candidate in due_candidates {
            let DueTrigger {
                key,
                overdue: _,
                interval,
                holds,
                timeout,
                bot_id,
                directory,
                target_identity,
                command,
            } = candidate;
            let cancel = {
                let mut in_flight = self
                    .0
                    .command_in_flight
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if in_flight.active.contains_key(&key) {
                    let soon = Duration::from_secs(2);
                    next_delay = Some(next_delay.map_or(soon, |d| d.min(soon)));
                    continue;
                }
                if in_flight.active.len() >= crate::automations::MAX_CONCURRENT_PRECHECKS {
                    let soon = Duration::from_secs(2);
                    next_delay = Some(next_delay.map_or(soon, |d| d.min(soon)));
                    break;
                }
                let flag = Arc::new(AtomicBool::new(false));
                in_flight.active.insert(key, Arc::clone(&flag));
                flag
            };
            if !holds {
                let mut timers = self
                    .0
                    .command_triggers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if let Some(trigger) = timers.get_mut(&key) {
                    trigger.due = now.after(interval);
                    trigger.checking = true;
                }
            }
            next_delay = Some(next_delay.map_or(interval, |d| d.min(interval)));
            let guard = CommandTriggerGuard {
                inner: Arc::clone(&self.0),
                key,
                cancel: Arc::clone(&cancel),
            };
            let last_run = self.last_run(bot_id);
            let handle = self.clone();
            let host = Arc::clone(host);
            let spawned = std::thread::Builder::new()
                .name(format!("bot-trigger-{}", &bot_id.to_string()[..8]))
                .spawn(move || {
                    let is_stopped = || cancel.load(Ordering::Acquire) || handle.is_stopping();
                    if !holds {
                        let found = run_shell_trigger(
                            &directory,
                            &target_identity,
                            &command,
                            last_run.as_deref(),
                            timeout,
                            is_stopped,
                        );
                        // What the command brought is kept though its bot was
                        // paused or the daemon stops: it may be nowhere else.
                        if found.is_ok() || !cancel.load(Ordering::Acquire) || handle.is_stopping()
                        {
                            let from = TriggerCommand { command, directory };
                            handle.take_up_check(&host, key, interval, from, found);
                        }
                    }
                    if !is_stopped() {
                        handle.start_held(&host, key);
                    }
                    drop(guard);
                    handle.wake();
                });
            match spawned {
                Ok(thread) => {
                    self.0
                        .command_in_flight
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .threads
                        .push(thread);
                }
                Err(error) => {
                    // `guard` was moved into the closure and dropped on error,
                    // cleaning up `command_in_flight.active` automatically.
                    tracing::warn!(%bot_id, %error, "failed to spawn command trigger thread");
                }
            }
        }
        // The condition variable counts only awake time. Recheck a long
        // wait within a minute of waking, as for a calendar schedule.
        next_delay.map(|delay| delay.min(RECHECK_CLOCK))
    }

    fn is_stopping(&self) -> bool {
        self.0
            .wake
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stopped
    }

    /// What became of the run asked for with `request`, whatever `bot` was when
    /// it was claimed. None if none was, or if that can't be read now.
    fn asked_for(&self, bot: Uuid, request: Uuid) -> Option<Asked> {
        use crate::host::model::RequestedFiring;
        let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
        let (firing, sent, cut_off, current) = match registry.requested_firing(bot, request) {
            Ok(RequestedFiring::None) => return None,
            Ok(RequestedFiring::Expired) => return Some(Asked::TakenUp(None)),
            Ok(RequestedFiring::Found {
                firing,
                sent,
                cut_off,
                current,
            }) => (firing, sent, cut_off, current),
            Err(error) => {
                tracing::warn!(%bot, %error, "cannot read the run a trigger command started");
                return None;
            }
        };
        let why = firing.diagnostic.clone().unwrap_or_default();
        Some(match firing.state {
            _ if sent => Asked::TakenUp(Some(firing.id)),
            state if state.is_active() => Asked::UnderWay(firing.id),
            FiringState::Failed => Asked::Unsent { why, failed: true },
            FiringState::Interrupted if cut_off => Asked::Unsent { why, failed: true },
            // Its prompt may have arrived, so it isn't sent again.
            FiringState::Interrupted => Asked::Unsure(firing.id),
            // Pausing or changing its bot cancels a run that hasn't begun, and
            // makes the bot another revision. Otherwise a person cancelled it.
            FiringState::Cancelled if !current => Asked::Unsent { why, failed: false },
            FiringState::Skipped => match &firing.skip {
                Some(SkipReason::PrecheckExit) | None => Asked::TakenUp(Some(firing.id)),
                Some(skip) => Asked::Unsent {
                    why: skip.why().into(),
                    failed: false,
                },
            },
            _ => Asked::TakenUp(Some(firing.id)),
        })
    }

    /// Settles what triggers hold by the runs asked for with it. Returns
    /// whether a bot says something else now.
    fn settle_held(&self) -> bool {
        let held: Vec<_> = self
            .0
            .command_triggers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter_map(|((bot, ..), trigger)| Some((*bot, trigger.held.as_ref()?.request)))
            .collect();
        let asked: Vec<_> = held
            .into_iter()
            .filter_map(|(bot, request)| Some((request, self.asked_for(bot, request)?)))
            .collect();
        if asked.is_empty() {
            return false;
        }
        let mut told = false;
        let mut settled = false;
        {
            let mut timers = self
                .0
                .command_triggers
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for (request, asked) in asked {
                let Some(trigger) = holding(&mut timers, request) else {
                    continue;
                };
                settled |= !matches!(asked, Asked::UnderWay(_));
                let noted = trigger.note.clone();
                trigger.settle(asked, TriggerTime::now());
                told |= trigger.note != noted;
            }
        }
        if settled {
            self.save_triggers();
        }
        told
    }

    /// Has the triggers follow their bots, whose execution revision is another
    /// one whenever one is paused, turned on or edited: each stays due when it
    /// was, whatever becomes of the others of its bot. One that has another
    /// command, or runs it elsewhere or at other times, starts afresh, though
    /// output of the same command that no run took up is still given to a run.
    /// Those that are gone are forgotten, with what they hold.
    fn carry_triggers(&self) {
        let known: Vec<_> = self
            .0
            .command_triggers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(key, trigger)| {
                let from = trigger
                    .held
                    .as_ref()
                    .map(|held| held.from.clone())
                    .or_else(|| {
                        trigger
                            .discarded
                            .as_ref()
                            .map(|discarded| discarded.from.clone())
                    });
                (*key, trigger.checks.clone(), from, trigger.held.is_some())
            })
            .collect();
        if known.is_empty() {
            return;
        }
        /// Where a trigger is now, and whether it is just as it was.
        struct Place {
            key: CommandTriggerKey,
            unchanged: bool,
        }
        let moved: Vec<(CommandTriggerKey, Option<Place>)> = {
            let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
            known
                .into_iter()
                .filter_map(|(key, checks, from, holds)| {
                    let (id, revision, trigger) = key;
                    let bot = match registry.automation(id) {
                        Ok(bot) => bot,
                        Err(error) if error == crate::automations::NOT_FOUND => {
                            return Some((key, None));
                        }
                        // One that can't be read may still be there.
                        Err(_) => return None,
                    };
                    if bot.execution_revision == revision && !holds {
                        return None;
                    }
                    let now = &bot.definition;
                    let directory = &now.agent.target.directory;
                    let unchanged = bot.execution_revision == revision
                        || checks.is_some_and(|before| {
                            before.directory == *directory
                                && now.trigger(trigger) == Some(&before.trigger)
                        });
                    let place = match from {
                        None => unchanged.then_some(trigger),
                        Some(from) => {
                            let is_it = |when: &When| {
                                matches!(when, When::ShellCommand { command, .. }
                                    if *command == from.command)
                            };
                            // Written again as another trigger, it still is
                            // what brought this.
                            let same = now.trigger(trigger).is_some_and(is_it);
                            same.then_some(trigger)
                                .or_else(|| {
                                    // A discard belongs only to this trigger.
                                    if !holds {
                                        return None;
                                    }
                                    Some(now.triggers().find(|(_, when)| is_it(when))?.0)
                                })
                                .filter(|_| *directory == from.directory)
                        }
                    };
                    let place = place.map(|now_is| Place {
                        key: (id, bot.execution_revision, now_is),
                        unchanged: unchanged && now_is == trigger,
                    });
                    (place.as_ref().map(|place| place.key) != Some(key)).then_some((key, place))
                })
                .collect()
        };
        let mut changed = false;
        {
            let mut timers = self
                .0
                .command_triggers
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let now = TriggerTime::now();
            for (key, place) in moved {
                let Some(place) = place else {
                    changed |= timers.remove(&key).is_some();
                    continue;
                };
                // It waits its turn behind what is found there already.
                if timers
                    .get(&place.key)
                    .is_some_and(|there| there.held.is_some() || there.checking)
                    && timers
                        .get(&key)
                        .is_none_or(|trigger| trigger.discarded.is_none() || trigger.held.is_some())
                {
                    continue;
                }
                let Some(mut trigger) = timers.remove(&key) else {
                    continue;
                };
                changed = true;
                // We may have chosen another trigger for what it held, then
                // seen the discard before applying that move. A discard
                // never belongs to a different trigger of the same command.
                if key.2 != place.key.2 {
                    trigger.discarded = None;
                }
                // Its bot may be another now, so it is asked at once.
                if let Some(held) = &mut trigger.held {
                    held.retry = now;
                }
                if place.unchanged && !timers.contains_key(&place.key) {
                    // The check under way ends with the revision it is of.
                    if std::mem::take(&mut trigger.checking) {
                        trigger.due = now;
                    }
                    timers.insert(place.key, trigger);
                } else if trigger.held.is_some() || trigger.discarded.is_some() {
                    let there = timers
                        .entry(place.key)
                        .or_insert_with(|| CommandTrigger::new(now));
                    if let Some(discarded) = trigger.discarded {
                        there.carry_discard(discarded);
                    }
                    let Some(held) = trigger.held else { continue };
                    if there.gave_up(&held) {
                        continue;
                    }
                    there.held = Some(held);
                    there.note = trigger.note;
                    if place.unchanged {
                        // What found this was its latest check.
                        there.due = there.due.later(trigger.due);
                    }
                }
            }
        }
        if changed {
            self.save_triggers();
        }
    }

    /// Takes up what a check of a trigger command found, and holds output that
    /// is to start a run.
    fn take_up_check(
        &self,
        host: &SharedHost,
        key: CommandTriggerKey,
        interval: Duration,
        from: TriggerCommand,
        found: Result<TriggerOutput, TriggerFailure>,
    ) {
        if matches!(found, Err(TriggerFailure::Stopped)) {
            // It is as if it had never run, so the next daemon runs it.
            if let Some(trigger) = self
                .0
                .command_triggers
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get_mut(&key)
            {
                trigger.due = TriggerTime::now();
                trigger.checking = false;
            }
            self.save_triggers();
            return;
        }
        // Read apart from the timers, whose lock is never held over the
        // registry's.
        let before = found.as_ref().ok().and_then(|output| {
            self.0
                .command_triggers
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&key)?
                .started_by(output)
        });
        let skipped = before.is_some_and(|run| self.was_skipped(run));
        let now = TriggerTime::now();
        let (told, save) = {
            let mut timers = self
                .0
                .command_triggers
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            // A bot paused meanwhile has none, and may still be turned on again.
            // The scheduler drops that of one which was changed or removed.
            if found.is_ok() {
                timers
                    .entry(key)
                    .or_insert_with(|| CommandTrigger::new(now));
            }
            let Some(trigger) = timers.get_mut(&key) else {
                return;
            };
            trigger.checking = false;
            trigger.due = trigger.due.later(now.after(interval));
            let noted = trigger.note.clone();
            let discarded = trigger.discarded.is_some();
            if trigger.checked(&from, &found, skipped, now)
                && let Ok(output) = found
            {
                let preview: String = from
                    .command
                    .trim()
                    .lines()
                    .next()
                    .unwrap_or("command")
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect();
                let source = format_command_trigger_source(&preview);
                trigger.held = Some(Held::new(output, from, source, now));
            }
            (
                trigger.note != noted,
                trigger.held.is_some() || discarded != trigger.discarded.is_some(),
            )
        };
        if told || save || interval >= REMEMBERED_INTERVAL {
            self.save_triggers();
        }
        if told {
            tell_windows(host);
        }
    }

    /// Asks for a run that takes up what the trigger `key` holds, which stays
    /// held until there is one.
    fn start_held(&self, host: &SharedHost, key: CommandTriggerKey) {
        let (bot, execution_revision, trigger) = key;
        let held = self
            .0
            .command_triggers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            .and_then(|trigger| trigger.held.clone());
        let Some(held) = held else {
            return;
        };
        let busy = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation(bot)
            .is_ok_and(|bot| bot.active_firing.is_some());
        if busy {
            // Another trigger's run came first. Its end wakes the scheduler.
            return;
        }
        let control = Arc::clone(host.control_gate());
        let asked = control.try_shared().map(|_control| {
            self.run_now_inner(
                bot,
                execution_revision,
                held.request,
                true,
                None,
                Some(trigger),
                Some(crate::automations::ExternalTrigger {
                    input: (!held.output.text.is_empty()).then(|| held.output.text.clone()),
                    source: Some(held.source.clone()),
                }),
            )
        });
        // Refused or not, a run asked for with it before may have it.
        let settled = self.asked_for(bot, held.request);
        let told = {
            let mut timers = self
                .0
                .command_triggers
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            // Its bot may have been paused or changed meanwhile.
            let Some(trigger) = holding(&mut timers, held.request) else {
                return;
            };
            let noted = trigger.note.clone();
            let now = TriggerTime::now();
            if let Some(settled) = settled {
                trigger.settle(settled, now);
            } else {
                trigger.note = Some(match asked {
                    Some(Err(error)) => {
                        tracing::warn!(%bot, %error, "a trigger command's output waits for a run");
                        waits_because(&error.to_string())
                    }
                    Some(Ok(_)) => WAITS.into(),
                    None => WAITS_FOR_DAEMON.into(),
                });
                if let Some(held) = &mut trigger.held {
                    held.refused(now);
                }
            }
            trigger.note != noted
        };
        self.save_triggers();
        if told {
            tell_windows(host);
        }
    }

    /// Reads what the last daemon kept, if that couldn't be read before.
    fn read_triggers_again(&self) {
        let unread = self
            .0
            .trigger_file
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|file| file.unread.is_some());
        if unread {
            self.save_triggers();
        }
    }

    /// Keeps the triggers for the next daemon.
    fn save_triggers(&self) {
        let mut file = self
            .0
            .trigger_file
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(file) = file.as_mut() else {
            return;
        };
        let mut save = || {
            let path = &file.path;
            // During an update the daemon of the other version writes it too.
            let lock = crate::secure_file::open_private_append_file(&path.with_extension("lock"))?;
            let _lock = crate::instance::owned_file_lock(lock, libc::LOCK_EX)?;
            // What it has is taken up before it is written over.
            if let Some(give_up) = file.unread {
                let now = service::now().map_err(std::io::Error::other)?;
                let read = match trigger_file::read_or_set_aside(path, TriggerTime::now(), now) {
                    Ok(read) => read,
                    // Said once, when it was opened.
                    Err(_) if Instant::now() < give_up => return Ok(()),
                    Err(error) => {
                        // Moving it may fail as well, which is said as rarely.
                        file.unread = Some(Instant::now() + trigger_file::KEEP_TRYING);
                        let aside = trigger_file::set_aside(path, now);
                        std::fs::rename(path, &aside)?;
                        tracing::warn!(%error, aside = %aside.display(), "set aside what bots' trigger commands found, which can't be read");
                        CommandTriggers::new()
                    }
                };
                let mut timers = self
                    .0
                    .command_triggers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                trigger_file::join(&mut timers, read);
                file.unread = None;
            }
            let bytes = {
                let timers = self
                    .0
                    .command_triggers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                // Sample both clocks together after any wait for the file.
                let now = service::now().map_err(std::io::Error::other)?;
                trigger_file::encode(&timers, TriggerTime::now(), now)?
            };
            crate::secure_file::replace_private_file(path, &bytes).map(drop)
        };
        if let Err(error) = save() {
            tracing::warn!(%error, "cannot save when bots' trigger commands last ran");
        }
    }

    /// Whether `run` was skipped, as one is during another run or by its own
    /// first command, and so left what started it.
    /// One that can't be read wasn't, so that nothing starts again over that.
    fn was_skipped(&self, run: Uuid) -> bool {
        self.0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_firing(run)
            .is_ok_and(|firing| firing.state == FiringState::Skipped)
    }

    /// Whether [`Self::trigger_notes`] may say something of `bot`.
    pub(super) fn has_trigger_commands(&self, bot: Uuid) -> bool {
        self.0
            .command_triggers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .any(|(id, ..)| *id == bot)
    }

    /// Why trigger commands of `bot`, which is `definition`, start nothing,
    /// where that isn't plain.
    pub(super) fn trigger_notes(
        &self,
        bot: Uuid,
        definition: &crate::automations::Definition,
        enabled: bool,
    ) -> Vec<crate::automations::TriggerNote> {
        self.0
            .command_triggers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|((id, ..), _)| *id == bot)
            .filter_map(|((.., trigger_id), trigger)| {
                let index = definition
                    .triggers()
                    .position(|(id, _)| id == *trigger_id)?;
                let holds = trigger.held.as_ref().filter(|held| held.run.is_none());
                Some(crate::automations::TriggerNote {
                    index,
                    said: match holds {
                        Some(_) if !enabled => WAITS_FOR_BOT.into(),
                        _ => trigger.note.clone()?,
                    },
                    holds: holds.map(|held| held.found.to_string()),
                })
            })
            .collect()
    }

    /// Gives up the output `found`, as [`crate::automations::TriggerNote`]
    /// names it, that `bot` holds. One that a run has is left to that run.
    pub(super) fn discard_found(&self, host: &SharedHost, bot: Uuid, found: &str) {
        {
            // Serialize with claim_manual_with, including the moment it
            // records which run has this. Neither lock is held over saving.
            let _registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
            let mut timers = self
                .0
                .command_triggers
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let item = Uuid::parse_str(found).ok();
            let legacy = blake3::Hash::from_hex(found).ok();
            let mut matches = timers.iter_mut().filter_map(|((id, ..), trigger)| {
                if *id != bot {
                    return None;
                }
                let held = trigger.held.as_ref()?;
                // A window opened on an earlier daemon has only a digest.
                // It can name an item only if the match is unambiguous.
                let named = item == Some(held.found) || legacy == Some(held.output.digest);
                (held.run.is_none() && named).then_some(trigger)
            });
            let Some(trigger) = matches.next() else {
                return;
            };
            if matches.next().is_some() {
                return;
            }
            let held = trigger.held.take().expect("matched held output");
            trigger.discarded = Some(Discarded {
                from: held.from,
                digest: held.output.digest,
            });
            trigger.note = None;
        }
        self.save_triggers();
        tell_windows(host);
    }

    /// Makes a claim on a thread other than the scheduler's, whose tick can
    /// run before the claim is launched. The caller holds the returned launch
    /// until then.
    fn claim_off_schedule(
        &self,
        claim: impl FnOnce(&mut Registry) -> Result<Claimed, String>,
    ) -> Result<(Claimed, Option<PendingLaunch<'_>>), String> {
        let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
        let claim = claim(&mut registry)?;
        // Publish before releasing the registry census lock. A tick that sees
        // this newly committed firing must also see its launch custody. No
        // registry or launching lock is held over validation or process I/O.
        let launching = (claim.created
            && ((claim.firing.state == FiringState::Prechecking
                && claim.definition.precheck.is_some())
                || claim.accepted.is_some()))
        .then(|| {
            self.0
                .launching
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(claim.firing.id);
            PendingLaunch {
                inner: &self.0,
                firing: claim.firing.id,
            }
        });
        Ok((claim, launching))
    }

    /// Caller holds shared control admission, either the IPC dispatcher or the
    /// scheduler tick below. Never acquire it again on this thread.
    fn launch(&self, host: &SharedHost, claim: Claimed) -> Result<(), String> {
        self.launch_claim(host, claim, None).map(|_| ())
    }

    /// Launches a claimed run or precheck. Returns `true` when a precheck
    /// worker was spawned and registered for polling.
    fn launch_claim(
        &self,
        host: &SharedHost,
        claim: Claimed,
        now: Option<u64>,
    ) -> Result<bool, String> {
        if !claim.created || !claim.firing.state.is_active() {
            return Ok(false);
        }
        let now_or_service = || now.map_or_else(service::now, Ok);
        if let Err(error) = crate::host::client::ensure_control_open(host) {
            let now = now_or_service()?;
            let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
            registry.fail_automation_start(claim.firing.id, error.message, now, None)?;
            if claim.definition.precheck.is_some() {
                // This branch precedes any Worker::launch attempt or proof file.
                registry.confirm_unlaunched_automation_precheck(
                    claim.firing.id,
                    claim.firing.revision,
                    now,
                )?;
            }
            return Ok(false);
        }
        // A definition that can never start pauses before its precheck runs,
        // as accepting its firing would pause it without one.
        let (directory, identity) = match claim
            .definition
            .startable()
            .map_err(|error| (error, StartProblem::Permission))
            .and_then(|()| {
                service::target_to_start(host, &claim.definition, &claim.target_identity)
            })
            .and_then(|directory| {
                agent_execution::selected_account(&claim.definition.agent)
                    .map(|_| directory)
                    .map_err(|error| (error, StartProblem::Account))
            }) {
            Ok(directory) => directory,
            Err((error, problem)) => {
                let now = now_or_service()?;
                let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
                // One answering prompts tries again later instead: the cause
                // may pass, and off it would leave every later prompt waiting.
                let pause = (!claim.firing.trigger.answers_prompts()).then_some(problem);
                registry.fail_automation_start(claim.firing.id, error, now, pause)?;
                if claim.definition.precheck.is_some() {
                    // Target/account refusal happened before Worker::launch.
                    registry.confirm_unlaunched_automation_precheck(
                        claim.firing.id,
                        claim.firing.revision,
                        now,
                    )?;
                }
                return Ok(false);
            }
        };
        torture_fault::hit_if(
            claim.accepted.is_some() || claim.definition.precheck.is_some(),
            torture_fault::AUTOMATION_AFTER_CLAIM_BEFORE_LAUNCH,
        );
        if let Some(accepted) = claim.accepted {
            let result = dispatch_run(
                host,
                &claim.definition,
                &claim.firing.trigger,
                accepted,
                directory,
            );
            if result.is_err() {
                self.settle_dispatch(
                    claim.firing.id,
                    result,
                    now.or_else(|| service::now().ok())
                        .unwrap_or(claim.firing.created_ms),
                )?;
            }
        } else if let Some(precheck) = claim.definition.precheck {
            let request = Request {
                firing: claim.firing.id,
                revision: claim.firing.revision,
                directory: claim.definition.agent.target.directory,
                target_identity: identity.raw().clone(),
                precheck,
                last_run: self.last_run(claim.firing.automation),
            };
            match Worker::launch(&self.0.root, &request) {
                Ok(worker) => {
                    self.0
                        .workers
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(claim.firing.id, worker);
                    return Ok(true);
                }
                Err(LaunchError {
                    error,
                    nothing_created,
                }) => {
                    let now = now_or_service()?;
                    let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
                    if error.kind() == std::io::ErrorKind::AlreadyExists {
                        // A colliding private record could belong to an earlier
                        // owner. Never overwrite its evidence or repeat a shell.
                        registry.interrupt_automation_precheck(
                            claim.firing.id,
                            format!("Cannot prove precheck ownership: {error}"),
                            now,
                        )?;
                    } else {
                        // launch returns only after successful spawn and has no
                        // fallible post-spawn operation. These errors prove no
                        // helper owns the new claim, so capacity can be released.
                        registry.fail_automation_start(
                            claim.firing.id,
                            format!("Cannot start the precheck: {error}"),
                            now,
                            None,
                        )?;
                        if nothing_created {
                            match registry.confirm_unlaunched_automation_precheck(
                                claim.firing.id,
                                claim.firing.revision,
                                now,
                            ) {
                                Ok(()) => return Ok(false),
                                Err(error) => warn_history_maintenance(&error),
                            }
                        }
                        drop(registry);
                        // Failed launch may have written partial private proof.
                        // Retain actual Worker::retire custody even if no child
                        // spawned; directory absence alone is not our ACK.
                        self.0
                            .workers
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(
                                claim.firing.id,
                                Worker::recover(
                                    &self.0.root,
                                    claim.firing.id,
                                    claim.firing.revision,
                                ),
                            );
                    }
                }
            }
        }
        Ok(false)
    }

    fn run(&self) {
        self.run_with(|host| self.tick(host));
    }

    fn run_with(&self, mut tick: impl FnMut(&SharedHost) -> Result<Option<Duration>, String>) {
        loop {
            let observed = {
                let state = self.0.wake.state.lock().unwrap_or_else(|p| p.into_inner());
                if state.stopped {
                    break;
                }
                state.generation
            };
            let Some(host) = self.0.host.upgrade() else {
                break;
            };
            let delay = match crate::host::service::attempt("automation scheduling", || tick(&host))
            {
                Ok(delay) => delay,
                Err(error) => {
                    tracing::warn!(%error, "automation scheduling is temporarily unavailable");
                    Some(Duration::from_secs(5))
                }
            };
            drop(host);
            if !self.0.wake.wait(observed, delay) {
                break;
            }
        }
    }

    fn transfer_attention(&self, host: &SharedHost) -> Option<Duration> {
        // Attention custody is independent of execution admission. Never poll
        // journal receipts behind the shutdown/update control writer, which
        // may be joining this coordinator. No receiver wait crosses any gate.
        let notifications = host.services().notifications();
        {
            let mut attention = self.0.attention.lock().unwrap_or_else(|p| p.into_inner());
            match attention.pump(&self.0.registry, notifications.as_ref()) {
                Ok(delay) => delay,
                Err(error) => {
                    // Storage failures are reported only when the bounded
                    // local retry is due, never once per ordinary tick.
                    tracing::warn!(%error, "automation attention is awaiting durable acknowledgement");
                    Some(attention.retry_remaining(Instant::now()))
                }
            }
        }
    }

    /// Starts what `automation`, whose time has come, is due, or records what
    /// it missed.
    fn start_due(
        &self,
        host: &SharedHost,
        automation: &Automation,
        now: u64,
        checking: &mut bool,
        slot_delay: &mut Option<Duration>,
    ) -> Result<(), String> {
        let Some(previous) = &automation.next else {
            return Ok(());
        };
        let schedules = automation
            .definition
            .triggers()
            .filter_map(|(id, when)| Some((id, when.schedule()?)));
        let mut plan: Option<crate::automations::schedule::Due> = None;
        for (trigger, schedule) in schedules {
            match Compiled::new(schedule).and_then(|compiled| compiled.due(previous, now)) {
                Ok(due) => {
                    plan = Some(match plan {
                        Some(other) => other.with(due),
                        None => due,
                    });
                }
                // Its schedule can't be worked out, as when a system update took
                // its time zone away. It never comes right by itself.
                Err(error) => {
                    return self
                        .0
                        .registry
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .pause_unschedulable_automation(
                            automation.id,
                            automation.execution_revision,
                            previous,
                            trigger,
                            error,
                            now,
                        );
                }
            }
        }
        let Some(plan) = plan else {
            return Ok(());
        };
        if let Some(occurrence) = plan.fire {
            let expected = if plan.missed && occurrence.due_ms > previous.due_ms {
                self.0
                    .registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .skip_automation_deadlines(
                        automation.id,
                        automation.execution_revision,
                        previous,
                        occurrence.clone(),
                        now,
                    )?;
                &occurrence
            } else {
                previous
            };
            let trigger = Trigger::Scheduled {
                occurrence: occurrence.clone(),
            };
            let routed = self.route(host, automation.id, &trigger, None, None, false);
            let claim = {
                let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
                // One started just before it may have taken the last slot.
                if registry.awaits_precheck_slot(automation.id, now)? {
                    return Ok(());
                }
                registry.claim_automation_routed(
                    automation.id,
                    automation.execution_revision,
                    Some(expected),
                    trigger,
                    Some(plan.next),
                    false,
                    None,
                    &routed.route,
                    now,
                )?
            };
            routed.accepted(claim.accepted.as_ref());
            *checking |= claim.created
                && claim.firing.state == FiringState::Prechecking
                && claim.definition.precheck.is_some();
            if claim.created && claim.firing.awaits_start() {
                // Refused just now: the next wake starts its timer.
                *slot_delay = Some(
                    slot_delay.map_or(SlotBackoff::FIRST, |delay| delay.min(SlotBackoff::FIRST)),
                );
            }
            self.launch(host, claim)?;
        } else {
            self.0
                .registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .skip_automation_deadlines(
                    automation.id,
                    automation.execution_revision,
                    previous,
                    plan.next,
                    now,
                )?;
        }
        Ok(())
    }

    fn history_retry_remaining(&self) -> Option<Duration> {
        let mut state = self.0.wake.state.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        let retry = state.history_retry?;
        if retry <= now {
            state.history_retry = None;
            None
        } else {
            Some(retry.duration_since(now))
        }
    }

    fn defer_history_maintenance(&self) {
        self.0
            .wake
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .history_retry = Some(Instant::now() + Duration::from_secs(60));
    }

    fn tick(&self, host: &SharedHost) -> Result<Option<Duration>, String> {
        let attention_delay = self.transfer_attention(host);
        // Receipt polling must remain possible while shutdown owns control.
        // Neither the HostState guard nor the control gate reaches advance().
        let notification_delay = self.advance_notifications(host);
        self.tick_under_control(host).map(|scheduler_delay| {
            [attention_delay, notification_delay, scheduler_delay]
                .into_iter()
                .flatten()
                .min()
        })
    }

    /// Shows a run that waits for the person, unless it already is. Each is
    /// shown as it starts, but one an earlier version kept out of the window
    /// wasn't, and has to be there to be answered.
    fn show_waiting_run(
        &self,
        host: &SharedHost,
        agent: crate::model::AgentId,
        run: crate::model::RunId,
    ) {
        if let Err(error) =
            agent_execution::publish_automation_pane(host, &self.0.registry, agent, run)
        {
            tracing::warn!(%error, %run, "cannot show the automation run that waits for an answer");
        }
    }

    fn advance_notifications(&self, host: &SharedHost) -> Option<Duration> {
        let notifications = host.services().notifications();
        let notifications = notifications?;
        let lifecycle = self
            .0
            .notifications
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .advance(&self.0.registry, &notifications, notification_event::build);
        let sign_ins = self
            .0
            .sign_in_notices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .advance(&self.0.registry, &notifications);
        [lifecycle, sign_ins]
            .into_iter()
            .filter_map(|advanced| {
                advanced.unwrap_or_else(|error| {
                    tracing::warn!(%error, "automation attention transfer is temporarily unavailable");
                    Some(notifications::RETRY)
                })
            })
            .min()
    }

    fn tick_under_control(&self, host: &SharedHost) -> Result<Option<Duration>, String> {
        let control = Arc::clone(host.control_gate());
        // Final update admission must exclude claims and receipt acceptance,
        // not just the eventual process spawn. Never wait behind shutdown's
        // writer: it may be joining this coordinator while dropping Broker.
        let Some(_control) = control.try_shared() else {
            return Ok(Some(Duration::from_millis(250)));
        };
        // A confirmed update's drain lets firings already claimed finish,
        // since the update waits for their prechecks and runs, but claims
        // no new one (below). Only its launch fence stops them all.
        if crate::host::client::ensure_control_open(host).is_err()
            || agent_execution::mailbox::refuses_for_update(host)
        {
            // The updater takes the launch fence before draining control
            // admission. Leave scheduled claims, slot retries and precheck
            // receipts pending until it releases that fence.
            return Ok(Some(Duration::from_millis(250)));
        }
        let now = service::now()?;
        // Optional history maintenance never gates the real work below: a
        // failure is logged and retried after a finite backoff.
        if self.history_retry_remaining().is_none() {
            let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
            let maintained = registry
                .next_removed_automation_history_deadline()
                .and_then(|deadline| match deadline {
                    Some(deadline) if deadline <= now => {
                        registry.maintain_removed_automation_history(now)
                    }
                    _ => Ok(()),
                });
            drop(registry);
            if let Err(error) = maintained {
                self.defer_history_maintenance();
                warn_history_maintenance(&error);
            }
        }
        let active = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .active_automation_firings()?;
        let owners: std::collections::BTreeSet<_> = active.iter().map(|firing| firing.id).collect();
        // Broker-owned work retries some steps on the ordinary cadence, such
        // as releasing a run whose provider is still busy or retiring a
        // precheck whose child has not been reaped, and nothing else wakes
        // the scheduler for those. While any is held, keep that cadence.
        let mut owns_work = !active.is_empty();
        let mut checking = false;
        let candidates = self
            .0
            .workers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .filter(|id| !owners.contains(id))
            .copied()
            .collect::<Vec<_>>();
        for id in candidates {
            let revision = self
                .0
                .workers
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&id)
                .map(Worker::revision);
            let Some(revision) = revision else {
                continue;
            };
            self.maintain_precheck_retirement(id, revision);
        }
        checking |= self.sweep_prechecks()?;
        for firing in active {
            if let Some(run) = firing.run {
                let reconciled = self
                    .0
                    .registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .reconcile_automation_run(run, now)?;
                match reconciled {
                    Some(firing) if firing.release_pending => {
                        checking |= self.release_run(host, &firing, now)?;
                    }
                    Some(Firing {
                        state: FiringState::Waiting,
                        agent: Some(agent),
                        ..
                    }) => self.show_waiting_run(host, agent, run),
                    _ => {}
                }
            } else if matches!(
                firing.state,
                FiringState::Prechecking | FiringState::Interrupted
            ) {
                checking |= self.observe_precheck(host, &firing, now)?;
            }
        }
        // A firing waiting for an agent slot, or one newly due, would start
        // a new turn. While a confirmed update drains, both stay pending,
        // durably, for whichever daemon serves next; recheck until it ends.
        if agent_execution::mailbox::defers_for_update(host) {
            return Ok(Some(Duration::from_millis(250)));
        }
        // Before this wake's claims, so a run due now starts a new
        // conversation rather than one that outlived its reuse time.
        let reuse_delay = self.retire_expired_reuse(host, None);
        // Before this wake's claims, so a freed slot goes to the firing that
        // has waited for it rather than to a later occurrence.
        let mut slot_delay = self.retry_slots(host, now)?;
        let unsent_delay = self.retry_unsent(host, now)?;
        // Four jobs per wake keeps a burst of slow filesystem validation from
        // starving completion/cleanup handling. Remaining due rows wake again.
        let due = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .due_automations(now, 4)?;
        // One that can't start leaves the others their turn.
        let mut failed = None;
        for automation in due {
            if let Err(error) =
                self.start_due(host, &automation, now, &mut checking, &mut slot_delay)
            {
                tracing::warn!(%error, automation = %automation.id, "a due automation could not start");
                failed.get_or_insert(error);
            }
        }
        // Before that failure ends this wake, for as long as it lasts.
        let command_trigger_delay = self.poll_command_triggers(host);
        if let Some(error) = failed {
            return Err(error);
        }
        let (automation_deadline, history_deadline) = {
            let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
            (
                registry.next_automation_deadline(now)?,
                registry.next_removed_automation_history_deadline(),
            )
        };
        // A real calendar schedule is rechecked at least once a minute, so a
        // wall-clock change or a suspend is noticed. With nothing scheduled
        // there is no clock wake at all.
        let automation_delay = automation_deadline
            .map(|due| Duration::from_millis(due.saturating_sub(now).max(50)).min(RECHECK_CLOCK));
        let history_delay = match history_deadline {
            Ok(None) => None,
            Ok(Some(deadline)) if deadline > now => {
                Some(Duration::from_millis((deadline - now).max(50)))
            }
            // Due: wait out a failed attempt's backoff, or continue a
            // bounded batch that left eligible history behind.
            Ok(Some(_)) => Some(
                self.history_retry_remaining()
                    .unwrap_or(Duration::from_millis(50)),
            ),
            // A failure already backing off was reported when it began.
            Err(error) => self.history_retry_remaining().or_else(|| {
                self.defer_history_maintenance();
                warn_history_maintenance(&error);
                self.history_retry_remaining()
            }),
        };
        owns_work |= !self
            .0
            .workers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty();
        let owned_delay = owns_work.then_some(OWNED_WORK_RECHECK);
        let delay = [
            automation_delay,
            history_delay,
            owned_delay,
            slot_delay,
            unsent_delay,
            reuse_delay,
            command_trigger_delay,
        ]
        .into_iter()
        .flatten()
        .min();
        let delay = if checking {
            Some(delay.map_or(Duration::from_millis(250), |delay| {
                delay.min(Duration::from_millis(250))
            }))
        } else {
            delay
        };
        drop(_control);
        // Reconciliation above may have committed a new source edge. Transfer
        // it before sleeping, outside the execution-admission guard as well.
        let attention_delay = self.transfer_attention(host);
        Ok([attention_delay, delay].into_iter().flatten().min())
    }

    /// Starts the firings waiting for an agent slot that can now have one,
    /// oldest first, and ends those that are no longer their automation's to
    /// start. Every wake asks whether a slot is free, which only reads; a
    /// firing asks for its slot regardless when its timer comes due. Returns
    /// how long until the next timer.
    fn retry_slots(&self, host: &SharedHost, now: u64) -> Result<Option<Duration>, String> {
        let waiting: Vec<_> = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .active_automation_firings()?
            .into_iter()
            .filter(|firing| firing.awaits_start())
            .collect();
        // Only this thread schedules retries, so its map is not held over
        // the registry or a launch.
        let previous = std::mem::take(&mut *self.0.slots.lock().unwrap_or_else(|p| p.into_inner()));
        let mut slots = BTreeMap::new();
        for firing in waiting {
            let backoff = previous.get(&firing.id).copied();
            let timed = backoff.is_none_or(|backoff| backoff.retry <= Instant::now());
            // Capacity wakes bypass capacity backoff. A failed retry must
            // wait for its timer so a free slot cannot cause a warning loop.
            let backing_off_error = backoff.is_some_and(|backoff| backoff.failed && !timed);
            match self.retry_slot(host, &firing, timed, !backing_off_error, now) {
                Ok(true) => {
                    let backoff = backoff
                        .filter(|_| !timed)
                        .unwrap_or_else(|| SlotBackoff::refused(backoff, Instant::now()));
                    slots.insert(firing.id, backoff);
                }
                Ok(false) => {}
                Err(_) if backing_off_error => {
                    slots.extend(backoff.map(|backoff| (firing.id, backoff)));
                }
                Err(error) => {
                    warn_slot_retry(firing.id, &error);
                    let mut backoff = SlotBackoff::refused(backoff, Instant::now());
                    backoff.failed = true;
                    slots.insert(firing.id, backoff);
                }
            }
        }
        let instant = Instant::now();
        let next = slots
            .values()
            .map(|backoff| backoff.retry.saturating_duration_since(instant))
            .min();
        *self.0.slots.lock().unwrap_or_else(|p| p.into_inner()) = slots;
        Ok(next)
    }

    /// Whether the firing still waits. It asks for its slot when one is free
    /// or it has nothing to wait for any more, and whenever `timed` says its
    /// timer came due.
    fn retry_slot(
        &self,
        host: &SharedHost,
        firing: &Firing,
        timed: bool,
        check_capacity: bool,
        now: u64,
    ) -> Result<bool, String> {
        if !timed
            && !self
                .0
                .registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .automation_slot_retry_due(firing.id, check_capacity)?
        {
            return Ok(true);
        }
        let routed = self.route_firing(host, firing);
        let retry = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retry_automation_start(firing.id, &routed.route, now)?;
        match retry {
            SlotRetry::Started(accepted) => {
                routed.accepted(Some(&accepted));
                self.dispatch(host, firing, *accepted, now)?;
                Ok(false)
            }
            SlotRetry::Waiting => Ok(true),
            SlotRetry::Settled => Ok(false),
        }
    }

    /// Sends the runs that could not start before, or that the last daemon
    /// left unsent, once their time comes. Returns how long until the next.
    fn retry_unsent(&self, host: &SharedHost, now: u64) -> Result<Option<Duration>, String> {
        let previous =
            std::mem::take(&mut *self.0.unsent.lock().unwrap_or_else(|p| p.into_inner()));
        let accepted: Vec<_> = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .active_automation_firings()?
            .into_iter()
            .filter(|firing| firing.state == FiringState::Accepted)
            .collect();
        let mut waiting = BTreeMap::new();
        for firing in accepted {
            if self
                .0
                .launching
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(&firing.id)
            {
                continue;
            }
            let Some(run) = firing.run else {
                continue;
            };
            let seen = previous.get(&run).copied();
            let unsent = self
                .0
                .registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .unsent_automation_run(&firing);
            match unsent.and_then(|unsent| match unsent {
                Some(unsent) if unsent.answers_prompts => self
                    .0
                    .registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .fail_automation_start(
                        firing.id,
                        "The daemon ended before this prompt review started".into(),
                        now,
                        None,
                    )
                    .map(|()| None),
                Some(unsent) => self.retry_run(host, &firing, unsent, seen, now),
                // On its way: it is remembered in case it comes back.
                None => Ok(seen.filter(|seen| seen.starting)),
            }) {
                Ok(next) => waiting.extend(next.map(|next| (run, next))),
                Err(error) => {
                    tracing::warn!(%run, %error, "cannot try an automation's run again yet");
                    let next = seen.unwrap_or(Unsent {
                        failures: 1,
                        retry: Instant::now(),
                        starting: false,
                    });
                    let retry = Instant::now() + Unsent::BUSY;
                    waiting.insert(run, Unsent { retry, ..next });
                }
            }
        }
        let instant = Instant::now();
        let next = waiting
            .values()
            .filter(|unsent| !unsent.starting)
            .map(|unsent| unsent.retry.saturating_duration_since(instant))
            .min();
        *self.0.unsent.lock().unwrap_or_else(|p| p.into_inner()) = waiting;
        Ok(next)
    }

    /// Tries `unsent` once its time comes, and gives up on one tried often
    /// enough. Returns what is known of it then, if it may need trying again.
    fn retry_run(
        &self,
        host: &SharedHost,
        firing: &Firing,
        unsent: crate::host::model::UnsentRun,
        seen: Option<Unsent>,
        now: u64,
    ) -> Result<Option<Unsent>, String> {
        if !unsent.current {
            // Dispatching it cancels it: its automation no longer starts it.
            return agent_execution::dispatch_accepted(host, unsent.accepted).map(|()| None);
        }
        let instant = Instant::now();
        let next = match seen {
            Some(seen) if !seen.starting => Some(seen),
            None if firing.waits_for() != Some(AWAITING_RETRY) => Some(Unsent {
                failures: 0,
                retry: instant,
                starting: false,
            }),
            seen => Unsent::failed(seen, instant),
        };
        let Some(next) = next else {
            let why = firing.retry_cause().unwrap_or("It could not start.");
            agent_execution::give_up_unsent(
                host,
                &unsent.accepted.run,
                format!(
                    "Gave up after {} tries; nothing was sent. The last one failed: {why}",
                    Unsent::DELAYS.len() + 1
                ),
            )?;
            return Ok(None);
        };
        if next.retry > instant {
            return Ok(Some(next));
        }
        let (automation, identity) = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_for_start(firing.automation)?;
        if let Err((error, problem)) =
            service::target_to_start(host, &automation.definition, &identity)
        {
            // As in `launch`, one answering prompts tries again later.
            let pause = (!firing.trigger.answers_prompts()).then_some(problem);
            self.0
                .registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .fail_automation_start(firing.id, error, now, pause)?;
            return Ok(None);
        }
        let mut accepted = unsent.accepted;
        if let Some(moved) = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .rehome_automation_run(accepted.run.id)?
        {
            accepted.agent = moved;
        }
        let accepted = self.on_account_with_room(host, firing, accepted)?;
        Ok(Some(match agent_execution::start(host, &accepted) {
            Ok(crate::agent_execution::Start::Queued { .. }) => {
                self.0
                    .registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .unsent_firing_says(firing.id, agent_execution::CONVERSATION_BUSY)?;
                Unsent {
                    retry: instant + Unsent::BUSY,
                    ..next
                }
            }
            // What went wrong is with the run, which is found unsent or
            // ended at the next look.
            Ok(crate::agent_execution::Start::Sent { .. }) | Err(_) => Unsent {
                starting: true,
                ..next
            },
        }))
    }

    /// `unsent` as it is to be tried again: what kept it from starting may be
    /// its account, so it goes where a new run of its automation would, unless
    /// its agent did something already. With no account free it starts where it
    /// is, and waits there as any run its account stops.
    fn on_account_with_room(
        &self,
        host: &SharedHost,
        firing: &Firing,
        unsent: crate::agent_execution::Accepted,
    ) -> Result<crate::agent_execution::Accepted, String> {
        let routed = self.route_firing(host, firing);
        let AccountRoute::On(on) = &routed.route else {
            return Ok(unsent);
        };
        if unsent.agent.spec.account.as_ref() == Some(&on.account)
            || !agent_execution::has_no_process(host, &unsent.agent)?
        {
            return Ok(unsent);
        }
        let moved = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .unsent_run_starts_on(firing.id, &unsent, on)?;
        let accepted = moved.unwrap_or(unsent);
        // The reservation ends here where the run stays.
        routed.accepted(Some(&accepted));
        Ok(accepted)
    }

    /// Launches a run accepted some time after its firing was claimed, once
    /// its target is confirmed to be the one that was saved.
    fn dispatch(
        &self,
        host: &SharedHost,
        firing: &Firing,
        accepted: crate::agent_execution::Accepted,
        now: u64,
    ) -> Result<(), String> {
        let (automation, identity) = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_for_start(firing.automation)?;
        match service::target_to_start(host, &automation.definition, &identity) {
            Ok((directory, _)) => self.settle_dispatch(
                firing.id,
                dispatch_run(
                    host,
                    &automation.definition,
                    &firing.trigger,
                    accepted,
                    directory,
                ),
                now,
            ),
            Err((error, problem)) => {
                // As in `launch`, one answering prompts tries again later.
                let pause = (!firing.trigger.answers_prompts()).then_some(problem);
                self.0
                    .registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .fail_automation_start(firing.id, error, now, pause)
            }
        }
    }

    fn settle_dispatch(
        &self,
        firing: Uuid,
        result: Result<(), String>,
        now: u64,
    ) -> Result<(), String> {
        result.or_else(|error| {
            // The registry only settles runs with no launch claim. Once
            // claimed, the execution service owns the run and its outcome.
            self.0
                .registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .fail_automation_start(firing, error.clone(), now, None)
                .or(Err(error))
        })
    }

    fn release_run(&self, host: &SharedHost, firing: &Firing, now: u64) -> Result<bool, String> {
        use agent_execution::AutomationRelease;
        let detail = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_run_detail(firing.id)?;
        let run = detail
            .run
            .ok_or("The automation lost its accepted run identity")?;
        let agent = detail
            .agent
            .ok_or("The automation lost its agent identity")?;
        if !agent.closed
            && let Err(error) = agent_execution::registry(host).and_then(|store| {
                agent_execution::publish_automation_pane(host, &store, agent.id, run.id)
            })
        {
            // The initial presentation edge is independent of dispatch. Retry
            // it while this finished firing still owns its exact agent.
            tracing::warn!(run = %run.id, %error, "cannot show the automation's conversation yet");
            return Ok(false);
        }
        // A run given up with nothing sent, whose chat still isn't open, shows
        // that the chat can't be opened again: the next run starts a new one.
        let unopened = run.state == crate::agent_execution::State::Failed
            && run.started_ms.is_none()
            && agent.session.as_ref().is_some_and(|session| {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                matches!(
                    state.chat_availability(session.id()),
                    Availability::Parked | Availability::Exited
                )
            });
        // The next run goes on in a chat that a person used as well.
        let used = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .person_uses_kept_chat(&agent)?;
        let release = match detail.definition.session_mode {
            SessionMode::Reuse if !unopened => AutomationRelease::Reuse,
            SessionMode::Reuse | SessionMode::Fresh => AutomationRelease::Fresh,
        };
        // One answering prompts only reads, so a run of it that lost its
        // provider leaves nothing to look into. Its agent is closed, and the
        // next prompt starts a new conversation. One of the steward queue is
        // closed too: its item says that it needs the person.
        let trigger = &firing.trigger;
        let unsent_interrupted = run.state == crate::agent_execution::State::Interrupted
            && self
                .0
                .registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .run_interrupted_before_send(run.id)?;
        let replaces = match run.state {
            crate::agent_execution::State::Interrupted => {
                trigger.outlives_interruption() || unsent_interrupted
            }
            crate::agent_execution::State::Failed => {
                trigger.answers_prompts()
                    && detail.definition.session_mode == SessionMode::Reuse
                    // It only came while the person was at work there.
                    && !(used && run.started_ms.is_none())
            }
            _ => false,
        };
        // Where the next run needs another chat, this one isn't closed on the
        // person who used it.
        if used && (release == AutomationRelease::Fresh || replaces) {
            self.0
                .registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .give_kept_chat_away(agent.id)?;
        }
        // Another daemon may have seen them, and closed before their report.
        if detail.firing.awaits_subagents() {
            host.execution().expect_last_report(run.id, Instant::now());
        }
        // Read while its chat still runs: closing it ends these with it.
        let mut left_running = if release == AutomationRelease::Fresh && !agent.closed {
            let handle = agent.session.as_ref().and_then(|session| {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                Some(state.chats.get(&session.id())?.handle())
            });
            handle.map_or_else(Vec::new, |handle| handle.background_commands())
        } else {
            Vec::new()
        };
        // Explicit user close is valid cleanup evidence even when the earlier
        // provider outcome was interrupted. It must never authorize a resend.
        let disposition = if agent.closed {
            Ok(agent_execution::Reconciliation::Closed)
        } else if replaces {
            let taken_over = {
                let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
                registry.automation_chat_detached(agent.id)?
                    || registry.agent_is_interactive(agent.id)?
            };
            if taken_over {
                Ok(agent_execution::Reconciliation::UserOwned)
            } else {
                agent_execution::close_owned(
                    host,
                    &agent.origin,
                    agent.id,
                    None,
                    crate::chat::StopCause::Cagents,
                )
                .map(|_| agent_execution::Reconciliation::Closed)
            }
        } else {
            agent_execution::reconcile_agent_run_under_control(host, &run, release)
        };
        let closed = matches!(
            disposition,
            Ok(agent_execution::Reconciliation::Closed | agent_execution::Reconciliation::Idle)
        );
        let said = if closed && detail.firing.awaits_subagents() {
            agent_execution::said_after(host, &self.0.registry, &agent, &run).unwrap_or_else(
                |error| {
                    tracing::warn!(run = %run.id, %error, "cannot read what a run's agent said after its subagents ended");
                    None
                },
            )
        } else {
            None
        };
        let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(said) = said
            && let Err(error) = registry.automation_said_last(firing.id, said, now)
        {
            tracing::warn!(run = %run.id, %error, "what a run's agent said last could not be saved");
        }
        if closed {
            left_running.extend(host.execution().none_left_at_work(run.id));
        }
        if closed
            && !left_running.is_empty()
            && let Err(error) = registry.automation_left_running(firing.id, &left_running, now)
        {
            tracing::warn!(run = %run.id, %error, "what a run left running could not be noted");
        }
        let result = match disposition {
            // User work in the former run pane may still be running on the
            // same provider. The exact firing's result releases the schedule.
            _ if registry.automation_chat_detached(agent.id)? => {
                registry.finish_automation_release(firing.id, &agent, now)
            }
            Ok(agent_execution::Reconciliation::Closed) => {
                let current = registry.agent(agent.id)?;
                if !current.closed {
                    Err("The provider close has no durable ownership receipt".into())
                } else {
                    registry.finish_automation_release(firing.id, &current, now)
                }
            }
            Ok(agent_execution::Reconciliation::Idle) => {
                let current = registry.agent(agent.id)?;
                registry.finish_automation_release(firing.id, &current, now)
            }
            Ok(agent_execution::Reconciliation::AwaitingConsoleOutput) => return Ok(true),
            Ok(
                disposition @ (agent_execution::Reconciliation::Busy
                | agent_execution::Reconciliation::LeftAtWork),
            ) => {
                let marked = disposition == agent_execution::Reconciliation::LeftAtWork
                    && registry.automation_awaits_subagents(firing.id, now)?;
                if marked {
                    drop(registry);
                    agent_execution::announce(host, &self.0.registry);
                }
                // No cleanup receipt yet. Keep both the exact owner and the
                // existing schedule; later deadlines skip overlap normally.
                // Retry on the ordinary scheduler cadence without replaying
                // this run or undoing an explicit disable.
                return Ok(false);
            }
            Ok(agent_execution::Reconciliation::UserOwned) => {
                registry.block_automation_release(
                    firing.id,
                    "You took over this chat. End it, then turn the automation on again.".into(),
                    now,
                )?;
                return Ok(false);
            }
            // The next run would go on in the same chat, perhaps to end alike.
            Ok(agent_execution::Reconciliation::ExitedAgain) => {
                registry.block_automation_release(firing.id, EXITED_AGAIN.into(), now)?;
                return Ok(false);
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => {
                drop(registry);
                agent_execution::announce(host, &self.0.registry);
                Ok(false)
            }
            // A durable result can arrive just before the actor drains its last
            // output and becomes idle. Keep the slot while allowing that brief
            // settling period, then surface a bounded cleanup failure.
            Err(_)
                if (replaces || run.state != crate::agent_execution::State::Interrupted)
                    && run
                        .finished_ms
                        .is_some_and(|finished| now >= finished && now - finished < 5_000) =>
            {
                Ok(true)
            }
            Err(error) if unsent_interrupted && agent.session.is_none() => {
                // Keep the schedule enabled while waiting for an unproved
                // cut launch to settle (or a reboot to prove it ended);
                // retry on the ordinary scheduler cadence without blocking.
                tracing::debug!(
                    run = %run.id,
                    %error,
                    "unstarted automation launch teardown not yet confirmed; retrying later"
                );
                Ok(false)
            }
            Err(error) => {
                let news = registry.block_automation_release(
                    firing.id,
                    "The run ended, but its chat can't be used again as it is. End the chat, then turn the automation on again.".into(),
                    now,
                )?;
                if news {
                    tracing::warn!(run = %run.id, %error, "cannot let go of an automation's chat");
                }
                Ok(false)
            }
        }
    }

    fn observe_precheck(
        &self,
        host: &SharedHost,
        firing: &Firing,
        now: u64,
    ) -> Result<bool, String> {
        if self
            .0
            .launching
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&firing.id)
        {
            return Ok(true);
        }
        let status = {
            let mut workers = self.0.workers.lock().unwrap_or_else(|p| p.into_inner());
            workers
                .entry(firing.id)
                .or_insert_with(|| Worker::recover(&self.0.root, firing.id, firing.revision))
                .status()
        };
        match status {
            Ok(Status::NotLaunched) => {
                let worker = self
                    .0
                    .workers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&firing.id)
                    .unwrap_or_else(|| Worker::recover(&self.0.root, firing.id, firing.revision));
                if let Err(error) = worker.discard_unlaunched() {
                    if firing.state != FiringState::Interrupted {
                        self.0
                            .registry
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .interrupt_automation_precheck(
                                firing.id,
                                format!("Cannot verify precheck cleanup: {error}"),
                                now,
                            )?;
                    }
                    return Ok(false);
                }
                let recovered = self
                    .0
                    .registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .recover_unlaunched_automation_precheck(firing.id, now)?;
                return match recovered {
                    UnlaunchedPrecheck::Settled => Ok(false),
                    UnlaunchedPrecheck::Launch(claim) => {
                        self.launch_claim(host, *claim, Some(now))
                    }
                };
            }
            Ok(Status::Running) => {
                let automation = self.0.registry.lock().unwrap_or_else(|p| p.into_inner()).automation(firing.automation)?;
                if (firing.cancel_requested || automation.execution_revision != firing.revision || (!automation.enabled && firing.trigger.follows_enabled()))
                    && let Some(worker) = self.0.workers.lock().unwrap_or_else(|p| p.into_inner()).get(&firing.id) { worker.cancel().map_err(|e| e.to_string())?; }
                return Ok(true);
            }
            Ok(Status::Complete(outcome)) => {
                let routed = self.route_firing(host, firing);
                let accepted = self.0.registry.lock().unwrap_or_else(|p| p.into_inner()).finish_automation_precheck_routed(firing.id, outcome, &routed.route, now)?;
                routed.accepted(accepted.as_ref());
                if let Some(accepted) = accepted {
                    self.dispatch(host, firing, accepted, now)?;
                }
            }
            Ok(Status::CleanupUnconfirmed) | Err(_) if firing.state == FiringState::Interrupted => {}
            Ok(Status::CleanupUnconfirmed) => self.0.registry.lock().unwrap_or_else(|p| p.into_inner()).interrupt_automation_precheck(firing.id, "cagents can't tell whether its first command has ended. Restarting the computer it runs on clears this".into(), now)?,
            Err(error) => self.0.registry.lock().unwrap_or_else(|p| p.into_inner()).interrupt_automation_precheck(firing.id, format!("Cannot verify precheck cleanup: {error}"), now)?,
        }
        Ok(false)
    }

    fn maintain_precheck_retirement(&self, id: Uuid, revision: u64) {
        if let Err(error) = self.retire_precheck(id, revision) {
            // Keep custody when verification is unavailable. Other firings
            // can proceed without relying on this receipt or issuing an ACK.
            tracing::warn!(%id, %error, "precheck retirement could not be verified");
        }
    }

    fn retire_precheck(&self, id: Uuid, revision: u64) -> Result<(), String> {
        // Neither an absent active-census entry nor a missing proof directory
        // authorizes retirement. Distinguish the exact durable model states.
        let state = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_precheck_retirement(id, revision)?;
        if state.is_protected() {
            return Ok(());
        }
        let mut workers = self.0.workers.lock().unwrap_or_else(|p| p.into_inner());
        let directory_missing = match self.0.root.join(id.to_string()).symlink_metadata() {
            Ok(_) => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => return Err(error.to_string()),
        };
        if !workers.contains_key(&id)
            && directory_missing
            && Worker::retirement_revision(&self.0.root, id)
                .map_err(|error| error.to_string())?
                .is_none()
        {
            // A census can contain both names, or a cached directory entry already
            // removed by the first pass. Absence skips work; it proves no ACK.
            return Ok(());
        }
        let worker = workers
            .entry(id)
            .or_insert_with(|| Worker::recover(&self.0.root, id, revision));
        if worker.revision() != revision {
            return Err("Precheck retirement does not match its mapped worker".into());
        }
        if state.is_missing()
            && !worker.retirement_is_unlinked()
            && Worker::retirement_revision(&self.0.root, id).map_err(|error| error.to_string())?
                != Some(revision)
        {
            return Err("Missing firing has no exact durable retirement receipt".into());
        }
        match worker.retire() {
            Ok(false) => return Ok(()),
            Err(error) => {
                tracing::warn!(%id, %error, "retired precheck files could not be reclaimed");
                // Proofs (or their durable retirement receipt) remain on disk.
                // Keep live Child custody, but avoid retaining and rescanning
                // every inaccessible historical directory on ordinary ticks.
                if worker.reaped().unwrap_or(false) {
                    workers.remove(&id);
                }
                return Ok(());
            }
            Ok(true) => {}
        }
        // The actual mapped Child is reaped, and a durable exact receipt now
        // survives both directory deletion and ACK-triggered compaction.
        drop(workers);
        if state.needs_ack() {
            let acknowledged = self
                .0
                .registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .confirm_retired_automation_precheck(id, revision, service::now()?);
            if let Err(error) = acknowledged {
                // The mapped worker still owns this receipt. Retry its ACK
                // on the normal retirement cadence while scheduling other work.
                tracing::warn!(%id, %error, "precheck retirement could not be acknowledged");
                return Ok(());
            }
        }
        let mut workers = self.0.workers.lock().unwrap_or_else(|p| p.into_inner());
        let worker = workers
            .get_mut(&id)
            .ok_or("Precheck retirement lost its mapped owner")?;
        if worker.revision() != revision {
            return Err("Precheck retirement does not match its mapped worker".into());
        }
        if let Err(error) = worker.forget_retirement() {
            // Only receipt reclamation remains. Keep the mapped worker so
            // another tick can retry, including an unlink whose fsync failed.
            tracing::warn!(%id, %error, "retired precheck receipt could not be reclaimed");
            return Ok(());
        }
        workers.remove(&id);
        Ok(())
    }

    fn sweep_prechecks(&self) -> Result<bool, String> {
        let (directory, entries, more) = {
            let mut scan = self.0.cleanup.lock().unwrap_or_else(|p| p.into_inner());
            let Some(iterator) = scan.as_mut() else {
                return Ok(false);
            };
            let directory = iterator
                .fd()
                .and_then(|fd| rustix::io::fcntl_dupfd_cloexec(fd, 0))
                .map_err(|error| error.to_string())?;
            let entries = iterator
                .by_ref()
                .filter(|result| {
                    !result
                        .as_ref()
                        .is_ok_and(|entry| matches!(entry.file_name().to_bytes(), b"." | b".."))
                })
                .take(32)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?;
            let more = entries.len() == 32;
            if !more {
                *scan = None;
            }
            (directory, entries, more)
        };
        for entry in entries {
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            if is_retirement_staging_name(name) {
                let _workers = self.0.workers.lock().unwrap_or_else(|p| p.into_inner());
                if let Err(error) =
                    reclaim_retirement_staging(&directory, entry.file_name(), entry.ino())
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    tracing::warn!(%name, %error, "precheck retirement staging file could not be reclaimed");
                }
                continue;
            }
            let (id, revision) = if let Some(id) = name
                .strip_suffix(".retired")
                .and_then(|name| Uuid::parse_str(name).ok())
            {
                let revision = match Worker::retirement_revision(&self.0.root, id) {
                    Ok(Some(revision)) => revision,
                    Ok(None) => continue,
                    Err(error) => {
                        tracing::warn!(%id, %error, "precheck retirement receipt could not be verified");
                        continue;
                    }
                };
                (id, revision)
            } else {
                let Some(id) = Uuid::parse_str(name).ok() else {
                    continue;
                };
                let kind = match entry.file_type() {
                    rfs::FileType::Unknown => rfs::statat(
                        &directory,
                        entry.file_name(),
                        rfs::AtFlags::SYMLINK_NOFOLLOW,
                    )
                    .map_or(rfs::FileType::Unknown, |stat| {
                        rfs::FileType::from_raw_mode(stat.st_mode)
                    }),
                    kind => kind,
                };
                if kind != rfs::FileType::Directory {
                    continue;
                }
                let Some(revision) = self
                    .0
                    .registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .retired_automation_precheck(id)?
                else {
                    continue;
                };
                (id, revision)
            };
            self.maintain_precheck_retirement(id, revision);
        }
        Ok(more)
    }
}

// Bound both receipt ownership and work per scheduler wake. The durable source
// query has the same maximum; an unavailable journal cannot grow daemon memory.
const MAX_ATTENTION_IN_FLIGHT: usize = 100;

enum AttentionCommit {
    Waiting(std::sync::mpsc::Receiver<Result<(), String>>),
    Committed,
}

#[derive(Default)]
struct AttentionTransfer {
    in_flight: BTreeMap<crate::host::model::AutomationAttentionReceipt, AttentionCommit>,
    retry_at: Option<Instant>,
    retry_delay: Duration,
}

enum AttentionProgress {
    Idle,
    Waiting,
    Retry,
}

impl AttentionTransfer {
    fn defer_retry(&mut self, now: Instant) -> Duration {
        self.retry_delay = if self.retry_delay.is_zero() {
            Duration::from_secs(1)
        } else {
            self.retry_delay
                .saturating_mul(2)
                .min(Duration::from_secs(30))
        };
        self.retry_at = Some(now + self.retry_delay);
        self.retry_delay
    }

    fn retry_remaining(&self, now: Instant) -> Duration {
        self.retry_at
            .map(|deadline| deadline.saturating_duration_since(now))
            .unwrap_or(Duration::from_secs(1))
    }

    /// No journal wait occurs here. Queue admission is bounded, and receipts
    /// are polled before taking the registry lock. A committed receipt survives
    /// a source-ACK storage failure so the next wake can retry that ACK alone.
    fn pump(
        &mut self,
        registry: &agent_execution::SharedRegistry,
        notifications: Option<&crate::host::notifications::Handle>,
    ) -> Result<Option<Duration>, String> {
        self.pump_with_clock(registry, notifications, Instant::now)
    }

    fn pump_with_clock(
        &mut self,
        registry: &agent_execution::SharedRegistry,
        notifications: Option<&crate::host::notifications::Handle>,
        now: impl Fn() -> Instant,
    ) -> Result<Option<Duration>, String> {
        if self.retry_at.is_some_and(|deadline| deadline > now()) {
            // A send/storage cooldown never stops observing original receipt
            // completion. Defer database retries, not ownership bookkeeping.
            self.poll_receipts(registry, false)?;
            let delay = self.retry_remaining(now());
            return Ok(Some(
                if self
                    .in_flight
                    .values()
                    .any(|state| matches!(state, AttentionCommit::Waiting(_)))
                {
                    delay.min(Duration::from_millis(250))
                } else {
                    delay
                },
            ));
        }
        self.retry_at = None;
        match self.pump_ready(registry, notifications) {
            Ok(AttentionProgress::Retry) => Ok(Some(self.defer_retry(now()))),
            Ok(AttentionProgress::Idle) => {
                self.retry_delay = Duration::ZERO;
                Ok(None)
            }
            // Queue admission and pending receipts do not prove recovery.
            // Preserve prior failures until the durable handoff is idle.
            Ok(AttentionProgress::Waiting) => Ok(Some(Duration::from_millis(250))),
            Err(error) => {
                self.defer_retry(now());
                Err(error)
            }
        }
    }

    fn poll_receipts(
        &mut self,
        registry: &agent_execution::SharedRegistry,
        acknowledge: bool,
    ) -> Result<bool, String> {
        use std::sync::mpsc::TryRecvError;

        let mut retry = false;
        let receipts = self.in_flight.keys().copied().collect::<Vec<_>>();
        for receipt in receipts {
            let state = self.in_flight.get_mut(&receipt).expect("captured receipt");
            match state {
                AttentionCommit::Waiting(receiver) => match receiver.try_recv() {
                    Ok(Ok(())) => *state = AttentionCommit::Committed,
                    Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                        // The journal did not prove commit. The source row is
                        // still durable; retry only that pending evidence.
                        self.in_flight.remove(&receipt);
                        retry = true;
                        continue;
                    }
                    Err(TryRecvError::Empty) => continue,
                },
                AttentionCommit::Committed => {}
            }
        }
        if acknowledge {
            let committed = self
                .in_flight
                .iter()
                .filter_map(|(receipt, state)| {
                    matches!(state, AttentionCommit::Committed).then_some(*receipt)
                })
                .collect::<Vec<_>>();
            if !committed.is_empty() {
                registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .ack_automation_attention_batch(&committed)?;
                // Retire proof only after the whole transaction commits. Any
                // failure retains every Committed entry for ACK-only retry.
                // An exact stale ACK can never remove a replacement edge.
                for receipt in committed {
                    self.in_flight.remove(&receipt);
                }
            }
        }

        Ok(retry)
    }

    fn pump_ready(
        &mut self,
        registry: &agent_execution::SharedRegistry,
        notifications: Option<&crate::host::notifications::Handle>,
    ) -> Result<AttentionProgress, String> {
        if self.poll_receipts(registry, true)? {
            return Ok(AttentionProgress::Retry);
        }
        // The first page may consist entirely of these original in-flight
        // edges. At capacity do not acquire a source write transaction merely
        // to rediscover them. Keep the full page limit below when partially
        // occupied, so an in-flight prefix cannot starve later source rows.
        if self.in_flight.len() == MAX_ATTENTION_IN_FLIGHT {
            return Ok(AttentionProgress::Waiting);
        }
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        // Nothing owed: a read settles an idle tick without waiting on another
        // connection's write lock while this registry mutex is held. A row
        // committed just after this read is the same as one after the transaction.
        if self.in_flight.is_empty() && !registry.has_pending_automation_attention()? {
            return Ok(AttentionProgress::Idle);
        }
        // A short Immediate source transaction also excludes writers using a
        // separate execution connection. A stale loaded edge must not enqueue
        // after its committed replacement. Handle admission is only a bounded
        // queue operation; no journal/receiver wait runs inside this callback.
        registry.with_pending_automation_attention(MAX_ATTENTION_IN_FLIGHT, |pending| {
            let busy = !pending.is_empty() || !self.in_flight.is_empty();
            if !busy {
                return Ok(AttentionProgress::Idle);
            }
            let Some(notifications) = notifications else {
                return Ok(AttentionProgress::Retry);
            };
            for pending in pending {
                if self.in_flight.contains_key(&pending.receipt) {
                    continue;
                }
                if self.in_flight.len() == MAX_ATTENTION_IN_FLIGHT {
                    break;
                }
                match notifications.record_committed(pending.event) {
                    Ok(receiver) => {
                        self.in_flight
                            .insert(pending.receipt, AttentionCommit::Waiting(receiver));
                    }
                    // Full/stopped queues leave the source untouched. Do not
                    // make backpressure fail an unrelated scheduling tick.
                    Err(_) => return Ok(AttentionProgress::Retry),
                }
            }
            Ok(AttentionProgress::Waiting)
        })
    }
}

/// What a run is told of the trigger that started it, before its values.
const TRIGGERED: &str = "A trigger started this run. `source` is where it came from, and `text` is what came with it, if anything did.";

/// The most a trigger's text takes in a prompt, where a line break or a quote
/// is written in two bytes and a hidden character in more.
const MAX_TRIGGER_WRITTEN: usize = 2 * crate::automations::MAX_TRIGGER_INPUT_BYTES;

/// What the run's prompt ends with, and where the trigger came from. All of it
/// is from outside, so it goes in as data.
/// Which external trigger of `definition` it is that `external` came by: the
/// one with the label it names as its source, or else the first.
fn external_trigger(
    definition: &crate::automations::Definition,
    external: Option<&crate::automations::ExternalTrigger>,
) -> Option<TriggerId> {
    let source = external?.source.as_deref().map(str::trim);
    let labels: Vec<_> = definition
        .triggers()
        .filter_map(|(id, when)| match when {
            When::External { label } => Some((id, label.as_deref().map(str::trim))),
            _ => None,
        })
        .collect();
    labels
        .iter()
        .find(|(_, label)| source.is_some() && *label == source)
        .or(labels.first())
        .map(|(id, _)| *id)
}

fn format_external_trigger(
    external: Option<&crate::automations::ExternalTrigger>,
) -> (Option<String>, Option<String>) {
    let Some(external) = external else {
        return (None, None);
    };
    let source = external
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let body = external
        .input
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let values: Vec<_> = [("source", source.as_deref()), ("text", body)]
        .into_iter()
        .filter_map(|(name, value)| Some((name, clipped(value?, MAX_TRIGGER_WRITTEN).into())))
        .collect();
    let input = (!values.is_empty()).then(|| {
        let mut prompt = Prompt::for_trigger(TRIGGERED);
        prompt.data(values);
        prompt.finish()
    });
    (input, source)
}

/// Formats a `Command · <preview>` trigger source that always fits within
/// `MAX_TRIGGER_SOURCE_BYTES` on a valid UTF-8 char boundary without control
/// characters.
fn format_command_trigger_source(preview: &str) -> String {
    const PREFIX: &str = "Command · ";
    const ELLIPSIS: &str = "…";
    let max_body =
        crate::automations::MAX_TRIGGER_SOURCE_BYTES.saturating_sub(PREFIX.len() + ELLIPSIS.len());
    let cleaned = preview.trim();
    if cleaned.len() <= max_body {
        return format!("{PREFIX}{cleaned}");
    }
    let mut end = max_body.min(cleaned.len());
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    format!("{PREFIX}{}{ELLIPSIS}", &cleaned[..end])
}

/// Truncates `text` to at most `max_bytes` on a UTF-8 char boundary.
fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn valid_pgid(pid: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(pid).ok().filter(|&p| p > 1)
}

/// RAII guard for a single `When::ShellCommand` child process isolated in its
/// own process group. Never touches unrelated children of the daemon, and
/// always signals the process group BEFORE reaping the leader so the PID
/// cannot be recycled first.
struct ShellTriggerChild(Option<std::process::Child>);

impl ShellTriggerChild {
    fn kill_and_reap(&mut self) {
        if let Some(mut child) = self.0.take() {
            if let Some(pgid) = valid_pgid(child.id()) {
                // SAFETY: `child` was spawned with `process_group(0)` and has
                // not yet been reaped, so `-pgid` targets only this shell
                // trigger's own process group without PID reuse.
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ShellTriggerChild {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

/// Runs a `When::ShellCommand` trigger in `directory` with a hard `timeout`,
/// verifying `target_identity` on an open directory FD and `fchdir`-ing into it
/// (eliminating path TOCTOU). The shell runs in its own process group so
/// timeouts and shutdowns reap only this trigger's own process tree.
/// Returns its stdout (NUL-stripped, trimmed, valid UTF-8 within
/// `MAX_TRIGGER_INPUT_BYTES`) when the command exits with status 0.
fn run_shell_trigger(
    directory: &Path,
    expected_identity: &super::target::Identity,
    command: &str,
    last_run: Option<&str>,
    timeout: Duration,
    stopped: impl Fn() -> bool,
) -> Result<TriggerOutput, TriggerFailure> {
    use std::io::Read;
    use std::os::unix::io::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let opened = match super::target::open(directory) {
        Ok(opened) => opened,
        Err(error) => {
            tracing::warn!(
                directory = %directory.display(),
                %error,
                "skipping shell trigger: cannot open target directory"
            );
            return Err(TriggerFailure::Folder);
        }
    };
    let current = match super::target::Identity::capture(&opened) {
        Ok(current) => current,
        Err(error) => {
            tracing::warn!(
                directory = %directory.display(),
                %error,
                "skipping shell trigger: cannot capture target directory identity"
            );
            return Err(TriggerFailure::Folder);
        }
    };
    if !expected_identity.matches(&current) {
        tracing::warn!(
            directory = %directory.display(),
            "skipping shell trigger: target directory identity changed"
        );
        return Err(TriggerFailure::Folder);
    }

    let dir_fd = opened.as_raw_fd();
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(command)
        .env_remove(crate::agent_execution::AUTHORITY_ENV)
        .env_remove(crate::automations::LAST_RUN_ENV)
        .env_remove("PWD")
        .envs(last_run.map(|time| (crate::automations::LAST_RUN_ENV, time)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    // SAFETY: `fchdir` is async-signal-safe and `opened` stays alive until
    // `spawn()` returns.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fchdir(dir_fd) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().map_err(|_| TriggerFailure::NotRun)?;
    drop(opened);
    let mut guard = ShellTriggerChild(Some(child));
    let child_fd = {
        let child = guard.0.as_ref().ok_or(TriggerFailure::NotRun)?;
        crate::process::identity::child_identity(child).map_err(|_| TriggerFailure::NotRun)?
    };
    let mut stdout = guard
        .0
        .as_mut()
        .and_then(|child| child.stdout.take())
        .ok_or(TriggerFailure::NotRun)?;
    let stdout_fd = stdout.as_raw_fd();
    let flags = unsafe { libc::fcntl(stdout_fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(stdout_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(TriggerFailure::NotRun);
    }

    let deadline = Instant::now() + timeout;
    let out_of_time = || {
        if stopped() {
            Err(TriggerFailure::Stopped)
        } else if Instant::now() >= deadline {
            Err(TriggerFailure::TimedOut(timeout.as_secs()))
        } else {
            Ok(())
        }
    };
    let mut bytes = Vec::new();
    let mut digest = blake3::Hasher::new();
    let mut eof = false;
    let mut status = None;
    let mut buf = [0u8; 4096];

    loop {
        // One that ended is heard out before the time or a stop is looked at. Its
        // end is read first, so that all it wrote can then be.
        if status.is_none()
            && let Some(child) = guard.0.as_ref()
        {
            match crate::process::identity::child_exit_status(
                &child_fd,
                child.id(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) {
                Ok(Some(exit)) => status = Some(exit),
                Ok(None) => {}
                Err(_) => return Err(TriggerFailure::NotRun),
            }
        }
        let mut read_limit_hit = false;
        if !eof {
            // More than a pipe holds.
            const MAX_READS_PER_ITERATION: usize = 32;
            for reads in 0..MAX_READS_PER_ITERATION {
                match stdout.read(&mut buf) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => {
                        digest.update(&buf[..n]);
                        let room =
                            crate::automations::MAX_TRIGGER_INPUT_BYTES.saturating_sub(bytes.len());
                        if room > 0 {
                            bytes.extend_from_slice(&buf[..n.min(room)]);
                        }
                        if reads + 1 == MAX_READS_PER_ITERATION {
                            read_limit_hit = true;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        eof = true;
                        break;
                    }
                }
            }
        }
        if let Some(exit) = status
            && eof
        {
            // Kill any surviving grandchildren in the process group while the
            // leader is still unreaped (PID reserved), then reap the leader.
            guard.kill_and_reap();
            if !exit.success() {
                return Err(exit
                    .code()
                    .map_or(TriggerFailure::Killed, TriggerFailure::Exited));
            }
            bytes.retain(|&b| b != 0);
            let lossy = String::from_utf8_lossy(&bytes);
            let trimmed = lossy.trim();
            return Ok(TriggerOutput {
                text: truncate_utf8_bytes(trimmed, crate::automations::MAX_TRIGGER_INPUT_BYTES)
                    .to_owned(),
                digest: digest.finalize(),
            });
        }
        out_of_time()?;
        if read_limit_hit {
            continue;
        }
        let wait_ms = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50))
            .as_millis()
            .max(1) as libc::c_int;
        let mut fds = [libc::pollfd {
            fd: -1,
            events: 0,
            revents: 0,
        }; 2];
        let mut nfds = 0;
        if !eof {
            fds[nfds] = libc::pollfd {
                fd: stdout_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            nfds += 1;
        }
        if status.is_none() {
            fds[nfds] = libc::pollfd {
                fd: child_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            nfds += 1;
        }
        if nfds > 0 {
            let _ = unsafe { libc::poll(fds.as_mut_ptr(), nfds as libc::nfds_t, wait_ms) };
        }
    }
}

mod trigger_file;
use trigger_file::TriggerFile;

#[cfg(test)]
mod account_tests;

#[cfg(test)]
mod attention_tests;

#[cfg(test)]
mod slot_tests;

#[cfg(test)]
mod tests;
