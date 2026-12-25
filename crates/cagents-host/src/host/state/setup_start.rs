//! The one start of a new worktree's setup commands.
//!
//! The window reserves the terminal's ID from this daemon and saves its pane.
//! The daemon starts it once, if the setup file and its trust still say exactly
//! the same. Anything else that would run a setup recipe is refused: a restarted
//! daemon knows none of the IDs an earlier one reserved.
//!
//! Only a window asks for this start (`CompletePendingTerminal`). An agent runs
//! the commands in its own shell with `cagents work setup run`.
use super::super::agent_execution;
use super::*;
use crate::worktree_setup::SetupError;

/// Admits the first start of the setup terminal `session`: for a saved pane,
/// under an ID this daemon reserved and nothing has started with.
pub(super) fn admit(
    shared: &SharedHost,
    session: &TerminalSession,
    pane: Option<crate::model::CardId>,
) -> Result<(), ProtocolError> {
    let unused = agent_execution::registry(shared).is_ok_and(|registry| {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .terminal_id_unused(session.id)
    });
    if pane.is_some()
        && session.predecessor.is_none()
        && session.recovery_origin.is_none()
        && unused
    {
        Ok(())
    } else {
        Err(already_started())
    }
}

pub(super) fn already_started() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::InvalidRequest,
        "The setup commands didn't start. cagents starts them only once for a new worktree, and it either tried already or restarted its background service before they could start. To run them, open a terminal in the worktree and enter `cagents work setup run .`",
        false,
    )
}

/// Reads the setup file and its trust again, right before `recipe` would run.
/// Neither the registry nor HostState may be locked: this runs Git.
pub(super) fn confirm(recipe: &crate::model::LaunchRecipe) -> Result<(), ProtocolError> {
    const REVIEW: &str = "Open a terminal in the worktree. Read them with `cagents work setup show`, trust them with `cagents work setup trust`, then enter `cagents work setup run .`";
    let cancel = crate::process::CancellationToken::new();
    crate::worktree_setup::confirm(recipe, &cancel).map_err(|error| {
        let message = match error {
            SetupError::ConfigChanged => format!(
                "The setup commands changed after this worktree was created, so they didn't run. {REVIEW}"
            ),
            SetupError::TrustRequired => {
                format!("The setup commands aren't trusted any more, so they didn't run. {REVIEW}")
            }
            error => format!(
                "cagents couldn't check the setup commands again, so they didn't run: {}. Once that is fixed, open a terminal in the worktree and enter `cagents work setup run .`",
                error.to_string().trim_end_matches('.')
            ),
        };
        ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
    })
}

#[cfg(test)]
mod tests;
