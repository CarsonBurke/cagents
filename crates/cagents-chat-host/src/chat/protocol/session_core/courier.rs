//! Single-flight courier steer tracking shared across providers (`Claude`,
//! `Codex`, and `Acp`).

use crate::chat::runtime::Rejection;
use std::borrow::Borrow;

/// Tracks a single in-flight courier steer, its settled outcome waiting for the
/// runtime actor to consume, the turn key that refused steering (so that turn
/// is not asked repeatedly), and whether an unrun steer is lost on close.
#[derive(Debug)]
pub(crate) struct CourierSteerSlot<TurnKey, const UNRUN_AT_CLOSE: bool = false> {
    in_flight: bool,
    outcome: Option<Result<(), Rejection>>,
    refused_turn: Option<TurnKey>,
}

impl<TurnKey, const UNRUN_AT_CLOSE: bool> Default for CourierSteerSlot<TurnKey, UNRUN_AT_CLOSE> {
    fn default() -> Self {
        Self {
            in_flight: false,
            outcome: None,
            refused_turn: None,
        }
    }
}

impl<TurnKey, const UNRUN_AT_CLOSE: bool> CourierSteerSlot<TurnKey, UNRUN_AT_CLOSE> {
    pub(crate) fn is_in_flight(&self) -> bool {
        self.in_flight
    }

    pub(crate) fn has_outcome(&self) -> bool {
        self.outcome.is_some()
    }

    pub(crate) fn unrun_at_close(&self) -> bool {
        UNRUN_AT_CLOSE && self.in_flight
    }

    /// Whether a new courier steer may be admitted for `current_turn`.
    pub(crate) fn can_steer<Q>(&self, current_turn: Option<&Q>) -> bool
    where
        TurnKey: Borrow<Q>,
        Q: ?Sized + PartialEq,
    {
        !self.in_flight
            && self.outcome.is_none()
            && !current_turn.is_some_and(|turn| {
                self.refused_turn
                    .as_ref()
                    .is_some_and(|refused| refused.borrow() == turn)
            })
    }

    /// Marks a courier steer as in flight.
    pub(crate) fn begin(&mut self) {
        self.in_flight = true;
    }

    /// Marks the in-flight courier steer as delivered to the provider.
    pub(crate) fn accept(&mut self) {
        self.in_flight = false;
        self.outcome = Some(Ok(()));
    }

    /// Marks the in-flight courier steer as rejected, optionally remembering
    /// `refused_turn` so the same turn is not steered again.
    pub(crate) fn reject(&mut self, rejection: Rejection, refused_turn: Option<TurnKey>) {
        self.in_flight = false;
        if let Some(turn) = refused_turn {
            self.refused_turn = Some(turn);
        }
        self.outcome = Some(Err(rejection));
    }

    /// Settles the in-flight courier steer with `outcome`, recording
    /// `refused_turn` when `outcome` is `Err`.
    pub(crate) fn settle(&mut self, outcome: Result<(), Rejection>, refused_turn: Option<TurnKey>) {
        self.in_flight = false;
        if outcome.is_err()
            && let Some(turn) = refused_turn
        {
            self.refused_turn = Some(turn);
        }
        self.outcome = Some(outcome);
    }

    /// Consumes the settled outcome for the runtime actor.
    pub(crate) fn take_outcome(&mut self) -> Option<Result<(), Rejection>> {
        self.outcome.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_flight_and_turn_refusal_lifecycle() {
        let mut slot = CourierSteerSlot::<String, true>::default();
        assert!(slot.can_steer(Some("turn-1")));
        assert!(!slot.is_in_flight());
        assert!(!slot.unrun_at_close());

        slot.begin();
        assert!(slot.is_in_flight());
        assert!(slot.unrun_at_close());
        assert!(!slot.can_steer(Some("turn-1")));

        slot.reject(Rejection::Refused("busy".into()), Some("turn-1".into()));
        assert!(!slot.is_in_flight());
        assert!(!slot.unrun_at_close());
        assert!(slot.has_outcome());
        assert!(!slot.can_steer(Some("turn-2")));
        assert!(matches!(
            slot.take_outcome(),
            Some(Err(Rejection::Refused(_)))
        ));
        assert!(slot.take_outcome().is_none());

        // Refused turn cannot be steered again, but the next turn can.
        assert!(!slot.can_steer(Some("turn-1")));
        assert!(slot.can_steer(Some("turn-2")));

        slot.begin();
        slot.accept();
        assert_eq!(slot.take_outcome(), Some(Ok(())));
        assert!(slot.can_steer(Some("turn-2")));
    }

    #[test]
    fn unrun_at_close_is_false_when_disabled() {
        let mut slot = CourierSteerSlot::<String>::default();
        slot.begin();
        assert!(slot.is_in_flight());
        assert!(!slot.unrun_at_close());
    }
}
