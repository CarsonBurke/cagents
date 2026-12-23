use super::*;
use crate::chat::ToolStatus;
use serde_json::json;

const ANTIGRAVITY_VERSION: &str = "1.5.22";
const MUSE_VERSION: &str = "1.4.24";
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

fn start_first_turn(live: &mut Replay, version: &str) -> (RunId, Value, String) {
    let new = open(live, version, "session/new");
    assert!(
        live.receive(reply(&new, json!({"sessionId": SESSION})))
            .is_empty()
    );
    assert!(live.stored.ready);

    let run = RunId::new();
    let writes = live.start_run(run, FIRST_PROMPT);
    let first = request(&writes, "method", "session/prompt").clone();
    let [(_, ProviderEvent::Started { key })] = live.execution.as_slice() else {
        panic!("one run starts: {:?}", live.execution);
    };
    let key = key.clone();
    assert!(key.starts_with(&format!("acp-prompt:{SESSION}:")));
    assert!(key.ends_with(&format!(":{}", first["id"])));
    assert!(live.stored.busy);
    (run, first, key)
}

fn answer_updates() -> [Value; 2] {
    let (start, end) = FIRST_ANSWER.split_at(3);
    [start, end].map(|delta| text("agent_message_chunk", Some("answer"), delta))
}

fn deliver_updates(replay: &mut Replay, updates: impl IntoIterator<Item = Value>) {
    for body in updates {
        assert!(replay.receive(update(SESSION, body)).is_empty());
    }
}

fn replay_history(
    provider: Provider,
    directory: &Path,
    version: &str,
    updates: impl IntoIterator<Item = Value>,
) -> Replay {
    let mut saved = Replay::new(provider, directory, Some(SESSION));
    let load = open(&mut saved, version, "session/load");
    assert_eq!(load["params"]["sessionId"], SESSION);
    deliver_updates(&mut saved, updates);
    assert!(
        saved
            .receive(reply(&load, json!({"sessionId": SESSION})))
            .is_empty()
    );
    assert!(saved.stored.ready);
    saved
}

fn assert_first_completion(live: &Replay, key: &str) {
    assert!(matches!(
        live.stored.completions.as_slice(),
        [
            Event::Execution { .. },
            Event::TurnFinished { key: Some(finished), outcome: Kind::Succeeded },
        ] if finished == key
    ));
}

#[test]
fn antigravity_plain_tracked_turn_matches_saved_acp_history() {
    plain_tracked_and_resumed(Provider::Antigravity, ANTIGRAVITY_VERSION);
}

#[test]
fn muse_plain_tracked_turn_matches_saved_acp_history() {
    plain_tracked_and_resumed(Provider::Muse, MUSE_VERSION);
}

fn plain_tracked_and_resumed(provider: Provider, version: &str) {
    let directory = tempfile::tempdir().unwrap();
    let mut live = Replay::new(provider, directory.path(), None);
    let (run, first, key) = start_first_turn(&mut live, version);
    let [start, end] = answer_updates();
    let updates = [text("user_message_chunk", None, FIRST_PROMPT), start, end];
    deliver_updates(&mut live, updates.iter().cloned());
    assert!(live.stored.busy);
    assert!(live.stored.completions.is_empty());

    let finished = reply(&first, json!({"stopReason": "end_turn"}));
    assert!(live.receive(finished.clone()).is_empty());
    assert!(live.receive(finished).is_empty());
    assert_first_completion(&live, &key);

    let mut saved = replay_history(provider, directory.path(), version, updates);
    live.assert_plain_success(run, &key, &mut saved);
}

/// A new process numbers its requests from the start again. Its turns must
/// still be told from the last one's, or they end without a notification.
#[test]
fn a_reopened_acp_conversation_names_its_turns_apart_from_the_last_process() {
    for (provider, version) in [
        (Provider::Antigravity, ANTIGRAVITY_VERSION),
        (Provider::Muse, MUSE_VERSION),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let turn = || {
            let mut reopened =
                replay_history(provider, directory.path(), version, answer_updates());
            let writes = reopened.start_run(RunId::new(), FIRST_PROMPT);
            let prompt = request(&writes, "method", "session/prompt").clone();
            reopened.receive(reply(&prompt, json!({"stopReason": "end_turn"})));
            let key = reopened
                .stored
                .completions
                .iter()
                .find_map(|event| match event {
                    Event::TurnFinished { key, .. } => key.clone(),
                    _ => None,
                });
            (prompt["id"].clone(), key.unwrap())
        };
        let (first, second) = (turn(), turn());
        assert_eq!(first.0, second.0, "each process counts from the start");
        assert_ne!(first.1, second.1);
    }
}

#[test]
fn antigravity_tracked_turn_and_queued_followup_match_saved_acp_history() {
    tracked_and_resumed(
        Provider::Antigravity,
        ANTIGRAVITY_VERSION,
        Phase::Commentary,
    );
}

#[test]
fn muse_tracked_turn_and_queued_followup_match_saved_acp_history() {
    tracked_and_resumed(Provider::Muse, MUSE_VERSION, Phase::Final);
}

fn tracked_and_resumed(provider: Provider, version: &str, thought_phase: Phase) {
    let directory = tempfile::tempdir().unwrap();
    let mut live = Replay::new(provider, directory.path(), None);
    let (run, first_request, first_key) = start_first_turn(&mut live, version);
    let [answer_start, answer_end] = answer_updates();
    let first_updates = [
        text("user_message_chunk", None, FIRST_PROMPT),
        text("agent_thought_chunk", Some("thought"), "I will check."),
        json!({"sessionUpdate": "tool_call", "toolCallId": "check", "kind": "execute",
            "title": "Print hello", "status": "in_progress",
            "rawInput": {"command": "printf hello", "cwd": directory.path()}}),
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "check", "status": "completed",
            "rawOutput": {"exitCode": 0}, "content": [{"type": "content",
                "content": {"type": "text", "text": "hello"}}]}),
        answer_start,
        answer_end,
    ];
    let foreign = text(
        "agent_message_chunk",
        Some("foreign"),
        "Another conversation",
    );
    assert!(live.receive(update("foreign-session", foreign)).is_empty());
    deliver_updates(&mut live, first_updates.iter().cloned());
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

    let finished = reply(&first_request, json!({"stopReason": "end_turn"}));
    assert!(live.receive(finished.clone()).is_empty());
    live.assert_execution_finished(run, &first_key);
    assert_first_completion(&live, &first_key);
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
    let next_request = request(&staged_writes, "method", "session/prompt");
    live.adapter
        .queued_turn_written(next_request["id"].as_u64().unwrap());
    assert!(live.adapter.recovery_queue().unwrap().is_empty());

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
    deliver_updates(&mut live, next_updates.iter().cloned());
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

    let mut saved = replay_history(
        provider,
        directory.path(),
        version,
        first_updates.into_iter().chain(next_updates),
    );
    live.assert_success(run, &first_key, &mut saved);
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
