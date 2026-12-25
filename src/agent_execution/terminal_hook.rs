//! The hook a provider in a cagents terminal runs to take its session's
//! messages into its agent's turn.
//!
//! The provider's hook script runs `cagents --terminal-hook PROVIDER EVENT`.
//! A terminal's `PATH` leads with the CLI paired with the daemon serving it,
//! as it does for the agent's own `cagents` commands. The hook asks that
//! daemon for the messages waiting for the session its authority names, and
//! answers the provider in its hook format. It is best effort: whatever
//! fails, it prints nothing and succeeds, so the provider carries on as if no
//! hook ran. It never starts a daemon. A terminal that outlived the daemon it
//! began under keeps its `PATH`, so the hook goes on as the serving version's
//! where the two no longer understand each other.

#[cfg(feature = "host")]
pub mod launch;

use crate::{
    agent::Provider,
    agent_execution::{AUTHORITY_ENV, Authority, Operation, Reply, mailbox::Hook},
    control::ControlClient,
    terminal_ipc::named::{Operation as _, TerminalHookActivity},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    io::{self, Read, Write},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// The argument that runs [`entry`]. It stays valid for good, with a provider
/// and an event after it; see [`crate::serving_version`].
pub const HOOK_ARG: &str = "--terminal-hook";

/// Tool hooks can include the tool's input and result. Retain only the fields
/// used to route the event, with a separate bound on the wire payload.
const MAX_INPUT_BYTES: u64 = 8 * 1024 * 1024;

/// How long the hook waits for the daemon from its start on, connecting
/// included. It runs before every model call, so a busy daemon must not slow
/// the agent; the messages then wait for a later step.
const ANSWER_WAIT: Duration = Duration::from_millis(1500);

/// How much of that it waits for the daemon to say which version it is.
/// Another version's hook then begins its own wait, and both have to end before
/// the provider gives up on them (`launch::TIMEOUT_SECS`): the daemon counts
/// what it handed over by then as delivered.
const VERSION_WAIT: Duration = Duration::from_millis(300);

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
    let deadline = Instant::now() + ANSWER_WAIT;
    let provider = arguments
        .next()
        .and_then(|name| Provider::from_program(&name.to_string_lossy()));
    let event = arguments.next();
    let hosted =
        std::env::var_os(AUTHORITY_ENV).is_some() && std::env::var_os(TERMINAL_MARKER).is_some();
    // Before the event is read, which the other version then finds untouched.
    if hosted && let Some(cli) = crate::serving_version::cli(VERSION_WAIT) {
        crate::serving_version::become_cli(&cli, std::env::args_os().skip(1));
    }
    let mut stdin = io::stdin().lock();
    let input = match (provider, event) {
        (Some(provider), Some(event)) if hosted => {
            let mut bounded = (&mut stdin).take(MAX_INPUT_BYTES + 1);
            let input = serde_json::from_reader::<_, Input>(&mut bounded).ok();
            input
                .filter(|_| bounded.limit() > 0)
                .map(|input| (provider, event, input))
        }
        _ => None,
    };
    // Read through EOF even when an invalid or oversized event is ignored.
    // A provider sending its payload should never see a broken pipe from us.
    let _ = io::copy(&mut stdin, &mut io::sink());
    let Some((provider, event, input)) = input else {
        return true;
    };
    if let Some(answer) = answer(provider, &event.to_string_lossy(), &input, |take| {
        let working = match (provider, event.to_str()?) {
            (Provider::Antigravity, "PreInvocation") => Some(true),
            (Provider::Antigravity, "SessionStart" | "Stop") => Some(false),
            _ => None,
        };
        ask(provider, take, working, deadline)
    }) {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "{answer}").and_then(|()| stdout.flush());
    }
    true
}

/// Ask the daemon, by `deadline`, for the messages waiting for this session,
/// framed as one prompt when `take`, or only show it that the hook runs.
fn ask(provider: Provider, take: bool, working: Option<bool>, deadline: Instant) -> Option<String> {
    let socket = crate::terminal_ipc::local_daemon_socket_path().ok()?;
    let mut client = ControlClient::connect_through_takeover(&socket, Some(deadline)).ok()?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let left = deadline.saturating_duration_since(Instant::now());
    let deadline_ms = u64::try_from((now + left).as_millis()).unwrap_or(u64::MAX);
    let authority = Authority::from_environment();
    if let Some(working) = working
        && client.supports(TerminalHookActivity::CAPABILITY)
    {
        return client
            .request_named_until(
                TerminalHookActivity {
                    authority,
                    working,
                    take,
                    deadline_ms,
                },
                deadline,
            )
            .ok()
            .flatten()
            .flatten();
    }
    // Old daemons already know how to deliver, without the activity report.
    match client.agent_before(
        authority,
        Operation::Hook(Hook {
            provider,
            take_until_ms: take.then_some(deadline_ms),
        }),
        Some(deadline),
    ) {
        Ok(Reply::Hook(text)) => text,
        _ => None,
    }
}

