//! Daemon-owned agent observation. Clients consume semantic events and the
//! reconnect snapshot; their visibility and connection count do not schedule I/O.
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::{Arc, Condvar, Mutex, Weak},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use super::state::{HostLock, SharedHost};
use crate::{
    agent::Provider,
    model::{HostSessionProof, TerminalId, agent_recovery::AgentProcess},
    terminal::TerminalHandle,
};

const WORKERS: usize = 2;
const INTERVAL: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
enum Outcome {
    Observed,
    Failed,
    Busy,
    /// An account or worktree operation holds the paths it would touch.
    Deferred,
}

#[derive(Default)]
struct WakeState {
    generation: u64,
    process_generation: u64,
    stopped: bool,
}

#[derive(Default)]
pub(super) struct Wake {
    state: Mutex<WakeState>,
    changed: Condvar,
}

impl Wake {
    pub(super) fn notify(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.generation = state.generation.wrapping_add(1);
        state.process_generation = state.process_generation.wrapping_add(1);
        self.changed.notify_one();
    }

    fn completed(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.generation = state.generation.wrapping_add(1);
        self.changed.notify_one();
    }

    fn process_generation(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .process_generation
    }

    fn stop(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.stopped = true;
        self.changed.notify_all();
    }

    fn generation(&self) -> Option<u64> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        (!state.stopped).then_some(state.generation)
    }

    fn wait(&self, generation: u64, deadline: Option<Instant>) {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let unchanged = |state: &mut WakeState| !state.stopped && state.generation == generation;
        if let Some(deadline) = deadline {
            let _ = self.changed.wait_timeout_while(
                state,
                deadline.saturating_duration_since(Instant::now()),
                unchanged,
            );
        } else {
            drop(self.changed.wait_while(state, unchanged));
        }
    }
}

/// How long an account or worktree reservation waits for provider listings
/// already in flight on its paths, which end within the census timeout.
const PROBE_PATIENCE: Duration = Duration::from_secs(5);

/// Provider observations in flight. They run outside the control gate, so
/// each is admitted under it the way a launch is: refused while an account or
/// worktree reservation covers its process's homes or directory. A
/// reservation, installed under the writer, then waits for the ones on its
/// paths, which were all admitted before it.
#[derive(Default)]
pub(super) struct Probes {
    running: Mutex<BTreeMap<u64, Probe>>,
    next: std::sync::atomic::AtomicU64,
    finished: Condvar,
}

/// What an observation may touch: its process's directory and account homes.
#[derive(Clone)]
pub(super) struct Probe {
    pub working_directory: std::path::PathBuf,
    pub environment: BTreeMap<String, String>,
    pub unset: BTreeSet<String>,
}

pub(super) struct ProbeLease {
    probes: Arc<Probes>,
    id: u64,
}

impl Drop for ProbeLease {
    fn drop(&mut self) {
        self.probes
            .running
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.id);
        self.probes.finished.notify_all();
    }
}

impl Probes {
    pub(super) fn admit(self: &Arc<Self>, probe: Probe) -> ProbeLease {
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.running
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, probe);
        ProbeLease {
            probes: Arc::clone(self),
            id,
        }
    }

    /// The observations running now.
    pub(super) fn running(&self) -> Vec<(u64, Probe)> {
        self.running
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(id, probe)| (*id, probe.clone()))
            .collect()
    }

    /// Waits up to `PROBE_PATIENCE` for the observations `ids` to end, and
    /// returns those that have not.
    pub(super) fn wait_for(&self, ids: &BTreeSet<u64>) -> Vec<Probe> {
        self.wait_within(ids, PROBE_PATIENCE)
    }

    fn wait_within(&self, ids: &BTreeSet<u64>, patience: Duration) -> Vec<Probe> {
        if ids.is_empty() {
            return Vec::new();
        }
        let running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        let (running, _) = self
            .finished
            .wait_timeout_while(running, patience, |running| {
                ids.iter().any(|id| running.contains_key(id))
            })
            .unwrap_or_else(|p| p.into_inner());
        ids.iter()
            .filter_map(|id| running.get(id).cloned())
            .collect()
    }
}

