//! Coalescing background outcome broker and leaf-locked wake slot.

use super::*;

#[derive(Clone)]
pub(in crate::host) struct Broker(Arc<Inbox>);

/// Leaf-locked slot for the retained-actor outcome broker, shared between
/// `HostLock` and `HostState` so steady-state wakes and worker startup never
/// serialize on `HostMutex<HostState>`.
#[derive(Clone, Default)]
pub(in crate::host) struct OutcomesBroker(Arc<Mutex<Option<Broker>>>);

impl OutcomesBroker {
    pub(super) fn broker(&self) -> Option<Broker> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub(in crate::host) fn forget(&self, id: TerminalId) {
        if let Some(broker) = self.broker() {
            broker.0.forget(id);
        }
    }

    pub(super) fn get_or_spawn(&self, host: &SharedHost) -> Option<Broker> {
        let mut slot = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(broker) = slot.as_ref() {
            return Some(broker.clone());
        }
        #[cfg(test)]
        let worker_lifetime = Arc::new(());
        let inbox = Arc::new(Inbox {
            pending: Mutex::new(BTreeSet::new()),
            removed: Mutex::new(BTreeSet::new()),
            wake: Condvar::new(),
            #[cfg(test)]
            worker_lifetime: Arc::downgrade(&worker_lifetime),
        });
        let mut outcomes = Outcomes::new(Arc::downgrade(host), inbox.clone(), drain);
        // The broker stops only once the daemon is gone or stopping, when
        // `wake` no longer hands it work; a panicking step is contained,
        // so a registered broker always has a live worker.
        if let Err(error) = crate::host::service::spawn(
            "cagents-actor-outcomes",
            Duration::from_secs(1),
            move || {
                #[cfg(test)]
                let _lifetime = &worker_lifetime;
                outcomes.step()
            },
        ) {
            tracing::error!(%error, "cannot start retained actor outcome broker; helper outbox remains unacknowledged");
            return None;
        }
        let broker = Broker(inbox);
        *slot = Some(broker.clone());
        Some(broker)
    }
}

pub(super) struct Inbox {
    pub(super) pending: Mutex<BTreeSet<TerminalId>>,
    pub(super) removed: Mutex<BTreeSet<TerminalId>>,
    pub(super) wake: Condvar,
    #[cfg(test)]
    pub(super) worker_lifetime: Weak<()>,
}

impl Inbox {
    pub(super) fn push(&self, id: TerminalId) {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id);
        self.wake.notify_one();
    }

    pub(super) fn forget(&self, id: TerminalId) {
        {
            let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            pending.remove(&id);
            self.removed
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(id);
        }
        self.wake.notify_one();
    }

    fn take_removed(&self) -> BTreeSet<TerminalId> {
        std::mem::take(&mut *self.removed.lock().unwrap_or_else(|p| p.into_inner()))
    }
}

#[cfg(test)]
pub(in crate::host) fn broker_running(host: &SharedHost) -> bool {
    host.native_actor_outcomes()
        .broker()
        .is_some_and(|broker| broker.0.worker_lifetime.strong_count() > 0)
}

pub(in crate::host) fn wake(host: &SharedHost, id: TerminalId) {
    let slot = host.native_actor_outcomes();
    if let Some(broker) = slot.broker() {
        broker.0.push(id);
        return;
    }
    if host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .shutting_down()
    {
        return;
    }
    let Some(broker) = slot.get_or_spawn(host) else {
        return;
    };
    broker.0.push(id);
}

/// How soon an actor whose drain returned an error is retried, doubling up to
/// [`MAX_ERROR_RETRY`] so one slow or unreachable helper yields to healthy
/// siblings instead of starving them behind repeated timeouts.
pub(super) const ERROR_RETRY: Duration = Duration::from_secs(1);
pub(super) const MAX_ERROR_RETRY: Duration = Duration::from_secs(8);

