//! What an agent may change about a saved bot by itself, and what is for the
//! person to approve. This is the only place that decides it, for every client.
use std::path::Path;

use crate::{
    agent_execution::permission::{Ceiling, Tier},
    automations::{Definition, PromptScope},
};

/// The agent that asks.
pub(super) struct Caller<'a> {
    pub(super) ceiling: &'a Ceiling,
    /// It runs in a sandbox that a bot's runs wouldn't keep to.
    pub(super) sandboxed: bool,
    /// The project it works in. None for a bot at work in a folder of its own.
    pub(super) project: Option<&'a Path>,
}

/// Why the person is to approve saving `new` over `saved`, or None where the
/// agent may do it itself: the bot that comes of it can do no more than the
/// agent can. What the bot could do before doesn't matter to that, since
/// whoever writes a bot's instructions uses everything it may do.
pub(super) fn beyond(
    saved: &Definition,
    new: &Definition,
    caller: &Caller<'_>,
) -> Option<&'static str> {
    // First, whatever the agent may do: it could loosen its own reviewer.
    if saved.has_permission_prompt() || new.has_permission_prompt() {
        return Some("The bot answers permission prompts");
    }
    if caller.sandboxed {
        return Some("The agent runs in a sandbox, and the bot doesn't");
    }
    let mode = new.agent.permission_mode.as_deref();
    let within = match mode {
        // It follows the provider's settings, whatever they say by then.
        None => caller.ceiling.tier() == Tier::Full,
        // One completed from the agent's own mode, as a Codex policy without
        // a sandbox is, says less than the bot needs to be held to it.
        Some(mode) => caller
            .ceiling
            .child(new.agent.provider, Some(mode))
            .is_ok_and(|held| held == mode),
    };
    if !within {
        return Some("The bot may do more than the agent without asking");
    }
    if (new.has_shell_command() || new.precheck.is_some())
        && (caller.ceiling.tier() != Tier::Full || caller.ceiling.sandbox().is_some())
    {
        return Some("The bot runs a command, and the agent has to ask before it runs one");
    }
    if new
        .all_triggers()
        .any(|when| when.scope() == Some(PromptScope::Everywhere))
    {
        return Some("The bot works in every project");
    }
    if new.is_project_agnostic() != saved.is_project_agnostic() {
        return Some("The bot moves into or out of a project");
    }
    let (place, was) = (&new.agent.target, &saved.agent.target);
    let own = match caller.project {
        Some(project) if !new.is_project_agnostic() => place.repository == project,
        _ => place == was,
    };
    (!own).then_some("The bot works in another folder than the agent")
}

#[cfg(test)]
mod tests;