/// Admits an observation of `process`, as a launch into its directory and
/// homes would be, unless a reservation covers them. The caller holds the
/// control gate, which orders this against every reservation's install.
fn admit(host: &SharedHost, probes: &Arc<Probes>, process: &AgentProcess) -> Option<ProbeLease> {
    let launch = &process.launch;
    let unset = crate::account::launch_credential_overrides(launch);
    super::account_lifecycle::ensure_launch(
        host,
        &launch.working_directory,
        &launch.environment,
        &unset,
        false,
    )
    .ok()?;
    Some(probes.admit(Probe {
        working_directory: launch.working_directory.clone(),
        environment: launch.environment.clone(),
        unset,
    }))
}

#[derive(Clone)]
struct Candidate {
    id: TerminalId,
    handle: TerminalHandle,
    process: AgentProcess,
    proof: HostSessionProof,
}

impl Candidate {
    fn matches(&self, other: &Self) -> bool {
        self.id == other.id
            && self.proof == other.proof
            && self.handle.same_worker(&other.handle)
            && self.process == other.process
    }
}

struct Entry {
    candidate: Candidate,
    due: Instant,
    failures: u32,
}

#[derive(Default)]
struct Schedule {
    entries: BTreeMap<TerminalId, Entry>,
    // Separate from candidates: an exiting/replaced process cannot free a slot
    // until its old observation has finished, or admit duplicate work for its ID.
    running: BTreeSet<TerminalId>,
}

impl Schedule {
    fn reconcile(&mut self, candidates: Vec<Candidate>, now: Instant) {
        let mut retained = BTreeSet::new();
        for candidate in candidates {
            retained.insert(candidate.id);
            let entry = self.entries.entry(candidate.id).or_insert_with(|| Entry {
                candidate: candidate.clone(),
                due: now,
                failures: 0,
            });
            if !entry.candidate.matches(&candidate) {
                *entry = Entry {
                    candidate,
                    due: now,
                    failures: 0,
                };
            }
        }
        self.entries.retain(|id, _| retained.contains(id));
    }

    fn next(&mut self, now: Instant) -> Option<Candidate> {
        if self.running.len() >= WORKERS {
            return None;
        }
        // Oldest deadline first, so slow or failing accounts cannot starve
        // terminals later in the ID map. No backlog is admitted to the workers.
        let entry = self
            .entries
            .values()
            .filter(|entry| entry.due <= now && !self.running.contains(&entry.candidate.id))
            .min_by_key(|entry| (entry.due, entry.candidate.id))?;
        let candidate = entry.candidate.clone();
        self.running.insert(candidate.id);
        Some(candidate)
    }

    fn complete(&mut self, candidate: &Candidate, outcome: Outcome, now: Instant) {
        self.running.remove(&candidate.id);
        if let Some(entry) = self.entries.get_mut(&candidate.id)
            && entry.candidate.matches(candidate)
        {
            let delay = match outcome {
                Outcome::Observed => {
                    entry.failures = 0;
                    INTERVAL
                }
                Outcome::Failed => {
                    entry.failures = entry.failures.saturating_add(1);
                    (INTERVAL * (1 << entry.failures.min(4))).min(MAX_BACKOFF)
                }
                Outcome::Busy => Duration::from_millis(500),
                Outcome::Deferred => INTERVAL,
            };
            entry.due = now + delay;
        }
    }

    fn deadline(&self) -> Option<Instant> {
        if self.running.len() >= WORKERS {
            return None;
        }
        self.entries
            .values()
            .filter(|entry| !self.running.contains(&entry.candidate.id))
            .map(|entry| entry.due)
            .min()
    }
}