/// How soon an actor whose drain panicked is drained again, doubling while it
/// keeps panicking. The helper retains every unacknowledged outcome, so a retry
/// recommits from the helper's outbox rather than from anything the panic left.
pub(super) const PANIC_RETRY: Duration = Duration::from_secs(1);

/// The broker worker's state between steps.
pub(super) struct Outcomes<D> {
    pub(super) host: Weak<HostLock>,
    pub(super) inbox: Arc<Inbox>,
    pub(super) drain: D,
    /// Actors with another page of outcomes to drain.
    pub(super) retry: BTreeSet<TerminalId>,
    pub(super) warned: BTreeSet<TerminalId>,
    /// Actors whose last drain returned an error, held back until their capped
    /// exponential backoff ends so one failing helper yields to healthy actors.
    pub(super) failed: BTreeMap<TerminalId, (Instant, crate::host::service::Backoff)>,
    pub(super) error_retry: Duration,
    pub(super) error_retry_max: Duration,
    /// Actors whose last drain panicked, held back until their backoff ends so
    /// a deterministic panic neither spins nor floods diagnostics. They stay
    /// here, rather than being dropped, until a drain returns.
    pub(super) panicked: BTreeMap<TerminalId, (Instant, crate::host::service::Backoff)>,
    pub(super) panic_retry: Duration,
}

impl<D: FnMut(&SharedHost, TerminalId) -> Result<bool, String>> Outcomes<D> {
    pub(super) fn new(host: Weak<HostLock>, inbox: Arc<Inbox>, drain: D) -> Self {
        Self {
            host,
            inbox,
            drain,
            retry: BTreeSet::new(),
            warned: BTreeSet::new(),
            failed: BTreeMap::new(),
            error_retry: ERROR_RETRY,
            error_retry_max: MAX_ERROR_RETRY,
            panicked: BTreeMap::new(),
            panic_retry: PANIC_RETRY,
        }
    }

    /// Waits for work, then drains each woken or retried actor once.
    pub(super) fn step(&mut self) -> crate::host::service::Next {
        use crate::host::service::Next;
        let work = self.next_work();
        let Some(host) = self.host.upgrade() else {
            return Next::Stop;
        };
        if host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .shutting_down()
        {
            return Next::Stop;
        }
        for id in work {
            self.drain_one(&host, id);
        }
        Next::Continue
    }

    pub(super) fn next_work(&mut self) -> BTreeSet<TerminalId> {
        let mut pending = self.inbox.pending.lock().unwrap_or_else(|p| p.into_inner());
        let mut forgotten = self.inbox.take_removed();
        if pending.is_empty() && forgotten.is_empty() {
            let idle = if self.retry.is_empty() {
                Duration::from_secs(5)
            } else {
                Duration::from_secs(1)
            };
            let now = Instant::now();
            let timeout = self
                .failed
                .values()
                .chain(self.panicked.values())
                .map(|(due, _)| due.saturating_duration_since(now))
                .fold(idle, Duration::min);
            if !timeout.is_zero() {
                pending = self
                    .inbox
                    .wake
                    .wait_timeout(pending, timeout)
                    .unwrap_or_else(|p| p.into_inner())
                    .0;
                forgotten.extend(self.inbox.take_removed());
            }
        }
        let mut work = std::mem::take(&mut *pending);
        drop(pending);
        for id in forgotten {
            self.retry.remove(&id);
            self.warned.remove(&id);
            self.failed.remove(&id);
            self.panicked.remove(&id);
        }
        work.append(&mut self.retry);
        let now = Instant::now();
        for (&id, (due, _)) in self.failed.iter().chain(self.panicked.iter()) {
            if *due <= now {
                work.insert(id);
            } else {
                work.remove(&id);
            }
        }
        work
    }

