//! Lock-independent coordination state for agent execution gates, reopened-run
//! receipts, and console run acknowledgements.
//!
//! # Lock order
//!
//! [`ExecutionCoordination`] sits strictly below [`super::HostLock`]'s
//! `HostMutex<HostState>` as a leaf lock: its holders perform only bounded
//! in-memory map/queue updates and never acquire `HostMutex<HostState>`,
//! a registry mutex, or any SQLite connection. Callers outside `HostMutex`
//! therefore never serialize on terminal redraws, chat traffic, or client
//! requests just to coordinate agent execution, while cleanup paths inside
//! `HostState` can still clear terminal entries atomically.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex, PoisonError, Weak},
    time::{Duration, Instant},
};

use crate::model::{AgentId, RunId, TerminalId};

use super::super::agent_execution::Undelivered;

/// How long, in milliseconds, a run the daemon goes on with waits after each
/// attempt to open its conversation again that failed. One more failure ends
/// the run.
#[cfg(not(test))]
const REOPENING_WAITS: [u64; 4] = [15_000, 30_000, 60_000, 120_000];
#[cfg(test)]
const REOPENING_WAITS: [u64; 4] = [20; 4];

/// How long, in milliseconds, after one run that was cut off the next goes on.
/// Starts slower right after a restart so a computer that has just booted
/// doesn't open every conversation at once and a run that takes the computer
/// down again is isolated with few others, then speeds up so a long list of
/// cut-off conversations still catches up quickly.
#[cfg(not(test))]
const CUT_RUN_GAPS: [u64; 3] = [2_000, 1_000, 500];
#[cfg(test)]
const CUT_RUN_GAPS: [u64; 3] = [20, 10, 5];

/// How many cut-off runs go on at each step of [`CUT_RUN_GAPS`] before
/// stepping down to the next shorter gap.
const CUT_RUN_SLOW_COUNT: u32 = 3;
const CUT_RUN_MEDIUM_COUNT: u32 = 10;

/// Quiet period past `next_cut_run` before a later cut-off run starts a fresh
/// recovery wave from the slowest gap again, in milliseconds.
#[cfg(not(test))]
const CUT_RUN_WAVE_RESET_MS: u64 = 60_000;
#[cfg(test)]
const CUT_RUN_WAVE_RESET_MS: u64 = 200;

fn cut_run_gap(started_in_wave: u32) -> u64 {
    if started_in_wave < CUT_RUN_SLOW_COUNT {
        CUT_RUN_GAPS[0]
    } else if started_in_wave < CUT_RUN_MEDIUM_COUNT {
        CUT_RUN_GAPS[1]
    } else {
        CUT_RUN_GAPS[2]
    }
}

/// A run whose conversation could not be opened again yet.
struct Reopening {
    run: RunId,
    failures: usize,
    /// When it is tried again, in milliseconds since the epoch.
    due: u64,
}

/// How long a run that ended has had subagents at work. A computer's sleep
/// doesn't count, as nothing works then.
struct LeftAtWork {
    since: Instant,
    /// Since when each only waits on background work of its own.
    waiting: Option<Instant>,
    seen: Instant,
    /// The names of those asked to stop.
    stopped: Option<String>,
    /// Since when neither they nor their agent have worked.
    quiet: Option<Instant>,
}

#[derive(Clone, Default)]
pub(in crate::host) struct ExecutionCoordination(Arc<Mutex<Inner>>);

#[derive(Default)]
struct Inner {
    /// Operations own their gates, including while waiting to acquire them.
    /// Weak entries let later lookups reclaim gates after every caller leaves.
    /// Each gate holds the run whose dispatcher released it to wait for the
    /// provider to become ready, before the prompt was submitted.
    gates: BTreeMap<AgentId, Weak<Mutex<Option<Undelivered>>>>,
    /// Serializes starting an agent's queued prompts, which may first reopen
    /// its conversation. Kept apart from `gates`: reopening adopts the
    /// successor under that gate.
    starts: BTreeMap<AgentId, Weak<Mutex<()>>>,
    /// When the next run that was cut off may go on, in milliseconds since the
    /// epoch, where one did.
    next_cut_run: u64,
    /// When the latest cut-off run went on, and the gap scheduled after it.
    last_cut_run: u64,
    last_cut_gap: u64,
    /// How many cut-off runs have gone on in the current recovery wave.
    cut_runs_in_wave: u32,
    /// The latest runs that went out once their agent's conversation was
    /// reopened for them, so a retry or a racing delivery still reports the
    /// reopening. Bounded, and lost with the daemon.
    reopened_runs: VecDeque<RunId>,
    /// The conversations being opened with what their automation is defined to
    /// run with, rather than with what their last process had.
    opening_as_defined: BTreeSet<String>,
    /// The run at the head of an agent's queue that waits to have its
    /// conversation opened again. Lost with the daemon: the next one starts
    /// over.
    reopenings: BTreeMap<AgentId, Reopening>,
    /// Last run output acknowledged by each live automation console.
    console_run_reads: BTreeMap<TerminalId, (RunId, u64)>,
    /// The runs whose chats their subagents keep open. Lost with the daemon,
    /// after which they have the whole time again.
    left_at_work: BTreeMap<RunId, LeftAtWork>,
}