pub(super) struct Monitor {
    wake: Arc<Wake>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    pub(super) fn start(host: &SharedHost) -> io::Result<Self> {
        let wake = Arc::clone(host.agent_activity_wake());
        let (jobs, received) = crossbeam_channel::bounded::<Candidate>(WORKERS);
        let (completed, results) = crossbeam_channel::unbounded();
        let mut workers = Vec::new();
        for index in 0..WORKERS {
            let host = Arc::downgrade(host);
            let received = received.clone();
            let completed = completed.clone();
            let wake = Arc::clone(&wake);
            match thread::Builder::new()
                .name(format!("cagentsd-activity-{index}"))
                .spawn(move || {
                    work(received, completed, &wake, |candidate| {
                        observe(&host, candidate)
                    });
                }) {
                Ok(worker) => workers.push(worker),
                Err(error) => {
                    drop(jobs);
                    for worker in workers {
                        let _ = worker.join();
                    }
                    return Err(error);
                }
            }
        }
        let host = Arc::downgrade(host);
        let coordinator_wake = Arc::clone(&wake);
        let thread = thread::Builder::new()
            .name("cagentsd-activity".into())
            .spawn(move || {
                coordinate(host, &coordinator_wake, &jobs, &results, candidates);
                drop(jobs);
                for worker in workers {
                    let _ = worker.join();
                }
            })?;
        Ok(Self {
            wake,
            thread: Some(thread),
        })
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.wake.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn work(
    received: crossbeam_channel::Receiver<Candidate>,
    completed: crossbeam_channel::Sender<(Candidate, Outcome)>,
    wake: &Wake,
    mut observe: impl FnMut(&Candidate) -> Outcome,
) {
    for candidate in received {
        let outcome = if wake.generation().is_some() {
            super::service::attempt("agent activity observation", || Ok(observe(&candidate)))
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "agent activity observation failed");
                    Outcome::Failed
                })
        } else {
            Outcome::Failed
        };
        if completed.send((candidate, outcome)).is_err() {
            break;
        }
        wake.completed();
    }
}

fn candidates(host: &SharedHost) -> Option<(Vec<Candidate>, bool)> {
    if host.shutting_down() {
        return None;
    }
    let gate = Arc::clone(host.control_gate());
    let proof = host.proof();
    let waiting = host.services().notifications().map(|notifications| {
        (
            notifications,
            proof.boot_id.clone(),
            host.presentation().terminal_ids(),
        )
    });
    // Session notices outside the snapshot require a SQLite lookup. Keep it
    // outside the host lock and control gate, and preserve watches on errors.
    let waiting = waiting
        .map(|(notifications, boot, sessions)| {
            notifications
                .terminal_waits(&boot, &sessions)
                .map(|waiting| (boot, sessions, waiting))
        })
        .transpose();
    let retry_waits = waiting.is_err();
    let waiting = waiting.unwrap_or_else(|error| {
        tracing::debug!(%error, "could not read terminal waiting notices");
        None
    });
    let _control = gate.shared();
    if host.shutting_down() {
        return None;
    }
    let notifications = host.services().notifications();
    let candidates = host.presentation().with_workers(|workers| {
        workers
            .iter()
            .filter_map(|(&id, worker)| {
                if let Some(notifications) = notifications.as_ref()
                    && !worker.notification_closed
                {
                    if let Some(exited) = worker.handle.exited_waiting_agent() {
                        // Read from the worker still registered for this exact
                        // proof. Another foreground provider may already exist.
                        notifications.clear_terminal_waiting(id, &proof.boot_id, exited);
                    }
                    if let Some((boot, sessions, waiting)) = &waiting
                        && boot == &proof.boot_id
                        && sessions.binary_search(&id).is_ok()
                    {
                        worker.handle.watch_waiting_agent(waiting.get(&id).copied());
                    }
                }
                if worker.handle.is_completed() {
                    return None;
                }
                let process = worker.handle.cached_agent_process()?;
                matches!(process.provider, Provider::Claude | Provider::Codex).then(|| Candidate {
                    id,
                    process,
                    handle: worker.handle.clone(),
                    proof: proof.clone(),
                })
            })
            .collect()
    });
    Some((candidates, retry_waits))
}

