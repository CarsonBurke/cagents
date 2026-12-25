//! The daemon-wide control admission gate.
//!
//! Requests and background effects hold it shared while they act; upgrade,
//! shutdown, close and inventory commits hold it exclusively so they see every
//! effect admitted before them and none while they run.
//!
//! Admission is not a plain reader-writer lock. With a writer-preferring lock,
//! an exclusive request waiting behind one slow shared request (a GitHub read,
//! a provider probe) also holds back every request that arrives after it,
//! including keystrokes to every terminal. A reader-preferring lock, or a
//! writer that only polls for a free gate, lets a steady stream of readers
//! starve shutdown instead. So the gate separates two kinds of shared holder:
//!
//! - Ordinary requests yield to a queued exclusive request, so it is admitted
//!   as soon as the requests already inside finish.
//! - Terminal I/O, which launches nothing and holds the gate only for a
//!   HostState update and a send to a terminal worker, does not wait behind
//!   the requests a queued exclusive request is waiting for. It waits only
//!   while an exclusive holder is inside, and at the moment the gate empties
//!   with one queued, so the queued request takes the first empty gate
//!   instead of losing it to the next keystroke. No client request reaches a
//!   terminal worker while an exclusive request holds the gate.
//!
//! A connection's requests run one at a time, so a request that waits ahead of
//! a keystroke on the same connection delays it just as surely. The snapshot a
//! redraw asks for is therefore admitted as terminal I/O only while its read is
//! queued to the worker, and waits for the frame outside the gate.
//!
//! Exclusive requests choose how they wait:
//!
//! - Operations that must eventually win (shutdown, upgrade, chat release and
//!   return, daemon exit) queue with [`ControlGate::exclusive_until`], holding
//!   back new ordinary requests until their deadline.
//! - Routine operations (closing a terminal, reserving a worktree removal)
//!   wait with [`ControlGate::exclusive_when_free_until`] without queuing, so
//!   they never hold anyone back; under steady traffic they may refuse at
//!   their deadline instead.
//!
//! Client requests have deadlines. Daemon exit and history retirement have
//! no client to ask to retry.
//!
//! An ordinary request whose work takes seconds, such as an account switch,
//! leaves the gate for that part and enters again through [`Shared::gate`], so
//! an exclusive request queued meanwhile holds nobody back for it. Anything
//! can happen in between: the request fences in HostState what must stay as it
//! is, and checks the rest again before it goes on.
//!
//! When another daemon takes this one's place, [`ControlGate::close`] shuts the
//! gate for good. Whoever comes to it afterwards stops there until the process
//! ends, moments later, and a client's request that never got past it is known
//! to have changed nothing (see [`super::parting`]).
//!
//! The gate sits first in the daemon's lock order: control gate, agent gate,
//! registry, HostState. Its own mutex is held only to update the counts, never
//! while acquiring anything else. A thread already holding a shared admission
//! must not take an ordinary one: a queued exclusive request arriving between
//! the two would wait for the first while the second waits for it. It may take
//! terminal I/O, as a request that answers with a snapshot does. Its own hold
//! keeps the shared count above zero, so no exclusive holder can be inside and
//! the gate cannot be empty, and terminal I/O is admitted without waiting.

use std::{
    sync::{Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use super::parting;
use crate::terminal_ipc::{ProtocolError, ProtocolErrorCode};

#[derive(Debug, Default)]
struct Counts {
    shared: usize,
    exclusive: bool,
    /// Queued exclusive requests; ordinary requests yield to them.
    queued: usize,
    /// Exclusive requests waiting without queuing; nobody yields to them.
    unqueued: usize,
    /// Once the current readers leave, reserve the empty gate for the
    /// accept loop to start ordinary cleanup.
    exit_waiting: bool,
    /// Nobody is admitted any more.
    closed: bool,
}

impl Counts {
    fn admits_exclusive(&self) -> bool {
        !self.closed && !self.exclusive && self.shared == 0 && !self.exit_waiting
    }

    fn admits_ordinary(&self) -> bool {
        !self.closed && !self.exclusive && self.queued == 0 && !self.exit_waiting
    }

    /// An empty gate with a request queued is that request's to take.
    fn admits_terminal_io(&self) -> bool {
        !self.closed
            && !self.exclusive
            && !(self.shared == 0 && (self.queued > 0 || self.exit_waiting))
    }

    fn waiters(&mut self, queued: bool) -> &mut usize {
        if queued {
            &mut self.queued
        } else {
            &mut self.unqueued
        }
    }

    fn exclusive_waiters(&self) -> bool {
        self.queued > 0 || self.unqueued > 0
    }
}

#[derive(Debug, Default)]
pub(super) struct ControlGate {
    counts: Mutex<Counts>,
    changed: Condvar,
}

/// Shared admission, released on drop.
#[derive(Debug)]
#[must_use = "admission ends when the guard is dropped"]
pub(super) struct Shared<'gate>(&'gate ControlGate);

/// Shared admission transferred to work that outlives its submitting request.
#[must_use = "admission ends when the guard is dropped"]
pub(super) struct OwnedShared(std::sync::Arc<ControlGate>);

impl<'gate> Shared<'gate> {
    pub(super) fn retain(&self, gate: std::sync::Arc<ControlGate>) -> OwnedShared {
        assert!(std::ptr::eq(self.0, gate.as_ref()));
        gate.counts().shared += 1;
        OwnedShared(gate)
    }

    /// The gate this admission holds, to enter again after giving it up.
    pub(super) fn gate(&self) -> &'gate ControlGate {
        self.0
    }
}