/// Holds a conversation [`opened as defined`](ExecutionCoordination::open_as_defined).
pub(in crate::host) struct OpeningAsDefined(ExecutionCoordination, String);

impl Drop for OpeningAsDefined {
    fn drop(&mut self) {
        self.0
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .opening_as_defined
            .remove(&self.1);
    }
}

impl ExecutionCoordination {
    pub(in crate::host) fn agent_gate(&self, id: AgentId) -> Arc<Mutex<Option<Undelivered>>> {
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        shared_gate(&mut inner.gates, id)
    }

    pub(in crate::host) fn start_gate(&self, id: AgentId) -> Arc<Mutex<()>> {
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        shared_gate(&mut inner.starts, id)
    }

    pub(in crate::host) fn is_reopened_run(&self, id: RunId) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .reopened_runs
            .contains(&id)
    }

    pub(in crate::host) fn remember_reopened_run(&self, id: RunId, capacity: usize) {
        if capacity == 0 {
            return;
        }
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.reopened_runs.len() == capacity {
            inner.reopened_runs.pop_front();
        }
        inner.reopened_runs.push_back(id);
    }

    /// Has the provider's `conversation` open without anything that was set in
    /// its last process, until what this returns is dropped.
    pub(in crate::host) fn open_as_defined(&self, conversation: String) -> OpeningAsDefined {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .opening_as_defined
            .insert(conversation.clone());
        OpeningAsDefined(self.clone(), conversation)
    }

    pub(in crate::host) fn opens_as_defined(&self, conversation: Option<&str>) -> bool {
        conversation.is_some_and(|conversation| {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .opening_as_defined
                .contains(conversation)
        })
    }

    /// Whether opening the conversation of `agent` for `run` failed so
    /// recently that it is not tried again yet.
    pub(in crate::host) fn reopening_waits(&self, agent: AgentId, run: RunId, now: u64) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .reopenings
            .get(&agent)
            .is_some_and(|reopening| reopening.run == run && reopening.due > now)
    }

    /// Records that opening the conversation of `agent` for `run` failed.
    /// Whether it is to be tried again.
    pub(in crate::host) fn reopening_failed(&self, agent: AgentId, run: RunId, now: u64) -> bool {
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let failures = inner
            .reopenings
            .remove(&agent)
            .filter(|reopening| reopening.run == run)
            .map_or(0, |reopening| reopening.failures);
        let Some(wait) = REOPENING_WAITS.get(failures) else {
            return false;
        };
        inner.reopenings.insert(
            agent,
            Reopening {
                run,
                failures: failures + 1,
                due: now.saturating_add(*wait),
            },
        );
        true
    }

    /// Whether a run that was cut off waits because another has only just gone
    /// on.
    pub(in crate::host) fn cut_run_waits(&self, now: u64) -> bool {
        let inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // A clock that was set back must not keep it waiting.
        inner
            .next_cut_run
            .checked_sub(now)
            .is_some_and(|left| (1..=inner.last_cut_gap).contains(&left))
    }

    /// A run that was cut off goes on `now`.
    pub(in crate::host) fn cut_run_goes_on(&self, now: u64) {
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let new_wave = inner.next_cut_run == 0
            || now < inner.last_cut_run
            || now.saturating_sub(inner.next_cut_run) >= CUT_RUN_WAVE_RESET_MS;
        let started = if new_wave { 0 } else { inner.cut_runs_in_wave };
        let gap = cut_run_gap(started);
        inner.cut_runs_in_wave = started.saturating_add(1);
        inner.last_cut_run = now;
        inner.last_cut_gap = gap;
        inner.next_cut_run = now.saturating_add(gap);
    }

    /// The conversation of `agent` is open again, or need not be.
    pub(in crate::host) fn reopening_ended(&self, agent: AgentId) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .reopenings
            .remove(&agent);
    }

    /// When the first conversation that could not be opened is tried again, or
    /// the next run that was cut off goes on, leaving out what was already due
    /// at `since`: that was tried then, or its run is gone.
    pub(in crate::host) fn next_reopening(&self, since: u64) -> Option<u64> {
        let inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        inner
            .reopenings
            .values()
            .map(|reopening| reopening.due)
            .chain([inner.next_cut_run])
            .filter(|due| *due > since)
            .min()
    }

    pub(in crate::host) fn console_run_read(
        &self,
        terminal_id: TerminalId,
    ) -> Option<(RunId, u64)> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .console_run_reads
            .get(&terminal_id)
            .copied()
    }

    pub(in crate::host) fn set_console_run_read(&self, terminal_id: TerminalId, run: (RunId, u64)) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .console_run_reads
            .insert(terminal_id, run);
    }

    pub(in crate::host) fn remove_console_run_read(&self, terminal_id: TerminalId) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .console_run_reads
            .remove(&terminal_id);
    }

    /// Records that subagents of `run`, which ended, are still there, all
    /// only `waiting` on background work of their own or not. How long that
    /// has been so, and for how long all have only waited.
    pub(in crate::host) fn left_at_work(
        &self,
        run: RunId,
        waiting: bool,
        now: Instant,
    ) -> (Duration, Option<Duration>) {
        /// They are looked at every minute; a run that isn't is let go of.
        const FORGOTTEN: Duration = Duration::from_secs(60 * 60);
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        inner
            .left_at_work
            .retain(|id, left| *id == run || now.duration_since(left.seen) < FORGOTTEN);
        let left = inner.left_at_work.entry(run).or_insert(LeftAtWork {
            since: now,
            waiting: None,
            seen: now,
            stopped: None,
            quiet: None,
        });
        left.seen = now;
        left.quiet = None;
        left.waiting = waiting.then(|| left.waiting.unwrap_or(now));
        (
            now.duration_since(left.since),
            left.waiting.map(|since| now.duration_since(since)),
        )
    }

    /// Has `run`'s chat stay open for the last report of subagents that may have
    /// ended before anything saw them outlive the run's turn, unless they were
    /// seen.
    pub(in crate::host) fn expect_last_report(&self, run: RunId, now: Instant) {
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        inner.left_at_work.entry(run).or_insert(LeftAtWork {
            since: now,
            waiting: None,
            seen: now,
            stopped: None,
            quiet: None,
        });
    }

    /// Records that `run`'s agent has a turn again, perhaps to read what its
    /// subagents reported. How long ago they were first seen, or `None` if none
    /// outlived the run's turn.
    pub(in crate::host) fn turn_after_work(&self, run: RunId, now: Instant) -> Option<Duration> {
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let left = inner.left_at_work.get_mut(&run)?;
        left.seen = now;
        left.quiet = None;
        Some(now.duration_since(left.since))
    }

    /// For how long both `run`'s subagents and its agent have been done.
    /// `None` if no subagent outlived the run's turn, or they were stopped and
    /// have nothing to report.
    pub(in crate::host) fn quiet_after_work(&self, run: RunId, now: Instant) -> Option<Duration> {
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let left = inner.left_at_work.get_mut(&run)?;
        if left.stopped.is_some() {
            return None;
        }
        left.seen = now;
        Some(now.duration_since(*left.quiet.get_or_insert(now)))
    }

    /// Remembers the names of the subagents of `run` that were asked to stop.
    pub(in crate::host) fn stopped_at_work(&self, run: RunId, names: Option<String>) {
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(left) = inner.left_at_work.get_mut(&run) {
            left.stopped = left.stopped.take().or(names);
        }
    }

    /// Forgets the subagents of `run`, whose chat has closed. The names of
    /// those stopped for that.
    pub(in crate::host) fn none_left_at_work(&self, run: RunId) -> Option<String> {
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        inner.left_at_work.remove(&run)?.stopped
    }

    #[cfg(test)]
    pub(in crate::host) fn agent_gates_len(&self) -> usize {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .gates
            .len()
    }

    #[cfg(test)]
    pub(in crate::host) fn has_live_agent_gates(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .gates
            .values()
            .any(|gate| gate.upgrade().is_some())
    }

    #[cfg(test)]
    pub(in crate::host) fn contains_agent_gate(&self, id: &AgentId) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .gates
            .contains_key(id)
    }
}

