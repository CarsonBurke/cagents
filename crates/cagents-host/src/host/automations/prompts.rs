//! Answering permission prompts with the automations started by them. While
//! one is on, it watches the pending prompts of the sessions it covers and
//! starts a run of itself to decide them, then answers each through the
//! session's own actor, which applies it only if the very same prompt still
//! waits. Whatever it decides is recorded and noted in the session.
//!
//! It never races the person: a prompt they answer first is gone when the
//! actor checks, and if they write in the session instead, the automation
//! decides again with what they wrote before anything is granted. A prompt
//! has no deadline; the run deciding it is watched instead, and one that
//! stops making progress is ended and its prompts tried again, however long
//! an outage lasts. It adds no permission policy: its answer is one the
//! prompt offers, as the person's would be.
//!
//! The runs are the automation's own, started through the broker like any
//! other: they reuse its agent or start a new one as it says, show in its
//! history, and stop when it is turned off.

mod ledger;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use uuid::Uuid;

pub(super) use self::ledger::SETTLED_RETENTION_MS;
use self::ledger::{Claim, Key, Ledger, Routed, Shown, Turn};
use crate::{
    agent_execution::{Agent, HostedSession, Origin, Run, State},
    automations::{
        Firing, FiringState, PromptScope, Request, Response,
        prompts::{self as shared, Coverage, Decision, Outcome, PromptRef, Status},
    },
    chat,
    host::{
        agent_execution,
        model::automation_prompts::{Answerer, route},
        state::{HostLock, SharedHost},
        wake::Wake,
    },
    model::{AgentId, TerminalId},
};

/// How often it looks again while a prompt or a run is in flight.
const ACTIVE_RECHECK: Duration = Duration::from_secs(1);
/// How often it looks while an automation is on with nothing in flight, in
/// case a prompt arrived without a wake.
const IDLE_RECHECK: Duration = Duration::from_secs(15);
/// How long a session's actor has to take up an answer before refusing it.
const ANSWER_DELIVERY_MS: u64 = 5_000;
/// A run whose conversation hasn't changed for this long has hung. Codex
/// gives up on a silent connection after five minutes and says it is trying
/// again, so a run that is only slow to hear from its model is not one.
const STALLED_AFTER: Duration = Duration::from_secs(6 * 60);
/// How often a run is checked for progress.
const PROGRESS_SAMPLE: Duration = Duration::from_secs(30);
/// How old a settled prompt may be and still be taken in when the daemon
/// starts. Longer than [`SETTLED_RETENTION_MS`], since nothing kept the ones
/// still waiting fresh while the daemon was down.
const RESTORED_RETENTION_MS: u64 = 30 * SETTLED_RETENTION_MS;
const STALLED: &str = "The automation's run stopped responding";
const LOST: &str = "The automation's run could not be read";
const UNREAD: &str = "The session's latest messages could not be read";
const WROTE: &str = "You wrote in the session while it was deciding";
const TAKEN_OVER: &str = "You took over the automation's session";

pub(in crate::host) fn start(host: &SharedHost) -> Result<Answering, String> {
    if host.services().automations().is_none() {
        return Err("automations are not running, so none could decide them".into());
    }
    let handle = Handle(Arc::new(Inner {
        host: Arc::downgrade(host),
        watching: AtomicBool::new(true),
        wake: Wake::default(),
        work: Mutex::default(),
        progress: Mutex::default(),
    }));
    let owner = handle.clone();
    let thread = std::thread::Builder::new()
        .name("prompt-answering".into())
        .spawn(move || owner.run())
        .map_err(|error| error.to_string())?;
    host.services().set_prompt_answering(Some(handle.clone()));
    Ok(Answering {
        handle,
        thread: Some(thread),
    })
}

/// Tells it a session's prompts or activity may have changed. Nothing while
/// no automation answers prompts: it has nothing to watch.
pub(in crate::host) fn wake(host: &SharedHost) {
    if let Some(handle) = handle(host).filter(|handle| handle.0.watching.load(Ordering::Acquire)) {
        handle.wake();
    }
}

/// Tells it the automations may have changed: one turned on, off or edited.
pub(in crate::host) fn automations_changed(host: &SharedHost) {
    if let Some(handle) = handle(host) {
        handle.wake();
    }
}

fn handle(host: &SharedHost) -> Option<Handle> {
    host.services().prompt_answering()
}

