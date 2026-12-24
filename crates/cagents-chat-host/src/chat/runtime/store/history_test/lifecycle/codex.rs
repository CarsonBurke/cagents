use super::*;
use serde_json::json;

fn reply(request: &Value, result: Value) -> Value {
    json!({"id":request["id"], "result":result})
}

fn open(replay: &mut Replay, directory: &Path, method: &str, turns: &[Value]) {
    let initialize = replay.initialize();
    let attach = replay.receive(reply(
        request(&initialize, "method", "initialize"),
        json!({"userAgent":"codex fixture", "codexHome":directory}),
    ));
    replay.receive(reply(
        request(&attach, "method", method),
        json!({"thread":{"id":SESSION, "canAcceptDirectInput":true, "status":{"type":"idle"}},
            "initialTurnsPage":{"data":turns, "nextCursor":null}}),
    ));
    replay.receive(reply(
        request(&attach, "method", "skills/list"),
        json!({"data":[]}),
    ));
    assert!(replay.stored.ready);
}

#[test]
fn tracked_codex_turn_matches_saved_page_after_the_bound_turn_completes() {
    let directory = tempfile::tempdir().unwrap();
    let mut live = Replay::new(Provider::Codex, directory.path(), None);
    open(&mut live, directory.path(), "thread/start", &[]);

    let run = RunId::new();
    let writes = live.start_run(run, FIRST_PROMPT);
    let request = request(&writes, "method", "turn/start");
    assert_eq!(request["params"]["input"][0]["text"], FIRST_PROMPT);
    let key = format!(
        "codex:{}",
        request["params"]["clientUserMessageId"].as_str().unwrap()
    );
    const TURN: &str = "fixture-turn";
    let announced = json!({"id":TURN, "status":"inProgress", "items":[]});
    live.receive(reply(request, json!({"turn":announced})));
    live.receive(json!({"method":"turn/started", "params":{"threadId":SESSION, "turn":announced}}));

    let user = json!({"id":"user", "type":"userMessage", "content":[{"type":"text", "text":FIRST_PROMPT}]});
    live.receive(
        json!({"method":"item/completed", "params":{"threadId":SESSION,
        "turnId":TURN, "item":user}}),
    );
    let (answer_start, answer_end) = FIRST_ANSWER.split_at(3);
    for delta in [answer_start, answer_end] {
        live.receive(
            json!({"method":"item/agentMessage/delta", "params":{"threadId":SESSION,
            "turnId":TURN, "itemId":"answer", "delta":delta}}),
        );
    }
    live.receive(
        json!({"method":"turn/completed", "params":{"threadId":SESSION,
        "turn":{"id":"earlier-turn", "status":"completed", "items":[]}}}),
    );
    assert!(live.stored.busy);
    assert!(live.stored.completions.is_empty());
    assert_eq!(
        live.execution,
        [(run, ProviderEvent::Started { key: key.clone() })]
    );

    let turn = json!({"id":TURN, "status":"completed", "items":[
        user, {"id":"answer", "type":"agentMessage", "text":FIRST_ANSWER},
    ]});
    let finished = json!({"method":"turn/completed", "params":{"threadId":SESSION, "turn":turn}});
    live.receive(finished.clone());
    live.receive(finished);
    assert!(matches!(live.stored.completions.as_slice(), [
        Event::TurnFinished { key: Some(key), outcome: Kind::Succeeded },
        Event::Execution { .. },
    ] if key == &format!("codex:{SESSION}:{TURN}")));

    let mut saved = Replay::new(Provider::Codex, directory.path(), Some(SESSION));
    open(&mut saved, directory.path(), "thread/resume", &[turn]);
    live.assert_plain_success(run, &key, &mut saved);
}
