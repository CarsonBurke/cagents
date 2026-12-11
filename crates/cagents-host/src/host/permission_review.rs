//! The built-in Permission reviewer's daemon side. While the person has it
//! on, it watches every session's pending prompts and asks one reviewer
//! agent to decide them, then answers each through the session's own actor,
//! which applies it only if the very same prompt still waits. Whatever it
//! decides is recorded in its own store and noted in the session.
//!
//! It never races the person: a prompt they answer first is gone when the
//! actor checks, and one the reviewer has not decided within
//! [`ANSWER_WINDOW_MS`] is left for them. It adds no permission policy: its
//! answer is one the prompt offers, as the person's would be.

mod ledger;
mod store;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

use uuid::Uuid;

use self::{
    ledger::{Claim, Key, Ledger, Settled, Turn},
    store::{Config, Store},
};
use super::{
    agent_execution,
    state::{HostLock, SharedHost},
};
use crate::{
    agent::Provider,
    agent_execution::{Authority, Destination, Origin, Spec, State, Submit, Surface, Target},
    chat,
    model::{AgentId, TerminalId},
    permission_review::{
        self as review, AUTOMATION_ID, Decision, MAX_TTL_MS, MIN_TTL_MS, Outcome,
        REVIEWER_PROVIDERS, Request, Response, Status,
    },
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
};

const REVIEWER_MODEL: &str = "gpt-6-luna";
const REVIEWER_REASONING_EFFORT: &str = "low";

const FILE_NAME: &str = "permission-review.sqlite3";
/// How often it looks again while a prompt or a turn is in flight.
const ACTIVE_RECHECK: Duration = Duration::from_secs(1);
/// How often it looks while on with nothing in flight, in case a prompt
/// arrived without a wake.
const IDLE_RECHECK: Duration = Duration::from_secs(15);
/// How long a session's actor has to take up an answer before refusing it.
const ANSWER_DELIVERY_MS: u64 = 5_000;
/// How long a provider that failed to run a reviewer is passed over.
const PROVIDER_FAILURE_BACKOFF_MS: u64 = 10 * 60 * 1000;

pub(super) fn start(host: &SharedHost) -> Result<Reviewer, String> {
    let directories =
        crate::instance::project_dirs().ok_or("The application data directory is unavailable")?;
    let store = Store::open(&directories.data_dir().join(FILE_NAME))?;
    let enabled = store.config()?.enabled;
    let handle = Handle(Arc::new(Inner {
        host: Arc::downgrade(host),
        enabled: AtomicBool::new(enabled),
        store: Mutex::new(store),
        wake: Wake::default(),
        work: Mutex::default(),
    }));
    let owner = handle.clone();
    let thread = std::thread::Builder::new()
        .name("permission-reviewer".into())
        .spawn(move || owner.run())
        .map_err(|error| error.to_string())?;
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .permission_reviewer = Some(handle.clone());
    Ok(Reviewer {
        handle,
        thread: Some(thread),
    })
}

/// Tells the reviewer a session's prompts or activity may have changed.
/// Nothing while it is off: it has nothing to watch.
pub(super) fn wake(host: &SharedHost) {
    let handle = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .permission_reviewer
        .clone();
    if let Some(handle) = handle.filter(|handle| handle.0.enabled.load(Ordering::Acquire)) {
        handle.wake();
    }
}

/// Owns the reviewer's thread; dropping it stops the thread.
pub(super) struct Reviewer {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Reviewer {
    fn drop(&mut self) {
        if let Some(host) = self.handle.0.host.upgrade() {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state
                .permission_reviewer
                .as_ref()
                .is_some_and(|handle| Arc::ptr_eq(&handle.0, &self.handle.0))
            {
                state.permission_reviewer = None;
            }
        }
        self.handle.0.wake.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Default)]
struct WakeState {
    generation: u64,
    stopped: bool,
}

/// Wakes a service thread when what it watches may have changed.
#[derive(Default)]
pub(super) struct Wake {
    state: Mutex<WakeState>,
    changed: Condvar,
}

impl Wake {
    pub(super) fn notify(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.generation = state.generation.wrapping_add(1);
        self.changed.notify_all();
    }

    pub(super) fn stop(&self) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).stopped = true;
        self.changed.notify_all();
    }

    pub(super) fn generation(&self) -> Option<u64> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        (!state.stopped).then_some(state.generation)
    }

    /// Waits for a wake after `observed`, or `timeout`. False once stopped.
    pub(super) fn wait(&self, observed: u64, timeout: Option<Duration>) -> bool {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let still = |state: &mut WakeState| !state.stopped && state.generation == observed;
        let state = match timeout {
            Some(timeout) => {
                self.changed
                    .wait_timeout_while(state, timeout, still)
                    .unwrap_or_else(|p| p.into_inner())
                    .0
            }
            None => self
                .changed
                .wait_while(state, still)
                .unwrap_or_else(|p| p.into_inner()),
        };
        !state.stopped
    }
}

