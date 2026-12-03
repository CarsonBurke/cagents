use super::*;
use serde_json::json;
use std::io::Write as _;

fn write_transcript(directory: &Path, session: &str, records: [Value; 2]) {
    let cwd = directory.canonicalize().unwrap();
    let key: String = cwd
        .to_str()
        .unwrap()
        .encode_utf16()
        .map(|unit| match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() => char::from(byte),
            _ => '-',
        })
        .collect();
    let key = match key.get(..200).filter(|_| key.len() > 200) {
        Some(prefix) => format!("{prefix}-fixture"),
        None => key,
    };
    let project = directory.join(".claude/projects").join(key);
    std::fs::create_dir_all(&project).unwrap();
    let mut output = std::fs::File::create_new(project.join(format!("{session}.jsonl"))).unwrap();
    let mut parent = Value::Null;
    for mut record in records {
        record["sessionId"] = session.into();
        record["parentUuid"] = parent;
        parent = record["uuid"].clone();
        writeln!(output, "{record}").unwrap();
    }
}

#[test]
fn tracked_claude_turn_matches_saved_jsonl_after_the_parent_result() {
    let directory = tempfile::tempdir().unwrap();
    let mut live = Replay::new(Provider::Claude, directory.path(), None);
    let initialization = live.initialize();
    let initialize = request(&initialization, "type", "control_request");
    assert_eq!(initialize["request"]["subtype"], "initialize");
    let initialized = json!({"type":"control_response", "response":{
        "subtype":"success", "request_id":initialize["request_id"], "response":{},
    }});
    live.receive(initialized.clone());
    assert!(live.stored.ready);

    let run = RunId::new();
    let writes = live.start_run(run, FIRST_PROMPT);
    let user = request(&writes, "type", "user");
    let session = user["session_id"].as_str().unwrap();
    let key = format!("claude:{}", user["uuid"].as_str().unwrap());
    let answer = json!({"type":"assistant", "uuid":"assistant-record", "session_id":session,
        "message":{"id":"answer", "content":[{"type":"text", "text":FIRST_ANSWER}]}});
    let stream = |event| json!({"type":"stream_event", "session_id":session, "event":event});
    live.receive(stream(
        json!({"type":"message_start", "message":{"id":"answer"}}),
    ));
    live.receive(stream(json!({"type":"content_block_start", "index":0,
        "content_block":{"type":"text", "text":""}})));
    let (answer_start, answer_end) = FIRST_ANSWER.split_at(3);
    for delta in [answer_start, answer_end] {
        live.receive(stream(json!({"type":"content_block_delta", "index":0,
            "delta":{"type":"text_delta", "text":delta}})));
    }
    live.receive(answer.clone());
    live.receive(stream(json!({"type":"content_block_stop", "index":0})));
    live.receive(stream(json!({"type":"message_stop"})));
    // An already-handled control response and the API message ending both
    // leave the managed turn active until its stream-json result arrives.
    live.receive(initialized);
    assert!(live.stored.busy);
    assert!(live.stored.completions.is_empty());
    assert_eq!(
        live.execution,
        [(run, ProviderEvent::Started { key: key.clone() })]
    );

    live.receive(
        json!({"type":"result", "uuid":"turn-result", "session_id":session,
        "subtype":"success", "is_error":false, "result":FIRST_ANSWER}),
    );
    assert!(matches!(live.stored.completions.as_slice(), [
        Event::TurnFinished { key: Some(key), outcome: Kind::Succeeded },
        Event::Execution { .. },
    ] if key == "claude:turn-result"));

    write_transcript(directory.path(), session, [user.clone(), answer]);
    let mut saved = Replay::new(Provider::Claude, directory.path(), Some(session));
    assert!(saved.initialize().is_empty());
    live.assert_success(run, key, &mut saved);
    assert_eq!(live.stored.items().len(), 2);
}
