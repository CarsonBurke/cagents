//! Ending a Codex a person runs by hand in a terminal, so that its
//! conversation can go on in chat.
//!
//! Such a Codex runs its conversation in its own process. Chat can't join it,
//! and must not start a second writer beside it. Ending it leaves what the
//! person quitting it would: a terminal that ended, which resumes its exact
//! conversation, and which the window continues in chat.

use super::*;
use crate::{
    agent::ActivityState,
    model::agent_recovery::{
        AgentProcess, CodexConversationRefusal, bind_session, codex_live_conversation,
        hint_from_launch,
    },
    terminal::TerminalHandle,
};

#[cfg(all(test, target_os = "linux"))]
#[path = "end_codex_tests.rs"]
mod tests;

const WORKING: &str = "Codex is working in this terminal. Switch once it has finished.";
const NOT_CODEX: &str = "Codex isn't running in the foreground of this terminal.";

/// Ends the Codex of `terminal` and answers with what resumes its
/// conversation. A refusal leaves it running.
pub(in crate::host) fn end_codex(
    host: &SharedHost,
    terminal: TerminalId,
) -> Result<String, ProtocolError> {
    let handle = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        // A chat's own terminal view shares its server, and switches to it.
        if state.chats.contains_key(&terminal) {
            return Err(error("This terminal already belongs to a chat"));
        }
        state
            .terminals
            .get(&terminal)
            .ok_or_else(|| error("This terminal no longer exists"))?
            .handle
            .clone()
    };
    let seen = Conversation::of(&handle)?;
    seen.require_startable(host)?;
    // Freeze exactly its processes before the last look at what they do.
    // Dropping the guard on any refusal lets them go on.
    let mut frozen = handle
        .prepare_upgrade()
        .map_err(|error| retryable_unavailable(error.to_string()))?;
    if !frozen.only_agent_tree(seen.process.pid) {
        return Err(retryable_unavailable(
            "This terminal also runs something else. Finish that first, then switch.",
        ));
    }
    if Conversation::of(&handle)? != seen {
        return Err(retryable_unavailable(
            "This terminal's conversation changed while it was read. Switch again.",
        ));
    }
    remember(host, terminal, &handle, &seen.hint)?;
    stop_source(&handle, &mut frozen)?;
    Ok(seen.hint)
}

/// The conversation an idle Codex holds, and the launch that resumes it.
#[derive(PartialEq, Eq)]
struct Conversation {
    process: AgentProcess,
    launch: chat::Launch,
    hint: String,
}

impl Conversation {
    fn of(handle: &TerminalHandle) -> Result<Self, ProtocolError> {
        let observation = handle
            .observe_conversation()
            .map_err(retryable_unavailable)?;
        let process = observation
            .agent
            .filter(|process| process.provider == Provider::Codex)
            .ok_or_else(|| retryable_unavailable(NOT_CODEX))?;
        let remote =
            |argument: &String| argument == "--remote" || argument.starts_with("--remote=");
        if process.launch.arguments.iter().any(remote) {
            return Err(error(
                "This Codex keeps its conversation on another server, so chat can't take it over.",
            ));
        }
        let id = codex_live_conversation(&process).map_err(|refusal| {
            retryable_unavailable(match refusal {
                CodexConversationRefusal::None => {
                    "Codex hasn't started a conversation in this terminal yet. Send it a message, then switch."
                }
                CodexConversationRefusal::Unclear => {
                    "Codex has more than one conversation open here. Quit it, then open the one you want from Resume chat."
                }
            })
        })?;
        if observation
            .reported_session
            .is_some_and(|reported| reported.id != id)
        {
            return Err(retryable_unavailable(
                "This terminal's conversation changed while it was read. Switch again.",
            ));
        }
        match crate::agent::observe::codex_activity(&process) {
            Some(ActivityState::Idle) => {}
            Some(ActivityState::Working) => return Err(retryable_unavailable(WORKING)),
            _ => {
                return Err(retryable_unavailable(
                    "cagents can't tell whether Codex has finished. Quit it, then open the chat from Resume chat.",
                ));
            }
        }
        let recipe = bind_session(&process.recovery, &id).ok_or_else(|| {
            unavailable(
                "This Codex was started with options chat can't use, so it stays a terminal.",
            )
        })?;
        let hint = hint_from_launch(&recipe).ok_or_else(|| {
            unavailable(
                "This Codex was started with options chat can't use, so it stays a terminal.",
            )
        })?;
        Ok(Self {
            process,
            launch: chat::Launch {
                provider: Provider::Codex,
                recipe,
                session_id: Some(id),
                draft_model: None,
            },
            hint,
        })
    }

    /// Checks what a start would refuse anyway, while there is still a
    /// terminal to keep.
    fn require_startable(&self, host: &SharedHost) -> Result<(), ProtocolError> {
        super::super::account_lifecycle::ensure_launch(
            host,
            &self.launch.recipe.working_directory,
            &self.launch.recipe.environment,
            &Default::default(),
            true,
        )?;
        // Only the options are checked: nothing listens there or is started.
        chat::protocol::codex::create_with_listener_for_start(
            &self.launch,
            std::path::PathBuf::from("/unused"),
        )
        .map(drop)
        .map_err(setup_error)
    }
}

/// Keeps the conversation with the terminal, so that it is still at hand if
/// the window never hears the answer.
fn remember(
    host: &SharedHost,
    terminal: TerminalId,
    handle: &TerminalHandle,
    hint: &str,
) -> Result<(), ProtocolError> {
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    let record = state
        .terminals
        .get_mut(&terminal)
        .ok_or_else(|| error("This terminal no longer exists"))?;
    if record.set_resume_hint(Some(hint)) {
        state
            .presentation
            .set_resume_hint(terminal, handle, Some(hint.to_owned()));
        if let Some(updates) = host.services().terminal_metadata() {
            updates.offer(terminal);
        }
        state.inventory_generation += 1;
    }
    Ok(())
}
