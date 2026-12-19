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

    pub(super) fn get_or_spawn(&self, host: &SharedHost) -> Option<Broker> {
        let mut slot = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(broker) = slot.as_ref() {
            return Some(broker.clone());
        }
        #[cfg(test)]
        let worker_lifetime = Arc::new(());
        let inbox = Arc::new(Inbox {
            pending: Mutex::new(BTreeSet::new()),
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

/// How soon an actor whose drain panicked is drained again, doubling while it
/// keeps panicking. The helper retains every unacknowledged outcome, so a retry
/// recommits from the helper's outbox rather than from anything the panic left.
pub(super) const PANIC_RETRY: Duration = Duration::from_secs(1);

/// The broker worker's state between steps.
pub(super) struct Outcomes<D> {
    pub(super) host: Weak<HostLock>,
    pub(super) inbox: Arc<Inbox>,
    pub(super) drain: D,
    /// Actors with another page, or whose last drain failed: revisited each
    /// second.
    pub(super) retry: BTreeSet<TerminalId>,
    pub(super) warned: BTreeSet<TerminalId>,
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
        if pending.is_empty() {
            let idle = if self.retry.is_empty() {
                Duration::from_secs(5)
            } else {
                Duration::from_secs(1)
            };
            let now = Instant::now();
            let timeout = self
                .panicked
                .values()
                .map(|(due, _)| due.saturating_duration_since(now))
                .fold(idle, Duration::min);
            pending = self
                .inbox
                .wake
                .wait_timeout(pending, timeout)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        let mut work = std::mem::take(&mut *pending);
        drop(pending);
        work.append(&mut self.retry);
        let now = Instant::now();
        for (&id, (due, _)) in &self.panicked {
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
                self.panicked.remove(&id);
                if more {
                    self.retry.insert(id);
                }
            }
            Ok(Err(error)) => {
                self.panicked.remove(&id);
                if self.warned.insert(id) {
                    tracing::warn!(%id, %error, "retained actor outcome is not committed; helper retains it for retry");
                }
                self.retry.insert(id);
            }
            Err(panicked) => {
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
