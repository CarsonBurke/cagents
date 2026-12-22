//! Starts an agent on a conversation its provider keeps in its history, for
//! the person who picked it from a list of them away from a window
//! ([`Destination::Saved`](crate::agent_execution::Destination::Saved)).
//!
//! The start itself refuses a conversation some process of this daemon runs
//! ([`super::super::chat::start_execution`]). What it can't see is a pane
//! whose provider stopped: its conversation reopens in that pane, and
//! starting it here as well would leave two panes writing one transcript.
use super::SharedRegistry;
use crate::{
    agent::Provider,
    agent_execution::{HostedSession, Saved},
    chat::Session,
    model::CardKind,
};

/// Refuses a conversation an open pane or agent already has, or one whose
/// transcript is gone.
pub(super) fn require_unopened(
    registry: &SharedRegistry,
    provider: Provider,
    saved: &Saved,
) -> Result<(), String> {
    if cagents_conversation_history::transcript_missing(&saved.transcript) {
        return Err("This conversation's saved transcript is gone".into());
    }
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let model = registry.model()?;
    let holds = |session: &Session| {
        session.launch.provider == provider
            && session.launch.session_id.as_deref() == Some(saved.conversation.as_str())
    };
    let shown = model
        .views
        .iter()
        .flat_map(|view| &view.panes)
        .any(|pane| matches!(&pane.kind, CardKind::Chat(session) if holds(session)));
    let owned = model.agents.iter().any(|agent| {
        !agent.closed
            && matches!(&agent.session, Some(HostedSession::Chat(session)) if holds(session))
    });
    if shown || owned {
        return Err("This conversation is already open; go on with it there".into());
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
