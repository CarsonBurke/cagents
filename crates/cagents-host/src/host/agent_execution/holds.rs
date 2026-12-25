//! What a later version marked as needing it; see `model/execution/holds.rs`.
//! No provider starts for such an agent, whoever asks for it. One that already
//! runs is left to its work.

use super::registry;
use crate::{
    agent::Provider,
    host::state::SharedHost,
    model::{LaunchRecipe, TerminalId, TerminalSession},
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
};

pub(super) const NEEDS_NEWER: &str =
    "This agent needs a newer version of cagents. Update cagents to go on with it.";

/// Whether a provider may start as one of `sessions`, to go on with
/// `conversation` if it names one.
pub(in crate::host) fn admit(
    host: &SharedHost,
    sessions: impl IntoIterator<Item = TerminalId>,
    conversation: Option<&str>,
) -> Result<(), ProtocolError> {
    // A host without a registry has no agents.
    let Ok(registry) = registry(host) else {
        return Ok(());
    };
    let refused = |reason: String, retryable| {
        ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, reason, retryable)
    };
    let waits = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .conversation_waits_for_newer(sessions, conversation)
        .map_err(|error| refused(error, true))?;
    if waits {
        return Err(refused(NEEDS_NEWER.into(), false));
    }
    Ok(())
}

/// Whether the terminal `session` may start `recipe`. A console only shows the
/// provider of its agent, and starts none.
pub(in crate::host) fn admit_terminal(
    host: &SharedHost,
    session: &TerminalSession,
    recipe: &LaunchRecipe,
) -> Result<(), ProtocolError> {
    if Provider::launched(recipe).is_none() {
        return Ok(());
    }
    let sessions = [
        Some(session.id),
        session.predecessor,
        session.recovery_origin,
    ];
    let conversation = crate::upgrade::exact_conversation(recipe).map(|(_, id)| id.to_string());
    admit(
        host,
        sessions.into_iter().flatten(),
        conversation.as_deref(),
    )
}