    pub(super) fn drain_one(&mut self, host: &SharedHost, id: TerminalId) {
        let drained = crate::host::service::contain("retained actor outcome drain", || {
            (self.drain)(host, id)
        });
        match drained {
            Ok(Ok(more)) => {
                self.warned.remove(&id);
                self.failed.remove(&id);
                self.panicked.remove(&id);
                if more {
                    self.retry.insert(id);
                }
            }
            Ok(Err(error)) => {
                self.panicked.remove(&id);
                let (due, backoff) = self.failed.entry(id).or_insert_with(|| {
                    (
                        Instant::now(),
                        crate::host::service::Backoff::new(self.error_retry),
                    )
                });
                let wait = backoff
                    .fail()
                    .min(self.error_retry_max.max(self.error_retry));
                *due = Instant::now() + wait;
                if self.warned.insert(id) {
                    tracing::warn!(
                        %id,
                        %error,
                        retry_seconds = wait.as_secs_f64(),
                        "retained actor outcome is not committed; helper retains it for retry"
                    );
                }
            }
            Err(panicked) => {
                self.failed.remove(&id);
                let (due, backoff) = self.panicked.entry(id).or_insert_with(|| {
                    (
                        Instant::now(),
                        crate::host::service::Backoff::new(self.panic_retry),
                    )
                });
                let wait = backoff.fail();
                *due = Instant::now() + wait;
                tracing::error!(%id, %panicked, retry_seconds = wait.as_secs_f64(),
                    "retained actor outcome drain panicked; helper retains the outcome for retry");
            }
        }
    }
}

#[cfg(test)]
mod outcome_broker_tests {
    use super::*;
    use std::sync::mpsc;

    const PROMPT: Duration = Duration::from_secs(10);

    pub(super) fn inbox() -> Arc<Inbox> {
        Arc::new(Inbox {
            pending: Mutex::new(BTreeSet::new()),
            removed: Mutex::new(BTreeSet::new()),
            wake: Condvar::new(),
            worker_lifetime: Weak::new(),
        })
    }

    /// A drain that panics while the same step still holds other actors must
    /// not lose them, and the broker must keep acknowledging later outcomes.
    #[test]
    pub(super) fn a_panicking_drain_does_not_end_acknowledgements() {
        let host = crate::host::service::test_host();
        let inbox = inbox();
        let (acknowledged, acknowledgements) = mpsc::channel();
        // Ordered ids: a step drains `failing` first, then `batched`.
        let [failing, batched, later] =
            [1, 2, 3].map(|id| TerminalId::from_uuid(uuid::Uuid::from_u128(id)));
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let mut outcomes = Outcomes::new(Arc::downgrade(&host), inbox.clone(), {
            let attempts = attempts.clone();
            let mut failures = 0;
            move |_: &SharedHost, id: TerminalId| {
                attempts.lock().unwrap().push(id);
                if id == failing && failures < 2 {
                    failures += 1;
                    panic!("drain fixture panics for {id}");
                }
                acknowledged.send(id).unwrap();
                Ok(false)
            }
        });
        outcomes.panic_retry = Duration::from_millis(20);
        let broker = crate::host::service::spawn(
            "outcome-broker-test",
            Duration::from_millis(1),
            move || outcomes.step(),
        )
        .unwrap();

        // One step takes both, so the panic happens while it still holds the
        // other actor.
        inbox.pending.lock().unwrap().extend([failing, batched]);
        inbox.wake.notify_one();
        assert_eq!(acknowledgements.recv_timeout(PROMPT), Ok(batched));
        assert_eq!(
            attempts.lock().unwrap()[..2],
            [failing, batched],
            "the batch-mate is drained after the panic in the same step"
        );
        inbox.push(later);
        // The panicked actor is retried after its backoff, without another
        // wake, until it drains.
        let rest: BTreeSet<_> = (0..2)
            .map(|_| acknowledgements.recv_timeout(PROMPT).unwrap())
            .collect();
        assert_eq!(rest, BTreeSet::from([failing, later]));
        assert!(!broker.is_finished());

        host.lock().unwrap().set_shutting_down(true);
        inbox.wake.notify_one();
        broker.join().expect("the broker stops only for shutdown");
    }

