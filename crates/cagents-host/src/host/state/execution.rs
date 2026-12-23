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
};

use crate::model::{AgentId, RunId, TerminalId};

use super::super::agent_execution::Undelivered;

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
    /// The latest runs that went out once their agent's conversation was
    /// reopened for them, so a retry or a racing delivery still reports the
    /// reopening. Bounded, and lost with the daemon.
    reopened_runs: VecDeque<RunId>,
    /// Last run output acknowledged by each live automation console.
    console_run_reads: BTreeMap<TerminalId, (RunId, u64)>,
    /// Agents whose pane shows their conversation only until they have a
    /// console again. Lost with the daemon, which leaves the conversation
    /// there.
    panes_without_console: BTreeSet<AgentId>,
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

    pub(in crate::host) fn set_pane_lacks_console(&self, id: AgentId, lacks: bool) {
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if lacks {
            inner.panes_without_console.insert(id);
        } else {
            inner.panes_without_console.remove(&id);
        }
    }

    pub(in crate::host) fn pane_lacks_console(&self, id: AgentId) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .panes_without_console
            .contains(&id)
    }

    pub(in crate::host) fn remove_console_run_read(&self, terminal_id: TerminalId) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .console_run_reads
            .remove(&terminal_id);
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
    use std::{sync::Arc, thread};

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
            let before = worker_host.mail_posted().generation();
            worker_host.mail_posted().notify();
            assert!(worker_host.mail_posted().generation() > before);
            worker_host
                .phone_watch()
                .report(7, "phone-fingerprint".into(), true);
            worker_host.phone_watch().forget(7);
        })
        .join()
        .expect("subsystems must not block while HostMutex<HostState> is held");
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
}
