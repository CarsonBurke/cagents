//! The hook a provider in a cagents terminal runs to take its session's
//! messages into its agent's turn.
//!
//! The provider's hook script runs `cagents --terminal-hook PROVIDER EVENT`.
//! A terminal's `PATH` leads with the CLI paired with the daemon serving it,
//! as it does for the agent's own `cagents` commands. The hook asks that
//! daemon for the messages waiting for the session its authority names, and
//! answers the provider in its hook format. It is best effort: whatever
//! fails, it prints nothing and succeeds, so the provider carries on as if no
//! hook ran. It never starts a daemon.

use crate::{
    agent::Provider,
    agent_execution::{AUTHORITY_ENV, Authority, Operation, Reply, mailbox::Hook},
    control::ControlClient,
};
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    io::{self, Read, Write},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// The argument that runs [`entry`].
pub const HOOK_ARG: &str = "--terminal-hook";

/// The most hook input read. Antigravity's is a few hundred bytes.
const MAX_INPUT_BYTES: u64 = 64 * 1024;

/// How long the hook waits for the daemon, connecting included. It runs
/// before every model call, so a busy daemon must not slow the agent; the
/// messages then wait for a later step.
const ANSWER_WAIT: Duration = Duration::from_millis(1500);

/// Set in a cagents terminal's environment, and in no native chat's, whose
/// messages the courier gives it: where the terminal's provider reports its
/// conversation (`agent_recovery::reports::SOCKET_ENV`).
const TERMINAL_MARKER: &str = "CAGENTS_CONVERSATION_SOCKET";

/// Answer a provider's hook when this process was started as one, and say
/// whether it was.
pub fn entry() -> bool {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next().as_deref() != Some(OsStr::new(HOOK_ARG)) {
        return false;
    }
    let provider = arguments
        .next()
        .and_then(|name| Provider::from_program(&name.to_string_lossy()));
    let event = arguments.next();
    let mut input = Vec::new();
    // The provider waits for its input to be read.
    let read = io::stdin()
        .take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut input);
    if read.is_err() || input.len() as u64 > MAX_INPUT_BYTES {
        return true;
    }
    let (Some(provider), Some(event)) = (provider, event) else {
        return true;
    };
    if std::env::var_os(AUTHORITY_ENV).is_none() || std::env::var_os(TERMINAL_MARKER).is_none() {
        return true;
    }
    let Ok(input) = serde_json::from_slice::<Value>(&input) else {
        return true;
    };
    let deadline = Instant::now() + ANSWER_WAIT;
    if let Some(answer) = answer(provider, &event.to_string_lossy(), &input, |take| {
        ask(provider, take, deadline)
    }) {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "{answer}").and_then(|()| stdout.flush());
    }
    true
}

/// Ask the daemon, by `deadline`, for the messages waiting for this session,
/// framed as one prompt when `take`, or only show it that the hook runs.
fn ask(provider: Provider, take: bool, deadline: Instant) -> Option<String> {
    let socket = crate::terminal_ipc::local_daemon_socket_path().ok()?;
    let mut client = ControlClient::connect_before(&socket, deadline).ok()?;
    let take_until_ms = take.then(|| {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let left = deadline.saturating_duration_since(Instant::now());
        u64::try_from((now + left).as_millis()).unwrap_or(u64::MAX)
    });
    match client.agent_before(
        Authority::from_environment(),
        Operation::Hook(Hook {
            provider,
            take_until_ms,
        }),
        Some(deadline),
    ) {
        Ok(Reply::Hook(text)) => text,
        _ => None,
    }
}

/// The provider's answer to `event`, carrying the messages `ask(true)`
/// gives, or nothing when the event cannot carry them or none wait. `ask` is
/// called at most once: with `true` only when the event can carry the
/// messages, as the daemon hands them over for good, and with `false` to show
/// the daemon that the hook runs before any turn could take them.
fn answer(
    provider: Provider,
    event: &str,
    input: &Value,
    ask: impl FnOnce(bool) -> Option<String>,
) -> Option<Value> {
    match provider {
        Provider::Antigravity => antigravity(event, input, ask),
        _ => None,
    }
}

