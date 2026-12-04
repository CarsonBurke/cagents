//! Pending observations from daemon-local native actors.

use super::{IdentityPublication, announce, now, persist_confirmed_identity};
use crate::{
    agent_execution::Update,
    host::{automations, service, state::SharedHost},
    model::{RunId, TerminalId},
};
use std::{
    collections::{BTreeMap, VecDeque, btree_map::Entry},
    sync::Arc,
    time::Duration,
};
use uuid::Uuid;

const RETRY: Duration = Duration::from_secs(1);

type Source = (TerminalId, Uuid);

struct Observation {
    run: RunId,
    update: Update,
    at: u64,
}

#[derive(Default)]
pub(in crate::host) struct Pending {
    queues: BTreeMap<Source, VecDeque<Arc<Observation>>>,
    retrying: bool,
}

pub(in crate::host) fn observed(
    host: &SharedHost,
    session: TerminalId,
    instance: Uuid,
    run: RunId,
    update: Update,
) {
    let source = (session, instance);
    let first = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if !state
            .chats
            .get(&session)
            .is_some_and(|record| record.execution_instance == instance)
        {
            return;
        }
        let queue = state
            .native_execution_observations
            .queues
            .entry(source)
            .or_default();
        queue.push_back(Arc::new(Observation {
            run,
            update,
            at: now(),
        }));
        queue.len() == 1
    };
    // Keep the normal publication synchronous. During a fault, subsequent
    // callbacks only enqueue and leave retries to the daemon.
    if first {
        match drain(host, source) {
            Ok(()) => return,
            Err(error) => {
                tracing::warn!(%error, %session, %run, "provider execution observation is pending");
            }
        }
    }
    retry(host);
}

/// After a local actor has joined, commit everything it reported before the
/// caller removes its attachment or settles its remaining runs as stopped.
pub(in crate::host) fn flush_observations(
    host: &SharedHost,
    session: TerminalId,
    instance: Uuid,
) -> Result<(), String> {
    drain(host, (session, instance))
        .map_err(|error| format!("Cannot save the provider's pending run observations: {error}"))
}

fn drain(host: &SharedHost, source: Source) -> Result<(), String> {
    let (session, instance) = source;
    let registry = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if !state
            .native_execution_observations
            .queues
            .contains_key(&source)
        {
            return Ok(());
        }
        state
            .execution_registry
            .clone()
            .ok_or("The agent execution registry is unavailable")?
    };
    // Serialize the callback, retry worker and teardown flush until each
    // committed observation is removed. Never run SQL under HostState.
    let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
    let mut changed = false;
    let result = (|| {
        loop {
            let (observation, session, handle) = {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                let Some(observation) = state
                    .native_execution_observations
                    .queues
                    .get(&source)
                    .and_then(|queue| queue.front().cloned())
                else {
                    return Ok(());
                };
                let Some(record) = state
                    .chats
                    .get(&session)
                    .filter(|record| record.execution_instance == instance)
                else {
                    state.native_execution_observations.queues.remove(&source);
                    return Ok(());
                };
                (observation, record.session.clone(), record.handle.clone())
            };
            changed |= store.record_native_agent_run(
                &session,
                observation.run,
                &observation.update,
                observation.at,
            )?;
            {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                if let Entry::Occupied(mut entry) =
                    state.native_execution_observations.queues.entry(source)
                {
                    entry.get_mut().pop_front();
                    if entry.get().is_empty() {
                        entry.remove();
                    }
                }
            }
            // Save the confirmed identity before announcing the run. Its
            // pane can be repaired independently of the run's transaction.
            match persist_confirmed_identity(
                &mut store,
                &session,
                handle.confirmed_session_id(),
                handle.native_continuity(),
                IdentityPublication::Live,
            ) {
                Ok(learned) => changed |= learned,
                Err(error) => tracing::warn!(%error, chat = %session.id,
                    "cannot save the provider's confirmed conversation ID"),
            }
        }
    })();
    drop(store);
    if changed {
        announce(host, &registry);
    } else if result.is_ok() {
        // An already settled run can still leave its provider newly idle.
        automations::wake(host);
    }
    result
}

fn retry(host: &SharedHost) {
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    let pending = &mut state.native_execution_observations;
    if pending.retrying || pending.queues.is_empty() {
        return;
    }
    let host = Arc::downgrade(host);
    match service::spawn("cagents-native-execution-observations", RETRY, move || {
        std::thread::sleep(RETRY);
        let Some(host) = host.upgrade() else {
            return service::Next::Stop;
        };
        let sources = {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            let shutting_down = state.shutting_down;
            let pending = &mut state.native_execution_observations;
            if shutting_down || pending.queues.is_empty() {
                pending.retrying = false;
                return service::Next::Stop;
            }
            pending.queues.keys().copied().collect::<Vec<_>>()
        };
        for source in sources {
            // The initial failure was logged. Leave the head in place until
            // the write commits or the registry no longer owns the run.
            let _ = drain(&host, source);
        }
        service::Next::Continue
    }) {
        Ok(_) => pending.retrying = true,
        Err(error) => tracing::error!(%error, "cannot start native execution observation retries"),
    }
}