struct Inner {
    host: Weak<HostLock>,
    /// Whether the person has it on, as last stored; lets a wake while it
    /// is off cost nothing.
    enabled: AtomicBool,
    store: Mutex<Store>,
    wake: Wake,
    work: Mutex<Work>,
}

#[derive(Default)]
struct Work {
    ledger: Ledger,
    /// Which turning-on it watched the sessions for at its last look, as
    /// [`Config::enabled_generation`]. A look that finds it newly on, even
    /// if it was off only between two looks, settles what already waits,
    /// which stays the person's.
    armed: Option<u64>,
    /// Providers that could not run a reviewer, until when they are passed
    /// over for another.
    failed_providers: BTreeMap<Provider, u64>,
}

#[derive(Clone)]
pub(in crate::host) struct Handle(Arc<Inner>);

/// What the host knows about a session with prompts, read under its lock.
struct Candidate {
    session: TerminalId,
    handle: chat::runtime::Handle,
}

enum Tick {
    Wait(Option<Duration>),
    Deliver(agent_execution::SharedRegistry, Vec<PendingAnswer>),
}

/// A resolved verdict, claimed under the work lock and delivered outside it.
struct PendingAnswer {
    key: Key,
    expected: chat::Request,
    answer: Option<chat::Command>,
    decision: Decision,
    deadline_ms: u64,
    enabled_generation: Option<u64>,
}

fn now() -> Result<u64, String> {
    chat::now_ms().ok_or_else(|| "The system clock is outside the supported range".into())
}

fn denied(message: &str) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::PermissionDenied, message, false)
}

fn invalid(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}

impl Handle {
    pub(super) fn wake(&self) {
        self.0.wake.notify();
    }

    fn store(&self) -> std::sync::MutexGuard<'_, Store> {
        self.0.store.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A control request. Only the person may use it: the reviewer answers
    /// on their behalf, so no agent may turn it on, change it, or read what
    /// it decided across their sessions.
    pub(super) fn process(
        &self,
        host: &SharedHost,
        authority: &Authority,
        request: Request,
    ) -> Result<Response, ProtocolError> {
        if authority.token().is_some() {
            return Err(denied(
                "Only the person can manage the Permission reviewer, not an agent",
            ));
        }
        match request {
            Request::Status => {}
            Request::SetEnabled { enabled } => {
                self.store()
                    .update_config(|config| {
                        if enabled && !config.enabled {
                            config.enabled_generation = config.enabled_generation.wrapping_add(1);
                        }
                        config.enabled = enabled;
                    })
                    .map_err(invalid)?;
                self.0.enabled.store(enabled, Ordering::Release);
            }
            Request::SetSession { session, enabled } => {
                // Keyed by the session's lineage, so the choice holds for the
                // sessions that resume it.
                let lineage = agent_execution::registry(host)
                    .map_err(invalid)?
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .session_lineage(session)
                    .map_err(invalid)?
                    .map_or(session, |lineage| lineage.0);
                self.store()
                    .set_opted_out(lineage, !enabled)
                    .map_err(invalid)?;
            }
            Request::Configure { provider, ttl_ms } => {
                if !REVIEWER_PROVIDERS.contains(&provider) {
                    return Err(invalid(format!(
                        "{} can't review prompts unattended; choose {}",
                        provider.label(),
                        REVIEWER_PROVIDERS
                            .iter()
                            .map(|provider| provider.label())
                            .collect::<Vec<_>>()
                            .join(" or ")
                    )));
                }
                if !(MIN_TTL_MS..=MAX_TTL_MS).contains(&ttl_ms) {
                    return Err(invalid(format!(
                        "A reviewer is reused for between {} and {} minutes",
                        MIN_TTL_MS / 60_000,
                        MAX_TTL_MS / 60_000
                    )));
                }
                self.store()
                    .update_config(|config| {
                        config.provider = provider;
                        config.ttl_ms = ttl_ms;
                    })
                    .map_err(invalid)?;
            }
            Request::History { session, limit } => {
                return self
                    .store()
                    .history(session, limit)
                    .map(Response::History)
                    .map_err(invalid);
            }
        }
        self.wake();
        self.status(host).map(Response::Status).map_err(invalid)
    }

    fn status(&self, host: &SharedHost) -> Result<Status, String> {
        let now = now()?;
        let (config, opt_outs, recent, left) = {
            let store = self.store();
            (
                store.config()?,
                store.opt_outs()?,
                store.history(None, review::RECENT)?,
                store.settled(now)?,
            )
        };
        Ok(Status {
            enabled: config.enabled,
            provider: config.provider,
            ttl_ms: config.ttl_ms,
            reviewer: config.fresh_reviewer(now).cloned(),
            disabled_sessions: disabled_sessions(host, opt_outs)?,
            recent,
            left: still_shown(host, left),
        })
    }