/// Antigravity steps its agent's turn through PreInvocation, before each
/// model call, the first of a turn included. Each can add steps to the turn;
/// a system message is the one it does not present as the user's. Stop runs
/// as a turn ends, and continuing the turn gives its reason to the model as a
/// system message too. SessionStart comes before any turn, so it only shows
/// that the hook runs: what it took would wait unseen until the person
/// prompts, or be lost if they never do. A subagent runs the same hooks for
/// its own conversation; the messages are its lead's, so it takes none.
fn antigravity(
    event: &str,
    input: &Value,
    ask: impl FnOnce(bool) -> Option<String>,
) -> Option<Value> {
    let field = |name| {
        input
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let subagent = field("parentConversationId").is_some()
        || field("rootConversationId")
            .zip(field("conversationId"))
            .is_some_and(|(root, conversation)| root != conversation);
    if subagent {
        return None;
    }
    match event {
        "SessionStart" => {
            ask(false);
            None
        }
        "PreInvocation" => Some(json!({
            "injectSteps": [{ "systemMessage": { "systemMessage": ask(true)? } }]
        })),
        // A turn the person cancelled or that failed is theirs to restart.
        "Stop"
            if input.get("terminationReason").and_then(Value::as_str) == Some("NO_TOOL_CALL") =>
        {
            Some(json!({ "decision": "continue", "reason": ask(true)? }))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// The answer to `event`, and what the daemon was asked: `Some(true)`
    /// to take the messages, `Some(false)` only to see the hook.
    fn answered(event: &str, input: Value) -> (Option<Value>, Option<bool>) {
        let asked = Cell::new(None);
        let answer = answer(Provider::Antigravity, event, &input, |take| {
            asked.set(Some(take));
            take.then(|| "From lead: hello".into())
        });
        (answer, asked.get())
    }

    #[test]
    fn antigravity_steps_carry_messages_as_system_messages() {
        let input = json!({"conversationId": "a", "rootConversationId": "a"});
        assert_eq!(
            answered("PreInvocation", input),
            (
                Some(
                    json!({"injectSteps": [{"systemMessage": {"systemMessage": "From lead: hello"}}]})
                ),
                Some(true)
            )
        );
    }

    #[test]
    fn a_session_start_only_shows_the_hook_runs() {
        assert_eq!(answered("SessionStart", json!({})), (None, Some(false)));
    }

    #[test]
    fn antigravity_continues_only_a_turn_that_finished() {
        assert_eq!(
            answered("Stop", json!({"terminationReason": "NO_TOOL_CALL"})),
            (
                Some(json!({"decision": "continue", "reason": "From lead: hello"})),
                Some(true)
            )
        );
        for reason in ["USER_CANCELED", "ERROR"] {
            assert_eq!(
                answered("Stop", json!({"terminationReason": reason})),
                (None, None)
            );
        }
    }

    #[test]
    fn antigravity_subagents_and_other_events_take_nothing() {
        for subagent in [
            json!({"conversationId": "child", "rootConversationId": "lead"}),
            json!({"conversationId": "child", "parentConversationId": "lead"}),
        ] {
            assert_eq!(answered("PreInvocation", subagent), (None, None));
        }
        assert_eq!(answered("PostToolUse", json!({})), (None, None));
    }

    #[test]
    fn nothing_waiting_answers_nothing() {
        let answer = answer(Provider::Antigravity, "PreInvocation", &json!({}), |_| None);
        assert_eq!(answer, None);
    }

    #[cfg(feature = "host")]
    #[test]
    fn the_terminal_marker_is_where_a_terminal_reports_its_conversation() {
        assert_eq!(
            TERMINAL_MARKER,
            crate::model::agent_recovery::reports::SOCKET_ENV
        );
    }

    #[test]
    fn other_providers_take_nothing() {
        let asked = Cell::new(false);
        let answer = answer(Provider::Claude, "PreInvocation", &json!({}), |_| {
            asked.set(true);
            None
        });
        assert_eq!((answer, asked.get()), (None, false));
    }
}
