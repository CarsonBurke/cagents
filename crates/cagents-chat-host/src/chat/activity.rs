//! Parent turn activity and maintenance, separate from outcome custody.

use super::Event;
use crate::{agent_execution::ProviderEvent, model::RunId, notifications::Kind};

#[cfg(test)]
mod tests;

/// A provider may reserve a turn before it has proved the start. Keep that
/// distinction through the projection so an optimistic start cannot confirm
/// a queued prompt or take custody of an interrupt.
#[derive(Default)]
pub(super) enum TurnStart {
    #[default]
    Vacant,
    Reserved,
    Submitted(String),
    Confirmed,
}

impl TurnStart {
    pub(super) fn is_started(&self) -> bool {
        !matches!(self, Self::Vacant)
    }

    pub(super) fn is_confirmed(&self) -> bool {
        matches!(self, Self::Confirmed)
    }

    pub(super) fn begin(&mut self) -> bool {
        if self.is_started() {
            return false;
        }
        *self = Self::Reserved;
        true
    }

    /// A local prompt has been staged. An advisory idle observation
    /// cannot release its input custody before the provider answers.
    pub(super) fn submit(&mut self, request: String) {
        if !self.is_confirmed() {
            *self = Self::Submitted(request);
        }
    }

    pub(super) fn is_submitted(&self, request: &str) -> bool {
        matches!(self, Self::Submitted(id) if id == request)
    }

    pub(super) fn needs_result(&self) -> bool {
        matches!(self, Self::Submitted(_) | Self::Confirmed)
    }

    pub(super) fn confirm(&mut self) -> bool {
        !std::mem::replace(self, Self::Confirmed).is_confirmed()
    }

    pub(super) fn reset(&mut self) {
        *self = Self::Vacant;
    }
}

/// Boundary facts the adapter has qualified for this conversation. A
/// finished outcome can arrive after the activity has moved to another turn.
pub(super) enum TurnBoundary {
    Started,
    StartConfirmed,
    Settled,
    Finished { key: Option<String>, outcome: Kind },
}

impl TurnBoundary {
    pub(super) fn publish(self, events: &mut Vec<Event>) {
        events.push(match self {
            Self::Started => Event::TurnStarted,
            Self::StartConfirmed => Event::TurnStartConfirmed,
            Self::Settled => Event::TurnSettled,
            Self::Finished { key, outcome } => Event::TurnFinished { key, outcome },
        });
    }
}

/// Receipt facts remain tied to their managed run even after the parent can
/// take more input. This is the only projection to the public event codec.
pub(super) enum RunActivity {
    Started {
        key: String,
    },
    Scope,
    Settled,
    Finished {
        outcome: Kind,
    },
    /// Retire the exact run at this boundary, freezing its capture in place.
    Interrupted,
}

impl RunActivity {
    pub(super) fn event(self, run: RunId) -> Event {
        let event = match self {
            Self::Started { key } => ProviderEvent::Started { key },
            Self::Scope => ProviderEvent::Scope,
            Self::Settled => ProviderEvent::Settled,
            Self::Finished { outcome } => ProviderEvent::Finished { outcome },
            Self::Interrupted => ProviderEvent::Finished {
                outcome: Kind::Interrupted,
            },
        };
        Event::Execution { run, event }
    }

    pub(super) fn publish(self, run: RunId, events: &mut Vec<Event>) {
        events.push(self.event(run));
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
    /// A confirmed parent is between provider loops.
    Paused,
    Active(TurnStart),
}

#[derive(Default)]
pub(super) struct ParentActivity {
    turn: ParentTurn,
    compacting: bool,
    reserved: bool,
    stamp: ActivityStamp,
}

impl ParentActivity {
    pub(super) fn is_busy(&self) -> bool {
        self.turn_is_busy() || self.compacting || self.reserved
    }

    pub(super) fn turn_is_busy(&self) -> bool {
        !matches!(self.turn, ParentTurn::Idle)
    }