fn coordinate(
    host: Weak<HostLock>,
    coordinator_wake: &Wake,
    jobs: &crossbeam_channel::Sender<Candidate>,
    results: &crossbeam_channel::Receiver<(Candidate, Outcome)>,
    mut candidates: impl FnMut(&SharedHost) -> Option<(Vec<Candidate>, bool)>,
) {
    let mut schedule = Schedule::default();
    let mut process_generation = None;
    let mut wait_retry = None;
    while let Some(generation) = coordinator_wake.generation() {
        let Some(host) = host.upgrade() else {
            break;
        };
        let observed_generation = coordinator_wake.process_generation();
        if process_generation != Some(observed_generation)
            || wait_retry.is_some_and(|due| Instant::now() >= due)
        {
            match super::service::attempt("activity reconciliation", || {
                let Some((candidates, retry_waits)) = candidates(&host) else {
                    return Ok(None);
                };
                schedule.reconcile(candidates, Instant::now());
                Ok(Some(retry_waits))
            }) {
                Ok(None) => break,
                Ok(Some(retry_waits)) => {
                    wait_retry = retry_waits.then(|| Instant::now() + INTERVAL);
                    process_generation = Some(observed_generation);
                }
                Err(error) => {
                    tracing::warn!(%error, "agent activity reconciliation is temporarily unavailable");
                    drop(host);
                    coordinator_wake.wait(generation, Some(Instant::now() + INTERVAL));
                    continue;
                }
            }
        }
        for (candidate, outcome) in results.try_iter() {
            schedule.complete(&candidate, outcome, Instant::now());
        }
        while let Some(candidate) = schedule.next(Instant::now()) {
            if jobs.send(candidate).is_err() {
                break;
            }
        }
        drop(host);
        let deadline = schedule.deadline().into_iter().chain(wait_retry).min();
        coordinator_wake.wait(generation, deadline);
    }
}