impl OwnedShared {
    /// The gate this admission holds, to enter again after giving it up.
    pub(super) fn gate(&self) -> std::sync::Arc<ControlGate> {
        std::sync::Arc::clone(&self.0)
    }
}

/// Why a client's request stopped waiting without admission.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum WaitFailure {
    Busy,
    Abandoned,
}

// A condition variable wakes for gate changes, not socket changes. Sample
// the peer while a request waits so a vanished writer stops holding back
// ordinary requests even when the current holder is still inside.
const PEER_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// Exclusive admission, released on drop.
#[derive(Debug)]
#[must_use = "admission ends when the guard is dropped"]
pub(super) struct Exclusive<'gate>(&'gate ControlGate);

impl ControlGate {
    fn counts(&self) -> MutexGuard<'_, Counts> {
        // Nothing panics while the counts are held, and every guard releases
        // its admission on unwind, so a poisoned mutex still has exact counts.
        self.counts.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The counts for someone who waits to be admitted. Doesn't return once
    /// the gate has closed.
    fn arrive(&self) -> MutexGuard<'_, Counts> {
        Self::unless_closed(self.counts())
    }

    fn unless_closed(counts: MutexGuard<'_, Counts>) -> MutexGuard<'_, Counts> {
        if counts.closed {
            drop(counts);
            parting::shut_out();
        }
        counts
    }

    fn wait<'a>(
        &self,
        counts: MutexGuard<'a, Counts>,
        at_most: Option<Duration>,
    ) -> MutexGuard<'a, Counts> {
        Self::unless_closed(match at_most {
            None => self.changed.wait(counts).unwrap_or_else(|p| p.into_inner()),
            Some(at_most) => {
                self.changed
                    .wait_timeout(counts, at_most)
                    .unwrap_or_else(|p| p.into_inner())
                    .0
            }
        })
    }

    fn admit_shared(&self, mut counts: MutexGuard<'_, Counts>) -> Shared<'_> {
        counts.shared += 1;
        parting::admitted();
        Shared(self)
    }

    fn admit_exclusive(&self, mut counts: MutexGuard<'_, Counts>) -> Exclusive<'_> {
        counts.exclusive = true;
        parting::admitted();
        Exclusive(self)
    }

    /// Shuts the gate for good. Until `polite_until` that waits for a moment
    /// when nobody is inside, then it holds back new ordinary requests, and at
    /// `deadline` it leaves behind whoever is still there. If it is `called_off`
    /// by then, the gate stays open, and this returns false.
    pub(super) fn close(
        &self,
        polite_until: Instant,
        deadline: Instant,
        called_off: impl Fn() -> bool,
    ) -> bool {
        let alone = self
            .exclusive_when_free_until(polite_until)
            .or_else(|| self.exclusive_until(deadline));
        // Whoever calls it off does so from inside or is about to come in.
        if called_off() {
            return false;
        }
        if alone.is_none() {
            tracing::warn!("the control gate closes with requests still inside");
        }
        self.counts().closed = true;
        // Nobody is let in by its release.
        std::mem::forget(alone);
        self.changed.notify_all();
        true
    }

    /// Whether nobody is admitted any more, because this daemon ends for
    /// another one.
    pub(super) fn is_closed(&self) -> bool {
        self.counts().closed
    }

    fn enter_shared(&self, admits: fn(&Counts) -> bool) -> Shared<'_> {
        let mut counts = self.arrive();
        while !admits(&counts) {
            counts = self.wait(counts, None);
        }
        let shared = self.admit_shared(counts);
        #[cfg(test)]
        self.changed.notify_all();
        shared
    }

    /// Ordinary shared admission. Waits while an exclusive request holds the
    /// gate or is queued for it.
    pub(super) fn shared(&self) -> Shared<'_> {
        self.enter_shared(Counts::admits_ordinary)
    }

    /// Inspection and connection teardown can proceed without admission once
    /// ordinary exit reserves the gate.
    pub(super) fn shared_or_exit(&self) -> Option<Shared<'_>> {
        let mut counts = self.arrive();
        while !counts.admits_ordinary() {
            if counts.exit_waiting {
                return None;
            }
            counts = self.wait(counts, None);
        }
        Some(self.admit_shared(counts))
    }

    /// Ordinary shared admission for a wire request whose client stops
    /// listening at `deadline` and can leave before it. The peer check also
    /// runs just before granting the gate, including when it is already free.
    pub(super) fn shared_until_while_connected(
        &self,
        deadline: Instant,
        abandoned: impl Fn() -> bool,
    ) -> Result<Shared<'_>, WaitFailure> {
        let mut counts = self.arrive();
        loop {
            if abandoned() {
                return Err(WaitFailure::Abandoned);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(WaitFailure::Busy);
            }
            if counts.admits_ordinary() {
                let shared = self.admit_shared(counts);
                #[cfg(test)]
                self.changed.notify_all();
                return Ok(shared);
            }
            counts = self.wait(counts, Some(remaining.min(PEER_CHECK_INTERVAL)));
        }
    }

    /// Shared admission for terminal I/O. Never waits behind the requests a
    /// queued exclusive request is waiting for, only for that request itself.
    pub(super) fn terminal_io(&self) -> Shared<'_> {
        self.enter_shared(Counts::admits_terminal_io)
    }

    /// Ordinary shared admission only if it would not wait.
    pub(super) fn try_shared(&self) -> Option<Shared<'_>> {
        let counts = self.counts();
        if !counts.admits_ordinary() {
            return None;
        }
        Some(self.admit_shared(counts))
    }

    /// Exclusive admission only if the gate is free now.
    pub(super) fn try_exclusive(&self) -> Option<Exclusive<'_>> {
        let counts = self.counts();
        if !counts.admits_exclusive() {
            return None;
        }
        Some(self.admit_exclusive(counts))
    }

    /// Keep the accept loop responsive until the current holders leave,
    /// while reserving the next empty gate for the daemon's exit barrier.
    pub(super) fn exit_exclusive(&self, listener_available: bool) -> Option<Exclusive<'_>> {
        if !listener_available {
            // A fatal listener error leaves no socket to serve while waiting.
            self.counts().exit_waiting = false;
            return Some(self.exclusive());
        }
        let mut counts = self.counts();
        if counts.closed {
            return None;
        }
        if counts.exclusive || counts.shared != 0 {
            if !counts.exit_waiting {
                counts.exit_waiting = true;
                self.changed.notify_all();
            }
            return None;
        }
        counts.exit_waiting = false;
        counts.exclusive = true;
        Some(Exclusive(self))
    }

    /// Queued exclusive admission once the shared holders inside have left, or
    /// `None` at `deadline`. While it waits, new ordinary requests wait for it.
    pub(super) fn exclusive_until(&self, deadline: Instant) -> Option<Exclusive<'_>> {
        self.enter_exclusive(Some(deadline), true, None).ok()
    }

    /// Queued admission for a wire request. The nonblocking peer check also
    /// runs just before granting the gate, including when it is already free.
    pub(super) fn exclusive_until_while_connected(
        &self,
        deadline: Instant,
        abandoned: impl Fn() -> bool,
    ) -> Result<Exclusive<'_>, WaitFailure> {
        self.enter_exclusive(Some(deadline), true, Some(&abandoned))
    }

    /// Exclusive admission whenever the gate is next free, or `None` at
    /// `deadline`. It holds back no other request while it waits.
    pub(super) fn exclusive_when_free_until(&self, deadline: Instant) -> Option<Exclusive<'_>> {
        self.enter_exclusive(Some(deadline), false, None).ok()
    }

    /// Background retirement waits for a gap without delaying new requests.
    pub(super) fn exclusive_when_free(&self) -> Exclusive<'_> {
        self.enter_exclusive(None, false, None)
            .expect("an exclusive wait without a deadline cannot expire")
    }

    /// Queued exclusive admission without a deadline. Only for daemon exit,
    /// which must win and has no client to ask to retry.
    pub(super) fn exclusive(&self) -> Exclusive<'_> {
        self.enter_exclusive(None, true, None)
            .expect("an exclusive wait without a deadline cannot expire")
    }

    /// Exclusive requests waiting without queuing, for tests to know a
    /// request has reached its wait.
    #[cfg(test)]
    pub(super) fn unqueued_waiters(&self) -> usize {
        self.counts().unqueued
    }

    #[cfg(test)]
    pub(super) fn wait_for_shared_admission(&self, timeout: Duration) -> bool {
        self.wait_for_counts(timeout, |counts| counts.shared > 0)
    }

    #[cfg(test)]
    pub(super) fn wait_for_queued_exclusive(&self, timeout: Duration) -> bool {
        self.wait_for_counts(timeout, |counts| counts.queued > 0)
    }

    #[cfg(test)]
    fn wait_for_counts(&self, timeout: Duration, ready: impl Fn(&Counts) -> bool) -> bool {
        let (counts, _) = self
            .changed
            .wait_timeout_while(self.counts(), timeout, |counts| !ready(counts))
            .unwrap_or_else(|error| error.into_inner());
        ready(&counts)
    }

    fn enter_exclusive(
        &self,
        deadline: Option<Instant>,
        queue: bool,
        abandoned: Option<&dyn Fn() -> bool>,
    ) -> Result<Exclusive<'_>, WaitFailure> {
        let mut counts = self.arrive();
        *counts.waiters(queue) += 1;
        #[cfg(test)]
        self.changed.notify_all();
        let failure = loop {
            if abandoned.is_some_and(|abandoned| abandoned()) {
                break WaitFailure::Abandoned;
            }
            // A waiter can wake to a free gate after its deadline.
            let remaining =
                deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if remaining == Some(Duration::ZERO) {
                break WaitFailure::Busy;
            }
            if counts.admits_exclusive() && (queue || counts.queued == 0) {
                *counts.waiters(queue) -= 1;
                return Ok(self.admit_exclusive(counts));
            }
            let at_most = remaining.map(|remaining| {
                if abandoned.is_some() {
                    remaining.min(PEER_CHECK_INTERVAL)
                } else {
                    remaining
                }
            });
            counts = self.wait(counts, at_most);
        };
        *counts.waiters(queue) -= 1;
        let released = queue && counts.queued == 0;
        drop(counts);
        if released {
            // Requests held back for this one may enter now.
            self.changed.notify_all();
        }
        Err(failure)
    }
}