/// Owns the thread; dropping it stops the thread.
pub(in crate::host) struct Answering {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Answering {
    fn drop(&mut self) {
        if let Some(host) = self.handle.0.host.upgrade() {
            host.services()
                .clear_prompt_answering_if(|handle| Arc::ptr_eq(&handle.0, &self.handle.0));
        }
        self.handle.0.wake.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Inner {
    host: Weak<HostLock>,
    /// Whether any automation answered prompts at the last look; lets a
    /// session's wake cost nothing while none does.
    watching: AtomicBool,
    wake: Wake,
    work: Mutex<Work>,
    /// How the prompts stood at the last look, for a reader that must not
    /// wait behind `work`, which is held while a run starts.
    progress: Mutex<Progress>,
}

/// The prompts runs are deciding, and those that wait to be tried again.
#[derive(Debug, Clone, Default)]
struct Progress {
    deciding: Vec<PromptRef>,
    retrying: Vec<PromptRef>,
}

#[derive(Default)]
struct Work {
    ledger: Ledger,
    /// The automations it watches for, each at the edit it was turned on or
    /// last changed at. One turned off, edited or removed since stops, and
    /// one newly on leaves what already waits for the person.
    armed: BTreeMap<Uuid, u64>,
    /// Whether it has looked at the sessions since the daemon started. An
    /// automation already on at the first look was on before, so a prompt
    /// that waited across the restart unsettled is still its own. Also set
    /// when what was settled before the restart can't be read.
    looked: bool,
    /// The run each automation has in flight, and when it last made progress.
    watches: BTreeMap<Uuid, Watch>,
    /// Whether every built-in automation was added, as it is once a project
    /// is open.
    seeded: bool,
    /// Why each automation that couldn't move to an open project last
    /// failed, so a failure repeated at every look is reported once.
    move_failures: BTreeMap<Uuid, String>,
}

/// Whether a run is still getting somewhere, by its conversation's
/// generation.
struct Watch {
    firing: Uuid,
    generation: Option<u64>,
    progressed: Instant,
    sampled: Instant,
}

impl Watch {
    fn new(firing: Uuid, now: Instant) -> Self {
        Self {
            firing,
            generation: None,
            progressed: now,
            sampled: now,
        }
    }

    /// Whether the run has hung. `newer` reads its conversation's generation
    /// if that is no longer the one given.
    fn stalled(&mut self, now: Instant, newer: impl FnOnce(Option<u64>) -> Option<u64>) -> bool {
        if now.duration_since(self.sampled) < PROGRESS_SAMPLE {
            return false;
        }
        self.sampled = now;
        if let Some(generation) = newer(self.generation) {
            self.generation = Some(generation);
            self.progressed = now;
        }
        now.duration_since(self.progressed) >= STALLED_AFTER
    }
}

/// A run that hung, to end once the work lock is released.
struct Stalled {
    owner: Uuid,
    firing: Uuid,
    agent: AgentId,
}

impl Work {
    /// Starts watching for each of `answerers` not watched for yet. Whatever
    /// already waits when an automation is turned on is the person's, and
    /// returned for the store to keep. One that was on before the daemon
    /// started keeps what it had not decided; what was the person's then is
    /// settled already.
    fn arm(
        &mut self,
        answerers: &[Answerer],
        pending: &[Routed],
        now: u64,
    ) -> Vec<(Key, chat::Request)> {
        let resuming = !std::mem::replace(&mut self.looked, true);
        let fresh: BTreeSet<Uuid> = answerers
            .iter()
            .filter(|answerer| self.armed.get(&answerer.id) != Some(&answerer.revision))
            .map(|answerer| answerer.id)
            .collect();
        for answerer in answerers.iter().filter(|a| fresh.contains(&a.id)) {
            self.armed.insert(answerer.id, answerer.revision);
        }
        let waiting = pending
            .iter()
            .filter(|(owner, _, _)| !resuming && fresh.contains(owner))
            .map(|(_, session, request)| (*session, request.clone()));
        self.ledger.settle_untracked(waiting, now)
    }

    /// Keeps watching for one that moved, as the edit it now is, and
    /// reports a failure to move once until it changes.
    fn note_moves(&mut self, moves: &super::service::Moves) {
        for moved in &moves.moved {
            if self.armed.get(&moved.id) == Some(&moved.from) {
                self.armed.insert(moved.id, moved.to);
            }
            self.move_failures.remove(&moved.id);
        }
        for (id, error) in &moves.failed {
            if self.move_failures.get(id) != Some(error) {
                tracing::warn!(%error, automation = %id, "an automation answering prompts in every project can't move to an open project yet");
                self.move_failures.insert(*id, error.clone());
            }
        }
    }
}

#[derive(Clone)]
pub(in crate::host) struct Handle(Arc<Inner>);

enum Tick {
    Wait(Option<Duration>),
    Deliver(agent_execution::SharedRegistry, Vec<PendingAnswer>),
    End(agent_execution::SharedRegistry, Vec<Stalled>),
}

/// A resolved verdict, delivered outside the work lock.
struct PendingAnswer {
    key: Key,
    expected: chat::Request,
    /// What the automation was shown of the session, for a verdict that lets
    /// it go on. Its prompt is claimed only once the session was read again;
    /// any other is claimed already.
    shown: Option<Shown>,
    answer: Option<chat::Command>,
    decision: Decision,
    /// The automation's edit it was decided under, and its name.
    revision: u64,
    name: String,
}

/// Who decided, or would have decided, a prompt.
#[derive(Clone, Copy)]
struct By {
    automation: Uuid,
    firing: Option<Uuid>,
    agent: Option<AgentId>,
}

impl By {
    fn turn(automation: Uuid, turn: &Turn, agent: Option<AgentId>) -> Self {
        Self {
            automation,
            firing: Some(turn.firing),
            agent,
        }
    }

    fn decided(decision: &Decision) -> Self {
        Self {
            automation: decision.automation.unwrap_or_default(),
            firing: decision.firing,
            agent: decision.reviewer,
        }
    }
}

fn now() -> Result<u64, String> {
    chat::now_ms().ok_or_else(|| "The system clock is outside the supported range".into())
}

impl Handle {
    pub(in crate::host) fn wake(&self) {
        self.0.wake.notify();
    }

    fn work(&self) -> std::sync::MutexGuard<'_, Work> {
        self.0.work.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn progress(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.0.progress.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn run(&self) {
        let restored = now().and_then(|now| {
            let host = self.0.host.upgrade().ok_or("The daemon is stopping")?;
            agent_execution::registry(&host)?
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .settled_prompts(now, RESTORED_RETENTION_MS)
        });
        match restored {
            Ok((settled, complete)) => {
                let mut work = self.work();
                work.ledger.restore(settled.into_iter().map(|prompt| {
                    (
                        (prompt.session, prompt.request.id.clone()),
                        prompt.request,
                        prompt.at_ms,
                    )
                }));
                // Without all of them it can't tell which waiting prompts
                // were left for the person, so all of them stay theirs.
                work.looked = !complete;
            }
            Err(error) => {
                tracing::warn!(%error, "cannot read the permission prompts already settled");
                self.work().looked = true;
            }
        }
        loop {
            let Some(observed) = self.0.wake.generation() else {
                return;
            };
            let Some(host) = self.0.host.upgrade() else {
                return;
            };
            let next = match self.tick_under_control(&host) {
                Ok(next) => next,
                Err(error) => {
                    tracing::warn!(%error, "could not check for permission prompts to answer");
                    Some(IDLE_RECHECK)
                }
            };
            drop(host);
            let progress = {
                let work = self.work();
                Progress {
                    deciding: work.ledger.deciding(),
                    retrying: work.ledger.retrying(),
                }
            };
            *self.progress() = progress;
            if !self.0.wake.wait(observed, next) {
                return;
            }
        }
    }

    fn tick_under_control(&self, host: &SharedHost) -> Result<Option<Duration>, String> {
        let control = Arc::clone(host.control_gate());
        let retry = if self.0.watching.load(Ordering::Acquire) {
            Duration::from_millis(250)
        } else {
            IDLE_RECHECK
        };
        // Never wait behind shutdown's writer, which may be joining this
        // thread.
        let Some(control_guard) = control.try_shared() else {
            return Ok(Some(retry));
        };
        // A confirmed update takes no new work, and answering a prompt gives
        // its session work.
        if crate::host::client::ensure_control_open(host).is_err()
            || agent_execution::mailbox::refuses_for_update(host)
        {
            return Ok(Some(retry));
        }
        let tick = self.tick(host)?;
        if let Tick::End(registry, stalled) = tick {
            // Under the control admission its close needs.
            for stalled in stalled {
                self.end_stalled(host, &registry, stalled)?;
            }
            return Ok(Some(ACTIVE_RECHECK));
        }
        drop(control_guard);
        match tick {
            Tick::Wait(next) => Ok(next),
            Tick::End(..) => unreachable!("ended above"),
            Tick::Deliver(registry, answers) => {
                for answer in answers {
                    self.answer(host, &registry, answer);
                }
                // Look again with the resulting prompts before starting the
                // next run.
                Ok(Some(Duration::ZERO))
            }
        }
    }

    fn tick(&self, host: &SharedHost) -> Result<Tick, String> {
        let registry = agent_execution::registry(host)?;
        let now = now()?;
        // First, as one added on may answer this look's prompts.
        {
            let mut work = self.work();
            if !work.seeded {
                work.seeded = super::builtins::seed(host);
            }
        }
        // One answering in every project whose project closed moves to an
        // open one, still watching.
        let moves = super::service::move_stranded(host).unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot look for automations to move to an open project");
            Default::default()
        });
        self.work().note_moves(&moves);
        let (answerers, opt_outs) = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            (registry.prompt_answerers()?, registry.prompt_opt_outs()?)
        };
        let broker = host.services().automations();
        let mut work = self.work();
        // One turned off, edited or removed since the last look stops; what
        // it was deciding is the person's.
        let stale: Vec<Uuid> = work
            .armed
            .iter()
            .filter(|(id, revision)| {
                !answerers
                    .iter()
                    .any(|answerer| answerer.id == **id && answerer.revision == **revision)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.withdraw(&registry, broker.as_ref(), &mut work, id, now);
            work.armed.remove(&id);
        }
        self.0
            .watching
            .store(!answerers.is_empty(), Ordering::Release);
        if answerers.is_empty() {
            work.looked = true;
            return Ok(Tick::Wait(None));
        }
        let (pending, withheld) = scan(host, &registry, &answerers, &opt_outs)?;
        let settled = work.arm(&answerers, &pending, now);
        keep_settled(&registry, &settled, now);
        let observed = work.ledger.observe(pending, withheld, now);
        keep_settled(&registry, &observed, now);
        // A confirmed update holds new runs and ends those in flight; the
        // prompts wait for it.
        let held = agent_execution::mailbox::defers_for_update(host);
        let mut answers = Vec::new();
        for (owner, turn) in work.ledger.turns() {
            let Some(answerer) = answerers.iter().find(|answerer| answerer.id == owner) else {
                continue;
            };
            answers.extend(self.follow(
                &registry,
                broker.as_ref(),
                &mut work,
                answerer,
                &turn,
                held,
                now,
            ));
        }
        if !answers.is_empty() {
            return Ok(Tick::Deliver(registry, answers));
        }
        if held {
            // What an update stopped hasn't hung.
            work.watches.clear();
        } else {
            let stalled = stalled(host, &registry, &mut work, &answerers);
            if !stalled.is_empty() {
                return Ok(Tick::End(registry, stalled));
            }
        }
        if let Some(broker) = broker.as_ref().filter(|_| !held) {
            for (owner, due) in work.ledger.due(now) {
                let Some(answerer) = answerers.iter().find(|answerer| answerer.id == owner) else {
                    continue;
                };
                // Its last run is still being wound up; the next starts after.
                if answerer.active_firing.is_some() {
                    continue;
                }
                match self.begin(
                    host,
                    &registry,
                    broker,
                    &mut work,
                    answerer,
                    due.clone(),
                    now,
                ) {
                    Ok(Some(turn)) => work.ledger.begin(owner, turn, now),
                    Ok(None) => {}
                    // An update confirmed meanwhile holds it as above.
                    Err(_) if agent_execution::mailbox::defers_for_update(host) => break,
                    Err(error) => {
                        tracing::warn!(%error, automation = %owner, "an automation could not start answering prompts");
                        let by = By {
                            automation: owner,
                            firing: None,
                            agent: None,
                        };
                        for (key, request) in due {
                            if !work.ledger.retry(&key, &request, now)
                                && work.ledger.settle(&key, &request, now)
                            {
                                keep_settled(&registry, &[(key.clone(), request.clone())], now);
                                record(&registry, &failed(&key, &request, &error, by, now));
                            }
                        }
                    }
                }
            }
        }
        Ok(Tick::Wait(Some(if work.ledger.is_active() {
            ACTIVE_RECHECK
        } else {
            IDLE_RECHECK
        })))
    }

    /// Follows a turn's run: takes its answers once it ends, and stops it
    /// once nothing it decides can be answered any more.
    #[allow(clippy::too_many_arguments)]
    fn follow(
        &self,
        registry: &agent_execution::SharedRegistry,
        broker: Option<&super::Handle>,
        work: &mut Work,
        answerer: &Answerer,
        turn: &Turn,
        held: bool,
        now: u64,
    ) -> Vec<PendingAnswer> {
        let owner = answerer.id;
        let firing = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_firing(turn.firing);
        let firing = match firing {
            Ok(firing) => firing,
            Err(error) => {
                // Its run can't be read, so its answer may never be: give the
                // turn up rather than wait on it forever, and let another try.
                tracing::warn!(%error, automation = %owner, "lost a run answering prompts");
                work.ledger.end_turn(owner);
                let mut lost = turn.clone();
                lost.prompts
                    .retain(|(_, key, expected)| !work.ledger.retry(key, expected, now));
                self.abandon(registry, work, By::turn(owner, turn, None), &lost, now);
                return Vec::new();
            }
        };
        let run = firing.run.and_then(|run| {
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .agent_run(run)
                .ok()
        });
        match run {
            Some(run) if held && run.state.is_terminal() && run.state != State::Succeeded => {
                // The update stopped it, so its prompts go to the next run.
                work.ledger.end_turn(owner);
                let by = By::turn(owner, turn, firing.agent);
                for (_, key, expected) in &turn.prompts {
                    if !work.ledger.give_back(key, expected)
                        && work.ledger.claim(key, expected, now) == Claim::Gone
                    {
                        record(registry, &superseded(key, expected, by, now));
                    }
                }
                Vec::new()
            }
            Some(run) if run.state.is_terminal() => {
                work.ledger.end_turn(owner);
                self.finish(registry, work, answerer, turn, &firing, &run, now)
            }
            _ if !firing.state.is_active() => {
                // It ended without a run that answered, as when it could
                // not start.
                work.ledger.end_turn(owner);
                let error = firing.diagnostic.clone().unwrap_or_else(|| {
                    format!(
                        "Its run ended {} before it answered",
                        firing.state_label().to_lowercase()
                    )
                });
                let by = By::turn(owner, turn, firing.agent);
                for (_, key, expected) in &turn.prompts {
                    if firing.state != FiringState::Cancelled
                        && work.ledger.retry(key, expected, now)
                    {
                        continue;
                    }
                    match work.ledger.claim(key, expected, now) {
                        Claim::Current => {
                            keep_settled(registry, &[(key.clone(), expected.clone())], now);
                            record(registry, &failed(key, expected, &error, by, now));
                        }
                        Claim::Settled => {}
                        Claim::Gone => record(registry, &superseded(key, expected, by, now)),
                    }
                }
                Vec::new()
            }
            _ if !work.ledger.turn_is_live(owner) => {
                // Every prompt it was deciding was answered, or left for the
                // person; its answer could no longer be used. Stopping the
                // run frees the automation for the next prompt.
                cancel(broker, owner, turn.firing);
                work.ledger.end_turn(owner);
                self.abandon(
                    registry,
                    work,
                    By::turn(owner, turn, firing.agent),
                    turn,
                    now,
                );
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// Starts a run of `answerer` deciding `due`, or none when no prompt in
    /// it can be described any more.
    #[allow(clippy::too_many_arguments)]
    fn begin(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        broker: &super::Handle,
        work: &mut Work,
        answerer: &Answerer,
        due: Vec<(Key, chat::Request)>,
        now: u64,
    ) -> Result<Option<Turn>, String> {
        let by = By {
            automation: answerer.id,
            firing: None,
            agent: None,
        };
        // A prompt that can't be described, as when its session closed since
        // it was looked at, drops out alone and is not taken up again. One
        // whose session's latest messages can't be read now waits a while,
        // as after a failed run.
        let described: Vec<((Key, chat::Request), shared::PromptContext, Shown)> = due
            .into_iter()
            .filter_map(|(key, request)| {
                match context(host, registry, key.0, &request, String::new()) {
                    Ok((context, shown)) => Some(((key, request), context, shown)),
                    Err(Undescribed::Unread(error)) => {
                        tracing::warn!(%error, session = %key.0, "a prompt's session could not be read");
                        if !work.ledger.retry(&key, &request, now)
                            && work.ledger.settle(&key, &request, now)
                        {
                            record(registry, &failed(&key, &request, UNREAD, by, now));
                            keep_settled(registry, &[(key, request)], now);
                        }
                        None
                    }
                    Err(Undescribed::Gone(error)) => {
                        tracing::debug!(%error, session = %key.0, "a prompt can no longer be answered");
                        if work.ledger.settle(&key, &request, now) {
                            keep_settled(registry, &[(key, request)], now);
                        }
                        None
                    }
                }
            })
            .enumerate()
            .map(|(index, (prompt, mut context, shown))| {
                context.reference = format!("P{}", index + 1);
                (prompt, context, shown)
            })
            .collect();
        if described.is_empty() {
            return Ok(None);
        }
        let contexts: Vec<_> = described
            .iter()
            .map(|(_, context, _)| context.clone())
            .collect();
        let count = u32::try_from(contexts.len()).unwrap_or(u32::MAX);
        let firing = broker.fire_on_prompts(
            answerer.id,
            answerer.execution_revision,
            count,
            &shared::input(&contexts),
        )?;
        if !firing.state.is_active() {
            let state = firing.state_label().to_lowercase();
            return Err(firing
                .diagnostic
                .unwrap_or_else(|| format!("Its run was {state}")));
        }
        let mut turn = Turn {
            firing: firing.id,
            prompts: Vec::with_capacity(described.len()),
            shown: BTreeMap::new(),
        };
        for ((key, request), context, shown) in described {
            turn.shown.insert(key.clone(), shown);
            turn.prompts.push((context.reference, key, request));
        }
        Ok(Some(turn))
    }

    /// Resolves the verdicts of a run that ended, and claims their prompts
    /// but for those [`Self::take_up`] claims.
    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        registry: &agent_execution::SharedRegistry,
        work: &mut Work,
        answerer: &Answerer,
        turn: &Turn,
        firing: &Firing,
        run: &Run,
        now: u64,
    ) -> Vec<PendingAnswer> {
        let by = By::turn(answerer.id, turn, firing.agent.or(Some(run.agent)));
        let verdicts = match run.state {
            State::Succeeded => shared::parse_verdicts(&run.result.text),
            state => Err(run
                .result
                .diagnostic
                .clone()
                .unwrap_or_else(|| format!("The automation's run ended {}", state.key()))),
        };
        if let Err(error) = &verdicts {
            tracing::warn!(%error, automation = %answerer.id, "an automation gave no usable answer to prompts");
        }
        // One that lost its provider or its connection says nothing about its
        // prompts, so another run gets to try.
        let again = matches!(run.state, State::Failed | State::Interrupted);
        if run.state == State::Succeeded {
            work.ledger.recovered(answerer.id, now);
        }
        let mut answers = Vec::new();
        for (reference, key, expected) in &turn.prompts {
            if again && work.ledger.retry(key, expected, now) {
                continue;
            }
            let resolution = verdicts
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|verdicts| shared::resolve(expected, &verdicts.get(reference)?));
            let goes_on = resolution.as_ref().is_ok_and(|resolution| {
                matches!(resolution.outcome, Outcome::Approved | Outcome::Answered)
            });
            let shown = (goes_on && work.ledger.is_current(key, expected))
                .then(|| turn.shown.get(key).cloned().unwrap_or_default());
            if shown.is_none() {
                match work.ledger.claim(key, expected, now) {
                    Claim::Current => {
                        keep_settled(registry, &[(key.clone(), expected.clone())], now);
                    }
                    Claim::Settled => continue,
                    Claim::Gone => {
                        record(registry, &superseded(key, expected, by, now));
                        continue;
                    }
                }
            }
            let resolution = match resolution {
                Ok(resolution) => resolution,
                Err(error) => {
                    record(registry, &failed(key, expected, &error, by, now));
                    continue;
                }
            };
            let decision = Decision {
                outcome: resolution.outcome,
                action: resolution.action,
                reason: resolution.reason,
                ..decision(key, expected, by, now)
            };
            answers.push(PendingAnswer {
                key: key.clone(),
                expected: expected.clone(),
                shown,
                answer: resolution.answer,
                decision,
                revision: answerer.revision,
                name: answerer.name.clone(),
            });
        }
        answers
    }

    /// Sends a verdict to its session and records what came of it.
    fn answer(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        pending: PendingAnswer,
    ) {
        if let Some(pending) = self.take_up(host, registry, pending) {
            let decision = self.deliver(host, registry, pending);
            record(registry, &decision);
        }
    }

    /// Reads the session again before a verdict that lets it go on is sent.
    /// If the person wrote there since the automation was shown it, or it
    /// can't be read, the verdict isn't given: the prompt goes back to be
    /// decided on what the session says now and, if that happens again, is
    /// left for the person. Returns what to send, if anything.
    fn take_up(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        mut pending: PendingAnswer,
    ) -> Option<PendingAnswer> {
        let Some(shown) = pending.shown.take() else {
            return Some(pending);
        };
        // With no lock held: a session in another process can be slow to
        // answer.
        let wrote = wrote_since(host, pending.key.0, &pending.expected.id, &shown);
        let (key, expected, at) = (&pending.key, &pending.expected, pending.decision.at_ms);
        if let Err(error) = &wrote {
            tracing::warn!(%error, session = %key.0, "a prompt's session could not be read before answering it");
        }
        {
            let mut work = self.work();
            if wrote != Ok(false) && work.ledger.decide_anew(key, expected) {
                return None;
            }
            if work.ledger.claim(key, expected, at) == Claim::Current {
                keep_settled(registry, &[(key.clone(), expected.clone())], at);
            }
        }
        match wrote {
            Ok(false) => {}
            Ok(true) => {
                pending.answer = None;
                pending.decision.outcome = Outcome::Deferred;
                pending.decision.action = None;
                pending.decision.reason = WROTE.into();
            }
            Err(_) => {
                let by = By::decided(&pending.decision);
                record(registry, &failed(key, expected, UNREAD, by, at));
                return None;
            }
        }
        Some(pending)
    }

    /// Sends a verdict to its session, unless the automation was turned
    /// off, edited, or turned off for the session since it began. Returns
    /// the decision as it ended.
    ///
    /// No lock is held over the send. A switch acknowledged before the check
    /// stops the answer; one that lands while it is being sent can't, but
    /// that answer lands within [`ANSWER_DELIVERY_MS`] or is refused by the
    /// session.
    fn deliver(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        pending: PendingAnswer,
    ) -> Decision {
        let PendingAnswer {
            ref key,
            ref expected,
            shown: _,
            answer,
            decision,
            revision,
            ref name,
        } = pending;
        let by = By::decided(&decision);
        let still_on = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let lineage = registry
                .session_lineage(key.0)
                .ok()
                .flatten()
                .map_or(key.0, |lineage| lineage.0);
            registry
                .automation(by.automation)
                .is_ok_and(|automation| automation.enabled && automation.revision == revision)
                && registry.prompt_opt_outs().is_ok_and(|opt_outs| {
                    !opt_outs.contains(&key.0) && !opt_outs.contains(&lineage)
                })
        };
        if !still_on {
            return withdrawn(key, expected, by, decision.at_ms);
        }
        let Some(sent) = chat::now_ms() else {
            return failed(
                key,
                expected,
                "The system clock is outside the supported range",
                by,
                decision.at_ms,
            );
        };
        let result = answer_session(
            host,
            key.0,
            chat::ReviewedAnswer {
                expected: expected.clone(),
                answer,
                declines: decision.outcome == Outcome::Denied,
                note: shared::note(&decision, name),
                // Well inside the wait for the session's reply, so an answer
                // it gives up on is refused rather than applied later.
                expires_at_ms: sent.saturating_add(ANSWER_DELIVERY_MS),
            },
        );
        let at = decision.at_ms;
        match result {
            Ok(()) => decision,
            Err(chat::runtime::Rejection::Refused(reason)) if reason == chat::REVIEW_SUPERSEDED => {
                superseded(key, expected, by, at)
            }
            Err(chat::runtime::Rejection::Refused(reason))
                if reason == chat::REVIEW_DECLINES_OTHERWISE =>
            {
                // Its reason argues for the other answer, so neither is
                // given in its name.
                failed(
                    key,
                    expected,
                    "Its answer would do the opposite of what it decided",
                    by,
                    at,
                )
            }
            Err(chat::runtime::Rejection::Refused(reason)) if reason == chat::REVIEW_LATE => {
                failed(
                    key,
                    expected,
                    "The session didn't take the answer in time",
                    by,
                    at,
                )
            }
            Err(chat::runtime::Rejection::Refused(reason)) if reason == chat::REVIEW_LASTING => {
                failed(
                    key,
                    expected,
                    "It chose a lasting permission, which only you can give",
                    by,
                    at,
                )
            }
            Err(chat::runtime::Rejection::Unacknowledged(error)) => {
                // Its answer expired before the wait for the reply ended, so
                // the session all but surely refused it: the prompt is the
                // person's. Had it landed, its note says so.
                tracing::warn!(%error, session = %key.0, "an automation's answer to a prompt is unconfirmed");
                failed(
                    key,
                    expected,
                    "The session didn't confirm the answer in time, so the prompt was left for you",
                    by,
                    at,
                )
            }
            Err(error) => {
                let error = String::from(error);
                tracing::warn!(%error, session = %key.0, "an automation could not answer a prompt");
                failed(key, expected, &error, by, at)
            }
        }
    }

    /// Records what became of a turn's prompts when its answer could no
    /// longer be used.
    fn abandon(
        &self,
        registry: &agent_execution::SharedRegistry,
        work: &mut Work,
        by: By,
        turn: &Turn,
        now: u64,
    ) {
        for (_, key, expected) in &turn.prompts {
            match work.ledger.claim(key, expected, now) {
                Claim::Current => {
                    keep_settled(registry, &[(key.clone(), expected.clone())], now);
                    record(registry, &failed(key, expected, LOST, by, now));
                }
                Claim::Settled => {}
                Claim::Gone => record(registry, &superseded(key, expected, by, now)),
            }
        }
    }

    /// Ends a run that hung by closing its agent, so the next one starts a
    /// new conversation. Its prompts are tried again, unless too many runs
    /// deciding them failed or the agent can't be closed, which leaves the
    /// automation unable to start another: then they are left for the person.
    fn end_stalled(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        stalled: Stalled,
    ) -> Result<(), String> {
        let Stalled {
            owner,
            firing,
            agent,
        } = stalled;
        tracing::warn!(automation = %owner, %agent, "a run answering prompts stopped responding; ending it");
        let end = || {
            // One the person took over is theirs, whatever it is doing.
            let taken_over = {
                let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                registry.automation_chat_detached(agent)? || registry.agent_is_interactive(agent)?
            };
            if taken_over {
                return Err(TAKEN_OVER.to_owned());
            }
            agent_execution::close_owned(host, &Origin::Automation { id: owner }, agent, None)
                .map(drop)
        };
        // One that failed partway, as on a busy store, is finished by the
        // next.
        let closed = end().or_else(|error| {
            if error == TAKEN_OVER {
                Err(error)
            } else {
                end()
            }
        });
        let reason = match &closed {
            Err(error) if error == TAKEN_OVER => TAKEN_OVER,
            _ => STALLED,
        };
        let now = now()?;
        let mut work = self.work();
        work.watches.remove(&owner);
        let turn = work
            .ledger
            .turn(owner)
            .is_some_and(|turn| turn.firing == firing)
            .then(|| work.ledger.end_turn(owner))
            .flatten();
        let by = By {
            automation: owner,
            firing: Some(firing),
            agent: Some(agent),
        };
        for (_, key, expected) in turn.iter().flat_map(|turn| &turn.prompts) {
            if closed.is_ok() && work.ledger.retry(key, expected, now) {
                continue;
            }
            match work.ledger.claim(key, expected, now) {
                Claim::Current => {
                    keep_settled(registry, &[(key.clone(), expected.clone())], now);
                    record(registry, &failed(key, expected, reason, by, now));
                }
                Claim::Settled => {}
                Claim::Gone => record(registry, &superseded(key, expected, by, now)),
            }
        }
        if let Err(error) = closed {
            tracing::warn!(%error, automation = %owner, %agent, "a run that stopped responding couldn't be ended");
            // What waits behind it can't be decided either.
            let (_, waiting) = work.ledger.disarm(owner, now);
            keep_settled(registry, &waiting, now);
            for (key, request) in &waiting {
                record(registry, &failed(key, request, reason, by, now));
            }
        }
        Ok(())
    }

    /// Stops `owner` deciding anything, as when it is turned off: what went
    /// to it stays the person's, and a run in flight answers nothing.
    fn withdraw(
        &self,
        registry: &agent_execution::SharedRegistry,
        broker: Option<&super::Handle>,
        work: &mut Work,
        owner: Uuid,
        now: u64,
    ) {
        let current: Vec<bool> = work.ledger.turn(owner).map_or_else(Vec::new, |turn| {
            turn.prompts
                .iter()
                .map(|(_, key, expected)| work.ledger.is_current(key, expected))
                .collect()
        });
        let (turn, settled) = work.ledger.disarm(owner, now);
        keep_settled(registry, &settled, now);
        let Some(turn) = turn else {
            return;
        };
        cancel(broker, owner, turn.firing);
        let by = By::turn(owner, &turn, None);
        for ((_, key, expected), current) in turn.prompts.iter().zip(current) {
            let decision = if current {
                withdrawn(key, expected, by, now)
            } else {
                // The person, or the provider, settled it first.
                superseded(key, expected, by, now)
            };
            record(registry, &decision);
        }
    }
}

/// Answering permission prompts' requests. Only the person may make them:
/// the automations answer on their behalf.
pub(in crate::host) fn process(host: &SharedHost, request: Request) -> Result<Response, String> {
    let registry = agent_execution::registry(host)?;
    match request {
        Request::PromptAnswering => {}
        Request::SetSessionPrompts { session, answered } => {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            // Keyed by the session's lineage, so the choice holds for the
            // sessions that resume it.
            let lineage = registry
                .session_lineage(session)?
                .map_or(session, |lineage| lineage.0);
            registry.set_prompt_opt_out(lineage, !answered)?;
            drop(registry);
            automations_changed(host);
        }
        Request::PromptDecisions {
            automation,
            session,
            limit,
        } => {
            return registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .prompt_decisions(automation, session, limit)
                .map(Response::PromptDecisions);
        }
        _ => return Err("Not a request about answering permission prompts".into()),
    }
    status(host, &registry).map(Response::PromptAnswering)
}

/// Which automation answers each live session's prompts, and which prompts
/// none will.
fn status(host: &SharedHost, registry: &agent_execution::SharedRegistry) -> Result<Status, String> {
    let now = now()?;
    let answering = handle(host);
    // Never started, so no prompt will be decided however the automations
    // are set. One still reopening the workspace is about to start it.
    if answering.is_none() && !crate::host::workspace_reopening(host) {
        return Ok(Status::default());
    }
    let Progress { deciding, retrying } =
        answering.map_or_else(Progress::default, |handle| handle.progress().clone());
    let live: Vec<(TerminalId, std::path::PathBuf)> = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .iter()
        .filter(|(_, record)| answerable(&record.handle()))
        .map(|(session, record)| {
            (
                *session,
                record.session().launch.recipe.working_directory.clone(),
            )
        })
        .collect();
    let registry_guard = registry.lock().unwrap_or_else(|p| p.into_inner());
    let answerers = registry_guard.prompt_answerers()?;
    let (settled, _) = registry_guard.settled_prompts(now, SETTLED_RETENTION_MS)?;
    let mut sessions = Vec::new();
    if !answerers.is_empty() && !live.is_empty() {
        let opt_outs: BTreeSet<TerminalId> =
            registry_guard.prompt_opt_outs()?.into_iter().collect();
        let own = registry_guard.prompt_answering_automations()?;
        let places = Places::new(&registry_guard, &answerers)?;
        let lineages = registry_guard.session_lineages(live.iter().map(|(session, _)| *session))?;
        for (session, directory) in live {
            if answers_prompts(&registry_guard, session, &own)? {
                continue;
            }
            let Some(answerer) = route(&answerers, places.project(&directory).as_deref()) else {
                continue;
            };
            let lineage = lineages.get(&session).map_or(session, |lineage| lineage.0);
            sessions.push(Coverage {
                session,
                automation: answerer.id,
                name: answerer.name.clone(),
                on: !opt_outs.contains(&session) && !opt_outs.contains(&lineage),
            });
        }
    }
    drop(registry_guard);
    Ok(Status {
        sessions,
        left: still_shown(host, settled),
        deciding,
        retrying,
    })
}

/// The runs in flight that hung. One kept from before the daemon restarted
/// is watched too: it holds up the automation's next.
fn stalled(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    work: &mut Work,
    answerers: &[Answerer],
) -> Vec<Stalled> {
    let now = Instant::now();
    work.watches.retain(|owner, watch| {
        answerers
            .iter()
            .any(|answerer| answerer.id == *owner && answerer.active_firing == Some(watch.firing))
    });
    let mut stalled = Vec::new();
    for answerer in answerers {
        let Some(firing) = answerer.active_firing else {
            continue;
        };
        let watch = work
            .watches
            .entry(answerer.id)
            .or_insert_with(|| Watch::new(firing, now));
        let mut agent = None;
        let hung = watch.stalled(now, |after| {
            // A run still queued for a free slot has nothing to hang: it
            // counts as progress. One that ended is watched until it is
            // wound up, since the next can't start before.
            let Some(running) = running_agent(registry, firing) else {
                return Some(after.unwrap_or_default());
            };
            agent = Some(running.id);
            let Some(HostedSession::Chat(session)) = running.session else {
                return None;
            };
            let handle = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .chats
                .get(&session.id)
                .map(|record| record.handle())?;
            handle.snapshot(after).map(|snapshot| snapshot.generation)
        });
        if let Some(agent) = agent.filter(|_| hung) {
            stalled.push(Stalled {
                owner: answerer.id,
                firing,
                agent,
            });
        }
    }
    stalled
}

/// The agent of `firing`'s run, once it has one.
fn running_agent(registry: &agent_execution::SharedRegistry, firing: Uuid) -> Option<Agent> {
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let firing = registry.automation_firing(firing).ok()?;
    let run = registry.agent_run(firing.run?).ok()?;
    registry.agent(run.agent).ok()
}

/// Stops an automation's run in flight. Best effort: one already ending
/// ends anyway.
fn cancel(broker: Option<&super::Handle>, automation: Uuid, firing: Uuid) {
    let Some(broker) = broker else {
        return;
    };
    if let Err(error) = broker.cancel(automation, firing) {
        tracing::debug!(%error, %automation, "a run answering prompts was not stopped");
    }
}

fn record(registry: &agent_execution::SharedRegistry, decision: &Decision) {
    let recorded = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .record_prompt_decision(decision);
    if let Err(error) = recorded {
        tracing::warn!(%error, "cannot record what an automation did about a prompt");
    }
}

fn keep_settled(
    registry: &agent_execution::SharedRegistry,
    settled: &[(Key, chat::Request)],
    now: u64,
) {
    if settled.is_empty() {
        return;
    }
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    for ((session, _), request) in settled {
        if let Err(error) = registry.settle_prompt(*session, request, now, SETTLED_RETENTION_MS) {
            tracing::warn!(%error, "cannot keep a prompt that stays the person's");
        }
    }
}

/// The settled prompts their sessions still show, unchanged: those left for
/// the person now. A prompt answered since, or another one that took its
/// ID, is not among them.
fn still_shown(
    host: &SharedHost,
    settled: Vec<crate::host::model::automation_prompts::Settled>,
) -> Vec<PromptRef> {
    let mut sessions: BTreeMap<TerminalId, Vec<chat::Request>> = BTreeMap::new();
    for prompt in settled {
        sessions
            .entry(prompt.session)
            .or_default()
            .push(prompt.request);
    }
    // Read the actors outside the host lock, as `scan` does.
    let handles: Vec<_> = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        sessions
            .keys()
            .filter_map(|session| Some((*session, state.chats.get(session)?.handle())))
            .collect()
    };
    handles
        .into_iter()
        .flat_map(|(session, handle)| {
            let shown = handle.requests();
            sessions
                .remove(&session)
                .unwrap_or_default()
                .into_iter()
                .filter(move |request| shown.contains(request))
                .map(move |request| PromptRef {
                    session,
                    request_id: request.id,
                })
        })
        .collect()
}

fn decision(key: &Key, request: &chat::Request, by: By, now: u64) -> Decision {
    Decision {
        id: Uuid::new_v4(),
        session: key.0,
        request_id: request.id.clone(),
        prompt: shared::title(request),
        outcome: Outcome::Failed,
        action: None,
        reason: String::new(),
        at_ms: now,
        reviewer: by.agent,
        summary: shared::summary(request),
        automation: Some(by.automation),
        firing: by.firing,
    }
}

fn unanswered(
    key: &Key,
    request: &chat::Request,
    outcome: Outcome,
    reason: &str,
    by: By,
    now: u64,
) -> Decision {
    Decision {
        outcome,
        reason: reason.into(),
        ..decision(key, request, by, now)
    }
}

fn failed(key: &Key, request: &chat::Request, error: &str, by: By, now: u64) -> Decision {
    unanswered(key, request, Outcome::Failed, error, by, now)
}

fn superseded(key: &Key, request: &chat::Request, by: By, now: u64) -> Decision {
    unanswered(
        key,
        request,
        Outcome::Superseded,
        "The prompt was answered before the automation's answer reached it",
        by,
        now,
    )
}

fn withdrawn(key: &Key, request: &chat::Request, by: By, now: u64) -> Decision {
    unanswered(
        key,
        request,
        Outcome::Withdrawn,
        "The automation was turned off before it answered",
        by,
        now,
    )
}

/// Whether a session can be waiting on prompts someone may answer.
fn answerable(handle: &chat::runtime::Handle) -> bool {
    !handle.is_completed() && !handle.is_read_only_history() && !handle.is_close_only()
}

/// Whether `session` is one an automation answering prompts runs: its
/// prompts are never sent to one.
fn answers_prompts(
    registry: &crate::host::model::Registry,
    session: TerminalId,
    own: &[Uuid],
) -> Result<bool, String> {
    Ok(registry.agent_for_session(session)?.is_some_and(
        |agent| matches!(agent.origin, Origin::Automation { id } if own.contains(&id)),
    ))
}

/// The project a session's directory is in, read only when an automation
/// covers one project rather than every one.
struct Places(Option<crate::workspace_model::WorkspaceModel>);

impl Places {
    fn new(
        registry: &crate::host::model::Registry,
        answerers: &[Answerer],
    ) -> Result<Self, String> {
        let needed = answerers
            .iter()
            .any(|answerer| answerer.scope == PromptScope::Project);
        Ok(Self(needed.then(|| registry.model()).transpose()?))
    }