    fn run(&self) {
        match now().and_then(|now| self.store().settled(now)) {
            Ok(settled) => self
                .0
                .work
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .ledger
                .restore(settled),
            Err(error) => {
                tracing::warn!(%error, "the Permission reviewer cannot read the prompts it settled");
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
                    tracing::warn!(%error, "the Permission reviewer could not check for prompts");
                    Some(IDLE_RECHECK)
                }
            };
            drop(host);
            if !self.0.wake.wait(observed, next) {
                return;
            }
        }
    }

    fn tick_under_control(&self, host: &SharedHost) -> Result<Option<Duration>, String> {
        let control = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .control_gate
            .clone();
        // Never wait behind shutdown's writer, which may be joining this
        // thread.
        // Off, it has only reviewers to close, which can wait.
        let retry = if self.0.enabled.load(Ordering::Acquire) {
            Duration::from_millis(250)
        } else {
            IDLE_RECHECK
        };
        let Some(control_guard) = control.try_shared() else {
            return Ok(Some(retry));
        };
        // A confirmed update takes no new work, and answering a prompt gives
        // its session work.
        if super::client::ensure_control_open(host).is_err()
            || agent_execution::mailbox::refuses_for_update(host)
        {
            return Ok(Some(retry));
        }
        let tick = self.tick(host)?;
        drop(control_guard);
        match tick {
            Tick::Wait(next) => Ok(next),
            Tick::Deliver(registry, answers) => {
                for answer in answers {
                    self.record(&self.deliver(host, &registry, answer));
                }
                // Scan again with the resulting prompt state before starting
                // the next turn.
                Ok(Some(Duration::ZERO))
            }
        }
    }

    fn tick(&self, host: &SharedHost) -> Result<Tick, String> {
        let registry = agent_execution::registry(host)?;
        let now = now()?;
        let (config, opt_outs) = {
            let store = self.store();
            (store.config()?, store.opt_outs()?)
        };
        self.0.enabled.store(config.enabled, Ordering::Release);
        let mut work = self.0.work.lock().unwrap_or_else(|p| p.into_inner());
        if !config.enabled {
            if work.armed.take().is_some() {
                self.withdraw(&mut work, now);
            }
            // Off, it keeps no reviewer, even one kept from before a restart.
            if let Some(reviewer) = config.reviewer {
                self.retire(host, &registry, reviewer.agent);
            }
            let retiring = self.close_retiring(host, &registry)?;
            return Ok(Tick::Wait(retiring.then_some(IDLE_RECHECK)));
        }
        let (pending, withheld) = scan(host, &registry, &opt_outs)?;
        if work.armed != Some(config.enabled_generation) {
            // Turned off and on again since the last look: what it was
            // deciding then is withdrawn, as if this look had seen it off.
            if work.armed.is_some() {
                self.withdraw(&mut work, now);
            }
            // Whatever already waits when it is turned on, or when the
            // daemon starts, is the person's: the reviewer only answers
            // prompts that arrive while it watches.
            work.armed = Some(config.enabled_generation);
            let settled = work
                .ledger
                .settle_all(pending.into_iter().chain(withheld), now);
            self.keep_settled(&settled, now);
        } else {
            let observed = work.ledger.observe(pending, withheld, now);
            self.keep_settled(&observed.settled, now);
            let reviewer = work.ledger.turn().map(|turn| turn.agent);
            for (key, request) in observed.expired {
                self.record(&timed_out(&key, &request, reviewer, now));
            }
        }
        if let Some(turn) = work.ledger.turn().cloned() {
            let run = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .agent_run(turn.run);
            let run = match run {
                Ok(run) => run,
                Err(error) => {
                    // Its run can't be read, so its answer never will be:
                    // give the turn up rather than wait on it forever.
                    tracing::warn!(%error, "the Permission reviewer lost its turn");
                    work.ledger.end_turn();
                    self.abandon(&mut work, &turn, now);
                    self.retire(host, &registry, turn.agent);
                    return Ok(Tick::Wait(Some(ACTIVE_RECHECK)));
                }
            };
            if run.state.is_terminal() {
                work.ledger.end_turn();
                let answers = self.finish(host, &registry, &mut work, &turn, &run, now);
                if !answers.is_empty() {
                    return Ok(Tick::Deliver(registry, answers));
                }
            } else if !work.ledger.turn_is_live() {
                // Every prompt it was deciding was answered, or left for the
                // person; its answer could no longer be used. Closing the
                // reviewer stops the turn, and the next prompt gets a fresh
                // one at once.
                work.ledger.end_turn();
                self.abandon(&mut work, &turn, now);
                self.retire(host, &registry, turn.agent);
            }
        }
        // Re-read: finishing a turn renews or retires the reviewer.
        let config = self.store().config()?;
        if work.ledger.turn().is_none()
            && let Some(reviewer) = &config.reviewer
            && config.fresh_reviewer(now).is_none()
        {
            self.retire(host, &registry, reviewer.agent);
        }
        let retiring = self.close_retiring(host, &registry)?;
        if work.ledger.turn().is_none() {
            let due = work.ledger.due(now);
            if !due.is_empty() {
                let config = self.store().config()?;
                match self.begin(host, &registry, &config, &mut work, due.clone(), now) {
                    Ok(Some(turn)) => work.ledger.begin(turn),
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(%error, "the Permission reviewer could not start");
                        for (key, request) in due {
                            if work.ledger.settle(&key, &request, now) {
                                self.keep_settled(&[(key.clone(), request.clone())], now);
                                self.record(&failed(&key, &request, &error, None, now));
                            }
                        }
                    }
                }
            }
        }
        Ok(Tick::Wait(Some(if work.ledger.is_active() {
            ACTIVE_RECHECK
        } else if retiring {
            IDLE_RECHECK
        } else {
            // Retire the reviewer when it goes stale, or look for prompts
            // that arrived without a wake.
            self.store()
                .config()?
                .reviewer
                .map(|reviewer| {
                    Duration::from_millis(
                        (reviewer.last_decision_ms + config.ttl_ms).saturating_sub(now),
                    )
                })
                .map_or(IDLE_RECHECK, |stale| stale.min(IDLE_RECHECK))
        })))
    }

    /// Starts a reviewer turn deciding `due`, or none when no prompt in it
    /// can be described any more.
    fn begin(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        config: &Config,
        work: &mut Work,
        due: Vec<(Key, chat::Request)>,
        now: u64,
    ) -> Result<Option<Turn>, String> {
        // A prompt that can't be described, as when its session closed since
        // it was looked at, drops out alone and is not taken up again.
        let described: Vec<((Key, chat::Request), review::PromptContext)> = due
            .into_iter()
            .filter_map(|(key, request)| {
                let reference = String::new();
                match context(host, registry, key.0, &request, reference) {
                    Ok(context) => Some(((key, request), context)),
                    Err(error) => {
                        tracing::debug!(%error, session = %key.0, "a prompt is no longer reviewable");
                        if work.ledger.settle(&key, &request, now) {
                            self.keep_settled(&[(key, request)], now);
                        }
                        None
                    }
                }
            })
            .enumerate()
            .map(|(index, (prompt, mut context))| {
                context.reference = format!("P{}", index + 1);
                (prompt, context)
            })
            .collect();
        if described.is_empty() {
            return Ok(None);
        }
        let contexts: Vec<_> = described
            .iter()
            .map(|(_, context)| context.clone())
            .collect();
        let prompt = review::review_prompt(&contexts);
        let reused = config.fresh_reviewer(now).and_then(|reviewer| {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let agent = registry.agent(reviewer.agent).ok()?;
            let run = registry.latest_agent_run(reviewer.agent).ok()?;
            (!agent.closed
                && agent.spec.provider == config.provider
                && agent.spec.model.as_deref() == Some(REVIEWER_MODEL)
                && agent.spec.reasoning_effort.as_deref() == Some(REVIEWER_REASONING_EFFORT)
                && run.state.is_terminal()
                && run.state != State::Interrupted)
                .then_some(agent.id)
        });
        let destination = match reused {
            Some(agent) => Destination::Existing(agent),
            None => {
                if let Some(stale) = &config.reviewer {
                    self.retire(host, registry, stale.agent);
                }
                let directory = &contexts[0].directory;
                let repository = registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .permission_review_project(directory)?
                    .ok_or("Open a project for the Permission reviewer to run in")?;
                Destination::New(self.reviewer_spec(config, work, repository, now)?)
            }
        };
        let submit = Submit {
            name: None,
            destination,
            prompt,
            idempotency_key: format!("permission-review:{}", Uuid::new_v4()),
        };
        submit.validate()?;
        let accepted = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .submit_permission_review(&submit, now)
            .map_err(|error| error.to_string())?;
        agent_execution::announce(host, registry);
        let agent = accepted.agent.id;
        let run = accepted.run.id;
        if reused.is_none() {
            let kept = self.store().update_config(|config| {
                config.reviewer = Some(review::Reviewer {
                    agent,
                    last_decision_ms: now,
                })
            });
            if let Err(error) = kept {
                // A reviewer it can't remember would never be closed.
                self.retire(host, registry, agent);
                return Err(error);
            }
        }
        if let Err(error) = agent_execution::dispatch_accepted(host, accepted) {
            // Leave no reviewer behind with a turn for prompts it will never
            // answer.
            self.retire(host, registry, agent);
            return Err(error);
        }
        Ok(Some(Turn {
            run,
            agent,
            prompts: described
                .into_iter()
                .map(|((key, request), context)| (context.reference, key, request))
                .collect(),
        }))
    }

    /// A new reviewer's settings: the configured provider unless it failed
    /// lately, in a mode that only reads and never asks anyone.
    fn reviewer_spec(
        &self,
        config: &Config,
        work: &mut Work,
        repository: PathBuf,
        now: u64,
    ) -> Result<Spec, String> {
        work.failed_providers.retain(|_, until| *until > now);
        let mut providers = std::iter::once(config.provider).chain(
            REVIEWER_PROVIDERS
                .into_iter()
                .filter(|provider| *provider != config.provider),
        );
        let mut refusal = None;
        providers
            .find_map(|provider| {
                if work.failed_providers.contains_key(&provider) {
                    refusal.get_or_insert_with(|| {
                        format!(
                            "{} could not run the Permission reviewer lately",
                            provider.label()
                        )
                    });
                    return None;
                }
                let spec = Spec {
                    provider,
                    account: None,
                    target: Target {
                        repository: repository.clone(),
                        directory: repository.clone(),
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: Some(REVIEWER_MODEL.into()),
                    permission_mode: Some(review::reviewer_permission_mode(provider)?.into()),
                    reasoning_effort: Some(REVIEWER_REASONING_EFFORT.into()),
                };
                match agent_execution::selected_account(&spec) {
                    Ok(_) => Some(spec),
                    Err(error) => {
                        refusal.get_or_insert(error);
                        None
                    }
                }
            })
            .ok_or_else(|| {
                refusal.unwrap_or_else(|| "No provider can run the Permission reviewer now".into())
            })
    }

    /// Claims and resolves the verdicts of a turn that ended.
    fn finish(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        work: &mut Work,
        turn: &Turn,
        run: &crate::agent_execution::Run,
        now: u64,
    ) -> Vec<PendingAnswer> {
        let verdicts = match run.state {
            State::Succeeded => review::parse_verdicts(&run.result.text),
            state => Err(run
                .result
                .diagnostic
                .clone()
                .unwrap_or_else(|| format!("The reviewer's turn ended {}", state.key()))),
        };
        if let Err(error) = &verdicts {
            tracing::warn!(%error, "the Permission reviewer gave no usable answer");
            // A reviewer that failed is not reused; a provider that could
            // not run one is passed over for a while.
            // One interrupted, as when the person closed it, says nothing
            // of the provider.
            if run.state == State::Failed {
                let provider = registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .agent(turn.agent)
                    .map(|agent| agent.spec.provider);
                if let Ok(provider) = provider {
                    work.failed_providers
                        .insert(provider, now + PROVIDER_FAILURE_BACKOFF_MS);
                }
            }
            self.retire(host, registry, turn.agent);
        }
        let mut answers = Vec::new();
        for (reference, key, expected) in &turn.prompts {
            let deadline_ms = match work.ledger.claim(key, expected, now) {
                Claim::Current { deadline_ms } => {
                    self.keep_settled(&[(key.clone(), expected.clone())], now);
                    deadline_ms
                }
                Claim::Late => {
                    self.keep_settled(&[(key.clone(), expected.clone())], now);
                    self.record(&timed_out(key, expected, Some(turn.agent), now));
                    continue;
                }
                Claim::Expired => continue,
                Claim::Gone => {
                    self.record(&superseded(key, expected, Some(turn.agent), now));
                    continue;
                }
            };
            let resolution = verdicts
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|verdicts| {
                    let verdict = verdicts
                        .iter()
                        .find(|verdict| verdict.reference == *reference)
                        .ok_or("The reviewer did not decide this prompt")?;
                    review::resolve(expected, verdict)
                });
            let resolution = match resolution {
                Ok(resolution) => resolution,
                Err(error) => {
                    self.record(&failed(key, expected, &error, Some(turn.agent), now));
                    continue;
                }
            };
            let decision = Decision {
                id: Uuid::new_v4(),
                session: key.0,
                request_id: expected.id.clone(),
                prompt: review::title(expected),
                outcome: resolution.outcome,
                action: resolution.action,
                reason: resolution.reason,
                at_ms: now,
                reviewer: Some(turn.agent),
                summary: review::summary(expected),
            };
            answers.push(PendingAnswer {
                key: key.clone(),
                expected: expected.clone(),
                answer: resolution.answer,
                decision,
                deadline_ms,
                enabled_generation: work.armed,
            });
        }
        if !answers.is_empty() {
            let agent = turn.agent;
            let renewed = self.store().update_config(|config| {
                if let Some(reviewer) = config.reviewer.as_mut().filter(|r| r.agent == agent) {
                    reviewer.last_decision_ms = now;
                }
            });
            if let Err(error) = renewed {
                tracing::warn!(%error, "cannot record the Permission reviewer's last decision");
            }
        }
        answers
    }

    /// Sends a verdict to its session, unless the reviewer was turned off,
    /// there or everywhere, since it began. Returns the decision as it ended.
    ///
    /// The store's lock covers only the check, never the send: status and
    /// settings requests take it too, and must not wait on a session. A
    /// switch acknowledged before the check stops the answer; one that lands
    /// while it is being sent can't, but that answer lands within
    /// [`ANSWER_DELIVERY_MS`] or is refused by the session.
    fn deliver(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        pending: PendingAnswer,
    ) -> Decision {
        let PendingAnswer {
            ref key,
            ref expected,
            answer,
            decision,
            deadline_ms,
            enabled_generation,
        } = pending;
        let lineage = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session_lineage(key.0)
            .ok()
            .flatten()
            .map_or(key.0, |lineage| lineage.0);
        let still_on = {
            let store = self.store();
            store.config().is_ok_and(|config| {
                config.enabled && Some(config.enabled_generation) == enabled_generation
            }) && store
                .opt_outs()
                .is_ok_and(|opt_outs| !opt_outs.contains(&key.0) && !opt_outs.contains(&lineage))
        };
        if !still_on {
            return withdrawn(key, expected, decision.reviewer, decision.at_ms);
        }
        let Some(sent) = chat::now_ms() else {
            return failed(
                key,
                expected,
                "The system clock is outside the supported range",
                decision.reviewer,
                decision.at_ms,
            );
        };
        if sent >= deadline_ms {
            return timed_out(key, expected, decision.reviewer, sent);
        }
        let expires_at_ms = sent.saturating_add(ANSWER_DELIVERY_MS).min(deadline_ms);
        let result = answer_session(
            host,
            key.0,
            chat::ReviewedAnswer {
                expected: expected.clone(),
                answer,
                declines: decision.outcome == Outcome::Denied,
                note: review::note(&decision),
                // Well inside the wait for the session's reply, so an answer
                // it gives up on is refused rather than applied later.
                expires_at_ms,
            },
        );
        match result {
            Ok(()) => decision,
            Err(chat::runtime::Rejection::Refused(reason)) if reason == chat::REVIEW_SUPERSEDED => {
                superseded(key, expected, decision.reviewer, decision.at_ms)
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
                    decision.reviewer,
                    decision.at_ms,
                )
            }
            Err(chat::runtime::Rejection::Refused(reason)) if reason == chat::REVIEW_LATE => {
                if expires_at_ms == deadline_ms {
                    return timed_out(key, expected, decision.reviewer, decision.at_ms);
                }
                failed(
                    key,
                    expected,
                    "The session didn't take the answer in time",
                    decision.reviewer,
                    decision.at_ms,
                )
            }
            Err(chat::runtime::Rejection::Refused(reason)) if reason == chat::REVIEW_LASTING => {
                failed(
                    key,
                    expected,
                    "It chose a lasting permission, which only you can give",
                    decision.reviewer,
                    decision.at_ms,
                )
            }
            Err(chat::runtime::Rejection::Unacknowledged(error)) => {
                // Its answer expired before the wait for the reply ended, so
                // the session all but surely refused it: the prompt is the
                // person's. Had it landed, its note says so.
                tracing::warn!(%error, session = %key.0, "a Permission reviewer answer is unconfirmed");
                failed(
                    key,
                    expected,
                    "The session didn't confirm the answer in time, so the prompt was left for you",
                    decision.reviewer,
                    decision.at_ms,
                )
            }
            Err(error) => {
                let error = String::from(error);
                tracing::warn!(%error, session = %key.0, "the Permission reviewer could not answer");
                failed(key, expected, &error, decision.reviewer, decision.at_ms)
            }
        }
    }

    /// Records what became of a turn's prompts when its answer could no
    /// longer be used.
    fn abandon(&self, work: &mut Work, turn: &Turn, now: u64) {
        for (_, key, expected) in &turn.prompts {
            if work.ledger.claim(key, expected, now) == Claim::Gone {
                self.record(&superseded(key, expected, Some(turn.agent), now));
            }
        }
    }

    /// Forgets what it was deciding, as when it is turned off, and records
    /// that a turn in flight answered nothing.
    fn withdraw(&self, work: &mut Work, now: u64) {
        let Some(turn) = work.ledger.turn().cloned() else {
            work.ledger.clear();
            return;
        };
        for (_, key, expected) in &turn.prompts {
            let decision = if work.ledger.is_current(key, expected) {
                withdrawn(key, expected, Some(turn.agent), now)
            } else {
                // The person, or its window, settled it first; that was
                // recorded when it happened, or is the person's own answer.
                if work.ledger.claim(key, expected, now) == Claim::Expired {
                    continue;
                }
                superseded(key, expected, Some(turn.agent), now)
            };
            self.record(&decision);
        }
        work.ledger.clear();
    }

    fn record(&self, decision: &Decision) {
        if let Err(error) = self.store().record(decision) {
            tracing::warn!(%error, "cannot record a Permission reviewer decision");
        }
    }

    fn keep_settled(&self, settled: &[(Key, chat::Request)], now: u64) {
        let store = self.store();
        for (key, request) in settled {
            if let Err(error) = store.settle(key, request, now) {
                tracing::warn!(%error, "cannot keep a prompt the Permission reviewer settled");
            }
        }
    }

    /// Closes a reviewer that is no longer reused, stopping any turn it is
    /// in. One that cannot be closed yet is kept for a later attempt, so no
    /// reviewer is left running.
    fn retire(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        agent: AgentId,
    ) {
        let closed = close_reviewer(host, registry, agent);
        let forgotten = self.store().update_config(|config| {
            if config.reviewer.as_ref().is_some_and(|r| r.agent == agent) {
                config.reviewer = None;
            }
            if !closed && !config.retiring.contains(&agent) {
                config.retiring.push(agent);
            }
        });
        if let Err(error) = forgotten {
            tracing::warn!(%error, "cannot forget a retired Permission reviewer");
        }
    }

    /// Tries again to close the reviewers that could not be closed before.
    /// True while some remain.
    fn close_retiring(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
    ) -> Result<bool, String> {
        let retiring = self.store().config()?.retiring;
        if retiring.is_empty() {
            return Ok(false);
        }
        let closed: Vec<AgentId> = retiring
            .into_iter()
            .filter(|agent| close_reviewer(host, registry, *agent))
            .collect();
        let config = self.store().update_config(|config| {
            config.retiring.retain(|agent| !closed.contains(agent));
        })?;
        Ok(!config.retiring.is_empty())
    }
}

