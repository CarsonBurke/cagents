//! The one start of a new worktree's setup commands.
//!
//! The window reserves the terminal's ID from this daemon and saves its pane.
//! The daemon starts it once, for the person, if the setup file and its trust
//! still say exactly the same. Anything else that would run a setup recipe is
//! refused: a restarted daemon knows none of the IDs an earlier one reserved.
use super::*;
use crate::worktree_setup::SetupError;

/// Whether this can be the first start of the setup terminal `session`: the
/// person's own, for a saved pane, under an ID this daemon reserved and
/// nothing has started with.
pub(super) fn may_start(
    shared: &SharedHost,
    client_id: ClientId,
    session: &TerminalSession,
    pane: Option<crate::model::CardId>,
) -> bool {
    use super::super::agent_execution;
    pane.is_some()
        && session.predecessor.is_none()
        && session.recovery_origin.is_none()
        && agent_execution::terminals::admit_user(shared, client_id).is_ok()
        && agent_execution::registry(shared).is_ok_and(|registry| {
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .terminal_id_unused(session.id)
        })
}

pub(super) fn interrupted() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::InvalidRequest,
        "Worktree setup was interrupted; review and explicitly resume it instead of replaying its saved recipe",
        false,
    )
}

/// Reads the setup file and its trust again, right before `recipe` would run.
/// Neither the registry nor HostState may be locked: this runs Git.
pub(super) fn confirm(recipe: &crate::model::LaunchRecipe) -> Result<(), ProtocolError> {
    let cancel = crate::process::CancellationToken::new();
    crate::worktree_setup::confirm(recipe, &cancel).map_err(|error| {
        let message = match error {
            SetupError::ConfigChanged => {
                "The setup commands changed after you created this worktree, so they didn't run. Read .cagents/worktree.toml in the project's main checkout, then use `cagents work setup trust` and `cagents work setup run`.".to_owned()
            }
            SetupError::TrustRequired => {
                "The setup commands aren't trusted any more, so they didn't run. Read .cagents/worktree.toml in the project's main checkout, then use `cagents work setup trust` and `cagents work setup run`.".to_owned()
            }
            error => format!(
                "cagents couldn't check the setup commands again, so they didn't run. {error}"
            ),
        };
        ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
    })
}

#[cfg(test)]
mod tests;