    fn project(&self, directory: &std::path::Path) -> Option<std::path::PathBuf> {
        let model = self.0.as_ref()?;
        crate::project_location::place(directory, model).project
    }
}

/// Every prompt live sessions wait on that an automation covers, other than
/// those of the automations' own sessions: those it may answer, each with
/// the automation it goes to, and those of sessions answering is turned
/// off for.
fn scan(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    answerers: &[Answerer],
    opt_outs: &[TerminalId],
) -> Result<(Vec<Routed>, Vec<(TerminalId, chat::Request)>), String> {
    // Read the actors outside the host lock: an actor publishing an update
    // takes it.
    let candidates: Vec<(TerminalId, std::path::PathBuf, chat::runtime::Handle)> = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .iter()
            .filter(|(_, record)| answerable(&record.handle()))
            .map(|(session, record)| {
                (
                    *session,
                    record.session().launch.recipe.working_directory.clone(),
                    record.handle(),
                )
            })
            .collect()
    };
    let waiting: Vec<(TerminalId, std::path::PathBuf, Vec<chat::Request>)> = candidates
        .into_iter()
        .filter_map(|(session, directory, handle)| {
            let requests = handle.requests();
            (!requests.is_empty()).then_some((session, directory, requests))
        })
        .collect();
    if waiting.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let opt_outs: BTreeSet<TerminalId> = opt_outs.iter().copied().collect();
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let own = registry.prompt_answering_automations()?;
    let places = Places::new(&registry, answerers)?;
    let (mut pending, mut withheld) = (Vec::new(), Vec::new());
    for (session, directory, requests) in waiting {
        if answers_prompts(&registry, session, &own)? {
            continue;
        }
        let Some(answerer) = route(answerers, places.project(&directory).as_deref()) else {
            continue;
        };
        let lineage = registry
            .session_lineage(session)?
            .map_or(session, |lineage| lineage.0);
        if opt_outs.contains(&session) || opt_outs.contains(&lineage) {
            withheld.extend(requests.into_iter().map(|request| (session, request)));
        } else {
            pending.extend(
                requests
                    .into_iter()
                    .map(|request| (answerer.id, session, request)),
            );
        }
    }
    Ok((pending, withheld))
}

