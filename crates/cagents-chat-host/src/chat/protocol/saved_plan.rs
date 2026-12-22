//! The plan a saved conversation opens with.
use crate::chat::PlanStep;

/// The plan a conversation's saved records leave, read as its live snapshot
/// reads their events: a turn that ends without changing the plan puts it
/// away, and every saved turn has ended, so only one its last turn changed is
/// pinned again. A plan published as it already stood is no change.
#[derive(Debug, Default)]
pub(super) struct SavedPlan {
    steps: Vec<PlanStep>,
    /// Whether the turn being read changed it.
    current: bool,
}

impl SavedPlan {
    pub fn turn_started(&mut self) {
        self.current = false;
    }

    pub fn publish(&mut self, steps: Vec<PlanStep>) {
        if self.steps != steps {
            self.steps = steps;
            self.current = true;
        }
    }

    /// The plan to pin, once every record is read.
    pub fn pinned(self) -> Option<Vec<PlanStep>> {
        (self.current && !self.steps.is_empty()).then_some(self.steps)
    }
}