    #[test]
    pub(super) fn a_panicked_actor_waits_out_its_backoff_even_when_woken() {
        let host = crate::host::service::test_host();
        let inbox = inbox();
        let drains = Arc::new(Mutex::new(Vec::new()));
        let mut outcomes = Outcomes::new(Arc::downgrade(&host), inbox.clone(), {
            let drains = drains.clone();
            move |_: &SharedHost, id: TerminalId| -> Result<bool, String> {
                drains.lock().unwrap().push(id);
                panic!("drain fixture always panics")
            }
        });
        outcomes.panic_retry = Duration::from_secs(60 * 60);
        let id = TerminalId::new();
        inbox.push(id);
        assert_eq!(outcomes.step(), crate::host::service::Next::Continue);
        assert!(outcomes.panicked.contains_key(&id));
        inbox.push(id);
        assert_eq!(outcomes.step(), crate::host::service::Next::Continue);
        assert_eq!(*drains.lock().unwrap(), [id], "woken during its backoff");
        assert!(
            outcomes.panicked.contains_key(&id),
            "the outcome is still owed"
        );
    }

    #[test]
    pub(super) fn a_failing_actor_backs_off_without_starving_healthy_siblings() {
        let host = crate::host::service::test_host();
        let inbox = inbox();
        // Ordered ids: `failing` precedes `healthy`, so a 0s retry would block
        // the sibling behind repeated failing drains on every wake.
        let [failing, healthy] = [1, 2].map(|id| TerminalId::from_uuid(uuid::Uuid::from_u128(id)));
        let drains = Arc::new(Mutex::new(Vec::new()));
        let mut outcomes = Outcomes::new(Arc::downgrade(&host), inbox.clone(), {
            let drains = drains.clone();
            move |_: &SharedHost, id: TerminalId| -> Result<bool, String> {
                drains.lock().unwrap().push(id);
                if id == failing {
                    Err("drain fixture times out".into())
                } else {
                    Ok(false)
                }
            }
        });
        outcomes.error_retry = Duration::from_secs(60 * 60);

        inbox.push(failing);
        assert_eq!(outcomes.step(), crate::host::service::Next::Continue);
        assert!(outcomes.failed.contains_key(&failing));
        assert!(outcomes.retry.is_empty());
        assert_eq!(*drains.lock().unwrap(), [failing]);

        // Healthy sibling wakes drain immediately without re-running `failing`.
        inbox.push(healthy);
        assert_eq!(outcomes.step(), crate::host::service::Next::Continue);
        inbox.pending.lock().unwrap().extend([failing, healthy]);
        assert_eq!(outcomes.step(), crate::host::service::Next::Continue);
        assert_eq!(
            *drains.lock().unwrap(),
            [failing, healthy, healthy],
            "failing actor must wait out its backoff instead of starving siblings"
        );
        assert!(outcomes.failed.contains_key(&failing));
    }

    #[test]
    pub(super) fn a_failing_actor_retries_after_backoff_and_resets_on_success_or_removal() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // 1. Consecutive errors double up to the cap, reset on Ok(Ok(_)), and
        // clear immediately when the actor is explicitly removed.
        let host = crate::host::service::test_host();
        let inbox = inbox();
        let failing = TerminalId::new();
        let should_fail = Arc::new(AtomicBool::new(true));
        let mut outcomes = Outcomes::new(Arc::downgrade(&host), inbox.clone(), {
            let should_fail = should_fail.clone();
            move |_: &SharedHost, _: TerminalId| -> Result<bool, String> {
                if should_fail.load(Ordering::Acquire) {
                    Err("helper unreachable".into())
                } else {
                    Ok(false)
                }
            }
        });
        for seconds in [1, 2, 4, 8, 8] {
            let expected = Duration::from_secs(seconds);
            let before = Instant::now();
            outcomes.drain_one(&host, failing);
            let after = Instant::now();
            let due = outcomes.failed[&failing].0;
            assert!(due >= before + expected);
            assert!(due <= after + expected);
        }