/// Closes a reviewer agent, whatever its turn is doing. True once it is
/// closed, or gone.
fn close_reviewer(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    agent: AgentId,
) -> bool {
    let open = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent(agent)
        .is_ok_and(|agent| !agent.closed);
    if !open {
        return true;
    }
    let origin = Origin::Automation { id: AUTOMATION_ID };
    match agent_execution::close_owned(host, &origin, agent, None) {
        Ok(_) => true,
        Err(error) => {
            tracing::debug!(%error, %agent, "the Permission reviewer's session stays open for now");
            false
        }
    }
}

fn failed(
    key: &Key,
    request: &chat::Request,
    error: &str,
    reviewer: Option<AgentId>,
    now: u64,
) -> Decision {
    unanswered(key, request, Outcome::Failed, error, reviewer, now)
}

/// The settled prompts their sessions still show, unchanged: those the
/// reviewer leaves for the person now. A prompt answered since, or another
/// one that took its ID, is not among them.
fn still_shown(host: &SharedHost, settled: Vec<Settled>) -> Vec<review::Left> {
    let mut sessions: BTreeMap<TerminalId, Vec<Settled>> = BTreeMap::new();
    for prompt in settled {
        sessions.entry(prompt.key.0).or_default().push(prompt);
    }
    // Read the actors outside the host lock, as `scan` does.
    let handles: Vec<_> = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        sessions
            .keys()
            .filter_map(|session| Some((*session, state.chats.get(session)?.handle.clone())))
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
                .filter(move |prompt| shown.contains(&prompt.request))
                .map(move |prompt| review::Left {
                    session,
                    request_id: prompt.key.1,
                })
        })
        .collect()
}