    pub(super) fn status(&self, detail: impl Into<String>) -> Event {
        Event::Status {
            busy: self.is_busy(),
            detail: detail.into(),
        }
    }

    /// Local work can reserve admission independently of the provider's
    /// turn, for example while waiting for queued input to start.
    pub(super) fn set_reserved(&mut self, reserved: bool) {
        if self.reserved != reserved {
            self.advance();
            self.reserved = reserved;
        }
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

    /// The local prompt owns admission before the provider confirms it.
    pub(super) fn reserve_turn(&mut self) -> bool {
        if matches!(self.turn, ParentTurn::Active(_) | ParentTurn::Paused) {
            return false;
        }
        self.advance();
        self.turn = ParentTurn::Active(TurnStart::Reserved);
        true
    }

    pub(super) fn turn_started(&self) -> bool {
        matches!(
            self.turn,
            ParentTurn::Active(TurnStart::Confirmed) | ParentTurn::Paused
        )
    }

    pub(super) fn paused(&self) -> bool {
        matches!(self.turn, ParentTurn::Paused)
    }

    /// A decoder has qualified proof of a previously reserved turn.
    pub(super) fn confirm_turn(&mut self) -> bool {
        if let ParentTurn::Active(start) = &mut self.turn
            && start.confirm()
        {
            self.advance();
            return true;
        }
        false
    }

    /// A provider start can also establish a turn without a local reservation.
    pub(super) fn start_turn(&mut self) -> bool {
        self.advance();
        !matches!(
            std::mem::replace(&mut self.turn, ParentTurn::Active(TurnStart::Confirmed)),
            ParentTurn::Active(TurnStart::Confirmed) | ParentTurn::Paused
        )
    }

    pub(super) fn continue_turn(&mut self) {
        self.advance();
        self.turn = match std::mem::take(&mut self.turn) {
            ParentTurn::Active(TurnStart::Confirmed) | ParentTurn::Paused => ParentTurn::Paused,
            reserved @ ParentTurn::Active(_) => reserved,
            _ => ParentTurn::Continuing,
        };
    }

    pub(super) fn end_turn(&mut self) -> bool {
        self.advance();
        matches!(
            std::mem::take(&mut self.turn),
            ParentTurn::Active(TurnStart::Confirmed) | ParentTurn::Paused
        )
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
        self.reserved = false;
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
            ParentTurn::Continuing | ParentTurn::Paused | ParentTurn::Active(_) => None,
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
    /// The provider reported an error in this turn, which ended its activity.
    /// Its completion still says how it ended, unless other work comes first.
    Errored {
        turn: String,
        last_started: Option<String>,
    },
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
            Self::Vacant | Self::Retired(_) | Self::Errored { .. } => None,
        }
    }

    /// The turn an error ended, while its completion is still to come.
    pub(super) fn errored(&self) -> Option<&str> {
        match self {
            Self::Errored { turn, .. } => Some(turn),
            _ => None,
        }
    }

    pub(super) fn last_started(&self) -> Option<&str> {
        match self {
            Self::Started(id) | Self::Retired(id) => Some(id),
            Self::Adopted { last_started, .. } | Self::Errored { last_started, .. } => {
                last_started.as_deref()
            }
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

    /// Retires the current turn, keeping its name for its completion.
    pub(super) fn end_on_error(&mut self) {
        *self = match std::mem::take(self) {
            Self::Started(id) => Self::Errored {
                turn: id.clone(),
                last_started: Some(id),
            },
            Self::Adopted {
                current,
                last_started,
            } => Self::Errored {
                turn: current,
                last_started,
            },
            ended => ended,
        };
    }

    fn take_last_started(&mut self) -> Option<String> {
        match std::mem::take(self) {
            Self::Vacant => None,
            Self::Started(id) | Self::Retired(id) => Some(id),
            Self::Adopted { last_started, .. } | Self::Errored { last_started, .. } => last_started,
        }
    }
}
