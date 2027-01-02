//! Answering permission prompts with the automations started by them. While
//! one is on, it watches the pending prompts of the sessions it covers and
//! starts a run of itself for each in turn, then gives the answer through the
//! session's own actor, which applies it only if the very same prompt still
//! waits. Whatever it decides is recorded and noted in the session.
//!
//! It never races the person: a prompt they answer first is gone when the
//! actor checks. A prompt has no deadline; the run deciding it is watched
//! instead, and one that stops making progress is ended and its prompts tried
//! again, however long an outage lasts. It adds no permission policy: its
//! answer is one the prompt offers, as the person's would be.
//!
//! The runs are the automation's own, started through the broker like any
//! other: they reuse its agent or start a new one as it says, show in its
//! history, and stop when it is turned off.

mod devices;
mod ledger;
pub(in crate::host) mod remote;
mod session;
mod written;
pub(in crate::host) use written::{Written, person_writes, tells};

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

pub(super) use self::{ledger::SETTLED_RETENTION_MS, session::waiting_prompts};
use self::{
    ledger::{Claim, Key, Ledger, Routed, Turn},
    session::{Folders, Kept, Unused, answerable, context},
};
use crate::{
    agent_execution::{Agent, HostedSession, Origin, Run, State},
    automations::{
        Firing, FiringState, PromptScope, Request, Response,
        prompts::{
            self as shared, Coverage, Decision, Offered, Outcome, PromptRef, Ruling, Said, Status,
        },
    },
    chat,
    host::{
        agent_execution,
        model::automation_prompts::{Answerer, Settled, route},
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
/// How soon to check again when a prompt's folders weren't read yet.
const FOLDERS_RECHECK: Duration = Duration::from_millis(50);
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
/// How often the settled prompts too old to remember are forgotten.
const FORGET_EVERY: Duration = Duration::from_secs(60 * 60);
const STALLED: &str = "The automation's run stopped responding";
const LOST: &str = "The automation's run could not be read";
const UNREAD: &str = "The session's latest messages could not be read";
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
        asked: Mutex::default(),
        devices: Default::default(),
        folders: Mutex::default(),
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
    host.services().prompt_offers().changed();
    if let Some(handle) = handle(host).filter(|handle| handle.0.watching.load(Ordering::Acquire)) {
        handle.wake();
    }
}

/// Tells it a run of an automation may have started or ended, or a session's
/// prompts may be the person's now.
pub(in crate::host) fn runs_changed(host: &SharedHost) {
    host.services().prompt_offers().changed();
    if let Some(handle) = handle(host) {
        handle.wake();
    }
}

/// Tells it a session here reached `device`, so that one waiting to try it
/// again does now.
pub(in crate::host) fn device_reached(host: &SharedHost, device: &str) {
    if let Some(handle) = handle(host) {
        handle.0.devices.reached(device);
    }
}

/// Tells it the automations may have changed: one turned on, off or edited.
pub(in crate::host) fn automations_changed(host: &SharedHost) {
    host.services().prompt_offers().changed();
    if let Some(handle) = handle(host) {
        handle.0.devices.changed();
        handle.wake();
    }
}

/// Tells it which linked devices' prompts to decide may have changed. Nothing
/// more is asked of one no longer chosen once this returns.
pub(in crate::host) fn devices_changed(host: &SharedHost) {
    let Some(handle) = handle(host) else {
        return;
    };
    handle.0.devices.changed();
    let followed = agent_execution::registry(host).and_then(|registry| {
        let answerers = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .prompt_answerers()?;
        handle.0.devices.follow(&handle, &registry, &answerers);
        Ok(())
    });
    if let Err(error) = followed {
        tracing::warn!(%error, "cannot tell which devices' prompts to answer; trying again");
        handle.wake();
    }
}

/// How the connection to each device whose prompts are decided here stands.
pub(in crate::host) fn device_connections(
    host: &SharedHost,
) -> BTreeMap<String, crate::device_trust::RelayState> {
    handle(host).map_or_else(BTreeMap::new, |handle| handle.0.devices.connections())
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
        self.handle.0.devices.close();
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
    /// The automations the person asked to answer what waits now, until the
    /// next look gives it to them.
    asked: Mutex<BTreeSet<Uuid>>,
    /// The linked devices whose prompts the automations here decide.
    devices: devices::Devices,
    /// Whose folders each waiting prompt can act in, read once ahead of
    /// `work` and of the control admission.
    folders: Mutex<Vec<(TerminalId, chat::Request, Folders)>>,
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
    /// Whether settled prompts from before startup have been restored under
    /// the same registry lock as `prompt_answerers` on the first tick.
    restored: bool,
    /// The last external settled-prompt generation synced from the registry.
    settled_generation: u64,
    /// The run each automation has in flight, and when it last made progress.
    watches: BTreeMap<Uuid, Watch>,
    /// Whether every built-in automation was added, as it is once a project
    /// is open.
    seeded: bool,
    /// Why each automation that couldn't move to an open project last
    /// failed, so a failure repeated at every look is reported once.
    move_failures: BTreeMap<Uuid, String>,
    /// When it last forgot the settled prompts too old to remember. The first
    /// time is a while after it starts, once the sessions still showing
    /// theirs are back.
    forgot_ms: Option<u64>,
    /// Prompts left for the person because no run could decide them, whose
    /// sessions are still to say so.
    undecided: Vec<(chat::Request, Decision)>,
    /// What runs said that came to nothing, which their chats are still to say.
    unused: Vec<Unused>,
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
    /// Records that `decision` left `request` for the person because nothing
    /// could decide it, and has its session say so.
    fn leave_undecided(
        &mut self,
        registry: &agent_execution::SharedRegistry,
        request: &chat::Request,
        decision: Decision,
    ) {
        record(registry, &decision);
        self.undecided.push((request.clone(), decision));
    }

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

    /// Whether [`Self::forget_settled`] is about to forget.
    fn may_forget(&self, now: u64) -> bool {
        self.forgot_ms
            .is_some_and(|last| u128::from(now.saturating_sub(last)) >= FORGET_EVERY.as_millis())
    }

    /// Has the store forget the settled prompts too old to remember.
    fn forget_settled(&mut self, registry: &agent_execution::SharedRegistry, now: u64) {
        let last = *self.forgot_ms.get_or_insert(now);
        if u128::from(now.saturating_sub(last)) < FORGET_EVERY.as_millis() {
            return;
        }
        self.forgot_ms = Some(now);
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(error) = registry.forget_settled_prompts(now, SETTLED_RETENTION_MS) {
            tracing::warn!(%error, "cannot forget the permission prompts settled long ago");
        }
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

/// A resolved verdict and its claimed prompt, delivered outside the work lock.
struct PendingAnswer {
    kept: Kept,
    /// How often the person had written in its session when the run was told
    /// of it.
    written: u64,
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

    fn asked(&self) -> std::sync::MutexGuard<'_, BTreeSet<Uuid>> {
        self.0.asked.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn progress(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.0.progress.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn run(&self) {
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
        if self.0.watching.load(Ordering::Acquire) {
            self.read_folders(host);
        }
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
        let tick = self.check(host)?;
        if let Tick::End(registry, stalled) = tick {
            // Under the control admission its close needs.
            for stalled in stalled {
                self.end_stalled(host, &registry, stalled)?;
            }
            drop(control_guard);
            self.say_undecided(host, &registry);
            return Ok(Some(ACTIVE_RECHECK));
        }
        drop(control_guard);
        match tick {
            Tick::Wait(next) => {
                self.say_undecided(host, &agent_execution::registry(host)?);
                Ok(next)
            }
            Tick::End(..) => unreachable!("ended above"),
            Tick::Deliver(registry, answers) => {
                for answer in answers {
                    self.answer(host, &registry, answer);
                }
                self.say_undecided(host, &registry);
                // Look again with the resulting prompts before starting the
                // next run.
                Ok(Some(Duration::ZERO))
            }
        }
    }

    fn folders(&self) -> std::sync::MutexGuard<'_, Vec<(TerminalId, chat::Request, Folders)>> {
        self.0.folders.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// What was read for a prompt. `None` for one that came up since, or before
    /// any automation answered prompts.
    fn folders_of(&self, session: TerminalId, request: &chat::Request) -> Option<Folders> {
        self.folders()
            .iter()
            .find(|(of, read, _)| *of == session && read == request)
            .map(|(_, _, folders)| folders.clone())
    }

    /// Reads the folders of the prompts that wait and weren't read yet, and
    /// forgets those of the others.
    fn read_folders(&self, host: &SharedHost) {
        let waiting = waiting_prompts(host);
        let mut read = std::mem::take(&mut *self.folders());
        let waiting = waiting
            .into_iter()
            .flat_map(|(session, _, requests)| {
                requests.into_iter().map(move |request| (session, request))
            })
            .map(|(session, request)| {
                let known = read
                    .iter()
                    .position(|(of, known, _)| *of == session && *known == request);
                let folders = match known {
                    Some(at) => read.swap_remove(at).2,
                    None if host.shutting_down() => Folders::unread(),
                    None => Folders::read(host, session, &request),
                };
                (session, request, folders)
            })
            .collect();
        *self.folders() = waiting;
    }

    /// A check with no thread of its own.
    #[cfg(test)]
    fn tick(&self, host: &SharedHost) -> Result<Tick, String> {
        self.read_folders(host);
        self.check(host)
    }

    fn check(&self, host: &SharedHost) -> Result<Tick, String> {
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
        if !moves.moved.is_empty()
            && let Err(error) = crate::host::device_trust::chosen::note_moves(&moves.moved)
        {
            tracing::warn!(error = %error.message, "an automation that moved to an open project leaves what waits on linked devices to the person");
        }
        let (needs_restore, seen_settled) = {
            let work = self.work();
            (!work.restored, work.settled_generation)
        };
        let (answerers, opt_outs, restored, synced_settled, settled_generation) = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let settled_generation = registry.prompt_settled_generation();
            let restored = if needs_restore {
                let offers = host.services().prompt_offers();
                if let Err(error) = offers.restore_settled(&registry, now) {
                    tracing::warn!(%error, "cannot restore the permission prompts already settled");
                }
                Some((
                    registry.settled_prompts(now, RESTORED_RETENTION_MS),
                    registry.recent_prompt_decisions(now, RESTORED_RETENTION_MS),
                ))
            } else {
                None
            };
            let synced_settled = if !needs_restore && settled_generation != seen_settled {
                Some(registry.settled_prompts(now, RESTORED_RETENTION_MS)?)
            } else {
                None
            };
            (
                registry.prompt_answerers()?,
                registry.prompt_opt_outs()?,
                restored,
                synced_settled,
                settled_generation,
            )
        };
        self.0.devices.follow(self, &registry, &answerers);
        let broker = host.services().automations();
        let mut work = self.work();
        // One turned off, edited or removed since the last look stops; what
        // it was deciding is the person's. Run before adopting external
        // settled rows so in-flight turns record `Outcome::Withdrawn` rather
        // than `Outcome::Superseded`.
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
        if let Some((restored, restored_decisions)) = restored {
            work.restored = true;
            work.settled_generation = settled_generation;
            match restored {
                Ok((settled, complete)) => {
                    let settled = settled.into_iter().map(|prompt| {
                        (
                            (prompt.session, prompt.request_id),
                            prompt.request,
                            prompt.at_ms,
                        )
                    });
                    work.ledger.restore(settled, now);
                    // Without all of them it can't tell which waiting prompts
                    // were left for the person, so all of them stay theirs.
                    if !complete {
                        work.looked = true;
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "cannot read the permission prompts already settled");
                    work.looked = true;
                }
            }
            match restored_decisions {
                Ok((decisions, complete)) => {
                    let decided = decisions
                        .into_iter()
                        .filter(|decision| decision.outcome != Outcome::Superseded)
                        .map(|decision| {
                            (
                                (decision.session, decision.request_id),
                                decision.prompt,
                                decision.summary,
                                decision.at_ms,
                            )
                        });
                    work.ledger.restore_decided(decided, now);
                    if !complete {
                        work.looked = true;
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "cannot read the permission prompt decisions already recorded"
                    );
                    work.looked = true;
                }
            }
        } else if let Some((settled, _)) = synced_settled {
            work.settled_generation = settled_generation;
            let settled = settled.into_iter().map(|prompt| {
                (
                    (prompt.session, prompt.request_id),
                    prompt.request,
                    prompt.at_ms,
                )
            });
            work.ledger.adopt_settled(settled);
        }
        self.0
            .watching
            .store(!answerers.is_empty(), Ordering::Release);
        // Before anything below forgets old ones: what was left for the person
        // stays theirs, also while the computer that decides the prompts here
        // is away.
        if work.may_forget(now)
            && let Err(error) = remote::keep_left(host, &registry, now)
        {
            tracing::warn!(%error, "cannot keep the prompts left for the person");
            // Nothing is forgotten until they are kept.
            work.forgot_ms = Some(now);
        }
        let written = host.services().written();
        if answerers.is_empty() {
            // Those of a linked computer's automations.
            if let Err(error) = written.forget_gone(host, &registry, now) {
                tracing::warn!(%error, "cannot forget the prompts that no longer wait");
            }
            self.asked().clear();
            work.looked = true;
            work.forget_settled(&registry, now);
            let wait = if super::builtins::asks_shell() {
                ACTIVE_RECHECK
            } else {
                FORGET_EVERY
            };
            return Ok(Tick::Wait(Some(wait)));
        }
        let before = written.before_look();
        let (pending, withheld) = scan(host, &registry, &answerers, &opt_outs)?;
        let settled = work.arm(&answerers, &pending, now);
        keep_settled(&registry, &settled, now)?;
        let asked = std::mem::take(&mut *self.asked());
        let given_back: Vec<Routed> = pending
            .iter()
            .filter(|(owner, _, _)| asked.contains(owner))
            .cloned()
            .collect();
        let observed = work.ledger.observe(pending, withheld, now);
        keep_settled(&registry, &observed, now)?;
        for owner in asked {
            let waiting = given_back
                .iter()
                .filter(|(to, _, _)| *to == owner)
                .map(|(_, session, request)| (*session, request.clone()));
            let given = work.ledger.take_back(owner, waiting, now);
            for key in &given {
                written.forget(&registry, key);
            }
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .unsettle_prompts(&given)?;
        }
        // Before any waits its turn.
        written.seen(host, &registry, work.ledger.undecided(), &before, now)?;
        work.forget_settled(&registry, now);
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
        // What a run's reply came to is said under it, before the next begins.
        if !answers.is_empty() || !work.unused.is_empty() {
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
        let mut next = None;
        if let Some(broker) = broker.as_ref().filter(|_| !held) {
            for (owner, due) in work.ledger.due(now) {
                let Some(answerer) = answerers.iter().find(|answerer| answerer.id == owner) else {
                    continue;
                };
                // Its last run is still being wound up; the next starts after.
                if answerer.busy {
                    continue;
                }
                // Its folders aren't read here, under `work`, but ahead of the
                // next check.
                let Some(folders) = self.folders_of(due.0.0, &due.1) else {
                    next = Some(FOLDERS_RECHECK);
                    continue;
                };
                match self.begin(
                    host,
                    &registry,
                    broker,
                    &mut work,
                    answerer,
                    due.clone(),
                    folders,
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
                        let (key, request) = due;
                        if !work.ledger.retry(&key, &request, now)
                            && work.ledger.settle(&key, &request, now)
                        {
                            warn_keep_settled(&registry, &[(key.clone(), request.clone())], now);
                            work.leave_undecided(
                                &registry,
                                &request,
                                failed(&key, &request, &error, by, now),
                            );
                        }
                    }
                }
            }
        }
        Ok(Tick::Wait(Some(next.unwrap_or(
            if work.ledger.is_active() {
                ACTIVE_RECHECK
            } else {
                IDLE_RECHECK
            },
        ))))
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
    ) -> Option<PendingAnswer> {
        let owner = answerer.id;
        let Turn {
            key,
            request: expected,
            ..
        } = turn;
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
                if !work.ledger.retry(key, expected, now) {
                    self.abandon(registry, work, By::turn(owner, turn, None), turn, now);
                }
                return None;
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
                // The update stopped it, so its prompt goes to the next run.
                work.ledger.end_turn(owner);
                let by = By::turn(owner, turn, firing.agent);
                if !work.ledger.give_back(key, expected)
                    && work.ledger.claim(key, expected, now) == Claim::Gone
                {
                    record(registry, &superseded(key, expected, by, now));
                }
                None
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
                if firing.state != FiringState::Cancelled && work.ledger.retry(key, expected, now) {
                    return None;
                }
                match work.ledger.claim(key, expected, now) {
                    Claim::Current => {
                        warn_keep_settled(registry, &[(key.clone(), expected.clone())], now);
                        work.leave_undecided(
                            registry,
                            expected,
                            failed(key, expected, &error, by, now),
                        );
                    }
                    Claim::Settled => {}
                    Claim::Gone => record(registry, &superseded(key, expected, by, now)),
                }
                None
            }
            _ if !work.ledger.turn_is_live(owner) => {
                // The prompt was answered, or left for the person, so its
                // answer could no longer be used. Stopping the run frees the
                // automation for the next prompt.
                cancel(broker, owner, turn.firing);
                work.ledger.end_turn(owner);
                self.abandon(
                    registry,
                    work,
                    By::turn(owner, turn, firing.agent),
                    turn,
                    now,
                );
                None
            }
            _ => None,
        }
    }

    /// Starts a run of `answerer` deciding `due`, or none when that can't be
    /// described any more.
    #[allow(clippy::too_many_arguments)]
    fn begin(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        broker: &super::Handle,
        work: &mut Work,
        answerer: &Answerer,
        due: (Key, chat::Request),
        folders: Folders,
        now: u64,
    ) -> Result<Option<Turn>, String> {
        let (key, request) = due;
        // Before anything is read, so that what is written meanwhile counts.
        let written = host
            .services()
            .written()
            .sending(registry, key.0, &request, now)?;
        // One whose session closed since it was looked at is not taken up again.
        let Some(context) = context(host, key.0, &request, folders) else {
            if work.ledger.settle(&key, &request, now) {
                warn_keep_settled(registry, &[(key, request)], now);
            }
            return Ok(None);
        };
        let by = starter(host, registry, answerer, key.0);
        let firing = broker.fire_on_prompts(
            answerer.id,
            answerer.execution_revision,
            by,
            1,
            &shared::input(key.0, &context, work.ledger.unclear(&key)),
            None,
        )?;
        if !firing.state.is_active() {
            let state = firing.state_label().to_lowercase();
            return Err(firing
                .diagnostic
                .unwrap_or_else(|| format!("Its run was {state}")));
        }
        Ok(Some(Turn {
            firing: firing.id,
            key,
            request,
            written,
        }))
    }

    /// Reads the reply of a run that ended, and claims its prompt.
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
    ) -> Option<PendingAnswer> {
        let by = By::turn(answerer.id, turn, firing.agent.or(Some(run.agent)));
        let (key, expected) = (&turn.key, &turn.request);
        let replied = run.state == State::Succeeded;
        let reply = replied.then(|| Said::of(run));
        let unclear = reply
            .as_ref()
            .and_then(|reply| reply.as_ref().err().copied());
        let said = match reply {
            Some(reply) => reply.map_err(|unclear| unclear.to_string()),
            None => Err(run
                .result
                .diagnostic
                .clone()
                .unwrap_or_else(|| format!("The automation's run ended {}", run.state.key()))),
        };
        if let Err(error) = &said {
            tracing::warn!(%error, automation = %answerer.id, "an automation gave no usable answer to a prompt");
        }
        if replied {
            work.ledger.recovered(answerer.id, now);
        }
        // One that lost its provider or its connection says nothing about its
        // prompt, so another run gets to try.
        if matches!(run.state, State::Failed | State::Interrupted)
            && work.ledger.retry(key, expected, now)
        {
            return None;
        }
        if let Some(unclear) = unclear
            && work.ledger.ask_again(key, expected, unclear)
        {
            let why = unclear.to_string();
            (work.unused).push(Unused::of(failed(key, expected, &why, by, now)));
            return None;
        }
        // Whether the reply said to do something about the prompt.
        let decided = replied
            && !matches!(
                said,
                Ok(Said {
                    ruling: Ruling::Leave,
                    ..
                })
            );
        if let Err(error) = adopt_external_settled_prompt(registry, work, key, expected, now) {
            tracing::warn!(
                %error,
                session = %key.0,
                "cannot verify settled prompts before answering"
            );
            work.ledger.settle(key, expected, now);
            return None;
        }
        let kept = match work.ledger.claim(key, expected, now) {
            Claim::Current => match Kept::record(registry, key, expected, now) {
                Ok(kept) => kept,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        session = %key.0,
                        "cannot keep a prompt settled before answering it"
                    );
                    return None;
                }
            },
            Claim::Settled => return None,
            Claim::Gone => {
                let decision = superseded(key, expected, by, now);
                record(registry, &decision);
                if decided {
                    work.unused.push(Unused::of(decision));
                }
                return None;
            }
        };
        let resolution = match said.and_then(|said| shared::resolve(expected, &said)) {
            Ok(resolution) => resolution,
            Err(error) => {
                let decision = failed(key, expected, &error, by, now);
                if decided {
                    work.unused.push(Unused::of(decision.clone()));
                }
                work.leave_undecided(registry, expected, decision);
                return None;
            }
        };
        Some(PendingAnswer {
            kept,
            written: turn.written,
            answer: resolution.answer,
            decision: Decision {
                outcome: resolution.outcome,
                action: resolution.action,
                reason: resolution.reason,
                ..decision(key, expected, by, now)
            },
            revision: answerer.revision,
            name: answerer.name.clone(),
        })
    }

    /// Sends a verdict to its session and records what came of it.
    fn answer(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        pending: PendingAnswer,
    ) {
        let (session, request_id) = pending.kept.key().clone();
        let decided = pending.decision.outcome;
        let (decision, left) = self.deliver(host, registry, pending);
        if decision.outcome != decided {
            let mut unused = Unused::of(decision.clone());
            // Unconfirmed, it may have been applied.
            unused.unsure = decision.outcome == Outcome::Failed && !left;
            self.work().unused.push(unused);
        }
        let forget = matches!(
            decision.outcome,
            Outcome::Approved | Outcome::Denied | Outcome::Answered
        )
        .then_some((session, request_id.as_str()));
        record_and_forget(registry, &decision, forget);
    }

    /// Sends a verdict to its session, unless the automation was turned
    /// off, edited, or turned off for the session since it began. Returns
    /// the decision as it ended, and whether the session refused the answer.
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
    ) -> (Decision, bool) {
        let PendingAnswer {
            kept,
            written,
            answer,
            decision,
            revision,
            name,
        } = pending;
        let automation = By::decided(&decision).automation;
        let expected = kept.expected().clone();
        let key = kept.key().clone();
        let still_on = |key: &Key| {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let lineage = registry
                .session_lineage(key.0)
                .ok()
                .flatten()
                .map_or(key.0, |lineage| lineage.0);
            registry
                .automation(automation)
                .is_ok_and(|automation| automation.enabled && automation.revision == revision)
                && registry.prompt_opt_outs().is_ok_and(|opt_outs| {
                    !opt_outs.contains(&key.0) && !opt_outs.contains(&lineage)
                })
        };
        let (decision, left) =
            session::give(host, kept, still_on, written, answer, decision, &name);
        host.services().written().forget(registry, &key);
        if left {
            self.work().undecided.push((expected, decision.clone()));
        }
        (decision, left)
    }

    /// Says in each session whose prompt no run could decide that it is left
    /// for the person, and why, while the prompt still waits. Says under a
    /// run's reply, too, that nothing came of it.
    ///
    /// No lock is held over the sends. The decision is already recorded, so a
    /// session that can't take the note loses only the note.
    fn say_undecided(&self, host: &SharedHost, registry: &agent_execution::SharedRegistry) {
        let (undecided, unused) = {
            let mut work = self.work();
            (
                std::mem::take(&mut work.undecided),
                std::mem::take(&mut work.unused),
            )
        };
        for unused in unused {
            unused.say(host, registry);
        }
        for (expected, decision) in undecided {
            let name = decision.automation.and_then(|automation| {
                let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                let automation = registry.automation(automation).ok()?;
                Some(automation.definition.name)
            });
            let Some(name) = name else {
                continue;
            };
            session::say(host, expected, &decision, &name);
        }
    }

    /// Records what became of a turn's prompt when its answer could no longer
    /// be used.
    fn abandon(
        &self,
        registry: &agent_execution::SharedRegistry,
        work: &mut Work,
        by: By,
        turn: &Turn,
        now: u64,
    ) {
        let (key, expected) = (&turn.key, &turn.request);
        match work.ledger.claim(key, expected, now) {
            Claim::Current => {
                warn_keep_settled(registry, &[(key.clone(), expected.clone())], now);
                work.leave_undecided(registry, expected, failed(key, expected, LOST, by, now));
            }
            Claim::Settled => {}
            Claim::Gone => record(registry, &superseded(key, expected, by, now)),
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
        // If it was a device's, whoever follows that takes its end as this.
        self.0.devices.stalled(owner, firing);
        let end = || {
            // One the person took over is theirs, whatever it is doing.
            let taken_over = {
                let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                registry.automation_chat_detached(agent)? || registry.agent_is_interactive(agent)?
            };
            if taken_over {
                return Err(TAKEN_OVER.to_owned());
            }
            agent_execution::close_owned(
                host,
                &Origin::Automation { id: owner },
                agent,
                None,
                crate::chat::StopCause::Cagents,
            )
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
        if closed.is_err() {
            self.0.devices.not_stalled(owner);
        }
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
        if let Some(Turn {
            key,
            request: expected,
            ..
        }) = &turn
            && !(closed.is_ok() && work.ledger.retry(key, expected, now))
        {
            match work.ledger.claim(key, expected, now) {
                Claim::Current => {
                    warn_keep_settled(registry, &[(key.clone(), expected.clone())], now);
                    work.leave_undecided(
                        registry,
                        expected,
                        failed(key, expected, reason, by, now),
                    );
                }
                Claim::Settled => {}
                Claim::Gone => record(registry, &superseded(key, expected, by, now)),
            }
        }
        if let Err(error) = closed {
            tracing::warn!(%error, automation = %owner, %agent, "a run that stopped responding couldn't be ended");
            // What waits behind it can't be decided either.
            let (_, waiting) = work.ledger.disarm(owner, now);
            warn_keep_settled(registry, &waiting, now);
            for (key, request) in &waiting {
                work.leave_undecided(registry, request, failed(key, request, reason, by, now));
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
        let current = work.ledger.turn_is_live(owner);
        let (turn, settled) = work.ledger.disarm(owner, now);
        warn_keep_settled(registry, &settled, now);
        let Some(turn) = turn else {
            return;
        };
        cancel(broker, owner, turn.firing);
        let by = By::turn(owner, &turn, None);
        let decision = if current {
            withdrawn(&turn.key, &turn.request, by, now)
        } else {
            // The person, or the provider, settled it first.
            superseded(&turn.key, &turn.request, by, now)
        };
        record(registry, &decision);
    }
}

/// Answering permission prompts' requests. Only the person may make them:
/// the automations answer on their behalf.
pub(in crate::host) fn process(host: &SharedHost, request: Request) -> Result<Response, String> {
    let registry = agent_execution::registry(host)?;
    match request {
        Request::PromptAnswering => {}
        Request::SetSessionPrompts { session, answered } => {
            if answered {
                let now = now()?;
                let waiting: Vec<(TerminalId, Vec<chat::Request>)> = waiting_prompts(host)
                    .into_iter()
                    .map(|(session, _, requests)| (session, requests))
                    .collect();
                let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                registry.opt_in_session_prompts(session, &waiting, now)?;
            } else {
                let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                // Keyed by the session's lineage, so the choice holds for the
                // sessions that resume it.
                let lineage = registry
                    .session_lineage(session)?
                    .map_or(session, |lineage| lineage.0);
                registry.set_prompt_opt_out(lineage, true)?;
            }
            runs_changed(host);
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

/// Has `id`, an automation that answers permission prompts, answer those that
/// wait now, also the ones left for the person: what running it by hand does.
/// `None` for an automation that something else starts, also besides prompts:
/// running that by hand gives it a run of its own.
pub(super) fn answer_waiting(
    host: &SharedHost,
    id: Uuid,
    execution_revision: u64,
    confirmed: bool,
) -> Result<Option<Status>, super::service::Error> {
    let registry = agent_execution::registry(host)?;
    let (answerers, opt_outs) = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        // One that is gone may still have run by hand, which its broker says.
        let Ok(automation) = registry.automation(id) else {
            return Ok(None);
        };
        let definition = &automation.definition;
        if !definition.answers_when_run() {
            return Ok(None);
        }
        if !confirmed {
            return Err("Confirm that this automation may answer the prompts waiting now".into());
        }
        if automation.execution_revision != execution_revision {
            return Err("The automation changed since you last saw it".into());
        }
        // What it answers while it is on is what turning it on agreed to.
        if !automation.enabled {
            return Err("Enable this automation first, so that it can answer prompts".into());
        }
        (registry.prompt_answerers()?, registry.prompt_opt_outs()?)
    };
    if agent_execution::mailbox::defers_for_update(host) {
        return Err(super::service::Error::UpdateInProgress);
    }
    let answering = handle(host).ok_or("Automations are still starting; try again in a moment")?;
    let (pending, _) = scan(host, &registry, &answerers, &opt_outs)?;
    if !pending.iter().any(|(owner, _, _)| *owner == id) {
        return Err(shared::NOTHING_WAITS.into());
    }
    answering.asked().insert(id);
    answering.wake();
    Ok(Some(status(host, &registry)?))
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
            if started(&registry_guard, session, &own)? == Started::Answering {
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
            // One that asks for permission itself waits for the person.
            if !handle.requests().is_empty() {
                return Some(after.unwrap_or_default());
            }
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

fn record_and_forget(
    registry: &agent_execution::SharedRegistry,
    decision: &Decision,
    forget_settled: Option<(TerminalId, &str)>,
) {
    let recorded = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .record_prompt_decision_and_forget_settled(decision, forget_settled);
    if let Err(error) = recorded {
        tracing::warn!(%error, "cannot record what an automation did about a prompt");
    }
}

/// If `automation_prompt_settled` was updated outside the ledger since the
/// last tick, adopts any matching settled row for `key` without advancing
/// `work.settled_generation` so the next tick still withdraws any stale
/// automation before adopting the remaining external settlements.
fn adopt_external_settled_prompt(
    registry: &agent_execution::SharedRegistry,
    work: &mut Work,
    key: &Key,
    expected: &chat::Request,
    at: u64,
) -> Result<(), String> {
    let settled = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        if registry.prompt_settled_generation() == work.settled_generation {
            return Ok(());
        }
        registry.settled_prompt(key.0, &key.1, at, RESTORED_RETENTION_MS)?
    };
    if let Some(settled) = settled
        && ledger::is_settled(&settled.request, expected)
    {
        work.ledger
            .adopt_settled([(key.clone(), settled.request, settled.at_ms)]);
    }
    Ok(())
}

fn keep_settled(
    registry: &agent_execution::SharedRegistry,
    settled: &[(Key, chat::Request)],
    now: u64,
) -> Result<(), String> {
    if settled.is_empty() {
        return Ok(());
    }
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    for ((session, _), request) in settled {
        // Those of the last day are forgotten apart, once the ones that still
        // wait were kept: see [`Work::forget_settled`].
        registry.settle_prompt(*session, request, now, RESTORED_RETENTION_MS)?;
    }
    Ok(())
}

fn warn_keep_settled(
    registry: &agent_execution::SharedRegistry,
    settled: &[(Key, chat::Request)],
    now: u64,
) {
    if let Err(error) = keep_settled(registry, settled, now) {
        tracing::warn!(%error, "cannot keep a prompt that stays the person's");
    }
}

/// The settled prompts their sessions still show: those left for
/// the person now. A prompt answered since, or another one that took its
/// ID, is not among them.
fn still_shown(host: &SharedHost, settled: Vec<Settled>) -> Vec<PromptRef> {
    let mut sessions: BTreeMap<TerminalId, Vec<Settled>> = BTreeMap::new();
    for prompt in settled {
        sessions.entry(prompt.session).or_default().push(prompt);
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
                .filter(move |prompt| {
                    shown.iter().any(|request| {
                        request.id == prompt.request_id
                            && ledger::is_settled(&prompt.request, request)
                    })
                })
                .map(move |prompt| PromptRef {
                    session,
                    request_id: prompt.request_id,
                })
        })
        .collect()
}

fn decision(key: &Key, request: &chat::Request, by: By, now: u64) -> Decision {
    Decision {
        id: Uuid::new_v4(),
        device: None,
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

/// Who started a session, as far as answering its prompts goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Started {
    /// An automation answering prompts runs it, or started it through agents of
    /// its own. Its prompts are never sent to one, which would have it answer
    /// itself.
    Answering,
    /// A session on a linked computer did, itself or through agents here. That
    /// may be the automation that answers prompts there, which only that
    /// computer knows.
    Elsewhere,
    Otherwise,
}

fn started(
    registry: &crate::host::model::Registry,
    session: TerminalId,
    own: &[Uuid],
) -> Result<Started, String> {
    let mut agent = registry.agent_for_session(session)?;
    let mut seen = BTreeSet::new();
    while let Some(started) = agent {
        match started.origin {
            Origin::Automation { id } if own.contains(&id) => return Ok(Started::Answering),
            Origin::Child { parent } if seen.insert(parent.0) => {
                agent = registry.agent_of_lineage(parent)?;
                if agent.is_none() && registry.peer_of(parent)?.is_some() {
                    return Ok(Started::Elsewhere);
                }
            }
            _ => break,
        }
    }
    Ok(Started::Otherwise)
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
            .flat_map(|answerer| &answerer.triggers)
            .any(|(_, scope)| *scope == PromptScope::Project);
        Ok(Self(needed.then(|| registry.model()).transpose()?))
    }

    fn project(&self, directory: &std::path::Path) -> Option<std::path::PathBuf> {
        let model = self.0.as_ref()?;
        crate::project_location::place(directory, model).project
    }
}

/// Which trigger of `answerer` has it answer `session`.
fn starter(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    answerer: &Answerer,
    session: TerminalId,
) -> Option<crate::automations::TriggerId> {
    if let [(only, _)] = answerer.triggers[..] {
        return Some(only);
    }
    let directory = {
        let host = host.lock().unwrap_or_else(|p| p.into_inner());
        let chat = host.chats.get(&session)?;
        chat.session().launch.recipe.working_directory.clone()
    };
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let places = Places::new(&registry, std::slice::from_ref(answerer)).ok()?;
    answerer
        .starter(places.project(&directory).as_deref())
        .map(|(_, trigger)| trigger)
}

/// Every prompt live sessions wait on that an automation covers, other than
/// those of the automations' own sessions: those it may answer, each with
/// the automation it goes to, and those left for the person: every prompt of
/// a session answering is turned off for, and any other than an approval an
/// automation can be shown whole and answer once.
fn scan(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    answerers: &[Answerer],
    opt_outs: &[TerminalId],
) -> Result<(Vec<Routed>, Vec<(TerminalId, chat::Request)>), String> {
    let waiting = waiting_prompts(host);
    if waiting.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let opt_outs: BTreeSet<TerminalId> = opt_outs.iter().copied().collect();
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let own = registry.prompt_answering_automations()?;
    let places = Places::new(&registry, answerers)?;
    let (mut pending, mut withheld) = (Vec::new(), Vec::new());
    for (session, directory, requests) in waiting {
        if started(&registry, session, &own)? == Started::Answering {
            continue;
        }
        let Some(answerer) = route(answerers, places.project(&directory).as_deref()) else {
            continue;
        };
        let lineage = registry
            .session_lineage(session)?
            .map_or(session, |lineage| lineage.0);
        let off = opt_outs.contains(&session) || opt_outs.contains(&lineage);
        for request in requests {
            if off || Offered::of(&request).is_none() {
                withheld.push((session, request));
            } else {
                pending.push((answerer.id, session, request));
            }
        }
    }
    Ok((pending, withheld))
}

#[cfg(test)]
mod tests {
    use super::{
        super::service::{Moved, Moves},
        Answerer, By, Decision, Folders, Inner, Key, Outcome, PROGRESS_SAMPLE,
        SETTLED_RETENTION_MS, STALLED_AFTER, Started, TerminalId, Turn, Watch, Work,
        agent_execution, answer_waiting, chat, context, failed, now, scan,
        session::WROTE,
        shared,
    };
    use crate::{
        agent::Provider,
        agent_execution::{Authority, Destination, Lineage, ResultSummary, Run, State, Submit},
        automations::{
            Firing, FiringState, Trigger,
            builtin::{self, PERMISSION_REVIEWER, PERMISSION_REVIEWER_ID},
        },
        chat::{
            protocol::{Adapter, ProcessSpec, Step},
            runtime::Handle,
        },
        host::{
            agent_execution::tests::{
                acp_mode::{install_fixture_provider, install_fixture_scripts},
                automation_fixture, eventually, fixture, isolated, pending_requests,
            },
            state::SharedHost,
        },
        model::{AgentId, RunId},
    };
    use std::{
        collections::BTreeSet,
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };
    use uuid::Uuid;

    fn everywhere() -> Answerer {
        Answerer {
            id: Uuid::new_v4(),
            revision: 1,
            execution_revision: 1,
            name: "Reviewer".into(),
            repository: "/project".into(),
            triggers: vec![(1, crate::automations::PromptScope::Everywhere)],
            created_ms: 0,
            active_firing: None,
            busy: false,
        }
    }

    /// Starts the agent `request` asks for with `prompt`, in a mode that asks.
    fn start(host: &SharedHost, authority: &Authority, request: &Submit, prompt: &str) -> AgentId {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some("default".into());
        request.prompt = prompt.into();
        request.idempotency_key = prompt.into();
        agent_execution::submit(host, authority, request)
            .unwrap()
            .agent
            .id
    }

    /// The session `agent` runs in and the request it waits on.
    fn waiting(host: &SharedHost, agent: AgentId) -> (TerminalId, chat::Request) {
        let [request]: [chat::Request; 1] = pending_requests(host, agent).try_into().unwrap();
        let registry = agent_execution::registry(host).unwrap();
        let session = registry.lock().unwrap().agent(agent).unwrap().session;
        (session.unwrap().id(), request)
    }

    /// What offers no way to allow it, or none to refuse it, is the person's,
    /// and so is everything in a session it is turned off for.
    #[test]
    fn an_automation_is_given_only_what_it_may_allow_or_refuse_where_it_is_on() {
        if isolated("host::automations::prompts::tests::an_automation_is_given_only_what_it_may_allow_or_refuse_where_it_is_on").is_some() {
            return;
        }
        let (host, request, path) = fixture();
        let root = path.parent().unwrap();
        install_fixture_scripts(root);
        let state = install_fixture_provider(root, "agy", "agy");
        std::fs::write(state.join("permission-lasts"), "").unwrap();
        let person = Authority::default();
        let ordinary = start(&host, &person, &request, "ASK_PERMISSION");
        let (ordinary, may_answer) = waiting(&host, ordinary);
        let mut lasting = request;
        let Destination::New(spec) = &mut lasting.destination else {
            unreachable!()
        };
        spec.provider = crate::agent::Provider::Antigravity;
        let lasting = start(&host, &person, &lasting, "Ask permission");
        let (lasting, may_refuse) = waiting(&host, lasting);
        assert!(!may_refuse.only_a_person_answers(), "{may_refuse:?}");

        let registry = agent_execution::registry(&host).unwrap();
        let answerers = [everywhere()];
        let (pending, withheld) = scan(&host, &registry, &answerers, &[]).unwrap();
        assert_eq!(pending, [(answerers[0].id, ordinary, may_answer.clone())]);
        // It could only refuse the other, which a run would be for nothing.
        assert_eq!(withheld, [(lasting, may_refuse.clone())]);

        let (pending, withheld) = scan(&host, &registry, &answerers, &[ordinary]).unwrap();
        assert!(pending.is_empty(), "{pending:?}");
        assert_eq!(withheld.len(), 2);
        for kept in [(ordinary, may_answer), (lasting, may_refuse)] {
            assert!(withheld.contains(&kept), "{withheld:?}");
        }
    }

    /// A session whose prompt no run could decide says so once, while the
    /// prompt waits for the person as it was.
    #[test]
    fn a_session_says_that_its_prompt_could_not_be_decided() {
        if isolated(
            "host::automations::prompts::tests::a_session_says_that_its_prompt_could_not_be_decided",
        )
        .is_some()
        {
            return;
        }
        let (host, request, _) = fixture();
        let automation = automation_fixture(&host, &request);
        let agent = start(&host, &Authority::default(), &request, "ASK_PERMISSION");
        let (session, asked) = waiting(&host, agent);
        let registry = agent_execution::registry(&host).unwrap();
        let by = By {
            automation: automation.id,
            firing: None,
            agent: None,
        };
        let key = (session, asked.id.clone());
        let decision = failed(&key, &asked, "The run ended early", by, now().unwrap());
        let mut changed = asked.clone();
        changed.title = "Another request".into();
        let answering = answering(&host);
        // One that no longer waits as it was read is not spoken of.
        answering.work().undecided = vec![
            (
                changed,
                failed(&key, &asked, "Superseded", by, now().unwrap()),
            ),
            (asked.clone(), decision.clone()),
        ];
        answering.say_undecided(&host, &registry);
        assert!(answering.work().undecided.is_empty());

        let handle = host.lock().unwrap().chats[&session].handle();
        let notes = || {
            let snapshot = handle.snapshot(None).unwrap();
            let notes = snapshot
                .items
                .iter()
                .filter(|item| item.id.starts_with(shared::NOTE_ID_PREFIX));
            notes.map(|item| (**item).clone()).collect::<Vec<_>>()
        };
        eventually(|| !notes().is_empty(), "the session was not told");
        let note = shared::note(&decision, &automation.definition.name);
        let [said] = notes().try_into().unwrap();
        assert_eq!((said.id, said.content), (note.id, note.content));
        assert_eq!(handle.requests(), [asked]);
    }

    /// A run that answers prompts starts in a project that is off, also where
    /// command rules have other chats there ask: its mode never does.
    #[test]
    fn prompts_are_answered_in_a_project_that_is_off_with_command_rules() {
        use crate::automations::builtin::PERMISSION_REVIEWER_ID;
        if isolated(
            "host::automations::prompts::tests::prompts_are_answered_in_a_project_that_is_off_with_command_rules",
        )
        .is_some()
        {
            return;
        }
        let (host, request, path) = fixture();
        let project = path.with_file_name("project");
        let rules = project.join(".codex/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("default.rules"), "").unwrap();
        let mut settings = crate::settings::AppSettings::default();
        settings
            .project_trust
            .insert(project.to_str().unwrap().into(), false);
        let file = crate::instance::settings_path().unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        crate::settings::save(&file, &settings).unwrap();

        let _broker = crate::host::automations::start(&host).unwrap();
        assert!(super::super::builtins::seed(&host));
        let registry = agent_execution::registry(&host).unwrap();
        {
            let mut registry = registry.lock().unwrap();
            let revision = registry
                .automation(PERMISSION_REVIEWER_ID)
                .unwrap()
                .revision;
            registry
                .set_event_automation_enabled(
                    PERMISSION_REVIEWER_ID,
                    revision,
                    true,
                    true,
                    now().unwrap(),
                )
                .unwrap();
        }
        let agent = start(&host, &Authority::default(), &request, "ASK_PERMISSION");
        waiting(&host, agent);

        let answering = answering(&host);
        let runs = || {
            let history =
                registry
                    .lock()
                    .unwrap()
                    .automation_history(Some(PERMISSION_REVIEWER_ID), None, 10);
            history.unwrap().firings.len()
        };
        // Its folders weren't read before this check, so it waits for the next.
        let super::Tick::Wait(Some(next)) = answering.check(&host).unwrap() else {
            panic!("it had something to deliver");
        };
        assert_eq!((runs(), next), (0, super::FOLDERS_RECHECK));
        answering.tick(&host).unwrap();
        assert!(answering.work().undecided.is_empty());
        assert_eq!(runs(), 1, "a run was started");
    }

    /// Answers prompts for `host` with no thread of its own.
    fn answering(host: &SharedHost) -> super::Handle {
        let answering = super::Handle(Arc::new(Inner {
            host: Arc::downgrade(host),
            watching: super::AtomicBool::new(true),
            wake: Default::default(),
            work: Default::default(),
            progress: Default::default(),
            asked: Default::default(),
            devices: Default::default(),
            folders: Mutex::default(),
        }));
        host.services()
            .set_prompt_answering(Some(answering.clone()));
        answering
    }

    fn typed(text: &str) -> chat::Command {
        chat::Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Steer,
        }
    }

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
    fn hosted(host: &SharedHost, handle: &Handle, provider: crate::agent::Provider) -> TerminalId {
        let id = TerminalId::new();
        let session = chat::Session {
            id,
            proof: None,
            terminal: None,
            native_continuity: Default::default(),
            owned_codex_listener: None,
            launch: chat::Launch {
                provider,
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

    /// A provider that takes a message into the running turn, or asks for what
    /// one opening with "ask: " names. It keeps the actions its prompts were
    /// answered with.
    struct Talks {
        said: usize,
        answers: Arc<Mutex<Vec<String>>>,
    }
    impl Talks {
        fn told(&mut self, text: &str) -> chat::Event {
            self.said += 1;
            if let Some(id) = text.strip_prefix("ask: ") {
                return chat::Event::Request(prompt_request(id, &format!("Approve {id}")));
            }
            let id = format!("said-{}", self.said);
            chat::Event::Item(message(id, chat::Role::User, text.into()))
        }
    }
    impl Adapter for Talks {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: chat::Command) -> Result<Step, String> {
            let events = match command {
                chat::Command::Prompt { text, .. } => vec![self.told(&text)],
                chat::Command::Answer {
                    request_id, action, ..
                } => {
                    self.answers.lock().unwrap().push(action);
                    vec![chat::Event::RequestResolved { id: request_id }]
                }
                // Lets the conversation close.
                chat::Command::Interrupt => vec![chat::Event::Status {
                    busy: false,
                    detail: String::new(),
                }],
                _ => Vec::new(),
            };
            Ok(Step {
                events,
                ..Step::default()
            })
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn answer_lasts(&self, request_id: &str, _: &str) -> Option<bool> {
            request_id.starts_with('r').then_some(false)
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
        handle.command(typed(text)).unwrap();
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
            let handle = read_back(vec![request], &answers);
            // Shown under an ID of cagents' own.
            let [request] = <[_; 1]>::try_from(handle.requests()).unwrap();
            let session = hosted(&host, &handle, Provider::Codex);
            let answering = answering(&host);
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
        /// and the run chooses `action`. Returns what it was told.
        fn run(&self, action: &str, meanwhile: impl FnOnce()) -> shared::PromptContext {
            let (described, answer) = self.finish_with(action, meanwhile);
            if let Some(answer) = answer {
                self.answering.answer(&self.host, &self.registry, answer);
            }
            described
        }

        fn finish_with(
            &self,
            action: &str,
            meanwhile: impl FnOnce(),
        ) -> (shared::PromptContext, Option<super::PendingAnswer>) {
            let owner = self.answerer.id;
            let due = self.answering.work().ledger.due(0).remove(&owner).unwrap();
            let (key, request) = due;
            self.answering.read_folders(&self.host);
            let folders = self.answering.folders_of(key.0, &request).unwrap();
            let described = context(&self.host, key.0, &request, folders).unwrap();
            assert!(!described.unread && !described.named_unread);
            let written = self.host.services().written();
            let written = written.sending(&self.registry, key.0, &request, 0);
            let turn = Turn {
                firing: Uuid::new_v4(),
                key,
                request,
                written: written.unwrap(),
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
                    text: reply(action),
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
                agreed_command: None,
                command: None,
                trigger_source: None,
                trigger_id: None,
            };
            let answer = {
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
            (described, answer)
        }

        /// Everything recorded about the prompt.
        fn recorded(&self) -> Vec<Decision> {
            self.registry
                .lock()
                .unwrap()
                .prompt_decisions(None, Some(self.key.0), 10)
                .unwrap()
        }

        /// Whether the prompt is kept as the person's.
        fn is_settled(&self) -> bool {
            let registry = self.registry.lock().unwrap();
            !registry.settled_prompts(1, 1_000).unwrap().0.is_empty()
        }

        fn answers(&self) -> Vec<String> {
            self.answers.lock().unwrap().clone()
        }

        fn close(self) {
            self.host.services().set_prompt_answering(None);
            self.handle.close().unwrap();
        }
    }

    #[test]
    fn an_approval_is_given_at_once_when_nothing_was_written_meanwhile() {
        let deciding = Deciding::new();
        deciding.run("allow", || {});
        assert_eq!(deciding.answers(), ["allow"]);
        assert_eq!(deciding.recorded()[0].outcome, Outcome::Approved);
        assert!(!deciding.is_settled(), "nothing of it is the person's");
        assert!(!deciding.is_due());
        deciding.close();
    }

    /// As one does that couldn't open a file of a linked computer's and says so.
    /// A clear reply to the second question counts, and there is no third.
    #[test]
    fn a_reply_that_is_unclear_is_asked_about_once_more() {
        const UNCLEAR: &str = "Allowed. I couldn't inspect the file, as it is on another computer.";
        for (second, outcome) in [
            ("allow", Outcome::Approved),
            ("deny", Outcome::Denied),
            ("Left for you. It may hold a token.", Outcome::Deferred),
            (UNCLEAR, Outcome::Failed),
        ] {
            let deciding = Deciding::new();
            let unclear = || deciding.answering.work().ledger.unclear(&deciding.key);
            deciding.run(UNCLEAR, || {});
            assert!(deciding.answers().is_empty(), "it is no yes");
            assert!(deciding.recorded().is_empty() && !deciding.is_settled());
            assert!(deciding.is_due());
            assert_eq!(unclear(), Some(shared::Unclear::Unread));
            assert_eq!(
                deciding.answering.work().unused.len(),
                1,
                "its chat says so"
            );

            deciding.run(second, || {});
            let [decision] = <[_; 1]>::try_from(deciding.recorded()).unwrap();
            assert_eq!(decision.outcome, outcome);
            let sent = matches!(outcome, Outcome::Approved | Outcome::Denied);
            assert_eq!(deciding.answers().len(), usize::from(sent));
            assert!(!deciding.is_due(), "it isn't asked a third time");
            deciding.close();
        }
    }

    /// What the person writes between the two questions counts.
    #[test]
    fn a_yes_to_the_second_question_is_theirs_once_the_person_wrote() {
        let deciding = Deciding::new();
        deciding.run("Looks fine to me.", || {});
        let written = deciding.host.services().written();
        written.note(&deciding.host, deciding.key.0);
        deciding.run("allow", || {});
        assert_eq!(deciding.recorded()[0].reason, WROTE);
        assert!(deciding.answers().is_empty());
        deciding.close();
    }

    /// What was said in the session is never sent to it, and what an agent says
    /// there meanwhile keeps no answer from being given.
    #[test]
    fn a_run_is_told_of_the_request_alone() {
        for (action, outcome) in [("allow", Outcome::Approved), ("deny", Outcome::Denied)] {
            let deciding = Deciding::new();
            say(&deciding.handle, "Leave main alone");
            let told = deciding.run(action, || say(&deciding.handle, "Tag it too"));
            let text = shared::input(deciding.key.0, &told, None);
            assert!(text.contains(&deciding.key.0.to_string()), "{text}");
            // The session's name can be the opening message's short form.
            for line in text.lines().skip(1) {
                for said in ["Leave main alone", "Tag it too", "Message 299"] {
                    assert!(!line.contains(said), "{text}");
                }
            }
            assert_eq!(deciding.answers(), [action]);
            assert_eq!(deciding.recorded()[0].outcome, outcome);
            deciding.close();
        }
    }

    #[test]
    fn a_yes_decided_before_the_person_wrote_is_left_for_them() {
        use crate::host::chat::tests::attached_command;

        const PERSON: crate::host::state::ClientId = 1;
        const AGENT: crate::host::state::ClientId = 2;
        for (client, action, outcome) in [
            (PERSON, "allow", Outcome::Deferred),
            (PERSON, "deny", Outcome::Denied),
            (AGENT, "allow", Outcome::Approved),
        ] {
            let deciding = Deciding::new();
            let session = deciding.key.0;
            deciding
                .host
                .client_standing()
                .lock()
                .agent_clients
                .insert(AGENT, Lineage(TerminalId::new()));
            deciding.run(action, || {
                attached_command(&deciding.host, client, session, typed("Wait")).unwrap();
            });
            let [decision] = <[_; 1]>::try_from(deciding.recorded()).unwrap();
            assert_eq!(decision.outcome, outcome);
            if outcome == Outcome::Deferred {
                assert_eq!((decision.action, &*decision.reason), (None, WROTE));
                assert!(deciding.answers().is_empty());
                assert_eq!(deciding.handle.requests().len(), 1, "it still waits");
                assert!(!deciding.is_due(), "it is not decided again");
                assert!(deciding.is_settled());
            } else {
                assert_eq!(deciding.answers(), [action]);
            }
            deciding.close();
        }
    }

    /// Whatever became of the run it was first sent to, also where the daemon
    /// restarted under it.
    #[test]
    fn a_yes_of_a_later_run_counts_what_the_person_wrote_since_the_first() {
        for (writes, restarts, outcome) in [
            (true, false, Outcome::Deferred),
            (true, true, Outcome::Deferred),
            (false, true, Outcome::Approved),
        ] {
            let deciding = Deciding::new();
            let (host, session) = (&deciding.host, deciding.key.0);
            host.services()
                .set_execution_registry(Some(Arc::clone(&deciding.registry)));
            let written = host.services().written();
            let send = || {
                let [request] = <[_; 1]>::try_from(deciding.handle.requests()).unwrap();
                written.sending(&deciding.registry, session, &request, 0)
            };
            let first = send().unwrap();
            assert_eq!(first, 0);
            if writes {
                written.note(host, session);
                assert_ne!(send().unwrap(), written.so_far(session));
            }
            if restarts {
                written.restart();
            }
            deciding.run("allow", || {});
            assert_eq!(deciding.recorded()[0].outcome, outcome);
            // Asked for anew, it starts over.
            let sent = || deciding.registry.lock().unwrap().sent_prompts().unwrap();
            assert_eq!(sent(), []);
            host.services().set_execution_registry(None);
            deciding.close();
        }
    }

    /// What was written while a restarted daemon had not read the store yet
    /// counts too.
    #[test]
    fn a_prompt_sent_before_a_restart_counts_what_is_written_right_after_it() {
        let deciding = Deciding::new();
        let (host, session) = (&deciding.host, deciding.key.0);
        let written = host.services().written();
        let [request] = <[_; 1]>::try_from(deciding.handle.requests()).unwrap();
        written
            .sending(&deciding.registry, session, &request, 0)
            .unwrap();
        written.restart();
        // No registry is open for it yet.
        written.note(host, session);
        deciding.run("allow", || {});
        assert_eq!(deciding.recorded()[0].reason, WROTE);
        deciding.close();
    }

    /// Before anything looked at it, and whether or not the store can keep it.
    #[test]
    fn a_yes_counts_what_the_person_wrote_before_the_first_look() {
        for (fails, restarts) in [(false, false), (false, true), (true, false)] {
            let deciding = Deciding::new();
            let (host, session) = (&deciding.host, deciding.key.0);
            host.services()
                .set_execution_registry(Some(Arc::clone(&deciding.registry)));
            let written = host.services().written();
            let execute = |sql: &str| {
                let registry = deciding.registry.lock().unwrap();
                registry.fixture_connection().execute_batch(sql).unwrap();
            };
            if fails {
                execute(
                    "CREATE TRIGGER full BEFORE INSERT ON automation_prompts_sent
                     BEGIN SELECT RAISE(ABORT, 'full'); END",
                );
            }
            written.note(host, session);
            let look = || {
                let before = written.before_look();
                let work = deciding.answering.work();
                let prompts = work.ledger.undecided();
                written.seen(host, &deciding.registry, prompts, &before, 0)
            };
            let sent = || deciding.registry.lock().unwrap().sent_prompts().unwrap();
            if fails {
                look().unwrap_err();
                execute("DROP TRIGGER full");
            }
            look().unwrap();
            assert!(sent()[0].written);
            if restarts {
                written.restart();
            }
            deciding.run("allow", || {});
            assert_eq!(deciding.recorded()[0].reason, WROTE);
            assert!(deciding.answers().is_empty());
            host.services().set_execution_registry(None);
            deciding.close();
        }
    }

    /// Also where the store could not keep it at first.
    #[test]
    fn a_prompt_counts_from_the_look_the_store_failed_on() {
        let deciding = Deciding::new();
        let (host, session) = (&deciding.host, deciding.key.0);
        let written = host.services().written();
        let execute = |sql: &str| {
            let registry = deciding.registry.lock().unwrap();
            registry.fixture_connection().execute_batch(sql).unwrap();
        };
        execute(
            "CREATE TRIGGER full BEFORE INSERT ON automation_prompts_sent
             BEGIN SELECT RAISE(ABORT, 'full'); END",
        );
        let [request] = <[_; 1]>::try_from(deciding.handle.requests()).unwrap();
        let send = || written.sending(&deciding.registry, session, &request, 0);
        send().unwrap_err();
        execute("DROP TRIGGER full");
        assert_eq!(send(), Ok(0));
        let kept = deciding.registry.lock().unwrap().sent_prompts().unwrap();
        assert_eq!(kept.len(), 1);
        deciding.close();
    }

    /// Nobody but the person decides it, so nothing is kept.
    #[test]
    fn a_prompt_nothing_may_decide_is_not_counted() {
        let deciding = Deciding::new();
        let (host, session) = (&deciding.host, deciding.key.0);
        host.services()
            .set_execution_registry(Some(Arc::clone(&deciding.registry)));
        let turned_off = {
            let registry = deciding.registry.lock().unwrap();
            let connection = registry.fixture_connection();
            connection
                .execute("UPDATE automations SET enabled = 0", [])
                .unwrap()
        };
        assert_eq!(turned_off, 1);
        host.services().written().note(host, session);
        let kept = deciding.registry.lock().unwrap().sent_prompts().unwrap();
        assert_eq!(kept, []);
        host.services().set_execution_registry(None);
        deciding.close();
    }

    /// Many prompts can wait their turn, and nothing was sent of this one yet.
    #[test]
    fn a_yes_counts_what_the_person_wrote_while_the_prompt_waited_its_turn() {
        for restarts in [false, true] {
            let deciding = Deciding::new();
            let (host, session) = (&deciding.host, deciding.key.0);
            host.services()
                .set_execution_registry(Some(Arc::clone(&deciding.registry)));
            let written = host.services().written();
            let before = written.before_look();
            let look = || {
                let work = deciding.answering.work();
                let prompts = work.ledger.undecided();
                written
                    .seen(host, &deciding.registry, prompts, &before, 0)
                    .unwrap();
            };
            look();
            written.note(host, session);
            look();
            if restarts {
                written.restart();
            }
            deciding.run("allow", || {});
            assert_eq!(deciding.recorded()[0].reason, WROTE);
            assert!(deciding.answers().is_empty());
            host.services().set_execution_registry(None);
            deciding.close();
        }
    }

    /// One that waits is counted for however long that takes. One that is gone
    /// has a while to be shown again, longer where its session isn't open.
    #[test]
    fn a_prompt_is_forgotten_once_it_is_gone_for_a_while() {
        const MINUTE: u64 = 60 * 1000;
        const DAY: u64 = 24 * 60 * MINUTE;
        let deciding = Deciding::new();
        let (host, session) = (&deciding.host, deciding.key.0);
        let written = host.services().written();
        let [request] = <[_; 1]>::try_from(deciding.handle.requests()).unwrap();
        let gone = prompt_request("gone", "Gone");
        let closed = TerminalId::new();
        for (session, request) in [(session, &request), (session, &gone), (closed, &gone)] {
            written
                .sending(&deciding.registry, session, request, 0)
                .unwrap();
        }
        let left = |now| {
            written.forget_gone(host, &deciding.registry, now).unwrap();
            let kept = deciding.registry.lock().unwrap().sent_prompts().unwrap();
            let kept = kept.into_iter();
            kept.map(|kept| (kept.session, kept.request_id))
                .collect::<BTreeSet<_>>()
        };
        let waits = (session, request.id.clone());
        let elsewhere = (closed, gone.id.clone());
        let both = BTreeSet::from([waits.clone(), elsewhere.clone()]);
        assert_eq!(left(MINUTE).len(), 3);
        assert_eq!(left(5 * MINUTE).len(), 3);
        assert_eq!(left(6 * MINUTE), both);
        assert_eq!(left(DAY), both);
        assert_eq!(left(MINUTE + DAY), BTreeSet::from([waits]));
        deciding.close();
    }

    #[test]
    fn whatever_tells_the_agent_something_is_writing_to_it() {
        let answer = |values: &[&str]| chat::Command::Answer {
            request_id: "r1".into(),
            action: "deny".into(),
            answers: vec![chat::Answer {
                field: chat::DENIAL_NOTE.into(),
                values: values.iter().map(|value| (*value).to_owned()).collect(),
            }],
        };
        for (command, tells) in [
            (typed("Wait"), true),
            (chat::Command::StartQueued { id: "q".into() }, true),
            (chat::Command::RemoveQueued { id: "q".into() }, true),
            (
                chat::Command::RevisePlan {
                    request_id: "p".into(),
                    text: "Leave main alone".into(),
                    attachments: Vec::new(),
                },
                true,
            ),
            (answer(&["Don't push"]), true),
            (answer(&[" "]), false),
            (answer(&[]), false),
            (chat::Command::Interrupt, false),
        ] {
            assert_eq!(super::tells(&command), tells, "{command:?}");
        }
    }

    #[test]
    fn a_session_that_closed_has_no_prompt_to_describe() {
        let host = crate::host::service::test_host();
        let (session, request) = (TerminalId::new(), approval("r1"));
        let folders = Folders::read(&host, session, &request);
        assert_eq!(context(&host, session, &request, folders), None);
    }

    #[test]
    fn a_prompt_the_person_answered_is_recorded_as_theirs_though_they_wrote_too() {
        let deciding = Deciding::new();
        deciding.run("allow", || {
            say(&deciding.handle, "Leave main alone");
            deciding
                .handle
                .command(chat::Command::Answer {
                    request_id: deciding.key.1.clone(),
                    action: "deny".into(),
                    answers: Vec::new(),
                })
                .unwrap();
        });
        assert_eq!(deciding.answers(), ["deny"]);
        assert_eq!(deciding.recorded()[0].outcome, Outcome::Superseded);
        deciding.close();
    }

    /// A bot that answers prompts, on in an own store, and the agent of the run
    /// it began.
    struct Began {
        registry: agent_execution::SharedRegistry,
        answerer: Answerer,
        firing: Uuid,
        agent: AgentId,
        repository: std::path::PathBuf,
        _directory: tempfile::TempDir,
    }

    impl Began {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let repository = directory.path().canonicalize().unwrap();
            let mut registry =
                crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap();
            open_project(&mut registry, &repository, "Prompts");
            let everywhere = crate::automations::PromptScope::Everywhere;
            let made = prompt_automation(&mut registry, &repository, "Reviewer", everywhere, 100);
            let on = registry
                .set_event_automation_enabled(made.id, made.revision, true, true, 110)
                .unwrap();
            let trigger = Trigger::PermissionPrompts {
                request: Uuid::new_v4(),
                prompts: 1,
            };
            let claimed = registry
                .claim_automation(
                    on.id,
                    on.execution_revision,
                    None,
                    trigger,
                    None,
                    false,
                    Some("## Session"),
                    120,
                )
                .unwrap();
            let answerer = registry.prompt_answerers().unwrap().remove(0);
            Self {
                registry: Arc::new(Mutex::new(registry)),
                answerer,
                firing: claimed.firing.id,
                agent: claimed.accepted.unwrap().agent.id,
                repository,
                _directory: directory,
            }
        }

        /// Has `agent` run in a chat of its own, called `session`.
        fn runs_in(&self, agent: AgentId, session: TerminalId) {
            let chat = chat::fresh_session(
                Provider::Codex,
                session,
                self.repository.clone(),
                &crate::account::Account::system(Provider::Codex),
            )
            .unwrap();
            let mut registry = self.registry.lock().unwrap();
            registry
                .bind_agent(agent, None, super::HostedSession::Chat(chat))
                .unwrap();
        }
    }

    /// Nor do those of an agent it started: it would wait on itself.
    #[test]
    fn a_reviewers_own_prompts_are_never_sent_to_it() {
        let began = Began::new();
        let (own, child, other) = (TerminalId::new(), TerminalId::new(), TerminalId::new());
        began.runs_in(began.agent, own);
        let start = |parent: TerminalId, key: &str, session| {
            let registry = &began.registry;
            let spec = registry.lock().unwrap().agent(began.agent).unwrap().spec;
            let request = Submit {
                name: None,
                destination: Destination::New(spec),
                prompt: "Read the file".into(),
                idempotency_key: key.into(),
            };
            let origin = super::Origin::Child {
                parent: Lineage(parent),
            };
            let accepted = registry
                .lock()
                .unwrap()
                .submit_agent(&origin, &request, 130);
            began.runs_in(accepted.unwrap().agent.id, session);
        };
        start(own, "child", child);
        start(TerminalId::new(), "other", other);
        // One a linked computer's session started, and one that one did.
        let (linked, theirs, grandchild) =
            (TerminalId::new(), TerminalId::new(), TerminalId::new());
        let peer = Uuid::new_v4();
        let noted = began.registry.lock().unwrap().note_peer_lineage(
            peer,
            Lineage(TerminalId::new()),
            Lineage(linked),
            130,
        );
        noted.unwrap();
        start(linked, "theirs", theirs);
        start(theirs, "grandchild", grandchild);
        let registry = began.registry.lock().unwrap();
        let started = |session, own: &[Uuid]| super::started(&registry, session, own).unwrap();
        let reviewers = [began.answerer.id];
        for (session, by, by_another_bot) in [
            (own, Started::Answering, Started::Otherwise),
            (child, Started::Answering, Started::Otherwise),
            (other, Started::Otherwise, Started::Otherwise),
            (theirs, Started::Elsewhere, Started::Elsewhere),
            (grandchild, Started::Elsewhere, Started::Elsewhere),
        ] {
            assert_eq!(started(session, &reviewers), by);
            assert_eq!(started(session, &[]), by_another_bot);
        }
    }

    /// In a mode that asks, which the person may choose, its own prompt is
    /// theirs to answer, however long that takes them.
    #[test]
    fn a_run_that_waits_for_the_person_has_not_hung() {
        let began = Began::new();
        let host = crate::host::service::test_host();
        let handle = read_back(vec![prompt_request("r1", "Its own")], &Arc::default());
        let session = hosted_in(&host, &handle, Provider::Codex, &began.repository);
        began.runs_in(began.agent, session);
        let hung = |handle_generation: Option<u64>| {
            let past = Instant::now() - 2 * STALLED_AFTER;
            let mut work = Work::default();
            work.watches.insert(
                began.answerer.id,
                Watch {
                    generation: handle_generation,
                    ..Watch::new(began.firing, past)
                },
            );
            let answerers = std::slice::from_ref(&began.answerer);
            super::stalled(&host, &began.registry, &mut work, answerers).len()
        };
        let seen = || Some(handle.snapshot(None).unwrap().generation);
        assert_eq!(hung(seen()), 0);
        let [request] = <[_; 1]>::try_from(handle.requests()).unwrap();
        handle
            .command(chat::Command::Answer {
                request_id: request.id,
                action: "allow".into(),
                answers: Vec::new(),
            })
            .unwrap();
        assert_eq!(hung(seen()), 1, "it says nothing more");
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
        let mut answerer = everywhere();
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

    #[test]
    fn pre_existing_waiting_prompts_stay_the_persons_after_crash_on_enable() {
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().canonicalize().unwrap();
        let model_path = directory.path().join("model.sqlite3");
        let mut registry = crate::host::model::Registry::at(&model_path).unwrap();
        registry
            .apply(&crate::workspace_model::ModelEdit::OpenProject {
                repository: repository.clone(),
                name: "Prompts".into(),
                kind: crate::model::ProjectKind::Folder,
            })
            .unwrap();
        let identity = crate::host::automations::target::Identity::capture(
            &std::fs::File::open(&repository).unwrap(),
        )
        .unwrap();
        let target = crate::agent_execution::Target {
            repository: repository.clone(),
            directory: repository.clone(),
            placement: None,
        };
        let created = registry
            .add_builtin(
                PERMISSION_REVIEWER_ID,
                builtin::default(PERMISSION_REVIEWER, target).unwrap(),
                identity,
                crate::host::model::automation_prompts::Legacy::default(),
                100,
            )
            .unwrap();
        assert!(!created.enabled);

        let host = crate::host::service::test_host();
        host.services()
            .set_execution_registry(Some(Arc::new(Mutex::new(registry))));
        let mut request = approval("r1");
        request.actions = [("allow", "Allow once"), ("deny", "Deny")]
            .map(|(id, label)| chat::Choice {
                id: id.into(),
                label: label.into(),
                description: String::new(),
            })
            .into();
        let answers = Arc::default();
        let handle = read_back(vec![request], &answers);
        let session = TerminalId::new();
        let mut session_recipe = recipe();
        session_recipe.working_directory = repository.clone();
        let chat_session = chat::Session {
            id: session,
            proof: None,
            terminal: None,
            native_continuity: Default::default(),
            owned_codex_listener: None,
            launch: chat::Launch {
                provider: Provider::Claude,
                recipe: session_recipe,
                session_id: None,
                draft_model: None,
            },
        };
        let stream = crate::host::chat::presentation::ChatStream::shared(
            handle.clone(),
            Uuid::new_v4(),
            &chat_session,
            Default::default(),
            Default::default(),
        );
        host.lock().unwrap().chats.insert(
            session,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream,
            },
        );

        // User turns on the automation while `r1` is already waiting.
        // Simulate SIGKILL right after `service::enabled` commits, before
        // `prompts::Handle` ever ticks.
        let enabled =
            super::super::service::enabled(&host, created.id, created.revision, true, true, None)
                .unwrap();
        assert!(enabled.enabled);

        // Restart: reopen the SQLite registry and restore a fresh `Work`.
        let reopened = Arc::new(Mutex::new(
            crate::host::model::Registry::at(&model_path).unwrap(),
        ));
        host.services()
            .set_execution_registry(Some(Arc::clone(&reopened)));
        let now_ms = super::now().unwrap();
        let (settled, complete) = reopened
            .lock()
            .unwrap()
            .settled_prompts(now_ms, super::RESTORED_RETENTION_MS)
            .unwrap();
        assert!(complete);
        let mut work = Work::default();
        work.ledger.restore(
            settled.into_iter().map(|prompt| {
                (
                    (prompt.session, prompt.request_id),
                    prompt.request,
                    prompt.at_ms,
                )
            }),
            now_ms,
        );
        let (answerers, opt_outs) = {
            let store = reopened.lock().unwrap();
            (
                store.prompt_answerers().unwrap(),
                store.prompt_opt_outs().unwrap(),
            )
        };
        let (pending, withheld) = scan(&host, &reopened, &answerers, &opt_outs).unwrap();
        let armed = work.arm(&answerers, &pending, now_ms);
        super::keep_settled(&reopened, &armed, now_ms).unwrap();
        let observed = work.ledger.observe(pending, withheld, now_ms);
        super::keep_settled(&reopened, &observed, now_ms).unwrap();
        assert!(
            work.ledger.due(now_ms).is_empty(),
            "a prompt that was already waiting before enabling must stay the person's after a crash and restart"
        );
        handle.close().unwrap();
    }

    fn open_project(
        registry: &mut crate::host::model::Registry,
        repository: &std::path::Path,
        name: &str,
    ) {
        registry
            .apply(&crate::workspace_model::ModelEdit::OpenProject {
                repository: repository.to_path_buf(),
                name: name.into(),
                kind: crate::model::ProjectKind::Folder,
            })
            .unwrap();
    }

    fn prompt_request(id: &str, title: &str) -> chat::Request {
        let mut request = approval(id);
        request.title = title.into();
        request.actions = [("allow", "Allow once"), ("deny", "Deny")]
            .map(|(id, label)| chat::Choice {
                id: id.into(),
                label: label.into(),
                description: String::new(),
            })
            .into();
        request
    }

    fn hosted_in(
        host: &SharedHost,
        handle: &Handle,
        provider: Provider,
        directory: &std::path::Path,
    ) -> TerminalId {
        let id = TerminalId::new();
        let mut session_recipe = recipe();
        session_recipe.working_directory = directory.to_path_buf();
        let session = chat::Session {
            id,
            proof: None,
            terminal: None,
            native_continuity: Default::default(),
            owned_codex_listener: None,
            launch: chat::Launch {
                provider,
                recipe: session_recipe,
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

    fn prompt_automation(
        registry: &mut crate::host::model::Registry,
        repository: &std::path::Path,
        name: &str,
        scope: crate::automations::PromptScope,
        created_ms: u64,
    ) -> crate::automations::Automation {
        let identity = crate::host::automations::target::Identity::capture(
            &std::fs::File::open(repository).unwrap(),
        )
        .unwrap();
        let target = crate::agent_execution::Target {
            repository: repository.to_path_buf(),
            directory: repository.to_path_buf(),
            placement: None,
        };
        let mut definition = builtin::default(PERMISSION_REVIEWER, target).unwrap();
        definition.name = name.into();
        definition.builtin = None;
        definition.when = crate::automations::When::PermissionPrompt { scope };
        registry
            .create_automation(definition, created_ms, identity)
            .unwrap()
    }

    fn restart_and_tick(host: &SharedHost, model_path: &std::path::Path) -> super::Handle {
        let reopened = Arc::new(Mutex::new(
            crate::host::model::Registry::at(model_path).unwrap(),
        ));
        host.services().set_execution_registry(Some(reopened));
        let handle = answering(host);
        handle.work().seeded = true;
        handle.tick(host).unwrap();
        handle
    }

    /// What a run says that chooses `action`.
    fn reply(action: &str) -> String {
        let ruling = match action {
            "allow" => "Allowed",
            "deny" => "Denied",
            unclear => return unclear.into(),
        };
        format!("{ruling}. The task says so.")
    }

    fn answer_due(
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        answering: &super::Handle,
        answerer: &Answerer,
        action: &str,
    ) {
        let now_ms = now().unwrap();
        let due = answering
            .work()
            .ledger
            .due(now_ms)
            .remove(&answerer.id)
            .unwrap();
        let (key, request) = due;
        let turn = Turn {
            firing: Uuid::new_v4(),
            key,
            request,
            written: 0,
        };
        answering
            .work()
            .ledger
            .begin(answerer.id, turn.clone(), now_ms);
        let agent = AgentId::new();
        let run = Run {
            id: RunId::new(),
            agent,
            state: State::Succeeded,
            revision: 1,
            accepted_ms: now_ms,
            started_ms: None,
            finished_ms: None,
            provider_key: None,
            result: ResultSummary {
                text: reply(action),
                ..Default::default()
            },
        };
        let firing = Firing {
            id: turn.firing,
            automation: answerer.id,
            name: answerer.name.clone(),
            revision: answerer.revision,
            trigger: Trigger::PermissionPrompts {
                request: Uuid::new_v4(),
                prompts: 1,
            },
            state: FiringState::Succeeded,
            release_pending: false,
            cancel_requested: false,
            created_ms: now_ms,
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
            agreed_command: None,
            command: None,
            trigger_source: None,
            trigger_id: None,
        };
        let answer = {
            let mut work = answering.work();
            work.ledger.end_turn(answerer.id);
            answering.finish(registry, &mut work, answerer, &turn, &firing, &run, now_ms)
        };
        if let Some(answer) = answer {
            answering.answer(host, registry, answer);
        }
    }

    #[test]
    fn prompt_arriving_after_enable_is_still_due_and_answered_after_crash_restart() {
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().canonicalize().unwrap();
        let model_path = directory.path().join("model.sqlite3");
        let mut registry = crate::host::model::Registry::at(&model_path).unwrap();
        open_project(&mut registry, &repository, "Prompts");
        let created = prompt_automation(
            &mut registry,
            &repository,
            "Reviewer",
            crate::automations::PromptScope::Everywhere,
            100,
        );

        let host = crate::host::service::test_host();
        host.services()
            .set_execution_registry(Some(Arc::new(Mutex::new(registry))));
        let answers = Arc::default();
        let handle = read_back(vec![prompt_request("r1", "Before enable")], &answers);
        let [before_enable] = <[_; 1]>::try_from(handle.requests()).unwrap();
        let session = hosted_in(&host, &handle, Provider::Codex, &repository);

        super::super::service::enabled(&host, created.id, created.revision, true, true, None)
            .unwrap();

        // A new prompt arrives after enabling, before any tick or crash.
        say(&handle, "ask: r2");
        let after_enable = handle
            .requests()
            .into_iter()
            .find(|request| request.id != before_enable.id)
            .unwrap();
        assert!(!after_enable.only_a_person_answers());

        let restarted = restart_and_tick(&host, &model_path);
        let due = restarted.work().ledger.due(now().unwrap());
        let ((due_session, due_id), due_request) = due[&created.id].clone();
        assert_eq!(due.len(), 1);
        assert_eq!(due_session, session);
        assert_eq!(due_id, after_enable.id);
        assert_eq!(due_request, after_enable);

        let reopened = agent_execution::registry(&host).unwrap();
        let answerer = reopened
            .lock()
            .unwrap()
            .prompt_answerers()
            .unwrap()
            .remove(0);
        answer_due(&host, &reopened, &restarted, &answerer, "allow");
        assert_eq!(answers.lock().unwrap().as_slice(), ["allow"]);
        assert_eq!(handle.requests(), [before_enable]);
        let decisions = reopened
            .lock()
            .unwrap()
            .prompt_decisions(None, Some(session), 10)
            .unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].outcome, Outcome::Approved);

        host.services().set_prompt_answering(None);
        handle.close().unwrap();
    }

    /// Running it by hand gives it what waits, also what it was left with: the
    /// prompts from before it was turned on, and those it left itself.
    #[test]
    fn running_it_by_hand_answers_the_prompts_left_for_the_person() {
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().canonicalize().unwrap();
        let model_path = directory.path().join("model.sqlite3");
        let mut registry = crate::host::model::Registry::at(&model_path).unwrap();
        open_project(&mut registry, &repository, "Prompts");
        let created = prompt_automation(
            &mut registry,
            &repository,
            "Reviewer",
            crate::automations::PromptScope::Everywhere,
            100,
        );
        let host = crate::host::service::test_host();
        let registry = Arc::new(Mutex::new(registry));
        host.services()
            .set_execution_registry(Some(Arc::clone(&registry)));
        let answers = Arc::default();
        let handle = read_back(vec![prompt_request("r1", "Before enable")], &answers);
        let session = hosted_in(&host, &handle, Provider::Codex, &repository);
        let run_now = |confirmed| {
            let automation = registry.lock().unwrap().automation(created.id).unwrap();
            answer_waiting(&host, created.id, automation.execution_revision, confirmed)
        };
        let answering = answering(&host);
        answering.work().seeded = true;
        assert!(run_now(true).is_err(), "it is paused");

        super::super::service::enabled(&host, created.id, created.revision, true, true, None)
            .unwrap();
        answering.tick(&host).unwrap();
        let due = |answering: &super::Handle| answering.work().ledger.waiting_for(created.id).len();
        assert_eq!(due(&answering), 0, "what waited is the person's");

        assert!(run_now(false).is_err(), "nothing runs unconfirmed");
        answering.tick(&host).unwrap();
        assert_eq!(due(&answering), 0);
        assert!(run_now(true).unwrap().is_some());
        answering.tick(&host).unwrap();
        assert_eq!(due(&answering), 1);
        let settled = |id: &str| {
            let registry = registry.lock().unwrap();
            registry
                .settled_prompt(session, id, now().unwrap(), SETTLED_RETENTION_MS)
                .unwrap()
                .is_some()
        };
        let [waiting] = <[_; 1]>::try_from(handle.requests()).unwrap();
        assert!(
            !settled(&waiting.id),
            "another look keeps it the automation's"
        );
        answering.tick(&host).unwrap();
        assert_eq!(due(&answering), 1);

        let answerer = registry
            .lock()
            .unwrap()
            .prompt_answerers()
            .unwrap()
            .remove(0);
        answer_due(&host, &registry, &answering, &answerer, "allow");
        assert_eq!(answers.lock().unwrap().as_slice(), ["allow"]);
        assert_eq!(
            run_now(true).unwrap_err().to_string(),
            shared::NOTHING_WAITS
        );

        host.services().set_prompt_answering(None);
        handle.close().unwrap();
    }

    #[test]
    fn live_enable_before_first_tick_keeps_pre_existing_prompt_for_the_person() {
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().canonicalize().unwrap();
        let model_path = directory.path().join("model.sqlite3");
        let mut registry = crate::host::model::Registry::at(&model_path).unwrap();
        open_project(&mut registry, &repository, "Prompts");
        let created = prompt_automation(
            &mut registry,
            &repository,
            "Reviewer",
            crate::automations::PromptScope::Everywhere,
            100,
        );

        let host = crate::host::service::test_host();
        host.services()
            .set_execution_registry(Some(Arc::new(Mutex::new(registry))));
        let answers = Arc::default();
        let handle = read_back(vec![prompt_request("r1", "Before enable")], &answers);
        let [before_enable] = <[_; 1]>::try_from(handle.requests()).unwrap();
        let session = hosted_in(&host, &handle, Provider::Claude, &repository);

        // Live handle exists before its first tick (`restored == false`, `looked == false`).
        let answering = answering(&host);
        answering.work().seeded = true;

        super::super::service::enabled(&host, created.id, created.revision, true, true, None)
            .unwrap();
        answering.tick(&host).unwrap();
        assert!(
            answering.work().ledger.due(now().unwrap()).is_empty(),
            "live enable before the first tick must not grab a pre-existing waiting prompt"
        );

        // A prompt arriving after enable is still due on the next tick.
        say(&handle, "ask: r2");
        let after_enable = handle
            .requests()
            .into_iter()
            .find(|request| request.id != before_enable.id)
            .unwrap();
        answering.tick(&host).unwrap();
        let due = answering.work().ledger.due(now().unwrap());
        let ((due_session, due_id), _) = due[&created.id].clone();
        assert_eq!((due_session, due_id), (session, after_enable.id));

        host.services().set_prompt_answering(None);
        handle.close().unwrap();
    }

    #[test]
    fn project_scoped_enable_isolates_other_projects_and_does_not_clobber_everywhere() {
        // Scope isolation: enabling a Project automation settles only its own project's prompts.
        {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let project_a = root.join("project-a");
            let project_b = root.join("project-b");
            std::fs::create_dir(&project_a).unwrap();
            std::fs::create_dir(&project_b).unwrap();
            let model_path = root.join("model.sqlite3");
            let mut registry = crate::host::model::Registry::at(&model_path).unwrap();
            open_project(&mut registry, &project_a, "Project A");
            open_project(&mut registry, &project_b, "Project B");
            let auto_a = prompt_automation(
                &mut registry,
                &project_a,
                "Project A reviewer",
                crate::automations::PromptScope::Project,
                100,
            );

            let host = crate::host::service::test_host();
            let shared_registry = Arc::new(Mutex::new(registry));
            host.services()
                .set_execution_registry(Some(Arc::clone(&shared_registry)));
            let answers = Arc::default();
            let handle_a = read_back(vec![prompt_request("r1", "In project A")], &answers);
            let handle_b = read_back(vec![prompt_request("r2", "In project B")], &answers);
            let [req_a] = <[_; 1]>::try_from(handle_a.requests()).unwrap();
            let session_a = hosted_in(&host, &handle_a, Provider::Claude, &project_a);
            let _session_b = hosted_in(&host, &handle_b, Provider::Claude, &project_b);

            super::super::service::enabled(&host, auto_a.id, auto_a.revision, true, true, None)
                .unwrap();

            let (settled, complete) = shared_registry
                .lock()
                .unwrap()
                .settled_prompts(now().unwrap(), super::SETTLED_RETENTION_MS)
                .unwrap();
            assert!(complete);
            assert_eq!(settled.len(), 1);
            assert_eq!(
                (settled[0].session, settled[0].request_id.as_str()),
                (session_a, req_a.id.as_str())
            );

            let restarted = restart_and_tick(&host, &model_path);
            assert!(restarted.work().ledger.due(now().unwrap()).is_empty());

            host.services().set_prompt_answering(None);
            handle_a.close().unwrap();
            handle_b.close().unwrap();
        }

        // Non-interference: enabling a Project automation does not settle prompts already
        // covered by an enabled Everywhere automation.
        {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let project_a = root.join("project-a");
            let project_b = root.join("project-b");
            std::fs::create_dir(&project_a).unwrap();
            std::fs::create_dir(&project_b).unwrap();
            let model_path = root.join("model.sqlite3");
            let mut registry = crate::host::model::Registry::at(&model_path).unwrap();
            open_project(&mut registry, &project_a, "Project A");
            open_project(&mut registry, &project_b, "Project B");
            let everywhere_auto = prompt_automation(
                &mut registry,
                &project_a,
                "Everywhere reviewer",
                crate::automations::PromptScope::Everywhere,
                100,
            );
            let auto_a = prompt_automation(
                &mut registry,
                &project_a,
                "Project A reviewer",
                crate::automations::PromptScope::Project,
                200,
            );

            let host = crate::host::service::test_host();
            let shared_registry = Arc::new(Mutex::new(registry));
            host.services()
                .set_execution_registry(Some(Arc::clone(&shared_registry)));
            super::super::service::enabled(
                &host,
                everywhere_auto.id,
                everywhere_auto.revision,
                true,
                true,
                None,
            )
            .unwrap();

            let answers = Arc::default();
            let handle_a = read_back(vec![prompt_request("r1", "In project A")], &answers);
            let handle_b = read_back(vec![prompt_request("r2", "In project B")], &answers);
            let [req_a] = <[_; 1]>::try_from(handle_a.requests()).unwrap();
            let [req_b] = <[_; 1]>::try_from(handle_b.requests()).unwrap();
            let session_a = hosted_in(&host, &handle_a, Provider::Claude, &project_a);
            let session_b = hosted_in(&host, &handle_b, Provider::Claude, &project_b);

            let answering = answering(&host);
            answering.work().seeded = true;
            answering.tick(&host).unwrap();
            assert_eq!(
                (answering.work().ledger)
                    .waiting_for(everywhere_auto.id)
                    .len(),
                2
            );

            super::super::service::enabled(&host, auto_a.id, auto_a.revision, true, true, None)
                .unwrap();
            let (settled, _) = shared_registry
                .lock()
                .unwrap()
                .settled_prompts(now().unwrap(), super::SETTLED_RETENTION_MS)
                .unwrap();
            assert!(
                settled.is_empty(),
                "enabling a Project automation must not settle prompts already covered by Everywhere"
            );

            // Live tick keeps both prompts tracked under Everywhere.
            answering.tick(&host).unwrap();
            let mut live_keys = answering.work().ledger.waiting_for(everywhere_auto.id);
            live_keys.sort();
            let mut expected = vec![(session_a, req_a.id.clone()), (session_b, req_b.id.clone())];
            expected.sort();
            assert_eq!(live_keys, expected);

            // Across restart, neither prompt was settled.
            let restarted = restart_and_tick(&host, &model_path);
            assert_eq!(
                restarted.work().ledger.waiting_for(auto_a.id),
                [(session_a, req_a.id)]
            );
            assert_eq!(
                restarted.work().ledger.waiting_for(everywhere_auto.id),
                [(session_b, req_b.id)]
            );

            host.services().set_prompt_answering(None);
            handle_a.close().unwrap();
            handle_b.close().unwrap();
        }
    }

    #[test]
    fn opting_session_back_in_keeps_waiting_prompts_for_the_person() {
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().canonicalize().unwrap();
        let model_path = directory.path().join("model.sqlite3");
        let mut registry = crate::host::model::Registry::at(&model_path).unwrap();
        open_project(&mut registry, &repository, "Prompts");
        let created = prompt_automation(
            &mut registry,
            &repository,
            "Reviewer",
            crate::automations::PromptScope::Everywhere,
            100,
        );

        let host = crate::host::service::test_host();
        let shared_registry = Arc::new(Mutex::new(registry));
        host.services()
            .set_execution_registry(Some(Arc::clone(&shared_registry)));
        super::super::service::enabled(&host, created.id, created.revision, true, true, None)
            .unwrap();

        let answers = Arc::default();
        let handle = read_back(Vec::new(), &answers);
        let other_handle = read_back(Vec::new(), &answers);
        let session = hosted_in(&host, &handle, Provider::Claude, &repository);
        let other_session = hosted_in(&host, &other_handle, Provider::Claude, &repository);

        // First tick arms the automation and completes startup restore.
        let answering = answering(&host);
        answering.work().seeded = true;
        answering.tick(&host).unwrap();

        super::process(
            &host,
            super::Request::SetSessionPrompts {
                session,
                answered: false,
            },
        )
        .unwrap();

        // Prompts arrive before the next tick runs while `session` is opted out.
        say(&handle, "ask: r1");
        say(&other_handle, "ask: r2");
        let [opted_out_prompt] = <[_; 1]>::try_from(handle.requests()).unwrap();
        let [other_prompt] = <[_; 1]>::try_from(other_handle.requests()).unwrap();

        // Re-enable before any tick observed `opted_out_prompt`.
        super::process(
            &host,
            super::Request::SetSessionPrompts {
                session,
                answered: true,
            },
        )
        .unwrap();

        // Persisted atomically in the opt-in transaction before any tick runs.
        let (settled, complete) = shared_registry
            .lock()
            .unwrap()
            .settled_prompts(now().unwrap(), super::SETTLED_RETENTION_MS)
            .unwrap();
        assert!(complete);
        assert_eq!(settled.len(), 1);
        assert_eq!(
            (settled[0].session, settled[0].request_id.as_str()),
            (session, opted_out_prompt.id.as_str())
        );

        // Live next tick: `opted_out_prompt` stays the person's; `other_prompt` is due.
        answering.tick(&host).unwrap();
        assert_eq!(
            answering.work().ledger.waiting_for(created.id),
            [(other_session, other_prompt.id.clone())]
        );

        // Across restart: `opted_out_prompt` still stays the person's.
        let restarted = restart_and_tick(&host, &model_path);
        assert_eq!(
            restarted.work().ledger.waiting_for(created.id),
            [(other_session, other_prompt.id.clone())]
        );

        // A prompt arriving after re-enabling is due for `session`.
        say(&handle, "ask: r3");
        let after_opt_in = handle
            .requests()
            .into_iter()
            .find(|request| request.id != opted_out_prompt.id)
            .unwrap();
        restarted.tick(&host).unwrap();
        let mut due_keys = restarted.work().ledger.waiting_for(created.id);
        due_keys.sort();
        let mut expected = vec![(session, after_opt_in.id), (other_session, other_prompt.id)];
        expected.sort();
        assert_eq!(due_keys, expected);

        host.services().set_prompt_answering(None);
        handle.close().unwrap();
        other_handle.close().unwrap();
    }

    #[test]
    fn crash_on_disable_of_project_automation_prevents_everywhere_from_stealing_prompt() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let project_a = root.join("project-a");
        let project_b = root.join("project-b");
        std::fs::create_dir(&project_a).unwrap();
        std::fs::create_dir(&project_b).unwrap();
        let model_path = root.join("model.sqlite3");
        let mut registry = crate::host::model::Registry::at(&model_path).unwrap();
        open_project(&mut registry, &project_a, "Project A");
        open_project(&mut registry, &project_b, "Project B");
        let everywhere_auto = prompt_automation(
            &mut registry,
            &project_a,
            "Everywhere reviewer",
            crate::automations::PromptScope::Everywhere,
            100,
        );
        let project_a_auto = prompt_automation(
            &mut registry,
            &project_a,
            "Project A reviewer",
            crate::automations::PromptScope::Project,
            200,
        );

        let host = crate::host::service::test_host();
        host.services()
            .set_execution_registry(Some(Arc::new(Mutex::new(registry))));
        let everywhere_on = super::super::service::enabled(
            &host,
            everywhere_auto.id,
            everywhere_auto.revision,
            true,
            true,
            None,
        )
        .unwrap();
        let project_a_on = super::super::service::enabled(
            &host,
            project_a_auto.id,
            project_a_auto.revision,
            true,
            true,
            None,
        )
        .unwrap();

        let answers = Arc::default();
        let handle_a = read_back(vec![prompt_request("r1", "In project A")], &answers);
        let handle_b = read_back(vec![prompt_request("r2", "In project B")], &answers);
        let [req_a] = <[_; 1]>::try_from(handle_a.requests()).unwrap();
        let [req_b] = <[_; 1]>::try_from(handle_b.requests()).unwrap();
        let session_a = hosted_in(&host, &handle_a, Provider::Claude, &project_a);
        let session_b = hosted_in(&host, &handle_b, Provider::Claude, &project_b);

        // Disable the Project automation and simulate a crash before `withdraw` runs.
        let disabled = super::super::service::enabled(
            &host,
            project_a_on.id,
            project_a_on.revision,
            false,
            false,
            None,
        )
        .unwrap();
        assert!(!disabled.enabled);

        let restarted = restart_and_tick(&host, &model_path);
        assert_eq!(
            restarted.work().ledger.waiting_for(everywhere_on.id),
            [(session_b, req_b.id.clone())],
            "Everywhere must not steal a prompt that was waiting under a disabled Project automation"
        );
        assert!((restarted.work().ledger.waiting_for(project_a_on.id)).is_empty());

        // A new prompt arriving in Project A after disable now falls back to Everywhere.
        say(&handle_a, "ask: r3");
        let after_disable = handle_a
            .requests()
            .into_iter()
            .find(|request| request.id != req_a.id)
            .unwrap();
        restarted.tick(&host).unwrap();
        let mut due_keys = restarted.work().ledger.waiting_for(everywhere_on.id);
        due_keys.sort();
        let mut expected = vec![(session_a, after_disable.id), (session_b, req_b.id)];
        expected.sort();
        assert_eq!(due_keys, expected);

        host.services().set_prompt_answering(None);
        handle_a.close().unwrap();
        handle_b.close().unwrap();
    }

    #[test]
    fn disabling_live_automation_with_in_flight_turn_records_withdrawn() {
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().canonicalize().unwrap();
        let model_path = directory.path().join("model.sqlite3");
        let mut registry = crate::host::model::Registry::at(&model_path).unwrap();
        open_project(&mut registry, &repository, "Prompts");
        let created = prompt_automation(
            &mut registry,
            &repository,
            "Reviewer",
            crate::automations::PromptScope::Everywhere,
            100,
        );

        let host = crate::host::service::test_host();
        let shared_registry = Arc::new(Mutex::new(registry));
        host.services()
            .set_execution_registry(Some(Arc::clone(&shared_registry)));
        let enabled =
            super::super::service::enabled(&host, created.id, created.revision, true, true, None)
                .unwrap();

        let answers = Arc::default();
        let handle = read_back(vec![prompt_request("r1", "In flight")], &answers);
        let [req] = <[_; 1]>::try_from(handle.requests()).unwrap();
        let session = hosted_in(&host, &handle, Provider::Claude, &repository);

        let answering = answering(&host);
        answering.work().seeded = true;
        answering.tick(&host).unwrap();

        let key = (session, req.id.clone());
        let turn = Turn {
            firing: Uuid::new_v4(),
            key,
            request: req,
            written: 0,
        };
        answering
            .work()
            .ledger
            .begin(enabled.id, turn, now().unwrap());

        super::super::service::enabled(&host, enabled.id, enabled.revision, false, false, None)
            .unwrap();
        answering.tick(&host).unwrap();

        let decisions = shared_registry
            .lock()
            .unwrap()
            .prompt_decisions(Some(enabled.id), Some(session), 10)
            .unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].outcome, Outcome::Withdrawn);
        assert!(answering.work().ledger.due(now().unwrap()).is_empty());

        host.services().set_prompt_answering(None);
        handle.close().unwrap();
    }

    #[test]
    fn keep_settled_failure_fails_closed_before_answering_prompt() {
        // Both `take_up` (Approved) and `finish` (Denied) must fail closed
        // without delivering an answer when persisting the settled fence fails.
        for action in ["allow", "deny"] {
            let deciding = Deciding::new();
            deciding
                .registry
                .lock()
                .unwrap()
                .set_settle_prompt_failure_for_test(true)
                .unwrap();
            deciding.run(action, || {});
            assert!(
                deciding.answers().is_empty(),
                "{action} must not reach answer_session when keep_settled fails"
            );
            assert_eq!(deciding.handle.requests().len(), 1);
            assert!(deciding.recorded().is_empty());
            assert!(!deciding.is_due());
            deciding.close();
        }
    }

    /// A prompt settled or gone while the run decided it isn't answered.
    #[test]
    fn a_verdict_on_a_prompt_settled_or_gone_meanwhile_is_never_sent() {
        let settled = |deciding: &Deciding| {
            let [request] = <[_; 1]>::try_from(deciding.handle.requests()).unwrap();
            deciding.answering.work().ledger.adopt_settled([(
                deciding.key.clone(),
                crate::host::model::automation_prompts::SettledRequest::of(&request),
                2,
            )]);
        };
        let gone = |deciding: &Deciding| {
            deciding.answering.work().ledger.observe([], [], 2);
        };
        // Settled only in the store, as by turning answering back on for the
        // session, which bumps `prompt_settled_generation`.
        let settled_elsewhere = |deciding: &Deciding| {
            let requests = deciding.handle.requests();
            let session = deciding.key.0;
            let mut registry = deciding.registry.lock().unwrap();
            registry.set_prompt_opt_out(session, true).unwrap();
            registry
                .opt_in_session_prompts(session, &[(session, requests)], 2)
                .unwrap();
        };
        let cases: [(&dyn Fn(&Deciding), &[Outcome]); 3] = [
            (&settled, &[]),
            (&gone, &[Outcome::Superseded]),
            (&settled_elsewhere, &[]),
        ];
        for (meanwhile, outcomes) in cases {
            let deciding = Deciding::new();
            deciding.run("allow", || meanwhile(&deciding));
            assert!(deciding.answers().is_empty());
            assert_eq!(deciding.handle.requests().len(), 1);
            let recorded: Vec<_> = deciding.recorded().iter().map(|d| d.outcome).collect();
            assert_eq!(recorded, outcomes);
            deciding.close();
        }
    }

    #[test]
    fn settled_fence_survives_when_recording_decision_fails() {
        let deciding = Deciding::new();
        deciding
            .registry
            .lock()
            .unwrap()
            .set_record_decision_failure_for_test(true)
            .unwrap();
        deciding.run("allow", || {});
        assert_eq!(deciding.answers(), ["allow"]);
        assert!(deciding.recorded().is_empty());
        assert!(
            deciding.is_settled(),
            "automation_prompt_settled must survive when recording the decision fails"
        );
        deciding.close();
    }

    #[test]
    fn startup_seeding_from_prompt_decisions_prevents_reanswering_on_restart() {
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().canonicalize().unwrap();
        let model_path = directory.path().join("model.sqlite3");
        let mut registry = crate::host::model::Registry::at(&model_path).unwrap();
        open_project(&mut registry, &repository, "Prompts");
        let created = prompt_automation(
            &mut registry,
            &repository,
            "Reviewer",
            crate::automations::PromptScope::Everywhere,
            100,
        );

        let host = crate::host::service::test_host();
        let shared_registry = Arc::new(Mutex::new(registry));
        host.services()
            .set_execution_registry(Some(Arc::clone(&shared_registry)));
        let enabled =
            super::super::service::enabled(&host, created.id, created.revision, true, true, None)
                .unwrap();

        let answers = Arc::default();
        let handle = read_back(
            vec![
                prompt_request("r1", "Already approved"),
                prompt_request("r2", "Already deferred"),
                prompt_request("r3", "Superseded blink"),
                prompt_request("r4", "Fresh prompt"),
            ],
            &answers,
        );
        let requests = handle.requests();
        let by_title = |title: &str| {
            requests
                .iter()
                .find(|request| request.title == title)
                .cloned()
                .unwrap()
        };
        let approved_req = by_title("Already approved");
        let deferred_req = by_title("Already deferred");
        let superseded_req = by_title("Superseded blink");
        let fresh_req = by_title("Fresh prompt");
        let session = hosted_in(&host, &handle, Provider::Codex, &repository);

        let now_ms = now().unwrap();
        let by = By {
            automation: enabled.id,
            firing: None,
            agent: None,
        };
        {
            let mut store = shared_registry.lock().unwrap();
            let approved = Decision {
                outcome: Outcome::Approved,
                action: Some("Allow once".into()),
                reason: "Allowed".into(),
                ..super::decision(
                    &(session, approved_req.id.clone()),
                    &approved_req,
                    by,
                    now_ms,
                )
            };
            store
                .settle_prompt(session, &approved_req, now_ms, super::SETTLED_RETENTION_MS)
                .unwrap();
            store
                .record_prompt_decision_and_forget_settled(
                    &approved,
                    Some((session, approved_req.id.as_str())),
                )
                .unwrap();

            let deferred = Decision {
                outcome: Outcome::Deferred,
                reason: "Left for you".into(),
                ..super::decision(
                    &(session, deferred_req.id.clone()),
                    &deferred_req,
                    by,
                    now_ms,
                )
            };
            store.record_prompt_decision(&deferred).unwrap();

            let superseded = super::superseded(
                &(session, superseded_req.id.clone()),
                &superseded_req,
                by,
                now_ms,
            );
            store.record_prompt_decision(&superseded).unwrap();

            let settled = store
                .settled_prompts(now_ms, super::SETTLED_RETENTION_MS)
                .unwrap()
                .0;
            assert!(
                settled.is_empty(),
                "automation_prompt_settled is empty before restart"
            );
        }

        let restarted = restart_and_tick(&host, &model_path);
        let mut due_ids: Vec<String> =
            (restarted.work().ledger.waiting_for(enabled.id).into_iter())
                .map(|(_, request_id)| request_id)
                .collect();
        due_ids.sort();
        let mut expected = vec![superseded_req.id, fresh_req.id];
        expected.sort();
        assert_eq!(
            due_ids, expected,
            "approved and deferred prompts must be fenced from prompt decisions on restart"
        );

        host.services().set_prompt_answering(None);
        handle.close().unwrap();
    }
}