/// Why the automation can't be told about a prompt.
#[derive(Debug)]
enum Undescribed {
    /// Its session closed, or nothing says what it is.
    Gone(String),
    /// Its session's latest messages, or what the daemon keeps about it,
    /// can't be read now. The automation isn't asked to decide on older
    /// messages, or on none.
    Unread(String),
}

/// The conversation with its newest messages, wherever a reader has moved
/// to. It fails while none of them are loaded.
fn newest(handle: &chat::runtime::Handle) -> Result<chat::Snapshot, String> {
    let snapshot = handle.newest().map_err(|failure| failure.message)?;
    if snapshot.history_loading && snapshot.items.is_empty() {
        return Err("The conversation is still loading".into());
    }
    Ok(snapshot)
}

/// The messages the person sent that wait for the agent to take them, as the
/// transcript will show them.
fn queued(snapshot: &chat::Snapshot) -> impl Iterator<Item = Arc<chat::Item>> {
    snapshot
        .queued_messages
        .iter()
        .map(|message| {
            Arc::new(chat::Item {
                id: message.id.clone(),
                role: chat::Role::User,
                content: chat::ItemContent::Text {
                    text: message.text.clone(),
                    thinking: false,
                    phase: Default::default(),
                },
                started_at: None,
                at: None,
            })
        })
        // Another session's message can wait there too.
        .filter(|item| !crate::agent_execution::mailbox::may_be_frame(item))
}

