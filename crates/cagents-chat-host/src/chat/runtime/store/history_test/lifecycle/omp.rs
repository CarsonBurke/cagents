use super::*;
use crate::chat::{ItemContent, Role};
use serde_json::json;

fn reply(request: &Value, data: Value) -> Value {
    json!({"type": "response", "id": request["id"], "command": request["type"],
        "success": true, "data": data})
}

fn idle(request: &Value) -> Value {
    reply(
        request,
        json!({"sessionId": SESSION, "isStreaming": false, "isCompacting": false}),
    )
}

fn open(replay: &mut Replay) -> Value {
    assert!(replay.initialize().is_empty());
    let negotiate = replay.receive(json!({"type": "ready"}));
    let refresh = replay.receive(reply(
        request(&negotiate, "type", "negotiate_protocol"),
        json!({"protocolVersion": 2}),
    ));
    let pages = replay.receive(idle(request(&refresh, "type", "get_state")));
    request(&pages, "type", "get_messages_page").clone()
}

fn page(request: &Value, messages: &[Value], next: Option<&str>) -> Value {
    reply(request, json!({"messages": messages, "nextCursor": next}))
}

#[test]
fn legacy_omp_tracked_turn_and_paged_history_match_after_exact_idle_proof() {
    let directory = tempfile::tempdir().unwrap();
    let mut live = Replay::new(Provider::Omp, directory.path(), None);
    let first_page = open(&mut live);
    assert!(live.receive(page(&first_page, &[], None)).is_empty());
    assert!(live.stored.ready);

    let run = RunId::new();
    let writes = live.start_run(run, FIRST_PROMPT);
    let prompt = request(&writes, "type", "prompt");
    let key = format!("omp-request:{}", prompt["id"].as_str().unwrap());
    assert!(live.receive(reply(prompt, json!({}))).is_empty());
    assert!(live.receive(json!({"type": "agent_start"})).is_empty());

    let user = json!({"role": "user", "timestamp": 1, "content": FIRST_PROMPT});
    let earlier = live.receive(json!({"type": "message_start", "message": user}));
    let earlier_state = request(&earlier, "type", "get_state");
    assert!(
        live.receive(json!({"type": "message_end", "message": user}))
            .is_empty()
    );
    let (answer_start, answer_end) = FIRST_ANSWER.split_at(3);
    for delta in [answer_start, answer_end] {
        assert!(
            live.receive(json!({"type": "message_update", "message": {
            "role": "assistant", "timestamp": 2
        }, "assistantMessageEvent": {"type": "text_delta", "contentIndex": 0, "delta": delta}}))
                .is_empty()
        );
    }
    assert!(
        live.receive(json!({"type": "agent_end", "isTerminal": false}))
            .is_empty()
    );
    assert!(live.stored.busy);
    assert_eq!(
        live.execution.as_slice(),
        [(run, ProviderEvent::Started { key: key.clone() })]
    );

    let answer = json!({"role": "assistant", "timestamp": 2, "stopReason": "stop",
        "content": [{"type": "text", "text": FIRST_ANSWER}], "usage": {"input": 3, "output": 5}});
    assert!(
        live.receive(json!({"type": "message_end", "message": answer}))
            .is_empty()
    );
    let checks =
        live.receive(json!({"type": "agent_end", "isTerminal": true, "messages": [user, answer]}));
    let probe = request(&checks, "type", "get_state");
    assert_eq!(live.stored.usage.output_tokens, 5);
    assert_eq!(
        live.execution.as_slice(),
        [
            (run, ProviderEvent::Started { key: key.clone() }),
            (run, ProviderEvent::Settled),
        ]
    );
    assert!(live.stored.completions.is_empty());
    assert_ne!(probe["id"], earlier_state["id"]);
    assert!(live.receive(idle(earlier_state)).is_empty());
    assert_eq!(live.execution.len(), 2);
    assert!(live.stored.completions.is_empty());
    // A refresh can overlap the terminal probe. Only its replacement reply
    // supplies current idle evidence, and the run still settles once.
    let refreshed = live.adapter.command(Command::Refresh).unwrap();
    let reads = live.apply(refreshed);
    let replacement = request(&reads, "type", "get_state");
    assert_ne!(probe["id"], replacement["id"]);
    assert!(live.receive(idle(probe)).is_empty());
    assert_eq!(live.execution.len(), 2);
    assert!(live.receive(idle(replacement)).is_empty());
    assert!(live.receive(idle(replacement)).is_empty());

    let mut saved = Replay::new(Provider::Omp, directory.path(), Some(SESSION));
    let first_page = open(&mut saved);
    let next = saved.receive(page(&first_page, &[user], Some("tail")));
    assert!(!saved.stored.ready);
    let second_page = request(&next, "type", "get_messages_page");
    assert_eq!(second_page["cursor"], "tail");
    assert!(saved.receive(page(second_page, &[answer], None)).is_empty());
    assert!(saved.stored.ready);
    live.assert_success(run, key, &mut saved);
    assert!(matches!(
        live.stored.completions.as_slice(),
        [
            Event::Execution { .. },
            Event::TurnFinished {
                outcome: Kind::Succeeded,
                ..
            },
        ]
    ));
    let items = live.stored.items();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].role, Role::User);
    assert!(matches!(&items[1].content, ItemContent::Text { text, .. } if text == FIRST_ANSWER));
}