        should_fail.store(false, Ordering::Release);
        outcomes.drain_one(&host, failing);
        assert!(!outcomes.failed.contains_key(&failing));
        assert!(!outcomes.warned.contains(&failing));

        // After a successful drain, a later error starts back at ERROR_RETRY.
        should_fail.store(true, Ordering::Release);
        let before = Instant::now();
        outcomes.drain_one(&host, failing);
        let after = Instant::now();
        let due = outcomes.failed[&failing].0;
        assert!(due >= before + ERROR_RETRY);
        assert!(due <= after + ERROR_RETRY);

        // Explicit removal clears backoff and warning state on the next step.
        inbox.forget(failing);
        assert_eq!(outcomes.step(), crate::host::service::Next::Continue);
        assert!(!outcomes.failed.contains_key(&failing));
        assert!(!outcomes.warned.contains(&failing));

        // 2. Live worker wakes on the earliest error backoff deadline without
        // another external wake and recovers once the failing actor succeeds.
        let host = crate::host::service::test_host();
        let inbox = self::inbox();
        let (acknowledged, acknowledgements) = mpsc::channel();
        let [failing, healthy] = [1, 2].map(|id| TerminalId::from_uuid(uuid::Uuid::from_u128(id)));
        let mut outcomes = Outcomes::new(Arc::downgrade(&host), inbox.clone(), {
            let mut failures = 0;
            move |_: &SharedHost, id: TerminalId| {
                if id == failing && failures < 2 {
                    failures += 1;
                    return Err("transient helper timeout".into());
                }
                acknowledged.send(id).unwrap();
                Ok(false)
            }
        });
        outcomes.error_retry = Duration::from_millis(20);
        outcomes.error_retry_max = Duration::from_millis(40);
        let broker = crate::host::service::spawn(
            "outcome-broker-error-test",
            Duration::from_millis(1),
            move || outcomes.step(),
        )
        .unwrap();

        inbox.pending.lock().unwrap().extend([failing, healthy]);
        inbox.wake.notify_one();
        assert_eq!(acknowledgements.recv_timeout(PROMPT), Ok(healthy));
        assert_eq!(acknowledgements.recv_timeout(PROMPT), Ok(failing));
        assert!(!broker.is_finished());

        host.lock().unwrap().set_shutting_down(true);
        inbox.wake.notify_one();
        broker.join().expect("the broker stops only for shutdown");
    }
}

#[cfg(test)]
mod outcomes_broker_tests {
    use super::*;
    use crate::host::state::{HostLock, HostState};
    use crate::model::{HostIncarnation, HostSessionId, HostSessionProof};

    #[test]
    pub(super) fn steady_state_wake_and_broker_running_do_not_block_on_host_mutex() {
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("outcomes-nonblocking"),
            boot_id: "boot-test".into(),
            host_incarnation: HostIncarnation::new("inc-test"),
        };
        let host: SharedHost = Arc::new(HostLock::new(HostState::new(proof)));
        assert!(!broker_running(&host));

        // First wake starts the broker outside HostMutex.
        wake(&host, TerminalId::new());
        assert!(broker_running(&host));

        // Hold HostMutex<HostState> on this thread while verifying that both
        // `broker_running` and steady-state `wake` never acquire it.
        let _guard = host.lock().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let host_clone = Arc::clone(&host);
        std::thread::spawn(move || {
            assert!(broker_running(&host_clone));
            wake(&host_clone, TerminalId::new());
            let _ = done_tx.send(());
        });
        done_rx.recv_timeout(Duration::from_secs(2)).expect(
            "steady-state retained_actor::wake and broker_running must not block on HostMutex",
        );
        drop(_guard);

        host.lock().unwrap().set_shutting_down(true);
        wake(&host, TerminalId::new());
    }
}
