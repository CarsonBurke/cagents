//! Pending observations from daemon-local native actors.

use super::{
    IdentityPublication, announce,
    continuation::{self, Turn},
    now, persist_confirmed_identity,
};
use crate::{
    agent_execution::Update,
    host::{automations, model::ExecutionError, service, state::SharedHost},
    model::{RunId, TerminalId},
};
use std::{
    collections::{BTreeMap, VecDeque, btree_map::Entry},
    sync::{Arc, Mutex, MutexGuard},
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
    /// The turn the provider was in when it said so.
    turn: Turn,
    /// When that turn finished, if already known when observed.
    finished_at: Option<u64>,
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
struct PendingState {
    queues: BTreeMap<Source, Queue>,
    ended_providers: BTreeMap<TerminalId, crate::chat::Session>,
    retrying: bool,
}

/// Leaf-locked queue of pending native execution observations shared on
/// [`HostLock`](crate::host::state::HostLock).
///
/// Lock ordering: never acquire `HostMutex<HostState>` or
/// `SharedChatPresentation` while holding this guard.
#[derive(Clone, Default)]
pub(in crate::host) struct Pending(Arc<Mutex<PendingState>>);

impl Pending {
    fn lock(&self) -> MutexGuard<'_, PendingState> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

pub(in crate::host) fn observed(
    host: &SharedHost,
    session: TerminalId,
    instance: Uuid,
    run: RunId,
    update: Update,
) {
    let source = (session, instance);
    let Some((_, handle)) = host
        .chat_presentation()
        .observation_target(session, instance)
    else {
        return;
    };
    let turn_num = handle.turn_generation();
    let turn = Turn::new(instance, turn_num);
    let finished_at = handle
        .finished_at()
        .filter(|_| handle.turn_generation() == turn_num);
    let first = {
        let mut pending = host.native_execution_observations().lock();
        let queue = pending.queues.entry(source).or_default();
        queue.observations.push_back(Arc::new(Observation {
            run,
            update,
            turn,
            finished_at,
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

/// Records that `session`'s provider process has exited or been retired from a
/// callback where blocking on the registry mutex could invert a caller's lock.
/// Persists immediately when the registry is uncontended and otherwise retries
/// on the observation retry worker.
pub(in crate::host) fn note_provider_ended(host: &SharedHost, session: crate::chat::Session) {
    if host.services().execution_registry().is_none() {
        return;
    }
    {
        let mut pending = host.native_execution_observations().lock();
        pending.ended_providers.insert(session.id, session);
    }
    if !drain_ended_providers(host, true) {
        retry(host);
    }
}

fn drain_ended_providers(host: &SharedHost, try_only: bool) -> bool {
    let Some(registry) = host.services().execution_registry() else {
        return false;
    };
    let mut store = if try_only {
        match registry.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return false,
        }
    } else {
        registry.lock().unwrap_or_else(|p| p.into_inner())
    };
    let mut freed_any = false;
    let mut all_done = true;
    loop {
        let next = host
            .native_execution_observations()
            .lock()
            .ended_providers
            .first_key_value()
            .map(|(&id, session)| (id, session.clone()));
        let Some((id, session)) = next else {
            break;
        };
        match store.note_interrupted_process_gone(&crate::agent_execution::HostedSession::Chat(
            session.clone(),
        )) {
            Ok(freed) => {
                freed_any |= freed;
                let mut pending = host.native_execution_observations().lock();
                if pending.ended_providers.get(&id) == Some(&session) {
                    pending.ended_providers.remove(&id);
                }
            }
            Err(error) => {
                tracing::warn!(chat = %id, %error, "cannot record that a stopped provider freed its slot; will retry");
                all_done = false;
                break;
            }
        }
    }
    drop(store);
    if freed_any {
        super::wake_slot_waiters(host);
    }
    all_done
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
    if !host
        .native_execution_observations()
        .lock()
        .queues
        .contains_key(&source)
    {
        return Ok(());
    }
    let registry = host.services().execution_registry();
    // Serialize the callback, retry worker and teardown flush until each
    // committed observation is removed. Never run SQL under HostState.
    let mut store = registry
        .as_ref()
        .map(|registry| registry.lock().unwrap_or_else(|p| p.into_inner()));
    let mut changed = false;
    let mut freed_slot = false;
    let result = (|| {
        loop {
            let Some(observation) = host
                .native_execution_observations()
                .lock()
                .queues
                .get(&source)
                .and_then(|queue| queue.observations.front().cloned())
            else {
                return Ok(());
            };
            let target = host
                .chat_presentation()
                .observation_target(session, instance);
            let Some((session, handle)) = target else {
                host.native_execution_observations()
                    .lock()
                    .queues
                    .remove(&source);
                return Ok(());
            };
            let provider_ended = handle.provider_confirmed_stopped();
            let ended_turn = observation
                .turn
                .ended_turn(observation.finished_at.or_else(|| {
                    handle
                        .finished_at()
                        .filter(|_| handle.turn_generation() == observation.turn.number())
                }));
            let result = match store.as_deref_mut() {
                Some(store) => store.record_native_agent_run_with_provider_end(
                    &session,
                    observation.run,
                    &observation.update,
                    observation.at,
                    provider_ended,
                    Some(ended_turn),
                ),
                None => Err(ExecutionError::Storage(
                    "The agent execution registry is unavailable".into(),
                )),
            };
            if let Ok((recorded, freed)) = &result {
                changed |= *recorded;
                freed_slot |= *freed;
                if *recorded && let Some(store) = store.as_deref() {
                    continuation::reported(
                        host,
                        store,
                        observation.run,
                        &observation.update,
                        session.id,
                        observation.turn,
                    );
                }
                if *recorded
                    && observation.update == Update::Waiting
                    && let Some(store) = store.as_deref_mut()
                    && let Err(error) = store.show_waiting_automation_run(observation.run)
                {
                    tracing::warn!(%error, run = %observation.run,
                        "cannot show the automation run that waits for an answer");
                }
            }
            let retry = {
                if store.is_none() && host.services().execution_registry().is_some() {
                    // The new writer can now commit this head.
                    return Err(
                        "The agent execution registry changed during the observation".into(),
                    );
                }
                let mut pending = host.native_execution_observations().lock();
                let Entry::Occupied(mut entry) = pending.queues.entry(source) else {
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
    } else if freed_slot {
        super::wake_slot_waiters(host);
    } else if result.is_ok() {
        // An already settled run can still leave its provider newly idle.
        automations::wake(host);
    }
    result
}

fn retry(host: &SharedHost) {
    let mut pending = host.native_execution_observations().lock();
    if pending.retrying || (pending.queues.is_empty() && pending.ended_providers.is_empty()) {
        return;
    }
    let host = Arc::downgrade(host);
    match service::periodic("cagents-native-execution-observations", RETRY, move || {
        let Some(host) = host.upgrade() else {
            return service::Next::Stop;
        };
        {
            let mut pending = host.native_execution_observations().lock();
            if pending.queues.is_empty() && pending.ended_providers.is_empty() {
                pending.retrying = false;
                return service::Next::Stop;
            }
        }
        let shutting_down = host.shutting_down();
        let (sources, has_ended) = {
            let mut pending = host.native_execution_observations().lock();
            if shutting_down || (pending.queues.is_empty() && pending.ended_providers.is_empty()) {
                pending.retrying = false;
                return service::Next::Stop;
            }
            let at = Instant::now();
            let sources = pending
                .queues
                .iter()
                .filter_map(|(&source, queue)| queue.ready(at).then_some(source))
                .collect::<Vec<_>>();
            (sources, !pending.ended_providers.is_empty())
        };
        for source in sources {
            // drain reports and schedules failed writes with the head still
            // locked to its registry transaction.
            let _ = drain(&host, source);
        }
        if has_ended {
            let _ = drain_ended_providers(&host, false);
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

    #[test]
    fn empty_flush_and_retry_do_not_block_on_host_mutex() {
        let host = Arc::new(crate::host::state::HostLock::new(
            crate::host::state::HostState::new(crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new("observations-test"),
                boot_id: crate::model::BootId::new("boot"),
                host_incarnation: crate::model::HostIncarnation::new("fixture"),
            }),
        ));
        let _guard = host.lock().unwrap();
        let worker_host = Arc::clone(&host);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = flush_observations(&worker_host, TerminalId::new(), Uuid::new_v4());
            retry(&worker_host);
            let _ = done_tx.send(result);
        });
        let result = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("empty observation flush and retry must not block on HostMutex");
        assert!(result.is_ok());
        worker.join().unwrap();
    }

    #[test]
    fn observed_and_drain_do_not_block_on_host_mutex() {
        let host = crate::host::service::test_host();
        let chat_id = TerminalId::new();
        let instance = Uuid::new_v4();
        let session = crate::chat::Session {
            id: chat_id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: crate::model::LaunchRecipe::shell("/tmp".into()).unwrap(),
                session_id: None,
                draft_model: None,
            },
            proof: Some(host.proof().clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: crate::chat::NativeContinuity::ReconnectOnly,
        };
        let handle = crate::chat::runtime::Handle::fixture_waiting_remote();
        let stream = crate::host::chat::presentation::ChatStream::shared(
            handle.clone(),
            instance,
            &session,
            Default::default(),
            Default::default(),
        );
        host.lock().unwrap().chats.insert(
            chat_id,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream,
            },
        );
        // Install an execution registry so drain settles without scheduling retries.
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::host::model::Registry::at(&dir.path().join("model.sqlite3")).unwrap();
        host.services()
            .set_execution_registry(Some(Arc::new(Mutex::new(registry))));

        let _guard = host.lock().unwrap();
        let worker_host = Arc::clone(&host);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            observed(
                &worker_host,
                chat_id,
                instance,
                RunId::new(),
                Update::Waiting,
            );
            let flush = flush_observations(&worker_host, chat_id, instance);
            let _ = done_tx.send(flush);
        });
        let result = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("live observed() and flush_observations() must not block on HostMutex");
        assert!(result.is_ok());
        worker.join().unwrap();
    }
}