fn shared_gate<T: Default>(
    gates: &mut BTreeMap<AgentId, Weak<Mutex<T>>>,
    id: AgentId,
) -> Arc<Mutex<T>> {
    // A holder or waiter keeps its Arc alive, so pruning cannot split an
    // active agent's serialization. Failed and repeated closes need no
    // special cleanup, and unused entries survive only until the next lookup.
    gates.retain(|_, gate| gate.strong_count() > 0);
    if let Some(gate) = gates.get(&id).and_then(Weak::upgrade) {
        return gate;
    }
    let gate = Arc::new(Mutex::new(T::default()));
    gates.insert(id, Arc::downgrade(&gate));
    gate
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        thread,
        time::{Duration, Instant},
    };

    use crate::{
        host::state::{HostLock, HostState},
        model::{AgentId, HostIncarnation, HostSessionId, HostSessionProof, RunId, TerminalId},
    };

    #[test]
    fn independent_subsystems_do_not_serialize_on_host_mutex() {
        let host = Arc::new(HostLock::new(HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("session-1"),
            boot_id: "boot-1".into(),
            host_incarnation: HostIncarnation::new("incarnation-1"),
        })));
        let _held_host_mutex = host.lock().unwrap();

        let worker_host = Arc::clone(&host);
        let agent = AgentId::new();
        let run = RunId::new();
        let terminal = TerminalId::new();

        thread::spawn(move || {
            let _gate = worker_host.execution().agent_gate(agent);
            let _start = worker_host.execution().start_gate(agent);
            worker_host.execution().remember_reopened_run(run, 4);
            assert!(worker_host.execution().is_reopened_run(run));
            worker_host
                .execution()
                .set_console_run_read(terminal, (run, 3));
            assert_eq!(
                worker_host.execution().console_run_read(terminal),
                Some((run, 3))
            );
            worker_host.execution().remove_console_run_read(terminal);
            assert_eq!(worker_host.execution().console_run_read(terminal), None);

            assert_eq!(worker_host.proof().host_session_id.as_str(), "session-1");
            assert_eq!(
                worker_host.proof_arc().host_incarnation.as_str(),
                "incarnation-1"
            );
            let _ = worker_host.rollouts();
            let _ = worker_host.device_stats();
            let before = worker_host.mail_posted().generations().mail;
            worker_host.mail_posted().notify();
            assert!(worker_host.mail_posted().generations().mail > before);
            worker_host
                .phone_watch()
                .report(7, "phone-fingerprint".into(), true);
            worker_host.phone_watch().forget(7);
        })
        .join()
        .expect("subsystems must not block while HostMutex<HostState> is held");
    }

    #[test]
    fn a_reopening_is_tried_a_few_times_for_one_run() {
        let coordination = super::ExecutionCoordination::default();
        let (agent, run) = (AgentId::new(), RunId::new());
        assert!(!coordination.reopening_waits(agent, run, 0));
        let mut now = 0;
        for wait in super::REOPENING_WAITS {
            assert!(coordination.reopening_failed(agent, run, now));
            assert!(coordination.reopening_waits(agent, run, now));
            assert!(!coordination.reopening_waits(agent, RunId::new(), now));
            assert_eq!(coordination.next_reopening(now), Some(now + wait));
            now += wait;
            assert!(!coordination.reopening_waits(agent, run, now));
            assert_eq!(coordination.next_reopening(now), None);
        }
        assert!(!coordination.reopening_failed(agent, run, now));
        assert!(coordination.reopening_failed(agent, run, now), "forgotten");
        assert!(coordination.reopening_failed(agent, RunId::new(), now));
        coordination.reopening_ended(agent);
        assert_eq!(coordination.next_reopening(0), None);
    }

    #[test]
    fn runs_that_were_cut_off_go_on_one_after_another() {
        let coordination = super::ExecutionCoordination::default();
        let slow = super::CUT_RUN_GAPS[0];
        let medium = super::CUT_RUN_GAPS[1];
        let fast = super::CUT_RUN_GAPS[2];
        let mut now = 1_000_000;
        assert!(!coordination.cut_run_waits(now));
        coordination.cut_run_goes_on(now);
        assert!(coordination.cut_run_waits(now));
        assert_eq!(coordination.next_reopening(now), Some(now + slow));
        assert!(!coordination.cut_run_waits(now + slow));
        assert_eq!(coordination.next_reopening(now + slow), None);
        // The clock was set back since.
        assert!(!coordination.cut_run_waits(1));

        // Walk an 80-run recovery wave: starts at `slow`, steps to `medium`,
        // then `fast`, catching up ~8.3x faster than a flat 5 s gap while
        // still keeping the first runs spaced out.
        let coordination = super::ExecutionCoordination::default();
        let start = 2_000_000;
        now = start;
        for index in 0..80u32 {
            assert!(!coordination.cut_run_waits(now), "run {index}");
            coordination.cut_run_goes_on(now);
            let expected = super::cut_run_gap(index);
            assert!(coordination.cut_run_waits(now));
            assert_eq!(coordination.next_reopening(now), Some(now + expected));
            if index + 1 < 80 {
                now += expected;
            }
        }
        let elapsed = now - start;
        assert_eq!(elapsed, 3 * slow + 7 * medium + 69 * fast);

        // After a quiet period, a new wave starts from the slowest gap again.
        let later = now + fast + super::CUT_RUN_WAVE_RESET_MS;
        coordination.cut_run_goes_on(later);
        assert_eq!(coordination.next_reopening(later), Some(later + slow));
    }

    #[test]
    fn reopened_runs_evicts_oldest_at_capacity() {
        let coordination = super::ExecutionCoordination::default();
        let first = RunId::new();
        let second = RunId::new();
        let third = RunId::new();
        coordination.remember_reopened_run(first, 2);
        coordination.remember_reopened_run(second, 2);
        assert!(coordination.is_reopened_run(first));
        assert!(coordination.is_reopened_run(second));
        coordination.remember_reopened_run(third, 2);
        assert!(!coordination.is_reopened_run(first));
        assert!(coordination.is_reopened_run(second));
        assert!(coordination.is_reopened_run(third));
    }

    #[test]
    fn a_subagent_that_works_again_has_not_only_waited() {
        let execution = super::ExecutionCoordination::default();
        let run = RunId::new();
        let start = Instant::now();
        let minutes = |minutes: u64| Duration::from_secs(minutes * 60);
        for (at, waiting, only_waited) in [
            (0, true, Some(0)),
            (50, true, Some(50)),
            (55, false, None),
            (70, true, Some(0)),
            (80, true, Some(10)),
        ] {
            assert_eq!(
                execution.left_at_work(run, waiting, start + minutes(at)),
                (minutes(at), only_waited.map(minutes))
            );
        }
        // Its agent may only now be told what they found.
        assert_eq!(
            execution.quiet_after_work(run, start + minutes(80)),
            Some(minutes(0))
        );
        assert_eq!(
            execution.quiet_after_work(run, start + minutes(81)),
            Some(minutes(1))
        );
        assert_eq!(
            execution.turn_after_work(run, start + minutes(85)),
            Some(minutes(85))
        );
        assert_eq!(
            execution.quiet_after_work(run, start + minutes(90)),
            Some(minutes(0))
        );
        execution.stopped_at_work(run, Some("“Server”".into()));
        assert_eq!(execution.quiet_after_work(run, start + minutes(91)), None);
        assert_eq!(
            execution.none_left_at_work(run).as_deref(),
            Some("“Server”")
        );
        assert_eq!(execution.none_left_at_work(run), None);
    }

    #[test]
    fn a_report_that_is_expected_is_waited_for_as_one_of_a_subagent_that_was_seen() {
        let execution = super::ExecutionCoordination::default();
        let run = RunId::new();
        let start = Instant::now();
        let second = Duration::from_secs(1);
        assert_eq!(execution.quiet_after_work(run, start), None);
        execution.expect_last_report(run, start);
        assert_eq!(execution.quiet_after_work(run, start), Some(Duration::ZERO));
        // Asked for again on every look, it doesn't start over.
        execution.expect_last_report(run, start + second);
        assert_eq!(
            execution.quiet_after_work(run, start + second),
            Some(second)
        );
    }

    /// The turn that reports may never end, so how long it is waited for counts
    /// from when its subagents were first seen, whatever else goes on.
    #[test]
    fn a_report_that_never_ends_is_waited_for_no_longer_than_its_subagents() {
        let execution = super::ExecutionCoordination::default();
        let run = RunId::new();
        let start = Instant::now();
        let minutes = |minutes: u64| Duration::from_secs(minutes * 60);
        assert_eq!(execution.turn_after_work(run, start), None);
        execution.expect_last_report(run, start);
        for at in (0..=360).step_by(40) {
            let now = start + minutes(at);
            assert_eq!(execution.turn_after_work(run, now), Some(minutes(at)));
            // Another run's subagents have those forgotten that nobody looks at.
            execution.left_at_work(RunId::new(), false, now + minutes(30));
        }
    }
}