/// Whether the person wrote in `session`, or queued a message there, since an
/// automation was `shown` it. Not once `request` is settled or the session
/// closed: the answer is refused then, for that reason.
fn wrote_since(
    host: &SharedHost,
    session: TerminalId,
    request: &str,
    shown: &Shown,
) -> Result<bool, String> {
    let handle = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&session)
        .map(|record| record.handle());
    let Some(handle) = handle else {
        return Ok(false);
    };
    let snapshot = newest(&handle)?;
    if !snapshot
        .requests
        .iter()
        .any(|waiting| waiting.id == request)
    {
        return Ok(false);
    }
    // Any message before the first one shown is an older one.
    let known = |item: &Arc<chat::Item>| shown.contains(&item.id);
    let first = snapshot.items.iter().position(known).unwrap_or(0);
    let mut since = snapshot.items[first..]
        .iter()
        .cloned()
        .chain(queued(&snapshot));
    Ok(since.any(|item| item.reader_message() && !known(&item)))
}

/// What the automation is told about `request`, which `session` waits on, and
/// the messages it is shown there.
fn context(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    session: TerminalId,
    request: &chat::Request,
    reference: String,
) -> Result<(shared::PromptContext, Shown), Undescribed> {
    let (provider, directory, handle) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state
            .chats
            .get(&session)
            .ok_or_else(|| Undescribed::Gone("The session closed before it was answered".into()))?;
        (
            record.session().launch.provider,
            record.session().launch.recipe.working_directory.clone(),
            record.handle(),
        )
    };
    let snapshot = newest(&handle).map_err(Undescribed::Unread)?;
    let agent_task = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        match registry
            .agent_for_session(session)
            .map_err(Undescribed::Unread)?
        {
            // Only a task the person gave says what they want; another
            // agent's is context, since that agent may be wrong.
            Some(agent) => registry
                .first_agent_prompt(agent.id)
                .map_err(Undescribed::Unread)?
                .map(|text| shared::Task {
                    text,
                    by_person: !matches!(agent.origin, Origin::Child { .. }),
                }),
            None => None,
        }
    };
    let task = agent_task.or_else(|| match &snapshot.opening_title {
        Some(chat::OpeningTitle::Prompt(prompt)) => Some(shared::Task {
            text: prompt.clone(),
            by_person: true,
        }),
        _ => None,
    });
    let mut request = request.clone();
    // A secret's prefilled value is never shown to anyone, the automation
    // included.
    for field in request.fields.iter_mut().filter(|field| field.secret) {
        field.initial.clear();
    }
    let mut said = snapshot.items.clone();
    said.extend(queued(&snapshot));
    let described = shared::PromptContext {
        reference,
        request,
        provider,
        directory,
        transcript: shared::excerpt(&said),
        permission_mode: snapshot.permission_mode,
        title: snapshot.title,
        task,
    };
    Ok((described, said.iter().map(|item| item.id.clone()).collect()))
}

