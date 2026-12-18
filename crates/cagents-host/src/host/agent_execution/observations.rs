//! Pending observations from daemon-local native actors.

use super::{IdentityPublication, announce, now, persist_confirmed_identity};
use crate::{
    agent_execution::Update,
    host::{automations, model::ExecutionError, service, state::SharedHost},
    model::{RunId, TerminalId},
};
use std::{
    collections::{BTreeMap, VecDeque, btree_map::Entry},
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;

const RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(15);
const WARN_INTERVAL: Duration = Duration::from_secs(30);
const RETRY_WINDOW: Duration = Duration::from_secs(5 * 60);

type Source = (TerminalId, Uuid);

struct Observation {
    run: RunId,
    update: Update,
    at: u64,
}

#[derive(Default)]
struct Queue {
    observations: VecDeque<Arc<Observation>>,
    /// Retry history belongs to the head. A successful write or a rejection
    /// gives the next observation its own retry window.
    failure: Option<Failure>,
}

struct Failure {
    abandon_at: Option<Instant>,
    outage_started: Option<Instant>,
    retry_at: Instant,
    warn_at: Instant,
    delay: Duration,
}

#[derive(Debug, PartialEq, Eq)]
enum RetryDecision {
    Warn,
    Wait,
    Complete,
}

impl Queue {
    fn ready(&self, at: Instant) -> bool {
        self.failure
            .as_ref()
            .is_none_or(|failure| at >= failure.retry_at)
    }

    fn failed(&mut self, at: Instant, may_poison: bool) -> RetryDecision {
        let failure = self.failure.get_or_insert(Failure {
            abandon_at: None,
            outage_started: None,
            retry_at: at,
            warn_at: at,
            delay: RETRY,
        });
        failure.retry_at = at + failure.delay;
        if may_poison {
            let abandon_at = failure.abandon_at.get_or_insert(at + RETRY_WINDOW);
            if let Some(outage_started) = failure.outage_started.take() {
                *abandon_at += at - outage_started;
            }
            if at >= *abandon_at {
                return RetryDecision::Complete;
            }
            failure.retry_at = failure.retry_at.min(*abandon_at);
        } else if failure.abandon_at.is_some() {
            // Pause the window for an outage while keeping the time already
            // spent retrying this observation before storage failed.
            failure.outage_started.get_or_insert(at);
        }
        failure.delay = (failure.delay * 2).min(MAX_RETRY_DELAY);
        if at >= failure.warn_at {
            failure.warn_at = at + WARN_INTERVAL;
            RetryDecision::Warn
        } else {
            RetryDecision::Wait
        }
    }
}

#[derive(Default)]
pub(in crate::host) struct Pending {
    queues: BTreeMap<Source, Queue>,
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
        queue.observations.push_back(Arc::new(Observation {
            run,
            update,
            at: now(),
        }));
        queue.observations.len() == 1
    };
    // Keep the normal publication synchronous. During a fault, subsequent
    // callbacks only enqueue and leave retries to the daemon.
    if !first || drain(host, source).is_err() {
        retry(host);
    }
}