impl ControlGate {
    fn release_shared(&self) {
        let mut counts = self.counts();
        counts.shared -= 1;
        let empty = counts.shared == 0;
        let notify_waiters = empty && counts.exclusive_waiters();
        let wake_exit = empty && counts.exit_waiting;
        drop(counts);
        if notify_waiters {
            self.changed.notify_all();
        }
        if wake_exit {
            crate::daemon::wake();
        }
    }
}

impl Drop for Shared<'_> {
    fn drop(&mut self) {
        self.0.release_shared();
    }
}

impl Drop for OwnedShared {
    fn drop(&mut self) {
        self.0.release_shared();
    }
}

impl Drop for Exclusive<'_> {
    fn drop(&mut self) {
        let mut counts = self.0.counts();
        counts.exclusive = false;
        let wake_exit = counts.exit_waiting;
        drop(counts);
        self.0.changed.notify_all();
        if wake_exit {
            crate::daemon::wake();
        }
    }
}

/// The retryable refusal for a request the gate did not admit in time.
pub(super) fn busy() -> ProtocolError {
    ProtocolError::daemon_busy()
}

/// The refusal for a request its client took back before it changed anything.
pub(super) fn withdrawn() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::NotAdmitted,
        "The client withdrew the request while it was waiting for the daemon",
        false,
    )
}

impl From<WaitFailure> for ProtocolError {
    fn from(failure: WaitFailure) -> Self {
        match failure {
            WaitFailure::Busy => busy(),
            WaitFailure::Abandoned => withdrawn(),
        }
    }
}

#[cfg(test)]
mod tests;