fn timed_out(key: &Key, request: &chat::Request, reviewer: Option<AgentId>, now: u64) -> Decision {
    Decision {
        id: Uuid::new_v4(),
        session: key.0,
        request_id: request.id.clone(),
        prompt: review::title(request),
        outcome: Outcome::TimedOut,
        action: None,
        reason: "No decision within a minute, so the prompt was left for you".into(),
        at_ms: now,
        reviewer,
        summary: review::summary(request),
    }
}

fn superseded(key: &Key, request: &chat::Request, reviewer: Option<AgentId>, now: u64) -> Decision {
    unanswered(
        key,
        request,
        Outcome::Superseded,
        "The prompt was answered before the reviewer's answer reached it",
        reviewer,
        now,
    )
}

fn withdrawn(key: &Key, request: &chat::Request, reviewer: Option<AgentId>, now: u64) -> Decision {
    unanswered(
        key,
        request,
        Outcome::Withdrawn,
        "The reviewer was turned off before it answered",
        reviewer,
        now,
    )
}

fn unanswered(
    key: &Key,
    request: &chat::Request,
    outcome: Outcome,
    reason: &str,
    reviewer: Option<AgentId>,
    now: u64,
) -> Decision {
    Decision {
        id: Uuid::new_v4(),
        session: key.0,
        request_id: request.id.clone(),
        prompt: review::title(request),
        outcome,
        action: None,
        reason: reason.into(),
        at_ms: now,
        reviewer,
        summary: review::summary(request),
    }
}

