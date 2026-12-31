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
        hint_from_launch, native_environment, recipe_from_hint, settings_shared_with,
        unkept_setting,
    },
    terminal::TerminalHandle,
};

#[cfg(all(test, target_os = "linux"))]
#[path = "end_codex_tests.rs"]
mod tests;

const WORKING: &str = "Codex is working in this terminal. Switch again to end its turn, or wait until it has finished.";
const OPTIONS: &str = "This Codex was started with options its chat can't use. To go on without them, quit Codex and open the chat from Resume chat.";
const SHELL: &str = "This Codex's shell has other settings than its chat would, such as an account key. To go on without them, quit Codex and open the chat from Resume chat.";
const PROFILE: &str = "This Codex has full access under a permission profile, and its chat might not keep what the profile denies. To go on anyway, quit Codex and open the chat from Resume chat.";
const NOT_CODEX: &str =
    "Codex isn't running in the foreground of this terminal. Bring it back, then switch.";

/// Ends the Codex of `terminal` and answers with what resumes its
/// conversation. A refusal leaves it running, as one that works is unless
/// `end_turn`.
pub(in crate::host) fn end_codex(
    host: &SharedHost,
    terminal: TerminalId,
    end_turn: bool,
) -> Result<String, ProtocolError> {
    let (handle, explicit) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        // A chat's own terminal view shares its server, and switches to it.
        if state.chats.contains_key(&terminal) {
            return Err(error("This terminal already belongs to a chat"));
        }
        let record = state
            .terminals
            .get(&terminal)
            .ok_or_else(|| error("This terminal no longer exists"))?;
        (
            record.handle.clone(),
            record.session.launch.environment.clone(),
        )
    };
    let seen = Conversation::of(&handle, &explicit, end_turn)?;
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
    if Conversation::of(&handle, &explicit, end_turn)? != seen {
        return Err(retryable_unavailable(
            "This terminal's conversation changed while it was read. Switch again.",
        ));
    }
    // Read while it is stopped, so that nobody chooses another meanwhile.
    if seen.may_lose_denied_paths() {
        return Err(error(PROFILE));
    }
    terminal_origin::remember(host, &seen.launch, &seen.execution)?;
    remember(host, terminal, &handle, &seen)?;
    stop_source(&handle, &mut frozen).map_err(|failure| {
        tracing::warn!(%terminal, error = %failure.message, "Codex didn't end for chat");
        retryable_unavailable(
            "Codex hasn't ended yet, so its chat can't open. Try again in a moment.",
        )
    })?;
    Ok(seen.hint)
}

/// The conversation Codex holds, and the launch that resumes it.
#[derive(PartialEq, Eq)]
struct Conversation {
    process: AgentProcess,
    launch: chat::Launch,
    hint: String,
    execution: BTreeMap<String, String>,
}

