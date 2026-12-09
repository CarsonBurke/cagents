//! Gives a provider in a terminal its messages through the hook cagents
//! installs for it.
//!
//! The courier never prompts a terminal, as typing into it could clobber
//! what a person is writing there. A provider that runs cagents' hook asks
//! for the messages waiting for its session before each step of its agent's
//! turn instead, and puts them into the turn itself. The call also shows that
//! the provider runs the hook, so while that process is the terminal's agent
//! a receipt can say that the agent receives the message before its next
//! step.

use super::{SharedHost, caller, registry, wake};
use crate::{
    agent_execution::{
        AcceptanceError, Authority, Lineage, MAX_PROMPT_BYTES,
        mailbox::{FramedPrompt, Hook},
    },
    model::TerminalId,
};
use std::collections::BTreeSet;

/// How long before the hook stops waiting the daemon stops handing messages
/// over, for the reply to reach it.
const REPLY_MARGIN_MS: u64 = 500;

/// The framed messages waiting for the caller, settled as delivered to it,
/// for its hook to put into its agent's turn. `peer` is the process that
/// made the call, which the provider's hook started. Nothing, and no proof of
/// the hook, unless the caller is a session in a terminal whose own agent,
/// a `provider` process, ran that process.
pub(in crate::host) fn take(
    host: &SharedHost,
    authority: &Authority,
    hook: Hook,
    peer: Option<u32>,
) -> Result<Option<String>, AcceptanceError> {
    let (_, session) = caller(host, authority)?;
    let Some(session) = session else {
        return Ok(None);
    };
    let handle = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        // The courier prompts a native conversation, including one whose
        // provider loads the same hooks.
        if state.chats.contains_key(&session) {
            return Ok(None);
        }
        let Some(record) = state.terminals.get(&session) else {
            return Ok(None);
        };
        record.handle.clone()
    };
    let Some(process) = peer
        .and_then(|pid| crate::model::agent_recovery::hook_provider_process(pid, hook.provider))
    else {
        return Ok(None);
    };
    // Only the terminal's own agent: another one it runs, such as `agy -p`
    // as a tool, inherits the session's authority but not its messages.
    let own = |agent: Option<crate::model::agent_recovery::AgentProcess>| {
        agent.is_some_and(|agent| agent.pid == process.pid && agent.start == process.start)
    };
    if !own(handle.cached_agent_process()) && !own(handle.observe_agent_process()) {
        return Ok(None);
    }
    {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if !state
            .terminals
            .get(&session)
            .is_some_and(|record| record.handle.same_worker(&handle))
        {
            return Ok(None);
        }
        state.terminal_hooks.insert(session, process);
    }
    let Some(until) = hook.take_until_ms else {
        return Ok(None);
    };
    let registry = registry(host)?;
    let now = super::super::now();
    let given = {
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let lineage = registry
            .session_lineage(session)?
            .unwrap_or(Lineage(session));
        let waiting = registry.deliverable_to(lineage, now)?;
        let waiting = within_one_prompt(waiting, now);
        // A hook that stopped waiting would drop what it was given.
        if waiting.is_empty() || super::super::now() + REPLY_MARGIN_MS > until {
            return Ok(None);
        }
        let ids: Vec<_> = waiting.iter().map(|message| message.id).collect();
        let settled = registry.hand_messages_to_hook(&ids, session, now)?;
        waiting
            .into_iter()
            .filter(|message| settled.contains(&message.id))
            .collect::<Vec<_>>()
    };
    if given.is_empty() {
        return Ok(None);
    }
    // Inbox attention for these messages is over.
    wake(host);
    Ok(Some(FramedPrompt::batch(&given, now).text))
}

/// The oldest of `waiting` that fit in one prompt, as the courier gives a
/// conversation its messages; the rest wait for the next step.
fn within_one_prompt(
    waiting: Vec<crate::agent_execution::mailbox::Message>,
    now: u64,
) -> Vec<crate::agent_execution::mailbox::Message> {
    let mut bytes = 0;
    let mut together = Vec::with_capacity(waiting.len());
    for message in waiting {
        bytes += crate::agent_execution::mailbox::frame(&message, now).len() + 1;
        if !together.is_empty() {
            bytes += 2; // Blank line between frames.
        }
        // A single message always fits: a body is far smaller than a prompt.
        if bytes > MAX_PROMPT_BYTES && !together.is_empty() {
            break;
        }
        together.push(message);
    }
    together
}

/// The terminals whose own agent showed that it runs cagents' hook and still
/// is their agent. Forgets the rest.
pub(in crate::host) fn hooked_terminals(host: &SharedHost) -> BTreeSet<TerminalId> {
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    let state = &mut *state;
    let terminals = &state.terminals;
    state.terminal_hooks.retain(|id, process| {
        terminals.get(id).is_some_and(|record| {
            record
                .handle
                .cached_agent_process()
                .is_some_and(|agent| agent.pid == process.pid && agent.start == process.start)
        })
    });
    state.terminal_hooks.keys().copied().collect()
}