#[derive(Deserialize)]
struct Input {
    hook_event_name: Option<String>,
    #[serde(rename = "agent_id", default, deserialize_with = "present")]
    subagent: bool,
    #[serde(rename = "parentConversationId")]
    parent_conversation: Option<String>,
    #[serde(rename = "rootConversationId")]
    root_conversation: Option<String>,
    #[serde(rename = "conversationId")]
    conversation: Option<String>,
    #[serde(rename = "terminationReason")]
    termination: Option<String>,
}

fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer).map(|_| true)
}

/// The provider's answer to `event`, carrying the messages `ask(true)`
/// gives, or nothing when the event cannot carry them or none wait. `ask` is
/// called at most once: with `true` only when the event can carry the
/// messages, as the daemon hands them over for good, and with `false` to show
/// the daemon that the hook runs before any turn could take them.
fn answer(
    provider: Provider,
    event: &str,
    input: &Input,
    ask: impl FnOnce(bool) -> Option<String>,
) -> Option<Value> {
    match provider {
        Provider::Antigravity => antigravity(event, input, ask),
        Provider::Claude | Provider::Codex
            if !input.subagent && input.hook_event_name.as_deref() == Some(event) =>
        {
            match event {
                "SessionStart" => {
                    ask(false);
                    None
                }
                "UserPromptSubmit" | "PostToolUse" => Some(json!({
                    "hookSpecificOutput": {
                        "hookEventName": event,
                        "additionalContext": ask(true)?,
                    }
                })),
                "Stop" => Some(json!({ "decision": "block", "reason": ask(true)? })),
                _ => None,
            }
        }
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
    input: &Input,
    ask: impl FnOnce(bool) -> Option<String>,
) -> Option<Value> {
    let nonempty = |value: &Option<String>| value.as_ref().is_some_and(|text| !text.is_empty());
    let subagent = nonempty(&input.parent_conversation)
        || (nonempty(&input.root_conversation)
            && nonempty(&input.conversation)
            && input.root_conversation != input.conversation);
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
        "Stop" if input.termination.as_deref() == Some("NO_TOOL_CALL") => {
            Some(json!({ "decision": "continue", "reason": ask(true)? }))
        }
        "Stop" => {
            ask(false);
            None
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
        provider_answer(Provider::Antigravity, event, input)
    }

    fn provider_answer(
        provider: Provider,
        event: &str,
        input: Value,
    ) -> (Option<Value>, Option<bool>) {
        let input = serde_json::from_value(input).unwrap();
        let asked = Cell::new(None);
        let answer = answer(provider, event, &input, |take| {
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
                (None, Some(false))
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
        let input = serde_json::from_value(json!({})).unwrap();
        let answer = answer(Provider::Antigravity, "PreInvocation", &input, |_| None);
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
    fn claude_and_codex_prove_the_hook_and_deliver_at_turn_boundaries() {
        for provider in [Provider::Claude, Provider::Codex] {
            assert_eq!(
                provider_answer(
                    provider,
                    "SessionStart",
                    json!({"hook_event_name": "SessionStart"})
                ),
                (None, Some(false))
            );
            for event in ["UserPromptSubmit", "PostToolUse"] {
                assert_eq!(
                    provider_answer(provider, event, json!({"hook_event_name": event})),
                    (
                        Some(json!({"hookSpecificOutput": {
                            "hookEventName": event,
                            "additionalContext": "From lead: hello",
                        }})),
                        Some(true)
                    )
                );
            }
            assert_eq!(
                provider_answer(provider, "Stop", json!({"hook_event_name": "Stop"})),
                (
                    Some(json!({"decision": "block", "reason": "From lead: hello"})),
                    Some(true)
                )
            );
        }
    }

    #[test]
    fn claude_and_codex_ignore_subagents_and_misrouted_events() {
        for provider in [Provider::Claude, Provider::Codex] {
            for input in [
                json!({"hook_event_name": "PostToolUse", "agent_id": "child"}),
                json!({"hook_event_name": "UserPromptSubmit"}),
                json!({}),
            ] {
                assert_eq!(
                    provider_answer(provider, "PostToolUse", input),
                    (None, None)
                );
            }
        }
    }
}