fn observe(host: &Weak<HostLock>, candidate: &Candidate) -> Outcome {
    let Some(host) = host.upgrade() else {
        return Outcome::Failed;
    };
    let gate = Arc::clone(host.control_gate());
    let observer = Arc::clone(host.agent_observer());
    let probes = Arc::clone(host.agent_probes());
    let current = || {
        !host.shutting_down()
            && host.proof() == &candidate.proof
            && host
                .presentation()
                .has_same_worker(candidate.id, &candidate.handle)
            && candidate.handle.cached_agent_process().as_ref() == Some(&candidate.process)
    };
    // Provider I/O can take seconds, so it runs outside the control gate and
    // shutdown or an upgrade never waits for it. It is admitted under the
    // gate like a launch into the same homes and directory, and its effects
    // apply under it only while the observed process is still current.
    // HostState is never held during provider I/O or while waiting on the PTY
    // owner.
    let observation = {
        let lease = {
            let _control = gate.shared();
            if !current() {
                return Outcome::Failed;
            }
            // An account or worktree operation holds the paths; look again
            // once it is likely done, without counting this as a failure.
            let Some(lease) = admit(&host, &probes, &candidate.process) else {
                return Outcome::Deferred;
            };
            lease
        };
        let observation = observer.try_observe(&candidate.process);
        // Released as soon as the listing ends, so a reservation waiting for
        // it is not also held up while its effects apply.
        drop(lease);
        observation
    };
    let _control = gate.shared();
    if !current() {
        return Outcome::Failed;
    }
    let (observation, outcome) = match observation {
        Ok(observation) => (observation, Outcome::Observed),
        Err(crate::agent::observe::ObserveError::Busy) => return Outcome::Busy,
        Err(crate::agent::observe::ObserveError::Unavailable) => {
            (Default::default(), Outcome::Failed)
        }
    };
    use crate::agent::observe::AttentionClear;
    let predecessors = if observation.clear_attention == Some(AttentionClear::TurnStarted) {
        super::agent_execution::registry(&host)
            .and_then(|registry| {
                registry
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .notice_predecessors(candidate.id)
            })
            .unwrap_or_default()
    } else {
        BTreeSet::new()
    };
    if (observation.attention.is_some() || observation.clear_attention.is_some())
        && let Some(notifications) = host.services().notifications()
    {
        host.presentation().with_workers(|workers| {
            let Some(worker) = workers.get(&candidate.id) else {
                return;
            };
            if host.shutting_down()
                || worker.notification_closed
                || host.proof() != &candidate.proof
                || !worker.handle.same_worker(&candidate.handle)
                || candidate.handle.cached_agent_process().as_ref() != Some(&candidate.process)
            {
                return;
            }
            match observation.clear_attention {
                Some(AttentionClear::TurnStarted) => {
                    notifications.session_started_turn(candidate.id, predecessors)
                }
                Some(AttentionClear::RequestResolved) => notifications.clear_terminal_waiting(
                    candidate.id,
                    &candidate.proof.boot_id,
                    candidate.process.identity(),
                ),
                None => {}
            }
            if let Some(evidence) = observation.attention {
                let mut event = crate::notifications::Event::session(
                    candidate.id,
                    candidate.process.provider,
                    candidate.process.launch.working_directory.clone(),
                    evidence,
                );
                let title = observation
                    .title
                    .as_deref()
                    .or(worker.conversation_title.as_deref());
                if let Some(title) = title {
                    event.content = Some(crate::notifications::Content {
                        conversation: crate::notifications::presentation::title(title),
                        preview: String::new(),
                        request: None,
                    });
                }
                if event.evidence.kind == crate::notifications::Kind::Waiting {
                    notifications.record_terminal_wait(
                        event,
                        &candidate.proof.boot_id,
                        candidate.process.identity(),
                    );
                } else {
                    notifications.record(event);
                }
            }
        });
    }
    let activity = candidate.handle.apply_agent_activity(
        candidate.process.clone(),
        observation.activity,
        observation.title,
    );
    if let Some(activity) = activity
        && let Some(record) = host.services().unfinished()
    {
        record.terminal(candidate.id, activity.state);
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        BootId, HostIncarnation, HostSessionId, LaunchRecipe, TerminalContinuity, TerminalSession,
    };

    fn candidate() -> Candidate {
        let launch = LaunchRecipe {
            unset_environment: Default::default(),
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), "read line".into()],
            working_directory: "/".into(),
            environment: BTreeMap::new(),
        };
        let id = TerminalId::new();
        let handle = TerminalHandle::spawn(
            TerminalSession {
                id,
                recovery_origin: None,
                predecessor: None,
                owned_codex_listener: None,
                launch: launch.clone(),
                transcript_path: None,
                resume_hint: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe: launch.clone(),
                    last_exit: None,
                },
            },
            Default::default(),
            |_| {},
        )
        .unwrap();
        Candidate {
            id,
            handle,
            process: AgentProcess {
                pid: 123,
                start: 456,
                provider: Provider::Claude,
                launch: launch.clone(),
                recovery: launch,
            },
            proof: HostSessionProof {
                boot_id: BootId::new("activity-test"),
                host_session_id: HostSessionId::new("activity-test"),
                host_incarnation: HostIncarnation::new("activity-test"),
            },
        }
    }

    #[test]
    fn activity_worker_reports_panics_and_observes_the_next_job() {
        let candidate = candidate();
        let host = crate::host::service::test_host();
        let wake = Arc::new(Wake::default());
        let (jobs, received) = crossbeam_channel::bounded(1);
        let (completed, results) = crossbeam_channel::unbounded();
        let worker_wake = wake.clone();
        let thread = std::thread::spawn(move || {
            let mut calls = 0;
            work(received, completed, &worker_wake, |_| {
                calls += 1;
                let _guard = host.lock().unwrap();
                if calls == 1 {
                    let _reentrant = host.lock().unwrap();
                    unreachable!();
                }
                Outcome::Observed
            });
        });
        let now = Instant::now();
        let mut schedule = Schedule::default();
        schedule.reconcile(vec![candidate.clone()], now);
        jobs.send(schedule.next(now).unwrap()).unwrap();
        let (failed, outcome) = results.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(outcome, Outcome::Failed));
        schedule.complete(&failed, outcome, now);
        assert!(schedule.next(now + INTERVAL).is_none());
        jobs.send(schedule.next(now + INTERVAL * 2).unwrap())
            .unwrap();
        let (observed, outcome) = results.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(outcome, Outcome::Observed));
        schedule.complete(&observed, outcome, now);
        drop(jobs);
        thread.join().unwrap();
        let _ = candidate.handle.shutdown();
    }

    #[test]
    fn activity_coordinator_retries_incomplete_reconciliation_without_a_new_process_event() {
        let candidate = candidate();
        let host = crate::host::service::test_host();
        let weak_host = Arc::downgrade(&host);
        let wake = Arc::new(Wake::default());
        let (jobs, received) = crossbeam_channel::bounded(1);
        let (_completed, results) = crossbeam_channel::unbounded();
        let coordinator_wake = wake.clone();
        let returned = candidate.clone();
        let thread = std::thread::spawn(move || {
            let mut calls = 0;
            coordinate(weak_host, &coordinator_wake, &jobs, &results, |host| {
                calls += 1;
                let _guard = host.lock().unwrap();
                if calls == 1 {
                    let _reentrant = host.lock().unwrap();
                    unreachable!();
                }
                if calls == 2 {
                    return Some((Vec::new(), true));
                }
                Some((vec![returned.clone()], false))
            });
            calls
        });
        let dispatched = received.recv_timeout(Duration::from_secs(8));
        wake.stop();
        assert_eq!(thread.join().unwrap(), 3);
        assert_eq!(dispatched.unwrap().id, candidate.id);
        let _ = candidate.handle.shutdown();
    }

    #[test]
    fn scheduling_is_bounded_fair_and_failed_accounts_back_off() {
        let first = candidate();
        let mut second = first.clone();
        second.id = TerminalId::new();
        let mut third = first.clone();
        third.id = TerminalId::new();
        let now = Instant::now();
        let mut schedule = Schedule::default();
        schedule.reconcile(vec![first.clone(), second, third], now);
        let a = schedule.next(now).unwrap();
        let b = schedule.next(now).unwrap();
        assert_ne!(a.id, b.id);
        assert!(schedule.next(now).is_none());
        assert!(
            schedule.deadline().is_none(),
            "full workers park until completion"
        );
        schedule.complete(&a, Outcome::Failed, now);
        let c = schedule.next(now).unwrap();
        assert_ne!(c.id, a.id);
        assert_ne!(c.id, b.id);
        schedule.complete(&b, Outcome::Observed, now);
        schedule.complete(&c, Outcome::Observed, now);
        assert!(schedule.next(now).is_none());
        assert_eq!(schedule.deadline(), Some(now + INTERVAL));
        let next = schedule.next(now + INTERVAL).unwrap();
        assert_ne!(
            next.id, a.id,
            "failed account waits longer than healthy accounts"
        );
        for _ in 0..10 {
            schedule.complete(&a, Outcome::Failed, now);
        }
        assert_eq!(schedule.entries[&a.id].due, now + MAX_BACKOFF);
        let _ = first.handle.shutdown();
    }

    #[test]
    fn replacement_waits_for_old_job_but_does_not_inherit_its_backoff() {
        let first = candidate();
        let mut schedule = Schedule::default();
        let now = Instant::now();
        schedule.reconcile(vec![first.clone()], now);
        let old = schedule.next(now).unwrap();
        let mut replacement = first.clone();
        replacement.process.start += 1;
        schedule.reconcile(vec![replacement.clone()], now);
        assert!(
            schedule.next(now).is_none(),
            "only one in-flight probe per terminal"
        );
        schedule.complete(&old, Outcome::Failed, now);
        let new = schedule.next(now).unwrap();
        assert_eq!(new.process.start, replacement.process.start);
        schedule.reconcile(Vec::new(), now);
        schedule.complete(&new, Outcome::Failed, now);
        assert!(schedule.deadline().is_none(), "no agents means no timer");
        assert!(schedule.next(now).is_none());
        let _ = first.handle.shutdown();
    }

    fn probe(directory: &str) -> Probe {
        Probe {
            working_directory: directory.into(),
            environment: BTreeMap::new(),
            unset: BTreeSet::new(),
        }
    }

    #[test]
    fn waiting_for_observations_returns_only_those_that_outlast_it() {
        let probes = Arc::new(Probes::default());
        assert!(
            probes
                .wait_within(&BTreeSet::new(), Duration::ZERO)
                .is_empty()
        );

        // Released while the wait runs: generous patience, so load cannot
        // turn the release into a timeout.
        let brief = probes.admit(probe("/brief"));
        let (waiting, started) = crossbeam_channel::bounded(1);
        let releaser = thread::spawn(move || {
            started.recv().unwrap();
            thread::sleep(Duration::from_millis(20));
            drop(brief);
        });
        let ids = probes.running().into_iter().map(|(id, _)| id).collect();
        waiting.send(()).unwrap();
        assert!(probes.wait_within(&ids, Duration::from_secs(60)).is_empty());
        releaser.join().unwrap();

        // One not asked about is neither waited for nor returned.
        let stuck = probes.admit(probe("/stuck"));
        let ids: BTreeSet<_> = probes.running().into_iter().map(|(id, _)| id).collect();
        let unrelated = probes.admit(probe("/unrelated"));
        let remaining = probes.wait_within(&ids, Duration::from_millis(10));
        assert_eq!(remaining.len(), 1);
        assert_eq!(
            remaining[0].working_directory,
            std::path::Path::new("/stuck")
        );
        drop(stuck);
        assert!(probes.wait_within(&ids, Duration::ZERO).is_empty());
        drop(unrelated);
        assert!(probes.running().is_empty());
    }

    #[test]
    fn an_observation_is_admitted_only_outside_reserved_homes_and_holds_a_lease() {
        use crate::account::{Account, home::Homes, registry::Store};

        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("claude-home");
        std::fs::create_dir(&home).unwrap();
        let candidate = candidate();
        let mut process = candidate.process.clone();
        process.launch.working_directory = root.path().into();
        process.launch.environment = BTreeMap::from([
            ("HOME".into(), root.path().to_str().unwrap().into()),
            ("CLAUDE_CONFIG_DIR".into(), home.to_str().unwrap().into()),
        ]);
        let host = super::super::account_lifecycle::tests::host();
        let probes = Arc::clone(host.agent_probes());

        let lease = admit(&host, &probes, &process).expect("no reservation");
        assert_eq!(probes.running().len(), 1);
        drop(lease);
        assert!(probes.running().is_empty());

        let reservation = super::super::account_lifecycle::Reservation::test_install(
            &host,
            &[Account::linked(
                Provider::Claude,
                uuid::Uuid::new_v4(),
                home.clone(),
            )],
            Store::at(root.path().join("registry")),
            &Homes::at(root.path().join("homes")),
        )
        .unwrap();
        assert!(admit(&host, &probes, &process).is_none());
        assert!(probes.running().is_empty());
        drop(reservation);
        assert!(admit(&host, &probes, &process).is_some());
        let _ = candidate.handle.shutdown();
    }

    #[test]
    fn wake_retains_changes_before_wait_and_stop_cancels_indefinite_wait() {
        let wake = Arc::new(Wake::default());
        let generation = wake.generation().unwrap();
        wake.notify();
        let process_generation = wake.process_generation();
        wake.completed();
        assert_eq!(
            wake.process_generation(),
            process_generation,
            "completed probes do not trigger a scan of every terminal"
        );
        // A lost edge here would block forever: wait must inspect generation.
        wake.wait(generation, None);
        let waiting = Arc::clone(&wake);
        let generation = wake.generation().unwrap();
        let waiter = thread::spawn(move || waiting.wait(generation, None));
        wake.stop();
        waiter.join().unwrap();
        assert!(wake.generation().is_none());
    }

    #[test]
    fn activity_candidates_and_observe_do_not_block_on_host_mutex() {
        let host = super::super::account_lifecycle::tests::host();
        let client = 1;
        host.lock().unwrap().register_client(client);
        let candidate = candidate();
        let weak = Arc::downgrade(&host);

        // Hold HostMutex<HostState> across candidate scanning, observation, and
        // peer delivery queue lookup: none of these paths may serialize on it.
        let _host_guard = host.lock().unwrap();
        let (found, retry_waits) = candidates(&host).expect("host is open");
        assert!(found.is_empty());
        assert!(!retry_waits);
        assert!(matches!(observe(&weak, &candidate), Outcome::Failed));
        assert_eq!(host.watchers().deliveries_for(&[client]).len(), 1);
        drop(_host_guard);

        let _ = candidate.handle.shutdown();
    }
}