/// A prompt as the session that waits on it shows it.
type Shown = (TerminalId, chat::Request);

/// Every prompt live sessions wait on, other than the reviewer's own: those
/// it may answer, and those of sessions it is turned off for.
fn scan(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    opt_outs: &[TerminalId],
) -> Result<(Vec<Shown>, Vec<Shown>), String> {
    // Read the actors outside the host lock: an actor publishing an update
    // takes it.
    let candidates: Vec<Candidate> = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .iter()
            .filter(|(_, record)| {
                !record.handle.is_completed()
                    && !record.handle.is_read_only_history()
                    && !record.handle.is_close_only()
            })
            .map(|(session, record)| Candidate {
                session: *session,
                handle: record.handle.clone(),
            })
            .collect()
    };
    let waiting: Vec<(TerminalId, Vec<chat::Request>)> = candidates
        .into_iter()
        .filter_map(|candidate| {
            let requests = candidate.handle.requests();
            (!requests.is_empty()).then_some((candidate.session, requests))
        })
        .collect();
    if waiting.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let opt_outs: BTreeSet<TerminalId> = opt_outs.iter().copied().collect();
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let (mut pending, mut withheld) = (Vec::new(), Vec::new());
    for (session, requests) in waiting {
        let lineage = registry
            .session_lineage(session)?
            .map_or(session, |lineage| lineage.0);
        let own = registry
            .agent_for_session(session)?
            .is_some_and(|agent| agent.origin == (Origin::Automation { id: AUTOMATION_ID }));
        if own {
            continue;
        }
        let shown = requests.into_iter().map(|request| (session, request));
        if opt_outs.contains(&session) || opt_outs.contains(&lineage) {
            withheld.extend(shown);
        } else {
            pending.extend(shown);
        }
    }
    Ok((pending, withheld))
}

