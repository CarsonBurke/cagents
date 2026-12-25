//! The changes to checkouts here that a window on another computer started
//! and may cancel, by the names those windows gave them.
//!
//! A cancel comes on a connection of its own, so it can overtake its change:
//! one for a change that isn't running is remembered for a while, and the
//! change is cancelled as it arrives.

use crate::{device_service::repository_change::Cancel, process::CancellationToken};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// The cancels remembered for changes yet to arrive. The oldest go first.
const MAX_EARLY: usize = 64;

/// Longer than a window waits for a change's answer, after which its
/// connection is closed.
const REMEMBER_FOR: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub(in crate::host) struct RepositoryChanges(Mutex<Changes>);

#[derive(Default)]
struct Changes {
    running: HashMap<Uuid, CancellationToken>,
    early: VecDeque<(Uuid, Instant)>,
    checkouts: usize,
}

/// A change that can be cancelled until this is dropped.
pub(in crate::host) struct Running {
    changes: Arc<RepositoryChanges>,
    operation: Uuid,
    cancellation: CancellationToken,
}

/// A pull request being checked out, until this is dropped.
#[must_use = "the checkout counts as over when this is dropped"]
pub(in crate::host) struct CheckingOut(Arc<RepositoryChanges>);

impl RepositoryChanges {
    fn changes(&self) -> MutexGuard<'_, Changes> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers `operation`, already cancelled if its cancel came first, or
    /// `None` while one of that name runs.
    pub(in crate::host) fn begin(self: &Arc<Self>, operation: Uuid) -> Option<Running> {
        let cancellation = CancellationToken::new();
        let mut changes = self.changes();
        if changes.running.contains_key(&operation) {
            return None;
        }
        changes.forget_old(Instant::now());
        if let Some(at) = changes.early.iter().position(|(id, _)| *id == operation) {
            changes.early.remove(at);
            cancellation.cancel();
        }
        changes.running.insert(operation, cancellation.clone());
        Some(Running {
            changes: Arc::clone(self),
            operation,
            cancellation,
        })
    }

    /// Registers a checkout, which holds off a shutdown or an upgrade without
    /// holding the control gate. The caller holds shared admission, so one
    /// admitted before it refuses it and a later one sees it.
    pub(in crate::host) fn check_out(self: &Arc<Self>) -> CheckingOut {
        self.changes().checkouts += 1;
        CheckingOut(Arc::clone(self))
    }

    pub(in crate::host) fn checking_out(&self) -> bool {
        self.changes().checkouts > 0
    }

    pub(in crate::host) fn cancel(&self, operation: Uuid) -> Cancel {
        let mut changes = self.changes();
        if let Some(cancellation) = changes.running.get(&operation) {
            cancellation.cancel();
            return Cancel::Stopping;
        }
        let now = Instant::now();
        changes.forget_old(now);
        if !changes.early.iter().any(|(id, _)| *id == operation) {
            if changes.early.len() == MAX_EARLY {
                changes.early.pop_front();
            }
            changes.early.push_back((operation, now));
        }
        Cancel::NotRunning
    }
}

impl Changes {
    fn forget_old(&mut self, now: Instant) {
        self.early
            .retain(|(_, at)| now.saturating_duration_since(*at) < REMEMBER_FOR);
    }
}

impl Running {
    pub(in crate::host) fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.changes.changes().running.remove(&self.operation);
    }
}

impl Drop for CheckingOut {
    fn drop(&mut self) {
        self.0.changes().checkouts -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_cancelled_by_its_own_name_while_it_runs() {
        let changes = Arc::new(RepositoryChanges::default());
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let running = changes.begin(first).unwrap();
        let other = changes.begin(second).unwrap();
        assert!(changes.begin(first).is_none(), "a name is one change's");

        assert_eq!(changes.cancel(first), Cancel::Stopping);
        assert!(running.cancellation().is_cancelled());
        assert!(!other.cancellation().is_cancelled());

        drop(running);
        assert_eq!(changes.cancel(first), Cancel::NotRunning);
    }

    #[test]
    fn a_change_that_panics_is_forgotten() {
        let changes = Arc::new(RepositoryChanges::default());
        let operation = Uuid::new_v4();
        let running = changes.begin(operation).unwrap();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _running = running;
            panic!("Git's reader failed");
        }));
        assert!(panicked.is_err());
        assert_eq!(changes.cancel(operation), Cancel::NotRunning);
    }

    #[test]
    fn a_cancel_that_overtakes_its_change_stops_it_once() {
        let changes = Arc::new(RepositoryChanges::default());
        let operation = Uuid::new_v4();
        assert_eq!(changes.cancel(operation), Cancel::NotRunning);
        assert_eq!(changes.cancel(operation), Cancel::NotRunning);
        let running = changes.begin(operation).unwrap();
        assert!(running.cancellation().is_cancelled());
        assert!(changes.changes().early.is_empty());
    }

    #[test]
    fn a_checkout_counts_until_the_last_one_is_over() {
        let changes = Arc::new(RepositoryChanges::default());
        assert!(!changes.checking_out());
        let first = changes.check_out();
        let second = changes.check_out();
        drop(first);
        assert!(changes.checking_out());
        drop(second);
        assert!(!changes.checking_out());
    }

    #[test]
    fn early_cancels_are_few_and_expire() {
        let changes = RepositoryChanges::default();
        let oldest = Uuid::new_v4();
        changes.cancel(oldest);
        for _ in 0..MAX_EARLY {
            changes.cancel(Uuid::new_v4());
        }
        let mut changes = changes.changes();
        assert_eq!(changes.early.len(), MAX_EARLY);
        assert!(changes.early.iter().all(|(id, _)| *id != oldest));
        changes.forget_old(Instant::now() + REMEMBER_FOR);
        assert!(changes.early.is_empty());
    }
}