/// Sends the automation's answer to `session`'s actor, which applies it only
/// while the prompt it decided still waits.
fn answer_session(
    host: &SharedHost,
    session: TerminalId,
    review: chat::ReviewedAnswer,
) -> Result<(), chat::runtime::Rejection> {
    use chat::runtime::Rejection;

    // Reserve the exact attachment while the daemon still admits work. The
    // retained reservation does not cross the socket. Local actors take a
    // bounded queue entry here. Neither path waits for its acknowledgment.
    let gate = crate::host::client::control_gate(host);
    let unavailable =
        || Rejection::Refused("The daemon stopped accepting work before it could answer".into());
    let admission = gate.try_shared().ok_or_else(unavailable)?;
    if crate::host::client::ensure_control_open(host).is_err()
        || agent_execution::mailbox::refuses_for_update(host)
    {
        return Err(unavailable());
    }
    let handle = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&session)
        .map(|record| record.handle())
        .ok_or_else(|| Rejection::Refused(chat::REVIEW_SUPERSEDED.into()))?;
    // A deferral only adds a note, so it doesn't count as resumed work.
    let gives_work = review.answer.is_some();
    let work = gives_work.then(|| agent_execution::begin_work(host, session, &handle));
    let delivery = handle.prepare_reviewed(review);
    drop(admission);
    let result = delivery.and_then(|send| send());
    if let Some(work) = work {
        work.finish(!matches!(result, Err(Rejection::Refused(_))));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{
        super::service::{Moved, Moves},
        Answerer, Decision, Key, Outcome, PROGRESS_SAMPLE, STALLED_AFTER, SharedHost, TerminalId,
        Turn, UNREAD, Undescribed, WROTE, Watch, Work, agent_execution, chat, context,
    };
    use crate::{
        agent_execution::{ResultSummary, Run, State},
        automations::{
            Firing, FiringState, Trigger,
            builtin::{self, PERMISSION_REVIEWER, PERMISSION_REVIEWER_ID},
        },
        chat::{
            protocol::{Adapter, ProcessSpec, Step},
            runtime::Handle,
        },
        model::{AgentId, RunId},
    };
    use std::{
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };
    use uuid::Uuid;

    fn approval(id: &str) -> chat::Request {
        chat::Request {
            kind: chat::RequestKind::Approval,
            id: id.into(),
            title: "Push".into(),
            description: String::new(),
            fields: Vec::new(),
            actions: Vec::new(),
            subject: None,
        }
    }

    fn recipe() -> crate::model::LaunchRecipe {
        crate::model::LaunchRecipe {
            program: "/bin/cat".into(),
            arguments: Vec::new(),
            working_directory: std::env::temp_dir(),
            environment: Default::default(),
            unset_environment: Default::default(),
        }
    }

    /// Hosts a conversation that `handle` runs.
    fn hosted(host: &SharedHost, handle: &Handle) -> TerminalId {
        let id = TerminalId::new();
        let session = chat::Session {
            id,
            proof: None,
            terminal: None,
            native_continuity: Default::default(),
            owned_codex_listener: None,
            launch: chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: recipe(),
                session_id: None,
                draft_model: None,
            },
        };
        let stream = crate::host::chat::presentation::ChatStream::shared(
            handle.clone(),
            Uuid::new_v4(),
            &session,
            Default::default(),
            Default::default(),
        );
        host.lock().unwrap().chats.insert(
            id,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream,
            },
        );
        id
    }

    /// A provider that takes a message into the running turn, queues one that
    /// opens with "later: ", and delivers one that opens with "agent: " as
    /// another agent's. It keeps the actions its prompts were answered with.
    struct Talks {
        said: usize,
        answers: Arc<Mutex<Vec<String>>>,
    }
    impl Adapter for Talks {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: chat::Command) -> Result<Step, String> {
            let event = match command {
                chat::Command::Prompt { text, .. } => {
                    self.said += 1;
                    let id = format!("said-{}", self.said);
                    if let Some(text) = text.strip_prefix("later: ") {
                        chat::Event::QueueChanged(vec![chat::QueuedMessage::new(id, text.into())])
                    } else if let Some(text) = text.strip_prefix("agent: ") {
                        chat::Event::Item(chat::Item {
                            id,
                            role: chat::Role::User,
                            content: chat::ItemContent::Delivery {
                                kind: chat::DeliveryKind::Message,
                                from: "Reviewer".into(),
                                sender: "reviewer".into(),
                                summary: String::new(),
                                body: text.into(),
                            },
                            started_at: None,
                            at: None,
                        })
                    } else {
                        chat::Event::Item(message(id, chat::Role::User, text))
                    }
                }
                chat::Command::Answer {
                    request_id, action, ..
                } => {
                    self.answers.lock().unwrap().push(action);
                    chat::Event::RequestResolved { id: request_id }
                }
                // Lets the conversation close.
                chat::Command::Interrupt => chat::Event::Status {
                    busy: false,
                    detail: String::new(),
                },
                _ => return Ok(Step::default()),
            };
            Ok(Step {
                events: vec![event],
                ..Step::default()
            })
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    fn message(id: String, role: chat::Role, text: String) -> chat::Item {
        chat::Item {
            id,
            role,
            content: chat::ItemContent::Text {
                text,
                thinking: false,
                phase: Default::default(),
            },
            started_at: None,
            at: None,
        }
    }

    /// A conversation of 300 messages, its window moved back by a reader,
    /// that waits on `requests`.
    fn read_back(requests: Vec<chat::Request>, answers: &Arc<Mutex<Vec<String>>>) -> Handle {
        let items = (0..300)
            .map(|n| {
                message(
                    format!("message-{n}"),
                    chat::Role::Assistant,
                    format!("Message {n}"),
                )
            })
            .collect();
        let mut events = vec![
            chat::Event::History {
                items,
                has_earlier: false,
                unfetched: None,
            },
            chat::Event::Status {
                busy: true,
                detail: "Working".into(),
            },
        ];
        events.extend(requests.into_iter().map(chat::Event::Request));
        let handle = opened(events, answers);
        handle.command(chat::Command::Seek { index: 50 }).unwrap();
        handle
    }

    /// A conversation that opens with `events`.
    fn opened(events: Vec<chat::Event>, answers: &Arc<Mutex<Vec<String>>>) -> Handle {
        let spec = ProcessSpec::from(&recipe());
        let mut initial = Step {
            events,
            ..Step::default()
        };
        let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
        let talks = Talks {
            said: 0,
            answers: answers.clone(),
        };
        let handle = Handle::start(spec, Box::new(talks), initial, store, None, |_| {}).unwrap();
        // Answered only once `events` have been taken.
        handle.command(chat::Command::RefreshPermissions).unwrap();
        handle
    }

    fn say(handle: &Handle, text: &str) {
        handle
            .command(chat::Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Steer,
            })
            .unwrap();
    }

    /// The Permission reviewer deciding the one prompt of a session, with
    /// what its runs reply given by the test.
    struct Deciding {
        host: SharedHost,
        registry: agent_execution::SharedRegistry,
        answering: super::Handle,
        answerer: Answerer,
        key: Key,
        handle: Handle,
        /// What the provider was answered.
        answers: Arc<Mutex<Vec<String>>>,
        _directory: tempfile::TempDir,
    }

    impl Deciding {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let repository = directory.path().canonicalize().unwrap();
            let mut registry =
                crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap();
            registry
                .apply(&crate::workspace_model::ModelEdit::OpenProject {
                    repository: repository.clone(),
                    name: "Prompts".into(),
                    kind: crate::model::ProjectKind::Folder,
                })
                .unwrap();
            let target = crate::agent_execution::Target {
                repository: repository.clone(),
                directory: repository,
                placement: None,
            };
            registry
                .add_builtin(
                    PERMISSION_REVIEWER_ID,
                    builtin::default(PERMISSION_REVIEWER, target).unwrap(),
                    crate::automations::DirectoryIdentity {
                        device: 1,
                        inode: 1,
                    },
                    crate::host::model::automation_prompts::Legacy {
                        enabled: true,
                        ..Default::default()
                    },
                    100,
                )
                .unwrap();
            let answerer = registry.prompt_answerers().unwrap().remove(0);
            let host = crate::host::service::test_host();
            let mut request = approval("r1");
            request.actions = [("allow", "Allow once"), ("deny", "Deny")]
                .map(|(id, label)| chat::Choice {
                    id: id.into(),
                    label: label.into(),
                    description: String::new(),
                })
                .into();
            let answers = Arc::default();
            let handle = read_back(vec![request.clone()], &answers);
            let session = hosted(&host, &handle);
            let answering = super::Handle(Arc::new(super::Inner {
                host: Arc::downgrade(&host),
                watching: super::AtomicBool::new(true),
                wake: super::Wake::default(),
                work: Mutex::default(),
                progress: Mutex::default(),
            }));
            let key = (session, request.id.clone());
            answering
                .work()
                .ledger
                .observe([(answerer.id, session, request)], [], 0);
            Self {
                host,
                registry: Arc::new(Mutex::new(registry)),
                answering,
                answerer,
                key,
                handle,
                answers,
                _directory: directory,
            }
        }

        /// Whether the prompt waits for a run to decide it.
        fn is_due(&self) -> bool {
            !self.answering.work().ledger.due(0).is_empty()
        }

        /// A run takes the prompt up, `meanwhile` happens in the session,
        /// and the run chooses `action`. Returns the messages it was shown.
        fn run(&self, action: &str, meanwhile: impl FnOnce()) -> String {
            let owner = self.answerer.id;
            let due = self.answering.work().ledger.due(0).remove(&owner).unwrap();
            let [(key, request)] = <[_; 1]>::try_from(due).unwrap();
            let (described, shown) =
                context(&self.host, &self.registry, key.0, &request, "P1".into()).unwrap();
            let turn = Turn {
                firing: Uuid::new_v4(),
                shown: [(key.clone(), shown)].into(),
                prompts: vec![("P1".into(), key, request)],
            };
            self.answering.work().ledger.begin(owner, turn.clone(), 0);
            meanwhile();

            let agent = AgentId::new();
            let run = Run {
                id: RunId::new(),
                agent,
                state: State::Succeeded,
                revision: 1,
                accepted_ms: 0,
                started_ms: None,
                finished_ms: None,
                provider_key: None,
                result: ResultSummary {
                    text: format!(
                        r#"{{"prompts": [{{"ref": "P1", "decision": "answer", "action": "{action}", "reason": "The task says so."}}]}}"#
                    ),
                    ..Default::default()
                },
            };
            let firing = Firing {
                id: turn.firing,
                automation: owner,
                name: self.answerer.name.clone(),
                revision: self.answerer.revision,
                trigger: Trigger::PermissionPrompts {
                    request: Uuid::new_v4(),
                    prompts: 1,
                },
                state: FiringState::Succeeded,
                release_pending: false,
                cancel_requested: false,
                created_ms: 0,
                started_ms: None,
                finished_ms: None,
                agent: Some(agent),
                run: Some(run.id),
                skip: None,
                diagnostic: None,
                skipped_occurrences: None,
                account: None,
                said: None,
                stopped_by: None,
            };
            let answers = {
                let mut work = self.answering.work();
                work.ledger.end_turn(owner);
                self.answering.finish(
                    &self.registry,
                    &mut work,
                    &self.answerer,
                    &turn,
                    &firing,
                    &run,
                    1,
                )
            };
            for answer in answers {
                self.answering.answer(&self.host, &self.registry, answer);
            }
            described.transcript
        }

        /// Everything recorded about the prompt.
        fn recorded(&self) -> Vec<Decision> {
            self.registry
                .lock()
                .unwrap()
                .prompt_decisions(None, Some(self.key.0), 10)
                .unwrap()
        }

        /// Whether the prompt is kept as the person's, or as answered.
        fn is_settled(&self) -> bool {
            let registry = self.registry.lock().unwrap();
            !registry.settled_prompts(1, 1_000).unwrap().0.is_empty()
        }

        fn answers(&self) -> Vec<String> {
            self.answers.lock().unwrap().clone()
        }

        fn close(self) {
            self.handle.close().unwrap();
        }
    }

    #[test]
    fn an_approval_is_given_at_once_when_nothing_was_written_meanwhile() {
        let deciding = Deciding::new();
        deciding.run("allow", || {});
        assert_eq!(deciding.answers(), ["allow"]);
        assert_eq!(deciding.recorded()[0].outcome, Outcome::Approved);
        assert!(deciding.is_settled());
        assert!(!deciding.is_due());
        deciding.close();
    }

    #[test]
    fn a_prompt_is_decided_again_with_what_the_person_wrote_meanwhile() {
        // Whether the agent already has it or it still waits its turn, and
        // though a reader is far back in the conversation.
        for (written, shown) in [
            ("Leave main alone", "user: Leave main alone"),
            ("later: Then tag it", "user: Then tag it"),
        ] {
            let deciding = Deciding::new();
            let first = deciding.run("allow", || say(&deciding.handle, written));
            assert!(!first.contains(shown));
            assert!(deciding.handle.snapshot(None).unwrap().has_later);
            assert!(deciding.answers().is_empty());
            assert!(deciding.recorded().is_empty(), "nothing was decided yet");
            assert!(!deciding.is_settled(), "it isn't the person's yet");
            assert!(deciding.is_due());

            let second = deciding.run("allow", || {});
            assert_eq!(second.lines().last(), Some(shown));
            assert_eq!(deciding.answers(), ["allow"]);
            assert_eq!(deciding.recorded()[0].outcome, Outcome::Approved);
            deciding.close();
        }
    }

    #[test]
    fn a_prompt_is_left_for_a_person_who_keeps_writing() {
        let deciding = Deciding::new();
        deciding.run("allow", || say(&deciding.handle, "Wait"));
        deciding.run("allow", || say(&deciding.handle, "Not like that"));
        assert!(deciding.answers().is_empty());
        assert_eq!(deciding.handle.requests().len(), 1, "it still waits");
        assert!(!deciding.is_due());
        assert!(deciding.is_settled());
        let recorded = deciding.recorded();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].outcome, Outcome::Deferred);
        assert_eq!(recorded[0].action, None);
        assert_eq!(recorded[0].reason, WROTE);
        deciding.close();
    }

    #[test]
    fn a_refusal_is_given_whatever_was_written_meanwhile() {
        let deciding = Deciding::new();
        deciding.run("deny", || say(&deciding.handle, "Leave main alone"));
        assert_eq!(deciding.answers(), ["deny"]);
        assert_eq!(deciding.recorded()[0].outcome, Outcome::Denied);
        deciding.close();
    }

    #[test]
    fn another_agents_message_holds_no_approval_back() {
        let deciding = Deciding::new();
        deciding.run("allow", || {
            say(&deciding.handle, "agent: The build is green")
        });
        assert_eq!(deciding.answers(), ["allow"]);
        assert_eq!(deciding.recorded()[0].outcome, Outcome::Approved);
        deciding.close();
    }

    #[test]
    fn a_prompt_the_person_answered_is_recorded_as_theirs_though_they_wrote_too() {
        let deciding = Deciding::new();
        deciding.run("allow", || {
            say(&deciding.handle, "Leave main alone");
            deciding
                .handle
                .command(chat::Command::Answer {
                    request_id: "r1".into(),
                    action: "deny".into(),
                    answers: Vec::new(),
                })
                .unwrap();
        });
        assert_eq!(deciding.answers(), ["deny"]);
        assert_eq!(deciding.recorded()[0].outcome, Outcome::Superseded);
        deciding.close();
    }

    #[test]
    fn an_approval_is_not_given_while_the_session_cannot_be_read() {
        let deciding = Deciding::new();
        let session = deciding.key.0;
        // Puts the session on `handle`, whose messages may not be readable.
        let host_with = |handle: &Handle| {
            let other = hosted(&deciding.host, handle);
            let mut state = deciding.host.lock().unwrap();
            let record = state.chats.remove(&other).unwrap();
            state.chats.insert(session, record);
        };
        deciding.run("allow", || host_with(&Handle::fixture_waiting_remote()));
        assert!(deciding.answers().is_empty());
        assert!(deciding.recorded().is_empty());
        assert!(deciding.is_due());

        host_with(&deciding.handle);
        deciding.run("allow", || host_with(&Handle::fixture_waiting_remote()));
        assert!(deciding.answers().is_empty());
        assert!(!deciding.is_due());
        let recorded = deciding.recorded();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].outcome, Outcome::Failed);
        assert_eq!(recorded[0].reason, UNREAD);
        deciding.close();
    }

    #[test]
    fn a_prompt_is_described_by_the_latest_messages_while_a_reader_is_elsewhere() {
        let directory = tempfile::tempdir().unwrap();
        let registry = Arc::new(Mutex::new(
            crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        ));
        let host = crate::host::service::test_host();
        let handle = read_back(Vec::new(), &Arc::default());
        let session = hosted(&host, &handle);
        assert!(handle.snapshot(None).unwrap().has_later);

        let (described, _) =
            context(&host, &registry, session, &approval("r1"), "P1".into()).unwrap();
        assert_eq!(
            described.transcript.lines().last(),
            Some("agent: Message 299")
        );
        assert!(!described.transcript.contains("Message 50"));
        assert!(
            handle.snapshot(None).unwrap().has_later,
            "the reader stays where they are"
        );
        handle.close().unwrap();
    }

    #[test]
    fn a_prompt_whose_sessions_latest_messages_cannot_be_read_is_not_described() {
        let directory = tempfile::tempdir().unwrap();
        let registry = Arc::new(Mutex::new(
            crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        ));
        let host = crate::host::service::test_host();
        let session = hosted(&host, &Handle::fixture_waiting_remote());
        let described = context(&host, &registry, session, &approval("r1"), "P1".into());
        assert!(
            matches!(described, Err(Undescribed::Unread(_))),
            "{described:?}"
        );
    }

    #[test]
    fn a_prompt_is_not_described_while_its_conversation_is_loading() {
        let directory = tempfile::tempdir().unwrap();
        let registry = Arc::new(Mutex::new(
            crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        ));
        let host = crate::host::service::test_host();
        let handle = opened(vec![chat::Event::HistoryLoading(true)], &Arc::default());
        let session = hosted(&host, &handle);
        let described = context(&host, &registry, session, &approval("r1"), "P1".into());
        assert!(
            matches!(described, Err(Undescribed::Unread(_))),
            "{described:?}"
        );
        handle.close().unwrap();
    }

    #[test]
    fn a_run_hangs_only_once_its_conversation_stops_changing() {
        let start = Instant::now();
        let mut watch = Watch::new(Uuid::new_v4(), start);
        assert!(!watch.stalled(start + Duration::from_secs(1), |_| panic!(
            "sampled too soon"
        )));
        // Slow but changing, for far longer than a hang takes.
        let mut now = start;
        for generation in 1..=30 {
            now += PROGRESS_SAMPLE;
            assert!(!watch.stalled(now, |_| Some(generation)));
        }
        let last = now;
        while now + PROGRESS_SAMPLE < last + STALLED_AFTER {
            now += PROGRESS_SAMPLE;
            assert!(!watch.stalled(now, |after| {
                assert_eq!(after, Some(30));
                None
            }));
        }
        assert!(watch.stalled(last + STALLED_AFTER, |_| None));
    }

    #[test]
    fn what_waited_is_the_automations_only_if_it_was_on_before_the_daemon_started() {
        let mut answerer = Answerer {
            id: Uuid::new_v4(),
            revision: 1,
            execution_revision: 1,
            name: "Reviewer".into(),
            repository: "/project".into(),
            scope: crate::automations::PromptScope::Everywhere,
            created_ms: 0,
            active_firing: None,
        };
        let session = TerminalId::new();
        let waiting = [(answerer.id, session, approval("r1"))];
        let settled = |work: &mut Work, answerer: &Answerer| {
            work.arm(std::slice::from_ref(answerer), &waiting, 0).len()
        };

        // On when the daemon starts: it was on before.
        let mut work = Work::default();
        assert_eq!(settled(&mut work, &answerer), 0);
        // Turned off and on since.
        answerer.revision = 2;
        assert_eq!(settled(&mut work, &answerer), 1);
        assert_eq!(settled(&mut work, &answerer), 0, "settled once");
        // Turned on only after the first look, or on while what was left for
        // the person before the restart can't be read.
        let mut work = Work {
            looked: true,
            ..Work::default()
        };
        assert_eq!(settled(&mut work, &answerer), 1);
    }

    #[test]
    fn a_moved_automation_keeps_watching_and_a_repeated_failure_is_noted_once() {
        let (moved, other, stuck) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut work = Work::default();
        work.armed.insert(moved, 3);
        work.armed.insert(other, 7);
        let failed = Moves {
            moved: Vec::new(),
            failed: vec![(stuck, "busy".into())],
        };
        work.note_moves(&failed);
        work.note_moves(&failed);
        assert_eq!(
            work.move_failures.get(&stuck).map(String::as_str),
            Some("busy")
        );
        work.note_moves(&Moves {
            moved: vec![
                Moved {
                    id: moved,
                    from: 3,
                    to: 4,
                },
                Moved {
                    id: stuck,
                    from: 1,
                    to: 2,
                },
            ],
            failed: Vec::new(),
        });
        // Still watching, at the edit it now is, so what it was deciding
        // stays its own; one not watching isn't started by moving.
        assert_eq!(work.armed.get(&moved), Some(&4));
        assert_eq!(work.armed.get(&other), Some(&7));
        assert_eq!(work.armed.get(&stuck), None);
        assert!(work.move_failures.is_empty());
    }
}