/// Drain a joined local actor before removing its attachment or settling its
/// remaining runs as stopped. Keep writes pending while storage is unavailable.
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
        state.services.execution_registry()
    };
    // Serialize the callback, retry worker and teardown flush until each
    // committed observation is removed. Never run SQL under HostState.
    let mut store = registry
        .as_ref()
        .map(|registry| registry.lock().unwrap_or_else(|p| p.into_inner()));
    let mut changed = false;
    let result = (|| {
        loop {
            let (observation, session, handle) = {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                let Some(observation) = state
                    .native_execution_observations
                    .queues
                    .get(&source)
                    .and_then(|queue| queue.observations.front().cloned())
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
            let result = match store.as_deref_mut() {
                Some(store) => store.record_native_agent_run(
                    &session,
                    observation.run,
                    &observation.update,
                    observation.at,
                ),
                None => Err(ExecutionError::Storage(
                    "The agent execution registry is unavailable".into(),
                )),
            };
            if let Ok(recorded) = &result {
                changed |= *recorded;
            }
            let retry = {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                if store.is_none() && state.services.execution_registry().is_some() {
                    // The new writer can now commit this head.
                    return Err(
                        "The agent execution registry changed during the observation".into(),
                    );
                }
                let Entry::Occupied(mut entry) =
                    state.native_execution_observations.queues.entry(source)
                else {
                    return Ok(());
                };
                let queue = entry.get_mut();
                // A pass that found no registry could overlap its installation
                // and a drain on the new connection. Leave that drain's head alone.
                if !queue
                    .observations
                    .front()
                    .is_some_and(|head| Arc::ptr_eq(head, &observation))
                {
                    return Ok(());
                }
                let retry = match &result {
                    Err(ExecutionError::Retry(_)) => queue.failed(Instant::now(), true),
                    Err(ExecutionError::Storage(_)) => queue.failed(Instant::now(), false),
                    _ => RetryDecision::Complete,
                };
                if retry == RetryDecision::Complete {
                    queue.observations.pop_front();
                    queue.failure = None;
                    if queue.observations.is_empty() {
                        entry.remove();
                    }
                }
                retry
            };
            let run = observation.run;
            match result {
                Ok(_) => {
                    // Save identity before announcing the run. Its pane can
                    // be repaired independently of the run's transaction.
                    if let Some(store) = store.as_deref_mut() {
                        match persist_confirmed_identity(
                            store,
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
                }
                Err(ExecutionError::Reject(error)) => {
                    tracing::warn!(%error, chat = %session.id, %instance, %run,
                        "discarding provider execution observation for an unusable registry record");
                }
                Err(ExecutionError::Retry(error) | ExecutionError::Storage(error)) => match retry {
                    RetryDecision::Warn => {
                        tracing::warn!(%error, chat = %session.id, %instance, %run,
                            "provider execution observation is pending");
                        return Err(error);
                    }
                    RetryDecision::Wait => return Err(error),
                    RetryDecision::Complete => {
                        tracing::warn!(%error, chat = %session.id, %instance, %run,
                            "discarding provider execution observation after its retry window expired");
                    }
                },
            }
        }
    })();
    drop(store);
    if changed && let Some(registry) = registry {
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
    match service::periodic("cagents-native-execution-observations", RETRY, move || {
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
            let at = Instant::now();
            pending
                .queues
                .iter()
                .filter_map(|(&source, queue)| queue.ready(at).then_some(source))
                .collect::<Vec<_>>()
        };
        for source in sources {
            // drain reports and schedules failed writes with the head still
            // locked to its registry transaction.
            let _ = drain(&host, source);
        }
        service::Next::Continue
    }) {
        Ok(_) => pending.retrying = true,
        Err(error) => tracing::error!(%error, "cannot start native execution observation retries"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_back_off_warn_periodically_and_expire() {
        let start = Instant::now();
        let mut queue = Queue::default();
        assert_eq!(queue.failed(start, true), RetryDecision::Warn);
        assert!(!queue.ready(start));
        let second_attempt = start + RETRY;
        assert!(queue.ready(second_attempt));
        assert_eq!(queue.failed(second_attempt, true), RetryDecision::Wait);
        assert!(!queue.ready(second_attempt + RETRY));
        assert!(queue.ready(second_attempt + RETRY * 2));

        let warning_at = start + WARN_INTERVAL;
        assert_eq!(queue.failed(warning_at, true), RetryDecision::Warn);
        assert_eq!(queue.failed(warning_at + RETRY, true), RetryDecision::Wait);
        let end = start + RETRY_WINDOW;
        assert_eq!(queue.failed(end - RETRY, true), RetryDecision::Warn);
        assert!(!queue.ready(end - RETRY));
        assert!(queue.ready(end));
        assert_eq!(queue.failed(end, true), RetryDecision::Complete);
    }

    #[test]
    fn storage_outages_keep_evidence_past_the_poison_retry_window() {
        for code in [
            rusqlite::ffi::SQLITE_FULL,
            rusqlite::ffi::SQLITE_CORRUPT,
            rusqlite::ffi::SQLITE_NOTADB,
        ] {
            let error = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
            assert!(matches!(
                ExecutionError::from(error),
                ExecutionError::Storage(_)
            ));
        }

        let start = Instant::now();
        let mut queue = Queue::default();
        assert_eq!(queue.failed(start, false), RetryDecision::Warn);
        let long_outage = start + RETRY_WINDOW * 2;
        assert_eq!(queue.failed(long_outage, false), RetryDecision::Warn);
        assert!(queue.ready(long_outage + MAX_RETRY_DELAY));
        assert_eq!(
            queue.failed(long_outage + MAX_RETRY_DELAY, true),
            RetryDecision::Wait
        );
    }

    #[test]
    fn recurring_outages_pause_the_poison_window_without_resetting_it() {
        let start = Instant::now();
        let mut queue = Queue::default();
        assert_eq!(queue.failed(start, true), RetryDecision::Warn);

        let first_outage = start + RETRY_WINDOW / 2;
        assert_eq!(queue.failed(first_outage, false), RetryDecision::Warn);
        assert_eq!(
            queue.failed(first_outage + RETRY_WINDOW, false),
            RetryDecision::Warn
        );
        let recovered = first_outage + RETRY_WINDOW * 2;
        assert_eq!(queue.failed(recovered, true), RetryDecision::Warn);

        let second_outage = recovered + RETRY_WINDOW / 2 - RETRY;
        assert_eq!(queue.failed(second_outage, false), RetryDecision::Warn);
        let recovered_again = second_outage + MAX_RETRY_DELAY;
        assert_eq!(queue.failed(recovered_again, true), RetryDecision::Wait);
        assert!(!queue.ready(recovered_again));
        let deadline = recovered_again + RETRY;
        assert!(queue.ready(deadline));
        assert_eq!(queue.failed(deadline, true), RetryDecision::Complete);
    }
}
