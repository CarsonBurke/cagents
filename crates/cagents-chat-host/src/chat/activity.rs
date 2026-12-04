//! Parent turn activity and maintenance, separate from outcome custody.

use super::Event;

#[cfg(test)]
mod tests;

/// The start published for the current parent turn, awaiting or holding
/// confirmation. The adapter decides which provider evidence confirms it.
pub(super) struct StartedTurn {
    confirmed: bool,
}

impl StartedTurn {
    pub(super) fn publish(events: &mut Vec<Event>) -> Self {
        events.push(Event::TurnStarted);
        Self { confirmed: false }
    }

    pub(super) fn confirm(&mut self, events: &mut Vec<Event>) {
        if !std::mem::replace(&mut self.confirmed, true) {
            events.push(Event::TurnStartConfirmed);
        }
    }

    pub(super) fn is_confirmed(&self) -> bool {
        self.confirmed
    }
}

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

    pub(super) fn has_started_turn(&self) -> bool {
        matches!(self.turn, ParentTurn::Started)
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

/// Exact provider turn authority. A correlated active history read may let
/// completion settle that turn without confirming a fresh start. Scalar
/// activity can change without either granting or revoking this authority.
#[derive(Default)]
pub(super) enum NamedTurnBoundary {
    #[default]
    Vacant,
    Retired(String),
    Adopted {
        current: String,
        last_started: Option<String>,
    },
    Started(String),
}

impl NamedTurnBoundary {
    pub(super) fn current(&self) -> Option<&str> {
        match self {
            Self::Adopted { current, .. } | Self::Started(current) => Some(current),
            Self::Vacant | Self::Retired(_) => None,
        }
    }

    pub(super) fn last_started(&self) -> Option<&str> {
        match self {
            Self::Started(id) | Self::Retired(id) => Some(id),
            Self::Adopted { last_started, .. } => last_started.as_deref(),
            Self::Vacant => None,
        }
    }

    /// The caller fenced this history read to its exact conversation and
    /// lifecycle. It can establish completion authority without a start.
    pub(super) fn adopt(&mut self, id: String) {
        if self.current() == Some(id.as_str()) {
            return;
        }
        *self = match self.take_last_started() {
            Some(last) if last == id => Self::Started(last),
            last_started => Self::Adopted {
                current: id,
                last_started,
            },
        };
    }

    /// A live start or its exact request acknowledgement confirms the same
    /// boundary, regardless of which one arrives first.
    pub(super) fn confirm_start(&mut self, id: &str) -> bool {
        if matches!(self, Self::Started(current) if current.as_str() == id) {
            return false;
        }
        let first = self.last_started() != Some(id);
        *self = Self::Started(id.into());
        first
    }

    pub(super) fn retire(&mut self) {
        *self = self.take_last_started().map_or(Self::Vacant, Self::Retired);
    }

    fn take_last_started(&mut self) -> Option<String> {
        match std::mem::take(self) {
            Self::Vacant => None,
            Self::Started(id) | Self::Retired(id) => Some(id),
            Self::Adopted { last_started, .. } => last_started,
        }
    }
}
