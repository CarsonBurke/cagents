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
    sync::{Arc, Condvar, Mutex, Weak},
    thread::JoinHandle,
    time::Duration,
};

use uuid::Uuid;

use self::{
    ledger::{Claim, Key, Ledger, Turn},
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

const FILE_NAME: &str = "permission-review.sqlite3";
/// How often it looks again while a prompt or a turn is in flight.
const ACTIVE_RECHECK: Duration = Duration::from_secs(1);
/// How often it looks while on with nothing in flight, in case a prompt
/// arrived without a wake.
const IDLE_RECHECK: Duration = Duration::from_secs(15);
/// How long a provider that failed to run a reviewer is passed over.
const PROVIDER_FAILURE_BACKOFF_MS: u64 = 10 * 60 * 1000;

pub(super) fn start(host: &SharedHost) -> Result<Reviewer, String> {
    let directories =
        crate::instance::project_dirs().ok_or("The application data directory is unavailable")?;
    let store = Store::open(&directories.data_dir().join(FILE_NAME))?;
    let handle = Handle(Arc::new(Inner {
        host: Arc::downgrade(host),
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
pub(super) fn wake(host: &SharedHost) {
    let handle = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .permission_reviewer
        .clone();
    if let Some(handle) = handle {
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

    fn stop(&self) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).stopped = true;
        self.changed.notify_all();
    }

    fn generation(&self) -> Option<u64> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        (!state.stopped).then_some(state.generation)
    }

    /// Waits for a wake after `observed`, or `timeout`. False once stopped.
    fn wait(&self, observed: u64, timeout: Option<Duration>) -> bool {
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
    store: Mutex<Store>,
    wake: Wake,
    work: Mutex<Work>,
}

#[derive(Default)]
struct Work {
    ledger: Ledger,
    /// Providers that could not run a reviewer, until when they are passed
    /// over for another.
    failed_providers: BTreeMap<Provider, u64>,
}

#[derive(Clone)]
pub(in crate::host) struct Handle(Arc<Inner>);

/// A prompt a session waits on, with what the reviewer is told about it.
struct Pending {
    session: TerminalId,
    request: chat::Request,
}

/// What the host knows about a session with prompts, read under its lock.
struct Candidate {
    session: TerminalId,
    handle: chat::runtime::Handle,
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
                    .update_config(|config| config.enabled = enabled)
                    .map_err(invalid)?;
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
        let (config, opt_outs, recent) = {
            let store = self.store();
            (
                store.config()?,
                store.opt_outs()?,
                store.history(None, review::RECENT)?,
            )
        };
        let now = now()?;
        Ok(Status {
            enabled: config.enabled,
            provider: config.provider,
            ttl_ms: config.ttl_ms,
            reviewer: config.fresh_reviewer(now).cloned(),
            disabled_sessions: disabled_sessions(host, opt_outs)?,
            recent,
        })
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
        let Some(_control) = control.try_shared() else {
            return Ok(Some(Duration::from_millis(250)));
        };
        // A confirmed update takes no new work, and answering a prompt gives
        // its session work.
        if super::client::ensure_control_open(host).is_err()
            || agent_execution::mailbox::refuses_for_update(host)
        {
            return Ok(Some(Duration::from_millis(250)));
        }
        self.tick(host)
    }

    fn tick(&self, host: &SharedHost) -> Result<Option<Duration>, String> {
        let registry = agent_execution::registry(host)?;
        let now = now()?;
        let (config, opt_outs) = {
            let store = self.store();
            (store.config()?, store.opt_outs()?)
        };
        let mut work = self.0.work.lock().unwrap_or_else(|p| p.into_inner());
        if !config.enabled {
            if let Some(turn) = work.ledger.clear() {
                self.cancel(host, &registry, &turn);
            }
            if let Some(reviewer) = config.reviewer {
                self.retire(host, &registry, reviewer.agent);
            }
            return Ok(None);
        }
        let pending = scan(host, &registry, &opt_outs)?;
        for ((session, _), request) in work.ledger.observe(
            pending
                .into_iter()
                .map(|pending| (pending.session, pending.request)),
            now,
        ) {
            self.record(&Decision {
                id: Uuid::new_v4(),
                session,
                request_id: request.id.clone(),
                prompt: request.title.clone(),
                outcome: Outcome::TimedOut,
                action: None,
                reason: "No decision within a minute, so the prompt was left for you".into(),
                at_ms: now,
                reviewer: work.ledger.turn().map(|turn| turn.agent),
            });
        }
        if let Some(turn) = work.ledger.turn().cloned() {
            let run = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .agent_run(turn.run)?;
            if run.state.is_terminal() {
                work.ledger.end_turn();
                self.finish(host, &registry, &mut work, &turn, &run, now);
            } else if !work.ledger.turn_is_live() {
                // Every prompt it was deciding was answered or left for the
                // person; its answer could no longer be used.
                work.ledger.end_turn();
                self.cancel(host, &registry, &turn);
            }
        }
        // Re-read: finishing a turn renews the reviewer.
        let config = self.store().config()?;
        if work.ledger.turn().is_none()
            && let Some(reviewer) = &config.reviewer
            && config.fresh_reviewer(now).is_none()
        {
            self.retire(host, &registry, reviewer.agent);
        }
        if work.ledger.turn().is_none() {
            let due = work.ledger.due(now);
            if !due.is_empty() {
                match self.begin(host, &registry, &config, &mut work, due.clone(), now) {
                    Ok(turn) => work.ledger.begin(turn),
                    Err(error) => {
                        tracing::warn!(%error, "the Permission reviewer could not start");
                        for (key, request) in due {
                            if work.ledger.claim(&key, &request) == Claim::Current {
                                self.record(&failed(&key, &request, &error, None, now));
                            }
                        }
                    }
                }
            }
        }
        Ok(Some(if work.ledger.is_active() {
            ACTIVE_RECHECK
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
        }))
    }

    /// Starts a reviewer turn deciding `due`.
    fn begin(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        config: &Config,
        work: &mut Work,
        due: Vec<(Key, chat::Request)>,
        now: u64,
    ) -> Result<Turn, String> {
        let contexts: Vec<review::PromptContext> = due
            .iter()
            .enumerate()
            .map(|(index, ((session, _), request))| {
                context(host, registry, *session, request, format!("P{}", index + 1))
            })
            .collect::<Result<_, String>>()?;
        let prompt = review::review_prompt(&contexts);
        let reused = config.fresh_reviewer(now).and_then(|reviewer| {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let agent = registry.agent(reviewer.agent).ok()?;
            let run = registry.latest_agent_run(reviewer.agent).ok()?;
            (!agent.closed && agent.spec.provider == config.provider && run.state.is_terminal())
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
            self.store().update_config(|config| {
                config.reviewer = Some(review::Reviewer {
                    agent,
                    last_decision_ms: now,
                })
            })?;
        }
        if let Err(error) = agent_execution::dispatch_accepted(host, accepted) {
            // Leave no accepted turn behind for prompts it will never answer.
            let turn = Turn {
                run,
                agent,
                prompts: Vec::new(),
            };
            self.cancel(host, registry, &turn);
            if reused.is_none() {
                self.retire(host, registry, agent);
            }
            return Err(error);
        }
        Ok(Turn {
            run,
            agent,
            prompts: due
                .into_iter()
                .zip(contexts)
                .map(|((key, request), context)| (context.reference, key, request))
                .collect(),
        })
    }

    /// A new reviewer's settings: the configured provider unless it failed
    /// lately, read-only, and never asking anyone.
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
                    model: None,
                    permission_mode: review::reviewer_permission_mode(provider).map(Into::into),
                    reasoning_effort: None,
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

    /// Acts on the verdicts of a turn that ended.
    fn finish(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        work: &mut Work,
        turn: &Turn,
        run: &crate::agent_execution::Run,
        now: u64,
    ) {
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
            if run.state != State::Succeeded {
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
        let mut decided = false;
        for (reference, key, expected) in &turn.prompts {
            match work.ledger.claim(key, expected) {
                Claim::Current => {}
                Claim::Expired => continue,
                Claim::Gone => {
                    self.record(&Decision {
                        id: Uuid::new_v4(),
                        session: key.0,
                        request_id: expected.id.clone(),
                        prompt: expected.title.clone(),
                        outcome: Outcome::Superseded,
                        action: None,
                        reason: "The prompt was answered before the reviewer decided".into(),
                        at_ms: now,
                        reviewer: Some(turn.agent),
                    });
                    continue;
                }
            }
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
            decided = true;
            let mut decision = Decision {
                id: Uuid::new_v4(),
                session: key.0,
                request_id: expected.id.clone(),
                prompt: expected.title.clone(),
                outcome: resolution.outcome,
                action: resolution.action,
                reason: resolution.reason,
                at_ms: now,
                reviewer: Some(turn.agent),
            };
            let review = chat::ReviewedAnswer {
                expected: expected.clone(),
                answer: resolution.answer,
                note: review::note(&decision),
            };
            match answer(host, key.0, review) {
                Ok(()) => {}
                Err(chat::runtime::Rejection::Refused(reason))
                    if reason == chat::REVIEW_SUPERSEDED =>
                {
                    decision.outcome = Outcome::Superseded;
                    decision.reason =
                        "The prompt was answered before the reviewer's answer reached it".into();
                    decision.action = None;
                }
                Err(error) => {
                    let error = String::from(error);
                    tracing::warn!(%error, session = %key.0, "the Permission reviewer could not answer");
                    decision = failed(key, expected, &error, Some(turn.agent), now);
                }
            }
            self.record(&decision);
        }
        if decided && verdicts.is_ok() {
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
    }

    fn record(&self, decision: &Decision) {
        if let Err(error) = self.store().record(decision) {
            tracing::warn!(%error, "cannot record a Permission reviewer decision");
        }
    }

    /// Stops a turn whose answer can no longer be used.
    fn cancel(&self, host: &SharedHost, registry: &agent_execution::SharedRegistry, turn: &Turn) {
        let run = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_run(turn.run);
        let result = run.and_then(|run| {
            if run.state.is_terminal() {
                Ok(())
            } else {
                agent_execution::cancel_agent_run_under_control(host, &run)
            }
        });
        if let Err(error) = result {
            tracing::debug!(%error, "cannot stop a Permission reviewer turn");
        }
    }

    /// Closes a reviewer that is no longer reused, and forgets it.
    fn retire(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        agent: AgentId,
    ) {
        let run = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .latest_agent_run(agent);
        let result = run.and_then(|run| {
            if run.state.is_terminal() && run.state != State::Interrupted {
                agent_execution::reconcile_agent_run_under_control(host, &run, true).map(drop)
            } else {
                // A turn still running ends on its own, or on cancellation;
                // the reviewer is closed when it is next found stale.
                Err(format!("its turn is {}", run.state.key()))
            }
        });
        match result {
            Ok(()) => {}
            Err(error) => {
                tracing::debug!(%error, %agent, "the Permission reviewer's session stays open");
            }
        }
        let forgotten = self.store().update_config(|config| {
            if config.reviewer.as_ref().is_some_and(|r| r.agent == agent) {
                config.reviewer = None;
            }
        });
        if let Err(error) = forgotten {
            tracing::warn!(%error, "cannot forget a retired Permission reviewer");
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
    Decision {
        id: Uuid::new_v4(),
        session: key.0,
        request_id: request.id.clone(),
        prompt: request.title.clone(),
        outcome: Outcome::Failed,
        action: None,
        reason: error.into(),
        at_ms: now,
        reviewer,
    }
}

/// Every prompt the reviewer may answer now: those of live sessions it is
/// on for, other than its own.
fn scan(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    opt_outs: &[TerminalId],
) -> Result<Vec<Pending>, String> {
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
        return Ok(Vec::new());
    }
    let opt_outs: BTreeSet<TerminalId> = opt_outs.iter().copied().collect();
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let mut pending = Vec::new();
    for (session, requests) in waiting {
        let lineage = registry
            .session_lineage(session)?
            .map_or(session, |lineage| lineage.0);
        if opt_outs.contains(&session) || opt_outs.contains(&lineage) {
            continue;
        }
        let own = registry
            .agent_for_session(session)?
            .is_some_and(|agent| agent.origin == (Origin::Automation { id: AUTOMATION_ID }));
        if own {
            continue;
        }
        pending.extend(
            requests
                .into_iter()
                .map(|request| Pending { session, request }),
        );
    }
    Ok(pending)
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
            Some(agent) => registry.first_agent_prompt(agent.id)?,
            None => None,
        }
    };
    let task = agent_task.or_else(|| {
        snapshot
            .as_ref()
            .and_then(|snapshot| match &snapshot.opening_title {
                Some(chat::OpeningTitle::Prompt(prompt)) => Some(prompt.clone()),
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
fn answer(
    host: &SharedHost,
    session: TerminalId,
    review: chat::ReviewedAnswer,
) -> Result<(), chat::runtime::Rejection> {
    let handle = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&session)
        .map(|record| record.handle.clone())
        .ok_or_else(|| chat::runtime::Rejection::Refused(chat::REVIEW_SUPERSEDED.into()))?;
    if review.answer.is_none() {
        // A deferral gives the session no work; it only adds the note.
        return handle.answer_reviewed(review);
    }
    agent_execution::submit_work(Some(host), session, &handle, || {
        handle.answer_reviewed(review)
    })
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
