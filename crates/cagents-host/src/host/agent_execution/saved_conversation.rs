//! Starts an agent on a conversation its provider keeps in its history, for
//! the person who picked it from a list of them away from a window
//! ([`Destination::Saved`](crate::agent_execution::Destination::Saved)).
//!
//! The registry refuses one that is already open, as it accepts the agent and
//! again as it commits the launch
//! ([`Registry::reserve_agent_launch`](crate::host::model::Registry)).
use crate::{agent_execution::Saved, chat::Session};

/// Refuses a conversation whose transcript is gone.
pub(super) fn require_transcript(saved: &Saved) -> Result<(), String> {
    if cagents_conversation_history::transcript_missing(&saved.transcript) {
        return Err("This conversation's saved transcript is gone".into());
    }
    Ok(())
}

/// What `fresh`, a new session on the account that keeps `saved`, launches as
/// to go on with it.
pub(super) fn session(fresh: &Session, saved: &Saved) -> Result<Session, String> {
    cagents_conversation_history::catalog::resumed(
        fresh,
        &saved.conversation,
        &fresh.launch.recipe.working_directory,
        Some(&saved.transcript),
    )
    .ok_or_else(|| "This provider can't go on with a saved conversation".into())
}