/// What the reviewer is told about `request`, which `session` waits on.
fn context(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    session: TerminalId,
    request: &chat::Request,
    reference: String,
) -> Result<review::PromptContext, String> {
    let (provider, directory, handle) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state
            .chats
            .get(&session)
            .ok_or("The session closed before it was reviewed")?;
        (
            record.session.launch.provider,
            record.session.launch.recipe.working_directory.clone(),
            record.handle.clone(),
        )
    };
    let snapshot = handle.snapshot(None);
    let agent_task = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        match registry.agent_for_session(session)? {
            // Only a task the person gave says what they want; another
            // agent's is context, since that agent may be wrong.
            Some(agent) => registry
                .first_agent_prompt(agent.id)?
                .map(|text| review::Task {
                    text,
                    by_person: !matches!(agent.origin, Origin::Child { .. }),
                }),
            None => None,
        }
    };
    let task = agent_task.or_else(|| {
        snapshot
            .as_ref()
            .and_then(|snapshot| match &snapshot.opening_title {
                Some(chat::OpeningTitle::Prompt(prompt)) => Some(review::Task {
                    text: prompt.clone(),
                    by_person: true,
                }),
                _ => None,
            })
    });
    let mut request = request.clone();
    // A secret's prefilled value is never shown to anyone, the reviewer
    // included.
    for field in request.fields.iter_mut().filter(|field| field.secret) {
        field.initial.clear();
    }
    Ok(review::PromptContext {
        reference,
        request,
        provider,
        directory,
        permission_mode: snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.permission_mode.clone()),
        title: snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.title.clone()),
        task,
        transcript: snapshot
            .as_ref()
            .map(|snapshot| review::excerpt(&snapshot.items))
            .unwrap_or_default(),
    })
}

