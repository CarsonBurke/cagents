//! How a conversation's last turn ended, as the stamp that closes a settled
//! transcript says it: "Finished 5 min ago", "Stopped 2 min ago". The
//! desktop and the phone read it from here, so they say the same.

use super::{Item, Role, Snapshot, ToolStatus};
use std::sync::Arc;

/// How the conversation's last turn ended, as its stamp and status say it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TurnOutcome {
    Finished,
    /// An ordinary finish beside an error that still stands.
    FinishedWithError,
    /// The person stopped it, in the words its stopped step and the
    /// timeline's marker use.
    Stopped,
    Failed,
    /// It ended without its provider saying how: its work may have
    /// finished, partly or not at all.
    Unknown,
}

impl TurnOutcome {
    /// How a turn that finished with `snapshot` ended, as its provider said.
    pub fn of(snapshot: &Snapshot) -> Self {
        match snapshot.detail.as_str() {
            super::TURN_INTERRUPTED => Self::Stopped,
            super::TURN_OUTCOME_UNKNOWN => Self::Unknown,
            super::TURN_FAILED => Self::Failed,
            _ => Self::Finished,
        }
    }

    /// The outcome kept for a turn that ended as this, once `snapshot`
    /// says how it stands now. The provider can say how a turn ended after
    /// it came to rest: only that account of the same turn moves an
    /// ordinary finish, and a later notice does not.
    pub fn since(self, snapshot: &Snapshot) -> Self {
        match (self, Self::of(snapshot)) {
            (Self::Finished, later @ (Self::Stopped | Self::Failed | Self::Unknown)) => later,
            (kept, _) => kept,
        }
    }

    /// The outcome said beside an error that still stands: an ordinary
    /// finish is said to have one, and any other outcome already says more.
    pub fn with_error(self, errs: bool) -> Self {
        if self == Self::Finished && errs {
            Self::FinishedWithError
        } else {
            self
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Finished => "Finished",
            Self::FinishedWithError => "Finished with error",
            Self::Stopped => "Stopped",
            Self::Failed => "Failed",
            Self::Unknown => "Outcome unknown",
        }
    }

    /// The caption closing a settled transcript, given when the turn ended
    /// as it reads in a sentence: "Finished 5 min ago". A turn whose outcome
    /// is unknown only ended, so it says that, then what is not known.
    pub fn caption(self, when: &str) -> String {
        match self {
            Self::Unknown => format!("Ended {when} · outcome unknown"),
            outcome => format!("{} {when}", outcome.label()),
        }
    }
}

/// The newest time in the last exchange of `items`. A provider may not
/// say when each message came, but an earlier exchange's time would pass
/// for this one's.
pub fn last_active(items: &[Arc<Item>]) -> Option<u64> {
    for item in items.iter().rev() {
        // What cagents says of the conversation is no part of its work, and
        // a step seen running here stopped as its provider went, which may
        // be long after its last work. One read from history has no start.
        if item.role == Role::System
            || (item.started_at.is_some() && item.content.status() == Some(ToolStatus::Stopped))
        {
            continue;
        }
        if item.at.is_some() || item.role == Role::User {
            return item.at;
        }
    }
    None
}

/// Whether the conversation in `snapshot` has come to rest, so its last
/// turn's outcome closes the transcript: nothing later is still to load,
/// the agent has finished, and no message waits to be sent.
pub fn settled(snapshot: &Snapshot) -> bool {
    !snapshot.has_later && snapshot.has_finished() && snapshot.queued_messages.is_empty()
}

/// Whether `snapshot` reports an error that still stands as its own: one
/// the agent carried on past is a notice, not an error.
pub fn reports_error(snapshot: &Snapshot) -> bool {
    snapshot
        .error
        .as_deref()
        .is_some_and(|message| !super::failure::is_notice(message))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ended(detail: &str) -> Snapshot {
        Snapshot {
            detail: detail.into(),
            ..Snapshot::default()
        }
    }

    #[test]
    fn a_turn_ends_as_its_provider_said() {
        assert_eq!(TurnOutcome::of(&ended("")), TurnOutcome::Finished);
        assert_eq!(
            TurnOutcome::of(&ended(crate::chat::TURN_INTERRUPTED)),
            TurnOutcome::Stopped
        );
        assert_eq!(
            TurnOutcome::of(&ended(crate::chat::TURN_OUTCOME_UNKNOWN)),
            TurnOutcome::Unknown
        );
        assert_eq!(TurnOutcome::of(&ended("Turn failed")), TurnOutcome::Failed);
        assert_eq!(
            TurnOutcome::Finished.with_error(true),
            TurnOutcome::FinishedWithError
        );
        assert_eq!(TurnOutcome::Failed.with_error(true), TurnOutcome::Failed);
    }

    #[test]
    fn only_the_providers_later_account_moves_an_ordinary_finish() {
        let stopped = ended(crate::chat::TURN_INTERRUPTED);
        assert_eq!(TurnOutcome::Finished.since(&stopped), TurnOutcome::Stopped);
        // Codex comes to rest on an error before it says the turn failed.
        assert_eq!(
            TurnOutcome::Finished.since(&ended(crate::chat::TURN_FAILED)),
            TurnOutcome::Failed
        );
        assert_eq!(
            TurnOutcome::Finished.since(&ended("Ready")),
            TurnOutcome::Finished
        );
        assert_eq!(
            TurnOutcome::Failed.since(&stopped),
            TurnOutcome::Failed,
            "a turn that failed stays failed"
        );
        assert_eq!(
            TurnOutcome::Stopped.since(&ended("Turn failed")),
            TurnOutcome::Stopped
        );
    }
}
