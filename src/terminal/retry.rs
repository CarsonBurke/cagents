//! Recipe selection for an explicit terminal Retry. The caller establishes
//! ownership and obtains launch admission before starting the replacement.

use crate::{
    agent::Provider,
    model::{LaunchRecipe, TerminalContinuity, TerminalExit, TerminalId, TerminalSession},
    upgrade::{RecoveryKind, recovery_plan},
};
use std::path::PathBuf;

pub const RETRY_UNAVAILABLE: &str = "cagents can't restart this agent. Its saved command may reopen a conversation the agent has since left, and cagents can't open the agent's conversation picker instead. Open a new terminal to keep working.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relaunch {
    /// Resume the agent's exact saved conversation.
    Resume,
    /// Open the provider's conversation picker.
    Picker(Provider),
    /// Run the saved command from the beginning.
    Rerun,
}

/// Resume a confirmed conversation or rerun the saved command. A command
/// that can reopen a conversation the agent has left needs a safe picker.
pub fn relaunch(
    session: &TerminalSession,
    saved: &LaunchRecipe,
) -> Result<(LaunchRecipe, Relaunch), String> {
    if let Some(recipe) = session.agent_resume_recipe() {
        return Ok((recipe, Relaunch::Resume));
    }
    if !session.resume_hint.as_deref().is_some_and(|hint| {
        crate::model::agent_recovery::reopens_unconfirmed_conversation(hint, saved)
    }) {
        return Ok((saved.clone(), Relaunch::Rerun));
    }
    recovery_plan(session)
        .map_err(|_| RETRY_UNAVAILABLE.to_owned())
        .and_then(classify_recovery)
}

fn classify_recovery(
    (recipe, kind): (LaunchRecipe, RecoveryKind),
) -> Result<(LaunchRecipe, Relaunch), String> {
    let relaunch = match kind {
        RecoveryKind::Exact => Relaunch::Resume,
        RecoveryKind::Shell => Relaunch::Rerun,
        RecoveryKind::Picker => Relaunch::Picker(
            Provider::recognize_launch(&recipe).ok_or_else(|| RETRY_UNAVAILABLE.to_owned())?,
        ),
    };
    Ok((recipe, relaunch))
}

fn saved_relaunch(session: &TerminalSession) -> (&LaunchRecipe, Option<&TerminalExit>) {
    match &session.continuity {
        TerminalContinuity::RelaunchAvailable { recipe, last_exit } => (recipe, last_exit.as_ref()),
        TerminalContinuity::Exited { last_exit } => (&session.launch, Some(last_exit)),
        TerminalContinuity::Live { .. }
        | TerminalContinuity::DetachedSameBoot { .. }
        | TerminalContinuity::Failed { .. } => (&session.launch, None),
    }
}

pub fn relaunch_plan(session: &TerminalSession) -> Result<Relaunch, String> {
    relaunch(session, saved_relaunch(session).0).map(|(_, plan)| plan)
}

pub fn replacement(source: &TerminalSession, id: TerminalId) -> Result<TerminalSession, String> {
    let (saved, last_exit) = saved_relaunch(source);
    let plan = relaunch(source, saved)?;
    Ok(replacement_session(source, id, plan, last_exit.cloned()))
}

/// A proof-backed loss first tries the normal recovery plan. For an explicit
/// replay of a completed or otherwise unrecoverable command, use the same
/// saved-command safety rules as the window's relaunch.
#[cfg(feature = "host")]
pub fn device_replacement(
    source: &TerminalSession,
    id: TerminalId,
) -> Result<TerminalSession, String> {
    if source.continuity.live_proof().is_some()
        && let Ok(plan) = recovery_plan(source)
    {
        return Ok(replacement_session(
            source,
            id,
            classify_recovery(plan)?,
            None,
        ));
    }
    replacement(source, id)
}

fn replacement_session(
    source: &TerminalSession,
    id: TerminalId,
    (recipe, plan): (LaunchRecipe, Relaunch),
    last_exit: Option<TerminalExit>,
) -> TerminalSession {
    TerminalSession {
        owned_codex_listener: None,
        recovery_origin: Some(source.recovery_origin.unwrap_or(source.id)),
        predecessor: Some(source.id),
        id,
        transcript_path: transcript_path(&recipe, id),
        launch: recipe.clone(),
        resume_hint: (plan == Relaunch::Resume)
            .then(|| source.resume_hint.clone())
            .flatten(),
        continuity: TerminalContinuity::RelaunchAvailable { recipe, last_exit },
    }
}

/// A sign-in can display an authorization code, so it has no transcript.
pub fn transcript_path(recipe: &LaunchRecipe, id: TerminalId) -> Option<PathBuf> {
    if crate::account::login::provider(recipe).is_some() {
        return None;
    }
    crate::instance::project_dirs().map(|dirs| {
        dirs.data_dir()
            .join("transcripts")
            .join(format!("{id}.log"))
    })
}
