//! Asynchronous client worker retirement and teardown scheduling.

use super::*;

pub(super) struct RetiredClient {
    pub(super) payload: InnerPayload,
    pub(super) next: Option<RetirementJob>,
}

impl RetiredClient {
    pub(super) fn ready(&mut self) -> bool {
        self.payload
            .reader
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_none_or(JoinHandle::is_finished)
            && self
                .payload
                .visibility_worker
                .get_mut()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .is_none_or(JoinHandle::is_finished)
    }

    pub(super) fn finish(mut self: Box<Self>) {
        debug_assert!(self.next.is_none());
        debug_assert!(self.ready());
        if let Some(reader) = self
            .payload
            .reader
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = reader.join();
        }
        if let Some(worker) = self
            .payload
            .visibility_worker
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = worker.join();
        }
        let id = self.payload.id;
        #[cfg(any(test, feature = "test-support"))]
        let completed = self.payload.retirement_complete.take();
        // Actual publication, codec scratch, pending replies, session metadata
        // and callback ownership all leave the event thread together.
        drop(self);
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "chat_client", chat_id = %id,
            released = true, resident_bytes = 0usize);
        #[cfg(any(test, feature = "test-support"))]
        if let Some(completed) = completed {
            let _ = completed.send(std::thread::current().id());
        }
    }
}

pub(super) enum RetirementJob {
    Client(Box<RetiredClient>),
    Publication(Box<RetiredPublication>),
}

impl RetirementJob {
    pub(super) fn next_mut(&mut self) -> &mut Option<Self> {
        match self {
            Self::Client(client) => &mut client.next,
            Self::Publication(publication) => &mut publication.next,
        }
    }

    pub(super) fn ready(&mut self) -> bool {
        match self {
            Self::Client(client) => client.ready(),
            Self::Publication(_) => true,
        }
    }

    pub(super) fn finish(self) {
        match self {
            Self::Client(client) => client.finish(),
            Self::Publication(publication) => publication.finish(),
        }
    }
}

/// One process-owned worker, separate from the parser/presentation FIFO. Each
/// admitted client and constructed publication already owns its intrusive node;
/// Drop allocates no queue node and never starts a thread. Outstanding client
/// and publication retirements have no fixed global byte cap. Never join an
/// unfinished client here.
pub(super) struct ClientRetirement {
    pub(super) incoming: Mutex<Option<RetirementJob>>,
    pub(super) wake: std::sync::Condvar,
    pub(super) worker: Mutex<Option<JoinHandle<()>>>,
}

/// Only a successful process owner is cached. An OS thread-spawn error must
/// refuse this admission without permanently poisoning later chat attempts.
pub(super) struct ClientRetirementInitializer {
    pub(super) owner: std::sync::OnceLock<Arc<ClientRetirement>>,
    pub(super) initialize: Mutex<()>,
}

impl ClientRetirementInitializer {
    pub(super) const fn new() -> Self {
        Self {
            owner: std::sync::OnceLock::new(),
            initialize: Mutex::new(()),
        }
    }

    pub(super) fn get_or_start(
        &self,
        start: impl FnOnce() -> Result<Arc<ClientRetirement>, String>,
    ) -> Result<Arc<ClientRetirement>, String> {
        if let Some(owner) = self.owner.get() {
            return Ok(owner.clone());
        }
        let _initializing = self.initialize.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(owner) = self.owner.get() {
            return Ok(owner.clone());
        }
        let owner = start()?;
        // This is the sole setter, serialized by initialize. Failure leaves
        // OnceLock empty; concurrent admissions can never start duplicate owners.
        assert!(
            self.owner.set(owner.clone()).is_ok(),
            "serialized retirement initialization"
        );
        Ok(owner)
    }
}

impl ClientRetirement {
    pub(super) fn shared() -> Result<Arc<Self>, String> {
        static OWNER: ClientRetirementInitializer = ClientRetirementInitializer::new();
        OWNER.get_or_start(|| {
            Self::start_with(|worker| {
                thread::Builder::new()
                    .name("chat-client-retire".into())
                    .spawn(worker)
            })
        })
    }

    pub(super) fn for_client(id: TerminalId) -> Result<Arc<Self>, String> {
        #[cfg(test)]
        if tests::fail_retirement_start(id) {
            return Self::start_with(|_| {
                Err(io::Error::other("fixture retirement worker startup failed"))
            });
        }
        #[cfg(not(test))]
        let _ = id;
        Self::shared()
    }

    pub(super) fn start_with(
        spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> io::Result<JoinHandle<()>>,
    ) -> Result<Arc<Self>, String> {
        let owner = Arc::new(Self {
            incoming: Mutex::new(None),
            wake: std::sync::Condvar::new(),
            worker: Mutex::new(None),
        });
        let running = owner.clone();
        // No client payload or connection thread has been admitted yet. A spawn
        // failure drops only this empty startup state and returns a real error.
        let worker = spawn(Box::new(move || running.run())).map_err(|error| error.to_string())?;
        *owner.worker.lock().unwrap_or_else(|p| p.into_inner()) = Some(worker);
        Ok(owner)
    }

    pub(super) fn enqueue(&self, mut retired: RetirementJob) {
        let mut incoming = self.incoming.lock().unwrap_or_else(|p| p.into_inner());
        *retired.next_mut() = incoming.take();
        *incoming = Some(retired);
        drop(incoming);
        self.wake.notify_one();
    }

    pub(super) fn run(&self) {
        let mut waiting = None;
        loop {
            let incoming = {
                let mut incoming = self.incoming.lock().unwrap_or_else(|p| p.into_inner());
                while incoming.is_none() && waiting.is_none() {
                    incoming = self.wake.wait(incoming).unwrap_or_else(|p| p.into_inner());
                }
                incoming.take()
            };
            // Both lists are owned only by this worker. No scan, join, trace or
            // payload destruction holds the short UI handoff mutex.
            for mut list in [incoming, waiting.take()] {
                while let Some(mut retired) = list {
                    list = retired.next_mut().take();
                    if retired.ready() {
                        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            retired.finish()
                        }))
                        .is_err()
                        {
                            // Each node is unlinked first: an ordinary payload
                            // destructor panic cannot drop or strand later jobs.
                            // Rust abort/double-panic behavior is unchanged.
                            tracing::error!("chat client retirement payload panicked");
                        }
                    } else {
                        *retired.next_mut() = waiting.take();
                        waiting = Some(retired);
                    }
                }
            }
            if waiting.is_some() {
                let incoming = self.incoming.lock().unwrap_or_else(|p| p.into_inner());
                if incoming.is_none() {
                    drop(
                        self.wake
                            .wait_timeout(incoming, Duration::from_millis(10))
                            .unwrap_or_else(|p| p.into_inner()),
                    );
                }
            }
        }
    }
}
