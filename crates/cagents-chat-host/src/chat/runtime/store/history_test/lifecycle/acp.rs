use super::*;
use crate::chat::{ItemContent, Phase, Role, ToolStatus};
use serde_json::json;

const QUEUED_PROMPT: &str = "Explain the follow-up";

fn reply(request: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
}

fn update(session: &str, body: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/update", "params": {
        "sessionId": session, "update": body,
    }})
}

fn text(kind: &str, message: Option<&str>, text: &str) -> Value {
    let mut body = json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}});
    if let Some(message) = message {
        body["messageId"] = message.into();
    }
    body
}

fn open(replay: &mut Replay, version: &str, method: &str) -> Value {
    let initialize = replay.initialize();
    let writes = replay.receive(reply(
        request(&initialize, "method", "initialize"),
        json!({
            "protocolVersion": 1, "agentInfo": {"name": "Offline fixture", "version": version},
            "agentCapabilities": {"loadSession": true},
        }),
    ));
    request(&writes, "method", method).clone()
}

#[test]
fn antigravity_tracked_turn_and_queued_followup_match_saved_acp_history() {
    tracked_and_resumed(Provider::Antigravity, "1.5.22", Phase::Commentary);
}

#[test]
fn muse_tracked_turn_and_queued_followup_match_saved_acp_history() {
    tracked_and_resumed(Provider::Muse, "1.4.24", Phase::Final);
}

fn tracked_and_resumed(provider: Provider, version: &str, thought_phase: Phase) {
    let directory = tempfile::tempdir().unwrap();
    let mut live = Replay::new(provider, directory.path(), None);
    let new = open(&mut live, version, "session/new");
    assert!(
        live.receive(reply(&new, json!({"sessionId": SESSION})))
            .is_empty()
    );
    assert!(live.stored.ready);

    let run = RunId::new();
    let writes = live.start_run(run, FIRST_PROMPT);
    let first_request = request(&writes, "method", "session/prompt");
    let first_id = first_request["id"].as_u64().unwrap();
    let first_key = format!("acp-prompt:{SESSION}:{first_id}");
    assert!(live.stored.busy);

    let (answer_start, answer_end) = FIRST_ANSWER.split_at(3);
    let first_updates = [
        text("user_message_chunk", None, FIRST_PROMPT),
        text("agent_thought_chunk", Some("thought"), "I will check."),
        json!({"sessionUpdate": "tool_call", "toolCallId": "check", "kind": "execute",
            "title": "Print hello", "status": "in_progress",
            "rawInput": {"command": "printf hello", "cwd": directory.path()}}),
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "check", "status": "completed",
            "rawOutput": {"exitCode": 0}, "content": [{"type": "content",
                "content": {"type": "text", "text": "hello"}}]}),
        text("agent_message_chunk", Some("answer"), answer_start),
        text("agent_message_chunk", Some("answer"), answer_end),
    ];
    let foreign = text(
        "agent_message_chunk",
        Some("foreign"),
        "Another conversation",
    );
    assert!(live.receive(update("foreign-session", foreign)).is_empty());
    for body in &first_updates {
        assert!(live.receive(update(SESSION, body.clone())).is_empty());
    }
    let queued = live
        .adapter
        .command(prompt(QUEUED_PROMPT, PromptMode::Queue))
        .unwrap();
    assert!(live.apply(queued).is_empty());
    let held = live.adapter.recovery_queue().unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].text, QUEUED_PROMPT);
    assert_eq!(live.stored.queued_messages[0].id, held[0].id);
    assert!(live.stored.completions.is_empty());
    assert!(!live.stored.items().iter().any(|item| matches!(
        &item.content, ItemContent::Text { text, .. } if text == QUEUED_PROMPT
    )));

    let finished = reply(first_request, json!({"stopReason": "end_turn"}));
    assert!(live.receive(finished.clone()).is_empty());
    live.assert_execution_finished(run, &first_key);
    assert!(matches!(
        live.stored.completions.as_slice(),
        [
            Event::Execution { .. },
            Event::TurnFinished { key: Some(key), outcome: Kind::Succeeded },
        ] if key == &first_key
    ));
    assert!(live.adapter.queued_turn_pending());
    assert!(
        live.stored.busy,
        "the projection stays busy while the queued turn is reserved"
    );
    assert_eq!(live.stored.queued_messages[0].id, held[0].id);
    assert_eq!(live.adapter.recovery_queue().unwrap(), held);

    // Stage the offline transport frames, then apply the successor events.
    // As in the Actor, the reserved input stays recoverable until both steps
    // finish, and the transport sees the frames only after that handoff.
    let mut successor = live.adapter.prepare_queued_turn().unwrap();
    let staged_writes = std::mem::take(&mut successor.writes);
    assert!(live.apply(successor).is_empty());
    assert!(live.stored.queued_messages.is_empty());
    assert_eq!(live.adapter.recovery_queue().unwrap(), held);
    live.adapter.queued_turn_staged();
    assert!(live.adapter.recovery_queue().unwrap().is_empty());

    let next_request = request(&staged_writes, "method", "session/prompt");
    assert_eq!(
        next_request["params"]["prompt"],
        json!([{"type": "text", "text": QUEUED_PROMPT}])
    );
    assert!(live.stored.busy);
    assert!(live.receive(finished).is_empty());
    assert!(
        live.stored.busy,
        "a duplicate reply must not settle the queued turn"
    );

    let next_updates = [
        text("user_message_chunk", None, QUEUED_PROMPT),
        text(
            "agent_message_chunk",
            Some("followup"),
            "The second turn finished.",
        ),
    ];
    for body in &next_updates {
        assert!(live.receive(update(SESSION, body.clone())).is_empty());
    }
    assert!(
        live.receive(reply(next_request, json!({"stopReason": "end_turn"})))
            .is_empty()
    );
    let turn_outcomes: Vec<_> = live
        .stored
        .completions
        .iter()
        .filter_map(|event| match event {
            Event::TurnFinished { outcome, .. } => Some(*outcome),
            _ => None,
        })
        .collect();
    assert_eq!(turn_outcomes, [Kind::Succeeded, Kind::Succeeded]);

    let mut saved = Replay::new(provider, directory.path(), Some(SESSION));
    let load = open(&mut saved, version, "session/load");
    assert_eq!(load["params"]["sessionId"], SESSION);
    for body in first_updates.into_iter().chain(next_updates) {
        assert!(saved.receive(update(SESSION, body)).is_empty());
    }
    assert!(
        saved
            .receive(reply(&load, json!({"sessionId": SESSION})))
            .is_empty()
    );
    assert!(saved.stored.ready);
    live.assert_success(run, first_key, &mut saved);
    let items = live.stored.items();
    assert_eq!(
        items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        [
            "acp:1",
            "acp-thought:thought",
            "tool:check",
            "acp-message:answer",
            "acp:2",
            "acp-message:followup",
        ]
    );
    assert!(
        matches!(&items[1].content, ItemContent::Text { phase, thinking, .. }
        if *phase == thought_phase && *thinking == (provider == Provider::Muse))
    );
    assert!(
        matches!(&items[2].content, ItemContent::Command { output, status: ToolStatus::Succeeded,
        exit_code: Some(0), .. } if output == "hello")
    );
    assert_eq!(items[4].role, Role::User);
}