impl Conversation {
    /// `explicit` is what the terminal's own launch set in its environment.
    /// Codex has to be idle unless its turn may end.
    fn of(
        handle: &TerminalHandle,
        explicit: &BTreeMap<String, String>,
        end_turn: bool,
    ) -> Result<Self, ProtocolError> {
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
                "This Codex keeps its conversation on another server, where chat can't open it. Go on with it in this terminal.",
            ));
        }
        if let Some(option) = own_setup(&process.launch.arguments) {
            return Err(error(format!(
                "This Codex was started with {option}, which its chat wouldn't keep. To go on without it, quit Codex and open the chat from Resume chat."
            )));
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
            Some(state) if state.is_unfinished() => {
                if !end_turn {
                    return Err(retryable_unavailable(WORKING));
                }
            }
            _ => {
                return Err(retryable_unavailable(
                    "cagents can't tell whether Codex has finished. Quit it, then open the chat from Resume chat.",
                ));
            }
        }
        // The conversation has its own permissions, among them any chosen since
        // Codex started, and goes on with those when its launch names none.
        // [`own_setup`] refused what it wouldn't.
        let mut launch = process.recovery.clone();
        crate::agent::codex::clear_permission_mode(&mut launch.arguments);
        let mut recipe = bind_session(&launch, &id).ok_or_else(|| unavailable(OPTIONS))?;
        // What the daemon has too, such as a key exported at login, its chat
        // has without being given it.
        let mut known = settings_shared_with(&process);
        known.extend(explicit.clone());
        let (durable, execution) =
            native_environment(&process, &known, None).map_err(|failure| {
                tracing::warn!(error = %failure, "Codex's environment can't go with it to chat");
                retryable_unavailable(SHELL)
            })?;
        recipe.environment = durable;
        let hint = hint_from_launch(&recipe).ok_or_else(|| unavailable(OPTIONS))?;
        // The window starts the chat from the hint alone.
        let recipe = recipe_from_hint(&hint).ok_or_else(|| unavailable(OPTIONS))?;
        if let Some(name) = unkept_setting(Provider::Codex, &execution, &recipe.environment) {
            return Err(error(format!(
                "This Codex uses {name} from its shell, which its chat wouldn't have. To go on without it, quit Codex and open the chat from Resume chat."
            )));
        }
        Ok(Self {
            process,
            launch: chat::Launch {
                provider: Provider::Codex,
                recipe,
                session_id: Some(id),
                draft_model: None,
            },
            hint,
            execution,
        })
    }

    /// Whether its chat could go on without what Codex's permission profile
    /// denies. It asks before it does, except in full access.
    fn may_lose_denied_paths(&self) -> bool {
        let home = self.launch.provider.session_root(&self.launch.recipe);
        let id = self.launch.session_id.as_deref();
        home.zip(id)
            .is_some_and(|(home, id)| chat::protocol::codex::may_lose_denied_paths(&home, id))
    }

    /// Checks what a start would refuse anyway, while there is still a
    /// terminal to keep.
    fn require_startable(&self, host: &SharedHost) -> Result<(), ProtocolError> {
        capacity::require_available(&host.lock().unwrap_or_else(|p| p.into_inner()))?;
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

/// The first option in `arguments` that sets Codex up in a way its saved
/// conversation doesn't bring back, so that its chat could do more than it.
///
/// The conversation brings back its approvals, its model and effort, and a
/// sandbox that allows no writes or everything. A permission profile it brings
/// back only where the account's configuration selects the same one. Its
/// standing instructions let it do nothing more.
fn own_setup(arguments: &[String]) -> Option<String> {
    let kept_sandbox = |sandbox: &str| matches!(sandbox, "read-only" | "danger-full-access");
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let (flag, inline) = match argument.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (argument.as_str(), None),
        };
        let mut value = || inline.or_else(|| arguments.next().map(String::as_str));
        let kept = match flag {
            "--profile" | "-p" => false,
            "--sandbox" | "-s" => value().is_some_and(kept_sandbox),
            "--config" | "-c" => value().is_some_and(|setting| {
                match setting
                    .split_once('=')
                    .map(|(key, value)| (key.trim(), value))
                {
                    Some(("approval_policy", _)) => true,
                    Some(("sandbox_mode", sandbox)) => {
                        kept_sandbox(sandbox.trim().trim_matches(['"', '\'']))
                    }
                    _ => crate::chat::fresh::codex_config_carries(setting),
                }
            }),
            _ => true,
        };
        if !kept {
            return Some(flag.into());
        }
    }
    None
}

/// Keeps the conversation with the terminal, so that it is still at hand if
/// the window never hears the answer, and remembers the verified process
/// environment so the chat that takes it over keeps that account.
fn remember(
    host: &SharedHost,
    terminal: TerminalId,
    handle: &TerminalHandle,
    seen: &Conversation,
) -> Result<(), ProtocolError> {
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    let record = state
        .terminals
        .get_mut(&terminal)
        .ok_or_else(|| error("This terminal no longer exists"))?;
    if record.set_resume_hint(Some(&seen.hint)) {
        state
            .presentation
            .set_resume_hint(terminal, handle, Some(seen.hint.clone()));
        if let Some(updates) = host.services().terminal_metadata() {
            updates.offer(terminal);
        }
        state.inventory_generation += 1;
    }
    if let Some(session_id) = seen.launch.session_id.as_deref() {
        state.record_terminal_conversation_origin(
            seen.launch.provider,
            session_id,
            &seen.launch.recipe,
            super::super::state::TerminalConversationOrigin::Exact(
                crate::terminal_ipc::ChatExecutionEnvironment(seen.execution.clone()),
            ),
        );
    }
    Ok(())
}
