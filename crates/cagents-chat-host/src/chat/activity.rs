//! Parent turn activity and maintenance, separate from outcome custody.

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ActivityStamp(u64);

#[derive(Default)]
enum ParentTurn {
    #[default]
    Idle,
    /// The confirmed conversation changed while unscoped live events were
    /// arriving. Wait for a sample issued for the new conversation.
    AwaitingSnapshot,
    /// A snapshot observes work without establishing a turn boundary.
    Observed,
    /// The provider specifically says work will continue, but a start has
    /// not been observed on this connection.
    Continuing,
    Started,
}

#[derive(Default)]
pub(super) struct ParentActivity {
    turn: ParentTurn,
    compacting: bool,
    stamp: ActivityStamp,
}

impl ParentActivity {
    pub(super) fn is_busy(&self) -> bool {
        !matches!(self.turn, ParentTurn::Idle) || self.compacting
    }

    pub(super) fn is_compacting(&self) -> bool {
        self.compacting
    }

    pub(super) fn awaits_snapshot(&self) -> bool {
        matches!(self.turn, ParentTurn::AwaitingSnapshot)
    }

    pub(super) fn stamp(&self) -> ActivityStamp {
        self.stamp
    }

    /// The first start observed for this turn confirms its boundary.
    pub(super) fn start_turn(&mut self) -> bool {
        self.advance();
        !matches!(
            std::mem::replace(&mut self.turn, ParentTurn::Started),
            ParentTurn::Started
        )
    }

    pub(super) fn continue_turn(&mut self) {
        self.advance();
        if !matches!(self.turn, ParentTurn::Started) {
            self.turn = ParentTurn::Continuing;
        }
    }

    pub(super) fn end_turn(&mut self) -> bool {
        self.advance();
        matches!(std::mem::take(&mut self.turn), ParentTurn::Started)
    }

    pub(super) fn set_compacting(&mut self, compacting: bool) {
        self.advance();
        self.compacting = compacting;
    }

    /// A new conversation can use the confirming response's activity if no
    /// live events have intervened. Those events carry no session identity.
    pub(super) fn switch_conversation(
        &mut self,
        requested_at: ActivityStamp,
    ) -> Option<ActivityStamp> {
        let current = requested_at == self.stamp;
        self.advance();
        self.turn = if current {
            ParentTurn::Idle
        } else {
            ParentTurn::AwaitingSnapshot
        };
        self.compacting = false;
        current.then_some(self.stamp)
    }

    /// The caller has already correlated the request and conversation. Its
    /// activity sample describes the time before any intervening live event.
    /// Only a turn boundary can retire a turn established by a live event.
    pub(super) fn observe_snapshot(
        &mut self,
        requested_at: ActivityStamp,
        streaming: Option<bool>,
        compacting: Option<bool>,
    ) {
        if self.stamp != requested_at {
            return;
        }
        let observed_streaming = match self.turn {
            // Keep the initial idle default for older snapshots that omit
            // streaming status. A live boundary in this scope takes priority.
            ParentTurn::AwaitingSnapshot => Some(streaming.unwrap_or(false)),
            ParentTurn::Idle | ParentTurn::Observed => streaming,
            ParentTurn::Continuing | ParentTurn::Started => None,
        };
        if let Some(streaming) = observed_streaming {
            self.turn = if streaming {
                ParentTurn::Observed
            } else {
                ParentTurn::Idle
            };
        }
        if let Some(compacting) = compacting {
            self.compacting = compacting;
        }
    }

    fn advance(&mut self) {
        self.stamp.0 = self.stamp.0.wrapping_add(1);
    }
}