/// Sends the reviewer's answer to `session`'s actor, which applies it only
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
    let gate = super::client::control_gate(host);
    let unavailable =
        || Rejection::Refused("The daemon stopped accepting work before it could answer".into());
    let admission = gate.try_shared().ok_or_else(unavailable)?;
    if super::client::ensure_control_open(host).is_err()
        || agent_execution::mailbox::refuses_for_update(host)
    {
        return Err(unavailable());
    }
    let handle = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&session)
        .map(|record| record.handle.clone())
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

/// The sessions the reviewer is off for: those turned off, and the live
/// sessions that resumed one of them.
fn disabled_sessions(
    host: &SharedHost,
    opt_outs: Vec<TerminalId>,
) -> Result<Vec<TerminalId>, String> {
    if opt_outs.is_empty() {
        return Ok(opt_outs);
    }
    let live: Vec<TerminalId> = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .keys()
        .copied()
        .collect();
    let lineages = agent_execution::registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .session_lineages(live)?;
    let mut disabled: BTreeSet<TerminalId> = opt_outs.into_iter().collect();
    disabled.extend(
        lineages
            .into_iter()
            .filter(|(_, lineage)| disabled.contains(&lineage.0))
            .map(|(session, _)| session)
            .collect::<Vec<_>>(),
    );
    Ok(disabled.into_iter().collect())
}

#[cfg(test)]
mod tests;
