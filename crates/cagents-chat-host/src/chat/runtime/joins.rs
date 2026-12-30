//! The daemon may let go of a chat while holding the very lock its worker's
//! last update takes. Only an explicit Close waits on its caller. Otherwise a
//! fixed pair of threads joins completed workers and disposes of their stores
//! and any native holders, outside the host.
//!
//! Count from before spawn, not from the last handle's drop. Even a handle
//! still in use after its record was removed must settle before a handoff.

use super::LocalActor;
use std::{
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Instant,
};

// This bounds cleanup, independently of the user's provider limit. Leave
// room for readers and predecessors alongside a full roster of providers.
const CAPACITY: usize =
    crate::native_chat_capacity::MAX_LIMIT as usize + crate::terminal_ipc::MAX_CHAT_CAPACITY_ROWS;

/// All local workers of one daemon, including any no longer in its inventory.
#[derive(Clone, Default)]
pub struct LocalWorkers(Arc<Group>);

#[derive(Default)]
struct Group {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    sender: Option<crossbeam_channel::Sender<Job>>,
    stranded: Vec<Job>,
    reserved: usize,
    pending: usize,
    sealed: bool,
    unconfirmed: bool,
}

impl LocalWorkers {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn reserve(&self) -> Result<Arc<Ready>, String> {
        let mut state = self.state();
        if state.sealed {
            return Err("The daemon is shutting down. No new chat can start.".into());
        }
        if state.reserved >= CAPACITY {
            return Err("Waiting for earlier chat workers to finish cleaning up".into());
        }
        if state.sender.is_none() {
            // No actor has been admitted if either thread fails to start.
            // Dropping the sender also stops any lane that did start.
            let (sender, receiver) = crossbeam_channel::bounded::<Job>(CAPACITY);
            for lane in 0..2 {
                let receiver = receiver.clone();
                thread::Builder::new()
                    .name(format!("chat-worker-join-{lane}"))
                    .spawn(move || {
                        while let Ok(job) = receiver.recv() {
                            job.finish();
                        }
                    })
                    .map_err(|error| format!("Cannot start chat worker cleanup: {error}"))?;
            }
            state.sender = Some(sender);
        }
        state.pending += 1;
        state.reserved += 1;
        Ok(Arc::new(Ready {
            permit: Some(Permit {
                workers: self.clone(),
                joined: AtomicBool::new(false),
            }),
            actor: OnceLock::new(),
        }))
    }

    /// Called only once exit is committed. A start admitted earlier still
    /// has its place, even if it hasn't installed a worker yet.
    pub fn seal(&self) {
        self.state().sealed = true;
    }

    pub fn pending(&self) -> usize {
        self.state().pending
    }

    /// An elapsed deadline never takes custody from the original join.
    pub fn wait_until(&self, deadline: Instant) -> Result<(), String> {
        let mut state = self.state();
        while state.pending != 0 {
            if !state.stranded.is_empty() {
                return Err("Chat worker cleanup unavailable; original owner retained".into());
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(format!(
                    "{} local chat worker(s) are still shutting down",
                    state.pending
                ));
            };
            state = self
                .0
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        if state.unconfirmed {
            return Err("A local chat worker ended without confirming provider cleanup".into());
        }
        Ok(())
    }
}

/// Exactly two references: the last public handle and the first local of
/// the worker body. Whichever is dropped last, including on unwind, sends
/// the job. A worker can even give up its last handle in its own callback.
pub(super) struct Ready {
    permit: Option<Permit>,
    actor: OnceLock<Box<LocalActor>>,
}

impl Ready {
    pub(super) fn retire(&self, actor: Box<LocalActor>) {
        assert!(self.actor.set(actor).is_ok());
    }

    /// An explicit close has joined the worker itself. The chat can retain
    /// its final snapshot and store without holding up daemon exit.
    pub(super) fn settled(&self, confirmed: bool) {
        self.permit.as_ref().unwrap().settled(confirmed);
    }
}

impl Drop for Ready {
    fn drop(&mut self) {
        let Some(actor) = self.actor.take() else {
            // Startup failed before constructing the handle.
            return;
        };
        let permit = self.permit.take().unwrap();
        let workers = permit.workers.clone();
        let mut state = workers.state();
        // One job at most per reservation. A job owns that reservation
        // through disposal, so a full queue here is impossible.
        let sender = state.sender.as_ref().unwrap();
        if let Err(error) = sender.try_send(Job { actor, permit }) {
            // Never run a blocking destructor on the caller, even if every
            // lane failed. Keep the original and its outstanding ticket.
            state.stranded.push(error.into_inner());
            state.unconfirmed = true;
            workers.0.changed.notify_all();
        }
    }
}

struct Permit {
    workers: LocalWorkers,
    joined: AtomicBool,
}

impl Permit {
    fn settled(&self, confirmed: bool) {
        let mut state = self.workers.state();
        if !confirmed {
            state.unconfirmed = true;
        }
        if !self.joined.swap(true, Ordering::AcqRel) {
            state.pending -= 1;
            self.workers.0.changed.notify_all();
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        // This includes a launch abandoned before a worker was started.
        let mut state = self.workers.state();
        state.reserved -= 1;
        if !*self.joined.get_mut() {
            state.pending -= 1;
            self.workers.0.changed.notify_all();
        }
    }
}

struct Job {
    actor: Box<LocalActor>,
    permit: Permit,
}

impl Job {
    fn finish(self) {
        let Self { mut actor, permit } = self;
        let settled = permit.joined.load(Ordering::Acquire);
        let finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let worker = actor.worker.get_mut().unwrap_or_else(|p| p.into_inner());
            let confirmed = match worker.thread.take() {
                Some(worker) => worker.join().is_ok() && actor.completed.load(Ordering::Acquire),
                // A previous close consumed the handle. An unsuccessful
                // holder RPC must not be mistaken for a completed close.
                None => settled && !worker.panicked,
            };
            // Holder::drop can itself wait on a provider. Only now can the
            // last reference to it and to the transcript cache be released.
            drop(actor);
            confirmed
        }));
        if !matches!(finished, Ok(true)) {
            permit.settled(false);
            tracing::error!("A dropped chat worker did not confirm provider cleanup");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_abandoned_start_returns_the_last_cleanup_slot() {
        let workers = LocalWorkers::default();
        // Model the other residents without creating thousands of chats.
        workers.state().reserved = CAPACITY - 1;
        let reservation = workers.reserve().unwrap();
        assert!(workers.reserve().is_err());
        assert_eq!(workers.pending(), 1);
        drop(reservation);
        workers.wait_until(Instant::now()).unwrap();
        let retry = workers.reserve().unwrap();
        assert_eq!(workers.state().reserved, CAPACITY);
        drop(retry);
        assert_eq!(workers.state().reserved, CAPACITY - 1);
    }
}
