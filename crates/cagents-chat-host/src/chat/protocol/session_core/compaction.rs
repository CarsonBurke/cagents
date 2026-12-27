//! Shared compaction gating state machine across provider protocol adapters.

/// Lifecycle phase of a conversation's compaction operation.
///
/// - [`Idle`](Self::Idle): no compaction request is pending or running.
/// - [`Requested`](Self::Requested): a compaction command has been sent and
///   awaits provider confirmation / start (blocking new work admission).
/// - [`Running`](Self::Running): the provider has reported compaction in
///   progress.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum CompactionPhase<Req = (), Run = ()> {
    #[default]
    Idle,
    Requested(Req),
    Running(Run),
}

/// Canonical compaction gate tracking `Idle | Requested | Running` and
/// exposing the standard `pending()`, `compacting()`, and
/// `admission_pending()` queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompactionGate<Req = (), Run = ()> {
    phase: CompactionPhase<Req, Run>,
}

impl<Req, Run> Default for CompactionGate<Req, Run> {
    fn default() -> Self {
        Self {
            phase: CompactionPhase::Idle,
        }
    }
}

impl<Req, Run> CompactionGate<Req, Run> {
    /// Whether a compaction request is in flight awaiting confirmation or
    /// settlement.
    pub(crate) fn pending(&self) -> bool {
        matches!(self.phase, CompactionPhase::Requested(_))
    }

    /// Whether the provider is actively compacting.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn compacting(&self) -> bool {
        matches!(self.phase, CompactionPhase::Running(_))
    }

    /// Whether compaction blocks admitting new work (`Requested | Running`).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn admission_pending(&self) -> bool {
        !matches!(self.phase, CompactionPhase::Idle)
    }

    pub(crate) fn request(&mut self, meta: Req) {
        self.phase = CompactionPhase::Requested(meta);
    }

    pub(crate) fn start_running(&mut self, meta: Run) {
        self.phase = CompactionPhase::Running(meta);
    }

    pub(crate) fn requested(&self) -> Option<&Req> {
        match &self.phase {
            CompactionPhase::Requested(meta) => Some(meta),
            CompactionPhase::Idle | CompactionPhase::Running(_) => None,
        }
    }

    pub(crate) fn requested_mut(&mut self) -> Option<&mut Req> {
        match &mut self.phase {
            CompactionPhase::Requested(meta) => Some(meta),
            CompactionPhase::Idle | CompactionPhase::Running(_) => None,
        }
    }

    pub(crate) fn running(&self) -> Option<&Run> {
        match &self.phase {
            CompactionPhase::Running(meta) => Some(meta),
            CompactionPhase::Idle | CompactionPhase::Requested(_) => None,
        }
    }

    /// Takes the pending request metadata, returning to [`CompactionPhase::Idle`].
    /// Leaves a [`CompactionPhase::Running`] phase untouched.
    pub(crate) fn take_requested(&mut self) -> Option<Req> {
        if !self.pending() {
            return None;
        }
        match std::mem::take(&mut self.phase) {
            CompactionPhase::Requested(meta) => Some(meta),
            CompactionPhase::Idle | CompactionPhase::Running(_) => unreachable!(),
        }
    }

    /// Clears a [`CompactionPhase::Requested`] phase back to `Idle`, leaving
    /// `Running` untouched.
    pub(crate) fn clear_requested(&mut self) -> bool {
        self.take_requested().is_some()
    }

    /// Clears a [`CompactionPhase::Running`] phase back to `Idle`, leaving
    /// `Requested` untouched.
    pub(crate) fn clear_running(&mut self) -> bool {
        if self.compacting() {
            self.phase = CompactionPhase::Idle;
            true
        } else {
            false
        }
    }

    /// Clears a [`CompactionPhase::Running`] phase back to `Idle` when
    /// `predicate` matches its metadata.
    pub(crate) fn finish_running_if(&mut self, predicate: impl FnOnce(&Run) -> bool) -> bool {
        if self.running().is_some_and(predicate) {
            self.phase = CompactionPhase::Idle;
            true
        } else {
            false
        }
    }

    pub(crate) fn reset(&mut self) {
        self.phase = CompactionPhase::Idle;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_transitions_and_canonical_queries() {
        let mut gate = CompactionGate::<u64, (&'static str, &'static str)>::default();
        assert!(!gate.pending());
        assert!(!gate.compacting());
        assert!(!gate.admission_pending());

        gate.request(42);
        assert!(gate.pending());
        assert!(!gate.compacting());
        assert!(gate.admission_pending());
        assert_eq!(gate.requested(), Some(&42));
        assert_eq!(gate.running(), None);

        // Clearing running while Requested is a no-op.
        assert!(!gate.clear_running());
        assert!(gate.pending());

        gate.start_running(("turn-1", "item-1"));
        assert!(!gate.pending());
        assert!(gate.compacting());
        assert!(gate.admission_pending());
        assert_eq!(gate.requested(), None);
        assert_eq!(gate.running(), Some(&("turn-1", "item-1")));

        // Clearing requested while Running is a no-op.
        assert!(!gate.clear_requested());
        assert!(gate.compacting());

        // Mismatched item does not clear Running; matching item does.
        assert!(!gate.finish_running_if(|(t, i)| *t == "turn-1" && *i == "other"));
        assert!(gate.compacting());
        assert!(gate.finish_running_if(|(t, i)| *t == "turn-1" && *i == "item-1"));
        assert!(!gate.pending());
        assert!(!gate.compacting());
        assert!(!gate.admission_pending());
    }

    #[test]
    fn take_requested_and_reset_clear_state() {
        let mut gate = CompactionGate::<String>::default();
        gate.request("req-1".into());
        assert_eq!(gate.take_requested().as_deref(), Some("req-1"));
        assert!(!gate.pending());
        assert!(!gate.admission_pending());

        gate.request("req-2".into());
        gate.reset();
        assert!(!gate.admission_pending());
    }
}
