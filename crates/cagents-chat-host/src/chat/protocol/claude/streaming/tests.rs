use super::super::Adapter;
use super::super::tests::{
    assert_scoped_body, busy_activity, correlation_history, errors, scoped_call, scoped_item,
    scoped_result, stream, stream_message,
};
use super::*;
use crate::chat::runtime::history_test::HistoryHarness;
use serde_json::json;

#[test]
#[ignore = "offline timing replay; run explicitly on fw16 with --ignored --nocapture"]
fn measure_stream_event_replay() {
    use std::time::Instant;

    let mut frames = Vec::with_capacity(3_072);
    for call in 0..512 {
        let parent = (call % 2 == 1).then_some("child");
        let input_delta = |fragment: &str| {
            json!({"type":"content_block_delta","index":0,
                "delta":{"type":"input_json_delta","partial_json":fragment}})
        };
        let events = [
            json!({"type":"message_start","message":{"id":format!("message-{call}")}}),
            json!({"type":"content_block_start","index":0,
                "content_block":{"type":"tool_use","id":format!("tool-{call}"),"name":"Bash","input":{}}}),
            input_delta(r#"{"command":"echo "#),
            input_delta(r#"hello"}"#),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_stop"}),
        ];
        for (index, event) in events.into_iter().enumerate() {
            frames.push(
                json!({"type":"stream_event","uuid":format!("stream-{call}-{index}"),
                "parent_tool_use_id":parent,"event":event}),
            );
        }
    }
    assert_eq!(frames.len(), 3_072);

    let mut adapter = Claude::default();
    let start = Instant::now();
    let emitted: usize = frames
        .into_iter()
        .map(|frame| adapter.receive(frame).unwrap().events.len())
        .sum();
    let elapsed = start.elapsed();
    assert_eq!(emitted, 2_307);
    eprintln!("Claude stream replay: 3,072 notifications, {emitted} events, {elapsed:?}");
}

#[test]
fn stream_event_replay_window_evicts_in_arrival_order_and_clears_on_reset() {
    let mut adapter = Claude::default();
    let start_text = |adapter: &mut Claude| {
        adapter
            .receive(stream(json!({"type":"message_start","message":{"id":"m"}})))
            .unwrap();
        adapter.receive(known_block_start(0, "text")).unwrap();
    };
    let delta = || {
        let mut frame = stream(json!({"type":"content_block_delta","index":0,
            "delta":{"type":"text_delta","text":"token"}}));
        frame["uuid"] = json!("delta");
        frame
    };
    let ping = |id| {
        let mut frame = stream(json!({"type":"ping"}));
        frame["uuid"] = json!(format!("ping-{id}"));
        frame
    };
    let publishes_delta = |step: Step| {
        step.events
            .iter()
            .any(|event| matches!(event, Event::TextDelta { delta, .. } if delta == "token"))
    };

    start_text(&mut adapter);
    assert!(publishes_delta(adapter.receive(delta()).unwrap()));
    for id in 0..2047 {
        adapter.receive(ping(id)).unwrap();
    }
    assert!(!publishes_delta(adapter.receive(delta()).unwrap()));
    adapter.receive(ping(2047)).unwrap();
    assert!(publishes_delta(adapter.receive(delta()).unwrap()));
    assert!(!publishes_delta(adapter.receive(delta()).unwrap()));

    adapter
        .receive(json!({"type":"result","is_error":false}))
        .unwrap();
    start_text(&mut adapter);
    assert!(!publishes_delta(adapter.receive(delta()).unwrap()));

    adapter
        .receive(json!({"type":"conversation_reset"}))
        .unwrap();
    start_text(&mut adapter);
    assert!(publishes_delta(adapter.receive(delta()).unwrap()));
}

fn stream_block_counts(adapter: &Claude) -> (usize, usize) {
    let mut known = 0;
    let mut future = 0;
    for slot in adapter
        .streams
        .by_parent
        .values()
        .flat_map(|message| message.blocks.values())
    {
        if slot.is_some() {
            known += 1;
        } else {
            future += 1;
        }
    }
    assert_eq!(adapter.streams.block_count, known + future);
    (known, future)
}

#[test]
fn sparse_open_messages_release_their_block_tables() {
    let mut streams = ActiveMessages::default();
    for parent in ["child-a", "child-b"] {
        streams.start(parent, Ok("same-message")).unwrap();
        for index in 0..64 {
            assert!(matches!(
                streams.start_block(parent, Some(index), |_, _| None),
                Ok(BlockStart::Stored(None))
            ));
        }
        let dense_capacity = streams.by_parent[parent].blocks.capacity();
        for index in 1..64 {
            streams.stop_block(parent, Some(index)).unwrap();
        }
        let blocks = &streams.by_parent[parent].blocks;
        assert_eq!(blocks.len(), 1);
        assert!(blocks.contains_key(&0));
        assert!(blocks.capacity() < dense_capacity / 2);
    }
    assert_eq!(streams.block_count, 2);
}

#[test]
fn malformed_nested_discriminants_are_not_future_protocol_variants() {
    for value in [
        None,
        Some(Value::Null),
        Some(json!(false)),
        Some(json!(7)),
        Some(json!({})),
        Some(json!([])),
        Some(json!("")),
    ] {
        let tagged = |key: &str| {
            let mut object = json!({});
            if let Some(value) = &value {
                object[key] = value.clone();
            }
            object
        };
        for frame in [
            {
                let mut frame = tagged("subtype");
                frame["type"] = json!("system");
                frame
            },
            stream(tagged("type")),
            json!({"type":"assistant","uuid":"malformed-content",
                "message":{"role":"assistant","content":[tagged("type")]}}),
        ] {
            let mut adapter = Claude::default();
            assert!(adapter.receive(frame.clone()).is_err(), "accepted {frame}");
            assert!(adapter.unknown_frames.is_empty());
        }

        let start = || stream(json!({"type":"message_start","message":{"id":"m"}}));
        let mut adapter = Claude::default();
        adapter.receive(start()).unwrap();
        adapter
            .receive(stream(json!({"type":"content_block_start","index":0,
                "content_block":{"type":"text","text":"retained"}})))
            .unwrap();
        assert!(
            adapter
                .receive(stream(json!({"type":"content_block_start","index":0,
            "content_block":tagged("type")})))
                .is_err()
        );
        assert_eq!(stream_block_counts(&adapter).0, 1);
        assert!(stream_block_counts(&adapter).1 == 0);
        assert!(matches!(
            &adapter.streams.by_parent[""].blocks[&0].as_ref().unwrap().item.content,
            ItemContent::Text { text, .. } if text == "retained"
        ));

        // Even deltas for a deliberately ignored future block need a type.
        for block_type in ["text", "future_content"] {
            let mut adapter = Claude::default();
            adapter.receive(start()).unwrap();
            adapter
                .receive(stream(json!({"type":"content_block_start","index":0,
                "content_block":{"type":block_type,"text":""}})))
                .unwrap();
            assert!(
                adapter
                    .receive(stream(json!({"type":"content_block_delta","index":0,
                "delta":tagged("type")})))
                    .is_err(),
                "accepted {value:?} for {block_type}"
            );
        }
    }

    let mut adapter = Claude::default();
    adapter
        .receive(stream(json!({"type":"message_start","message":{"id":"m"}})))
        .unwrap();
    for index in 0..MAX_TOOLS {
        adapter
            .receive(stream(json!({"type":"content_block_start","index":index,
            "content_block":{"type":"future_content"}})))
            .unwrap();
    }
    assert!(
        adapter
            .receive(stream(
                json!({"type":"content_block_start","index":MAX_TOOLS,
        "content_block":{}})
            ))
            .is_err(),
        "a full block budget must not hide a missing type"
    );
    assert_eq!(stream_block_counts(&adapter).1, MAX_TOOLS);
}

fn message_with_blocks(count: usize, block: Value) -> Claude {
    let mut adapter = Claude::default();
    adapter
        .receive(stream(json!({"type":"message_start","message":{"id":"m"}})))
        .unwrap();
    for index in 0..count {
        adapter
            .receive(stream(
                json!({"type":"content_block_start","index":index,"content_block":block}),
            ))
            .unwrap();
    }
    adapter
}

fn known_block_start(index: usize, block_type: &str) -> Value {
    let block = match block_type {
        "text" => json!({"type":"text","text":""}),
        "thinking" => json!({"type":"thinking","thinking":""}),
        _ => json!({"type":block_type,"id":"tool","name":"Opaque"}),
    };
    stream(json!({"type":"content_block_start","index":index,"content_block":block}))
}

#[test]
fn known_stream_tool_metadata_is_validated_before_the_block_budget() {
    for (retained_type, count) in [
        ("future_content", 0),
        ("future_content", MAX_TOOLS - 1),
        ("future_content", MAX_TOOLS),
        ("text", MAX_TOOLS),
    ] {
        let mut adapter = message_with_blocks(count, json!({"type":retained_type,"text":""}));
        for block_type in ["tool_use", "server_tool_use"] {
            for field in ["id", "name"] {
                for value in [
                    None,
                    Some(Value::Null),
                    Some(json!(false)),
                    Some(json!(7)),
                    Some(json!({})),
                    Some(json!([])),
                    Some(json!("")),
                ] {
                    let mut block = json!({"type":block_type,"id":"tool","name":"Bash"});
                    if let Some(value) = &value {
                        block[field] = value.clone();
                    } else {
                        block.as_object_mut().unwrap().remove(field);
                    }
                    assert_eq!(
                        adapter
                            .receive(stream(json!({"type":"content_block_start","index":count,
                                "content_block":block})))
                            .err(),
                        Some(format!("Claude protocol frame is missing {field}")),
                        "accepted {block_type} with {field}={value:?} after {count} {retained_type} blocks"
                    );
                    assert_eq!(adapter.streams.block_count, count);
                    assert!(!adapter.streams.by_parent[""].truncated);
                }
            }
        }
    }
}

#[test]
fn valid_stream_tools_still_overflow_the_block_budget_nonfatally() {
    for retained_type in ["future_content", "text"] {
        for count in [MAX_TOOLS - 1, MAX_TOOLS] {
            for block_type in ["tool_use", "server_tool_use"] {
                let mut adapter =
                    message_with_blocks(count, json!({"type":retained_type,"text":""}));
                let mut events = Vec::new();
                for index in count..MAX_TOOLS + 2 {
                    events.extend(
                        adapter
                            .receive(stream(json!({"type":"content_block_start","index":index,
                                "content_block":{"type":block_type,"id":format!("tool-{index}"),"name":"Bash"}})))
                            .unwrap()
                            .events,
                    );
                    assert_eq!(adapter.streams.block_count, MAX_TOOLS);
                }
                assert_eq!(errors(&events).len(), 1);
                assert!(events.iter().any(|event| matches!(event,
                    Event::Error { message, fatal: false }
                        if message.contains("too many streaming blocks")
                )));
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(event, Event::Item(_)))
                        .count(),
                    MAX_TOOLS - count
                );
                assert!(adapter.activity.is_busy() && adapter.streams.by_parent[""].truncated);
            }
        }
    }
}

#[test]
fn known_stream_delta_payloads_are_validated_before_the_block_budget() {
    for count in [MAX_TOOLS - 1, MAX_TOOLS] {
        for (block_type, delta_type, field) in [
            ("text", "text_delta", "text"),
            ("thinking", "thinking_delta", "thinking"),
            ("tool_use", "input_json_delta", "partial_json"),
            ("server_tool_use", "input_json_delta", "partial_json"),
        ] {
            let mut adapter = message_with_blocks(count, json!({"type":"future_content"}));
            adapter
                .receive(known_block_start(count, block_type))
                .unwrap();
            assert_eq!(adapter.streams.by_parent[""].truncated, count == MAX_TOOLS);
            for payload in [
                None,
                Some(Value::Null),
                Some(json!(false)),
                Some(json!(7)),
                Some(json!({})),
                Some(json!([])),
            ] {
                let mut delta = json!({"type":delta_type});
                if let Some(payload) = &payload {
                    delta[field] = payload.clone();
                }
                assert_eq!(
                    adapter
                        .receive(stream(json!({"type":"content_block_delta","index":count,
                            "delta":delta})))
                        .err(),
                    Some(
                        if delta_type == "input_json_delta" {
                            "Claude tool input delta has no string payload"
                        } else {
                            "Claude text delta has no string payload"
                        }
                        .into()
                    ),
                    "accepted {delta_type} with {field}={payload:?} after {count} future blocks"
                );
                assert_eq!(adapter.streams.block_count, MAX_TOOLS);
                assert_eq!(adapter.streams.by_parent[""].truncated, count == MAX_TOOLS);
            }
        }
    }
}

#[test]
fn valid_stream_delta_overflow_keeps_unknown_indices_and_next_text_usable() {
    for count in [MAX_TOOLS - 1, MAX_TOOLS] {
        for (block_type, delta_type, field, payload) in [
            ("text", "text_delta", "text", "kept"),
            ("thinking", "thinking_delta", "thinking", "kept"),
            ("tool_use", "input_json_delta", "partial_json", "{}"),
            ("server_tool_use", "input_json_delta", "partial_json", "{}"),
        ] {
            let mut adapter = message_with_blocks(count, json!({"type":"future_content"}));
            let start = adapter
                .receive(known_block_start(count, block_type))
                .unwrap();
            assert_eq!(errors(&start.events).len(), usize::from(count == MAX_TOOLS));
            for payload in ["", payload] {
                let mut delta = json!({"type":delta_type});
                delta[field] = json!(payload);
                let step = adapter
                    .receive(stream(json!({"type":"content_block_delta","index":count,
                        "delta":delta})))
                    .unwrap();
                assert!(errors(&step.events).is_empty());
                if count == MAX_TOOLS {
                    assert!(step.events.is_empty());
                } else {
                    assert!(step.events.iter().any(|event| match event {
                        Event::TextDelta { delta, .. } => delta == payload,
                        Event::ToolInputDelta {
                            id,
                            offset: 0,
                            delta,
                        } => id == "tool" && delta == payload,
                        _ => false,
                    }));
                }
            }
            // Future delta types remain advisory even at an unowned index.
            assert!(
                adapter
                    .receive(stream(json!({"type":"content_block_delta","index":count+1,
                        "delta":{"type":"future_delta"}})))
                    .unwrap()
                    .events
                    .is_empty()
            );
            // An index explicitly owned by future content keeps its opaque
            // delta behavior, even when a known-looking payload is absent.
            assert!(
                adapter
                    .receive(stream(json!({"type":"content_block_delta","index":0,
                        "delta":{"type":"text_delta"}})))
                    .unwrap()
                    .events
                    .is_empty()
            );
            // Replacing just that ignored index makes room for real text;
            // truncation must not poison the next retained valid block.
            adapter
                .receive(stream(json!({"type":"content_block_start","index":0,
                    "content_block":{"type":"text","text":""}})))
                .unwrap();
            let resumed = adapter
                .receive(stream(json!({"type":"content_block_delta","index":0,
                    "delta":{"type":"text_delta","text":"next valid answer"}})))
                .unwrap();
            assert!(resumed.events.iter().any(|event| matches!(event,
                Event::TextDelta { delta, .. } if delta == "next valid answer"
            )));
            assert!(errors(&resumed.events).is_empty());
            assert_eq!(adapter.streams.block_count, MAX_TOOLS);
        }
    }
}

/// Claude Code 2.1.296 sends `post_turn_summary` before every result; the
/// frame below keeps a live haiku turn's fields with fixture identifiers.
#[test]
fn a_post_turn_summary_does_not_fail_the_turn() {
    let mut adapter = Claude {
        activity: busy_activity(),
        ..Claude::default()
    };
    adapter.receive(json!({"type":"assistant","uuid":"00000000-0000-4000-8000-000000000002","message":{"id":"m","role":"assistant","content":[{"type":"text","text":"ready"}]}})).unwrap();
    let summary = adapter
        .receive(json!({
            "type": "system",
            "subtype": "post_turn_summary",
            "summarizes_uuid": "00000000-0000-4000-8000-000000000002",
            "status_category": "completed",
            "status_detail": "replied 'ready' as requested",
            "needs_action": "",
            "uuid": "00000000-0000-4000-8000-000000000003",
            "session_id": "00000000-0000-4000-8000-000000000001"
        }))
        .unwrap();
    assert!(
        !summary
            .events
            .iter()
            .any(|event| matches!(event, Event::Item(_) | Event::Error { .. }))
    );
    let result = adapter
        .receive(json!({"type":"result","subtype":"success","result":"ready","is_error":false,"session_id":"00000000-0000-4000-8000-000000000001"}))
        .unwrap();
    assert!(result.events.iter().any(|event| matches!(
        event,
        Event::TurnFinished {
            outcome: crate::notifications::Kind::Succeeded,
            ..
        }
    )));
    assert!(!adapter.activity.is_busy());
}

#[test]
fn unknown_frames_do_not_interrupt_a_streamed_turn() {
    let mut adapter = Claude {
        activity: busy_activity(),
        ..Claude::default()
    };
    for frame in [
        json!({"type":"future_frame", "payload":"private protocol payload"}),
        json!({"type":"system", "subtype":"future_system", "payload":"private protocol payload"}),
    ] {
        assert!(adapter.receive(frame).unwrap().events.is_empty());
    }
    adapter
        .receive(
            json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"m"}}}),
        )
        .unwrap();
    for event in [
        json!({"type":"future_stream_event"}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"future_content","opaque":"private protocol payload"}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"future_delta"}}),
    ] {
        assert!(
            adapter
                .receive(json!({"type":"stream_event","event":event}))
                .unwrap()
                .events
                .is_empty()
        );
    }
    adapter.receive(json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}})).unwrap();
    let oversized = format!("future-\u{1b}\n{}", "🦀".repeat(200));
    let unknown = adapter
        .receive(json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":oversized}}}))
        .unwrap();
    assert!(unknown.events.is_empty());
    let warning = adapter
        .unknown_frames
        .iter()
        .find(|key| key.starts_with("stream delta:"))
        .unwrap();
    assert!(warning.len() <= "stream delta:".len() + 128);
    assert!(!warning.chars().any(char::is_control));
    let delta = adapter.receive(json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"answer"}}})).unwrap();
    assert!(
        delta
            .events
            .iter()
            .any(|event| matches!(event, Event::TextDelta { delta, .. } if delta == "answer"))
    );
    let result = adapter
        .receive(json!({"type":"result","subtype":"success","result":"answer","is_error":false}))
        .unwrap();
    assert!(result.events.iter().any(|event| matches!(
        event,
        Event::TurnFinished {
            outcome: crate::notifications::Kind::Succeeded,
            ..
        }
    )));
    assert!(
        !result
            .events
            .iter()
            .any(|event| matches!(event, Event::Error { .. }))
    );
    assert!(!adapter.activity.is_busy());

    let message = adapter.receive(json!({"type":"assistant","uuid":"unknown-body","message":{"role":"assistant","content":[{"type":"future_content","payload":"private protocol payload"}]}})).unwrap();
    assert!(
        !message
            .events
            .iter()
            .any(|event| matches!(event, Event::Item(_) | Event::Error { .. }))
    );
}

#[test]
fn unknown_frame_warnings_keep_bounded_names_and_cardinality() {
    let mut adapter = Claude::default();
    for index in 0..100 {
        let name = format!("future-{index}-\u{1b}\n{}", "🦀".repeat(200));
        adapter.receive(json!({"type":name})).unwrap();
    }
    assert_eq!(adapter.unknown_frames.len(), 64);
    assert!(
        adapter
            .unknown_frames
            .iter()
            .all(|key| { key.len() <= "frame:".len() + 128 && !key.chars().any(char::is_control) })
    );
}

#[test]
fn unknown_stream_blocks_own_scoped_indices_until_stop_or_settlement() {
    fn event(adapter: &mut Claude, parent: &str, event: Value) -> Result<Step, String> {
        adapter.receive(json!({"type":"stream_event","parent_tool_use_id":parent,"event":event}))
    }
    let mut adapter = Claude::default();
    for parent in ["", "child"] {
        event(
            &mut adapter,
            parent,
            json!({"type":"message_start","message":{"id":"m"}}),
        )
        .unwrap();
    }
    event(
        &mut adapter,
        "",
        json!({"type":"content_block_start","index":1,"content_block":{"type":"future_content"}}),
    )
    .unwrap();
    for delta in [
        json!({"type":"text_delta","text":"omitted text"}),
        json!({"type":"thinking_delta","thinking":"omitted thinking"}),
        json!({"type":"input_json_delta","partial_json":"{}"}),
    ] {
        assert!(
            event(
                &mut adapter,
                "",
                json!({"type":"content_block_delta","index":1,"delta":delta})
            )
            .unwrap()
            .events
            .is_empty()
        );
    }
    assert!(event(&mut adapter, "child", json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"unowned child index"}})).is_err());
    event(&mut adapter, "", json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"old"}})).unwrap();
    event(
        &mut adapter,
        "",
        json!({"type":"content_block_start","index":0,"content_block":{"type":"future_content"}}),
    )
    .unwrap();
    assert!(event(&mut adapter, "", json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"must not append to old"}})).unwrap().events.is_empty());
    assert!(adapter.streams.by_parent[""].blocks[&0].is_none());
    event(&mut adapter, "", json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"fresh"}})).unwrap();
    let delta = event(&mut adapter, "", json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" answer"}})).unwrap();
    assert!(
        delta
            .events
            .iter()
            .any(|event| matches!(event, Event::TextDelta { delta, .. } if delta == " answer"))
    );
    event(
        &mut adapter,
        "",
        json!({"type":"content_block_stop","index":1}),
    )
    .unwrap();
    assert!(stream_block_counts(&adapter).1 == 0);
    assert!(event(&mut adapter, "", json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"after stop"}})).is_err());
    event(
        &mut adapter,
        "",
        json!({"type":"content_block_start","index":2,"content_block":{"type":"future_content"}}),
    )
    .unwrap();
    event(
        &mut adapter,
        "",
        json!({"type":"message_start","message":{"id":"successor"}}),
    )
    .unwrap();
    assert!(
        stream_block_counts(&adapter).1 == 0,
        "a new message settles the abandoned stream"
    );
    assert!(stream_block_counts(&adapter).0 == 0);
}

#[test]
fn unknown_stream_blocks_share_the_existing_block_budget_and_clear_on_reset() {
    let mut adapter = Claude::default();
    adapter
        .receive(
            json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"m"}}}),
        )
        .unwrap();
    for index in 0..MAX_TOOLS {
        adapter.receive(json!({"type":"stream_event","event":{"type":"content_block_start","index":index,"content_block":{"type":"future_content"}}})).unwrap();
    }
    assert_eq!(stream_block_counts(&adapter).1, MAX_TOOLS);
    // Replacement at a full budget releases only that exact index.
    adapter.receive(json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"known"}}})).unwrap();
    assert_eq!(stream_block_counts(&adapter).0, 1);
    assert_eq!(stream_block_counts(&adapter).1, MAX_TOOLS - 1);
    adapter.receive(json!({"type":"stream_event","event":{"type":"content_block_start","index":MAX_TOOLS,"content_block":{"type":"future_content"}}})).unwrap();
    assert_eq!(adapter.streams.block_count, MAX_TOOLS);
    adapter
        .receive(json!({"type":"conversation_reset"}))
        .unwrap();
    assert!(stream_block_counts(&adapter) == (0, 0));
}

#[test]
fn unknown_frame_tolerance_preserves_identity_and_known_protocol_errors() {
    let mut adapter = Claude::default();
    let session = uuid::Uuid::new_v4().to_string();
    adapter.session_id = Some(session.clone());
    assert!(
        adapter
            .receive(json!({"type":"future_frame","session_id":uuid::Uuid::new_v4().to_string()}))
            .unwrap_err()
            .contains("different session ID")
    );
    assert_eq!(adapter.session_id.as_deref(), Some(session.as_str()));
    assert!(adapter.receive(json!({"payload":"missing type"})).is_err());
    let control = adapter.control(json!({"subtype":"initialize"})).unwrap();
    let id = control.writes[0]["request_id"].clone();
    assert!(adapter.receive(json!({"type":"control_response","response":{"request_id":id,"subtype":"future_response"}})).is_err());
    let auth = adapter
        .receive(json!({"type":"auth_status","error":"Authentication failed"}))
        .unwrap();
    assert!(auth.events.iter().any(
        |event| matches!(event, Event::Error { message, .. } if message == "Authentication failed")
    ));
    adapter
        .receive(
            json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"m"}}}),
        )
        .unwrap();
    assert!(adapter.receive(json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"unowned"}}})).is_err());
    adapter.receive(json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}})).unwrap();
    assert!(adapter.receive(json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta"}}})).is_err());
}

#[test]
fn fragmented_colliding_child_streams_settle_and_replay_independently() {
    let mut adapter = Claude::default();
    let frame = |parent: &str, event: Value| json!({"type":"stream_event","parent_tool_use_id":parent,"event":event});
    for parent in ["one", "two"] {
        adapter
            .receive(frame(
                parent,
                json!({"type":"message_start","message":{"id":"same-message"}}),
            ))
            .unwrap();
        adapter.receive(frame(parent, json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"same","name":"SendMessage"}}))).unwrap();
        adapter.receive(frame(parent, json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"message\":\""}}))).unwrap();
    }
    for parent in ["one", "two"] {
        adapter.receive(frame(parent, json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":format!("{parent}\"}}")}}))).unwrap();
        adapter
            .receive(frame(
                parent,
                json!({"type":"content_block_stop","index":0}),
            ))
            .unwrap();
        adapter
            .receive(frame(parent, json!({"type":"message_stop"})))
            .unwrap();
        let result = adapter
            .receive(scoped_result(
                Some(parent),
                &format!("result-{parent}"),
                "same",
                false,
            ))
            .unwrap();
        assert_scoped_body(&result, Some(parent), "same", parent, ToolStatus::Succeeded);
        // Both full-envelope and streamed replays must preserve the completed item.
        let replay = adapter
            .receive(scoped_call(
                Some(parent),
                &format!("replay-{parent}"),
                "same",
                "SendMessage",
                json!({"message":"must not replace completion"}),
            ))
            .unwrap();
        assert!(
            !replay
                .events
                .iter()
                .any(|e| matches!(e,Event::SubagentItem{item,..} if item.id=="same"))
        );
        let replay = stream_message(
            &mut adapter,
            Some(parent),
            &format!("replay-stream-{parent}"),
            &[
                json!({"type":"tool_use","id":"same","name":"SendMessage","input":{"message":"must not replace completion"}}),
            ],
        );
        assert!(
            !replay
                .iter()
                .any(|e| matches!(e,Event::SubagentItem{item,..} if item.id=="same"))
        );
        let result = adapter
            .receive(scoped_result(
                Some(parent),
                &format!("result-replay-{parent}"),
                "same",
                false,
            ))
            .unwrap();
        assert_scoped_body(&result, Some(parent), "same", parent, ToolStatus::Succeeded);
    }
}

#[test]
fn completed_carriers_upsert_each_streamed_block_not_message_zero() {
    let mut adapter = Claude::default();
    adapter
        .receive(stream(
            json!({"type":"message_start","message":{"id":"msg-1"}}),
        ))
        .unwrap();
    adapter.receive(stream(json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}))).unwrap();
    adapter.receive(stream(json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Consider"}}))).unwrap();
    adapter.receive(stream(json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}))).unwrap();
    let delta = adapter.receive(stream(json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Answer"}}))).unwrap();
    assert!(delta.events.iter().any(
        |e| matches!(e, Event::TextDelta { id, delta, .. } if id == "msg-1:1" && delta == "Answer")
    ));
    let thinking = adapter.receive(json!({"type":"assistant","uuid":"a1","message":{"id":"msg-1","content":[{"type":"thinking","thinking":"Consider"}]}})).unwrap();
    let text = adapter.receive(json!({"type":"assistant","uuid":"a2","message":{"id":"msg-1","content":[{"type":"text","text":"Answer"}]}})).unwrap();
    assert!(
        thinking
            .events
            .iter()
            .any(|e| matches!(e, Event::Item(i) if i.id == "msg-1:0"))
    );
    assert!(
        text.events
            .iter()
            .any(|e| matches!(e, Event::Item(i) if i.id == "msg-1:1"))
    );
}

#[test]
fn duplicate_active_starts_preserve_stopped_blocks_in_their_original_scope() {
    let mut adapter = Claude::default();
    let frame = |parent: Option<&str>, event: Value| json!({"type":"stream_event","parent_tool_use_id":parent,"event":event});
    let start = json!({"type":"message_start","message":{"id":"shared"}});
    let scopes = [(None, 2), (Some("worker"), 0)];
    for (parent, index) in scopes {
        adapter.receive(frame(parent, start.clone())).unwrap();
        adapter
            .receive(frame(
                parent,
                json!({"type":"content_block_start","index":index,
            "content_block":{"type":"text","text":""}}),
            ))
            .unwrap();
        adapter
            .receive(frame(
                parent,
                json!({"type":"content_block_delta","index":index,
            "delta":{"type":"text_delta","text":"Shared"}}),
            ))
            .unwrap();
    }
    for (parent, index) in scopes {
        adapter.receive(frame(parent, start.clone())).unwrap();
        adapter
            .receive(frame(
                parent,
                json!({"type":"content_block_delta","index":index,
            "delta":{"type":"text_delta","text":" reply"}}),
            ))
            .unwrap();
        adapter
            .receive(frame(
                parent,
                json!({"type":"content_block_stop","index":index}),
            ))
            .unwrap();
    }
    // Identical text in the other scope must never win the carrier's search
    // for the block it completed, even when that scope has a lower index.
    for (parent, index) in scopes {
        let carrier = adapter
            .receive(json!({"type":"assistant","uuid":format!("carrier-{index}"),
            "parent_tool_use_id":parent,"message":{"id":"shared",
            "content":[{"type":"text","text":"Shared reply"}]}}))
            .unwrap();
        assert!(matches!(
            &scoped_item(&carrier, parent, &format!("shared:{index}")).content,
            ItemContent::Text { text, .. } if text == "Shared reply"
        ));
    }
}

#[test]
fn releasing_an_index_or_scope_returns_only_its_share_of_the_block_budget() {
    let mut adapter = Claude::default();
    let start = |index, block| {
        stream(json!({"type":"content_block_start","index":index,"content_block":block}))
    };
    let text = |index| start(index, json!({"type":"text","text":"Root"}));
    let child = |event| json!({"type":"stream_event","parent_tool_use_id":"worker","event":event});
    let opening = json!({"type":"message_start","message":{"id":"shared"}});
    adapter.receive(stream(opening.clone())).unwrap();
    adapter.receive(child(opening)).unwrap();
    for index in 0..MAX_TOOLS - 3 {
        adapter
            .receive(start(index, json!({"type":"future_content"})))
            .unwrap();
    }
    let root = MAX_TOOLS - 3;
    adapter.receive(text(root)).unwrap();
    for (index, text) in ["Child kept", "Child retracted"].into_iter().enumerate() {
        adapter
            .receive(child(json!({"type":"content_block_start","index":index,
            "content_block":{"type":"text","text":text}})))
            .unwrap();
    }
    let refused = adapter.receive(text(MAX_TOOLS - 2)).unwrap();
    assert!(refused.events.iter().any(|event| matches!(
        event, Event::Error { message, fatal: false } if message.contains("too many streaming blocks")
    )));
    assert!(
        !refused
            .events
            .iter()
            .any(|event| matches!(event, Event::Item(_)))
    );

    adapter
        .receive(stream(json!({"type":"content_block_stop","index":0})))
        .unwrap();
    let reusing = adapter.receive(text(MAX_TOOLS - 2)).unwrap();
    scoped_item(&reusing, None, &format!("shared:{}", MAX_TOOLS - 2));
    let refused = adapter.receive(text(MAX_TOOLS - 1)).unwrap();
    assert!(refused.events.is_empty());

    let carrier = adapter
        .receive(json!({"type":"assistant","uuid":"worker-block",
        "parent_tool_use_id":"worker","message":{"id":"shared",
        "content":[{"type":"text","text":"Child retracted"}]}}))
        .unwrap();
    scoped_item(&carrier, Some("worker"), "shared:1");
    let retracted = adapter
        .receive(json!({"type":"assistant","uuid":"replacement",
        "supersedes":["worker-block"],"message":{"content":"Correction"}}))
        .unwrap();
    assert!(retracted.events.iter().any(|event| matches!(
        event, Event::SubagentItemsRemoved { id, ids } if id == "worker" && ids == &["shared:1"]
    )));
    let reusing = adapter.receive(text(MAX_TOOLS - 1)).unwrap();
    scoped_item(&reusing, None, &format!("shared:{}", MAX_TOOLS - 1));
    let refused = adapter.receive(text(MAX_TOOLS)).unwrap();
    assert!(refused.events.is_empty());

    adapter
        .receive(child(json!({"type":"message_stop"})))
        .unwrap();
    let reusing = adapter.receive(text(MAX_TOOLS)).unwrap();
    scoped_item(&reusing, None, &format!("shared:{MAX_TOOLS}"));
    let refused = adapter.receive(text(MAX_TOOLS + 1)).unwrap();
    assert!(refused.events.is_empty());
    let continued = adapter
        .receive(stream(json!({"type":"content_block_delta","index":root,
        "delta":{"type":"text_delta","text":" still open"}})))
        .unwrap();
    assert!(continued.events.iter().any(|event| matches!(
        event, Event::TextDelta { id, delta, .. }
            if id == &format!("shared:{root}") && delta == " still open"
    )));
}

#[test]
fn streamed_split_carriers_keep_their_item_ids_and_settlement_on_saved_replay() {
    let mut adapter = Claude::default();
    let mut live = HistoryHarness::default();
    let prompt =
        json!({"type":"user","uuid":"stream-prompt","message":{"content":"Find the answer"}});
    live.apply(adapter.receive(prompt.clone()).unwrap().events);
    let blocks = [
        json!({"type":"thinking","thinking":"Choose a lookup."}),
        json!({"type":"text","text":"Checking the source."}),
        json!({"type":"tool_use","id":"stream-tool","name":"mcp__fixture__lookup","input":{"query":"answer"}}),
    ];
    live.apply(stream_message(&mut adapter, None, "stream-model", &blocks));
    let mut saved_frames = vec![prompt];
    saved_frames.extend(blocks.iter().enumerate().map(|(index, block)| {
        json!({"type":"assistant","uuid":format!("stream-model-{index}"),
            "message":{"id":"stream-model","content":[block]}})
    }));
    for frame in [
        json!({"type":"user","uuid":"stream-tool-result","message":{"content":[
            {"type":"tool_result","tool_use_id":"stream-tool","content":"Found the source."}
        ]}}),
        json!({"type":"assistant","uuid":"stream-answer","message":{"id":"answer",
            "content":[{"type":"text","text":"The answer is ready."}]}}),
    ] {
        live.apply(adapter.receive(frame.clone()).unwrap().events);
        saved_frames.push(frame);
    }
    live.apply(
        adapter
            .receive(json!({"type":"result","uuid":"stream-finished",
        "subtype":"success","is_error":false}))
            .unwrap()
            .events,
    );
    assert!(matches!(
        live.completions.as_slice(),
        [Event::TurnFinished {
            outcome: crate::notifications::Kind::Succeeded,
            ..
        }]
    ));
    let mut saved_adapter = Claude {
        history: Some(correlation_history(saved_frames)),
        ..Claude::default()
    };
    let mut saved = HistoryHarness::default();
    saved.apply_step(saved_adapter.initialize().unwrap());
    assert_eq!(
        live.items()
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        [
            "stream-prompt:0",
            "stream-model:0",
            "stream-model:1",
            "stream-tool",
            "answer:0"
        ]
    );
    live.assert_matches(&mut saved);
}

/// One turn runs one API call per tool round trip, and the turn's
/// `result` is the only frame that used to release their blocks, so a
/// long agentic turn ended the conversation (#262).
#[test]
fn a_long_turn_streams_more_blocks_than_one_message_may_hold() {
    let mut adapter = Claude::default();
    for call in 0..MAX_TOOLS {
        let id = format!("msg-{call}");
        let tool = format!("tool-{call}");
        let events = stream_message(
            &mut adapter,
            None,
            &id,
            &[
                json!({"type":"thinking","thinking":"Plan"}),
                json!({"type":"text","text":"Checking"}),
                json!({"type":"tool_use","id":tool,"name":"Bash","input":{"command":"ls"}}),
            ],
        );
        assert_eq!(errors(&events), Vec::<&str>::new());
        // Each completed assistant frame upserts the item its block streamed.
        let ids = events
            .iter()
            .filter_map(|event| match event {
                Event::Item(item) => Some(item.id.clone()),
                _ => None,
            })
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            ids,
            [format!("{id}:0"), format!("{id}:1"), tool.clone()].into()
        );
        adapter.receive(json!({"type":"user","uuid":format!("result-{call}"),"message":{"id":format!("user-{call}"),"content":[{"type":"tool_result","tool_use_id":tool,"content":"ok"}]}})).unwrap();
        assert!(stream_block_counts(&adapter).0 == 0);
    }
    assert!(adapter.streams.by_parent.is_empty());
}

/// Streams stay independent per parent tool use, and a stream that has
/// stopped no longer counts against the simultaneous-stream bound.
/// The main stream remains available while child streams start and stop.
#[test]
fn stopped_parent_streams_leave_an_open_stream_intact() {
    let mut adapter = Claude::default();
    adapter
        .receive(stream(
            json!({"type":"message_start","message":{"id":"main"}}),
        ))
        .unwrap();
    adapter.receive(stream(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}))).unwrap();
    for task in 0..MAX_PENDING * 2 {
        let events = stream_message(
            &mut adapter,
            Some(&format!("task-{task}")),
            &format!("sub-{task}"),
            &[json!({"type":"text","text":"Subagent report"})],
        );
        assert_eq!(errors(&events), Vec::<&str>::new());
        assert!(events.iter().any(
            |e| matches!(e, Event::SubagentTextDelta { id, item_id, .. } if *id == format!("task-{task}") && *item_id == format!("sub-{task}:0"))
        ));
    }
    assert_eq!(adapter.streams.by_parent.len(), 1);
    let delta = adapter.receive(stream(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Done"}}))).unwrap();
    assert!(delta.events.iter().any(
        |e| matches!(e, Event::TextDelta { id, delta, .. } if id == "main:0" && delta == "Done")
    ));
}

#[test]
fn a_parent_result_preserves_background_child_streams() {
    let mut adapter = Claude::default();
    let child =
        |event: Value| json!({"type":"stream_event", "parent_tool_use_id":"child", "event":event});
    adapter
        .receive(child(
            json!({"type":"message_start","message":{"id":"child-message"}}),
        ))
        .unwrap();
    adapter.receive(child(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}))).unwrap();
    adapter
        .receive(json!({"type":"result","uuid":"parent-result","is_error":false}))
        .unwrap();
    let delta = adapter.receive(child(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"still working"}}))).unwrap();
    assert!(delta.events.iter().any(|event| matches!(event, Event::SubagentTextDelta { id, delta, .. } if id == "child" && delta == "still working")));
    adapter
        .receive(child(json!({"type":"content_block_stop","index":0})))
        .unwrap();
    adapter
        .receive(child(json!({"type":"message_stop"})))
        .unwrap();
    assert!(adapter.streams.by_parent.is_empty());
    assert!(stream_block_counts(&adapter).0 == 0);
    assert!(!adapter.activity.is_busy());
}

/// Claude Code closes a message it abandons mid-stream, but a message
/// that never reaches its `message_stop` is still released once its
/// stream starts another.
#[test]
fn an_unstopped_message_is_released_by_the_next_message_start() {
    let mut adapter = Claude::default();
    adapter
        .receive(stream(
            json!({"type":"message_start","message":{"id":"msg-1"}}),
        ))
        .unwrap();
    adapter.receive(stream(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}))).unwrap();
    adapter.receive(stream(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Partial"}}))).unwrap();
    // The aborted partial frame still upserts the block it streamed.
    let partial = adapter.receive(json!({"type":"assistant","uuid":"a1","message":{"id":"msg-1","content":[{"type":"text","text":"Partial"}]}})).unwrap();
    assert!(
        partial
            .events
            .iter()
            .any(|e| matches!(e, Event::Item(i) if i.id == "msg-1:0"))
    );
    adapter
        .receive(stream(
            json!({"type":"message_start","message":{"id":"msg-2"}}),
        ))
        .unwrap();
    assert!(stream_block_counts(&adapter).0 == 0);
    let events = stream_message(
        &mut adapter,
        None,
        "msg-2",
        &[json!({"type":"text","text":"Retried"})],
    );
    assert_eq!(errors(&events), Vec::<&str>::new());
    assert!(stream_block_counts(&adapter).0 == 0 && adapter.streams.by_parent.is_empty());
}

/// A retried request closes the failed attempt with a synthetic stop for
/// its partial block, which never gets an assistant frame. A tool call
/// cut off mid-input was discarded, so it leaves the transcript.
#[test]
fn a_retried_request_closes_its_partial_attempt() {
    let mut adapter = Claude::default();
    adapter
        .receive(stream(
            json!({"type":"message_start","message":{"id":"msg-1"}}),
        ))
        .unwrap();
    for event in [
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Done"}}),
    ] {
        adapter.receive(stream(event)).unwrap();
    }
    adapter.receive(json!({"type":"assistant","uuid":"a0","message":{"id":"msg-1","content":[{"type":"text","text":"Done"}]}})).unwrap();
    let mut events = Vec::new();
    for event in [
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tool-1","name":"Bash"}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"comm"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_stop"}),
    ] {
        let step = adapter.receive(stream(event)).unwrap();
        assert_eq!(errors(&step.events), Vec::<&str>::new());
        events.extend(step.events);
    }
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ItemsRemoved { ids } if *ids == ["tool-1"]))
    );
    assert!(stream_block_counts(&adapter).0 == 0 && adapter.streams.by_parent.is_empty());
    let events = stream_message(
        &mut adapter,
        None,
        "msg-2",
        &[json!({"type":"tool_use","id":"tool-2","name":"Bash","input":{"command":"ls"}})],
    );
    assert_eq!(errors(&events), Vec::<&str>::new());
    assert!(stream_block_counts(&adapter).0 == 0);
}

/// Claude Code marks the stop of a response it gave up on with the blocks
/// that never get an assistant frame. The retry's answer takes the place of
/// their text, whether it streams or arrives whole. After a Stop or a last
/// failure nothing does, so the text stays.
#[test]
fn a_retry_replaces_the_text_of_the_response_it_gave_up_on() {
    let error = json!({"type":"assistant","uuid":"e","error":"server_error",
        "message":{"id":"e","content":[{"type":"text","text":"API Error"}]}});
    let ended = json!({"type":"result","subtype":"error_during_execution",
        "is_error":true,"uuid":"r"});
    let streamed = stream(json!({"type":"message_start","message":{"id":"msg-2"}}));
    let whole = json!({"type":"assistant","uuid":"a2","message":{"id":"msg-2",
        "content":[{"type":"text","text":"Whole"}]}});
    let marked = |from: u64| {
        let mut stop = stream(json!({"type":"message_stop"}));
        stop["abandoned_blocks"] = json!({"api_message_id":"msg-1","from_block_index":from});
        stop
    };
    for (stop, between, answer, gone) in [
        (marked(1), None, &streamed, true),
        (marked(1), None, &whole, true),
        // The error of a failed attempt is no answer.
        (marked(1), Some(&error), &streamed, true),
        // Neither is a turn that ended, whatever the next one says.
        (marked(1), Some(&ended), &streamed, false),
        // Without the marker nothing is known, nor of blocks it leaves out.
        (
            stream(json!({"type":"message_stop"})),
            None,
            &streamed,
            false,
        ),
        (marked(2), None, &streamed, false),
    ] {
        let mut adapter = Claude::default();
        let mut frames = vec![stream(
            json!({"type":"message_start","message":{"id":"msg-1"}}),
        )];
        for (index, text) in ["Kept", "Partial"].into_iter().enumerate() {
            frames.push(stream(json!({"type":"content_block_start","index":index,
                "content_block":{"type":"text","text":""}})));
            frames.push(stream(json!({"type":"content_block_delta","index":index,
                "delta":{"type":"text_delta","text":text}})));
        }
        frames.push(
            json!({"type":"assistant","uuid":"a1","message":{"id":"msg-1",
            "content":[{"type":"text","text":"Kept"}]}}),
        );
        frames.push(stop.clone());
        for frame in frames.into_iter().chain(between.cloned()) {
            let step = adapter.receive(frame).unwrap();
            assert_eq!(removed(&step.events), Vec::<&str>::new());
        }
        let answered = adapter.receive(answer.clone()).unwrap();
        let expected: &[&str] = if gone { &["msg-1:1"] } else { &[] };
        assert_eq!(
            removed(&answered.events),
            expected,
            "{stop} {between:?} {answer}"
        );
    }

    // An assistant frame that carried a block outweighs the marker.
    let mut adapter = Claude::default();
    let mut frames = vec![stream(
        json!({"type":"message_start","message":{"id":"msg-1"}}),
    )];
    frames.push(stream(json!({"type":"content_block_start","index":0,
        "content_block":{"type":"text","text":"Kept"}})));
    frames.push(
        json!({"type":"assistant","uuid":"a1","message":{"id":"msg-1",
        "content":[{"type":"text","text":"Kept"}]}}),
    );
    frames.extend([marked(0), streamed]);
    let events = receive_all(&mut adapter, frames);
    assert_eq!(removed(&events), Vec::<&str>::new());
}

/// The frames of a call that started streaming in `message` and was cut off
/// before any of its input arrived, under `parent`.
fn cut_off_call(parent: Option<&str>, message: &str, tool: &str) -> Vec<Value> {
    [
        json!({"type":"message_start","message":{"id":message}}),
        json!({"type":"content_block_start","index":0,
            "content_block":{"type":"tool_use","id":tool,"name":"Bash","input":{}}}),
        json!({"type":"content_block_delta","index":0,
            "delta":{"type":"input_json_delta","partial_json":""}}),
    ]
    .into_iter()
    .map(|event| json!({"type":"stream_event","parent_tool_use_id":parent,"event":event}))
    .collect()
}

fn receive_all(adapter: &mut Claude, frames: impl IntoIterator<Item = Value>) -> Vec<Event> {
    let mut events = Vec::new();
    for frame in frames {
        let step = adapter.receive(frame).unwrap();
        assert_eq!(errors(&step.events), Vec::<&str>::new());
        events.extend(step.events);
    }
    events
}

/// The row a call shows from its first fragment says nothing of its command
/// until the command arrives. A call cut off before then, which the
/// request's retry replaces without closing, never ran: its row leaves
/// rather than staying "running" an unknown command for good.
#[test]
fn a_call_its_retry_replaces_unclosed_leaves_the_transcript() {
    let mut adapter = Claude::default();
    let started = receive_all(&mut adapter, cut_off_call(None, "msg-1", "tool-1"));
    assert!(started.iter().any(|event| matches!(event,
        Event::Item(Item { id, content: ItemContent::Command { command, .. }, .. })
            if id == "tool-1" && command.is_empty())));

    let retried = stream_message(
        &mut adapter,
        None,
        "msg-2",
        &[json!({"type":"tool_use","id":"tool-2","name":"Bash","input":{"command":"ls"}})],
    );
    assert_eq!(
        retried
            .iter()
            .filter_map(|event| match event {
                Event::ItemsRemoved { ids } => Some(ids.as_slice()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        [["tool-1".to_owned()].as_slice()]
    );
    assert!(retried.iter().any(|event| matches!(event,
        Event::Item(Item { id, content: ItemContent::Command { command, .. }, .. })
            if id == "tool-2" && command == "ls")));
    assert!(stream_block_counts(&adapter).0 == 0 && adapter.streams.by_parent.is_empty());
}

/// A message that stops, or a turn that ends, with a call still unclosed
/// and never carried whole drops that call too; one its assistant frame
/// carried stays, and so does everything else the message said.
#[test]
fn a_call_its_message_ends_without_stays_only_once_carried() {
    for end in ["message_stop", "result", "interrupted"] {
        let mut adapter = Claude::default();
        let mut frames = cut_off_call(None, "msg-1", "cut");
        frames.extend([
            stream(json!({"type":"content_block_start","index":1,
                "content_block":{"type":"tool_use","id":"carried","name":"Bash","input":{}}})),
            json!({"type":"assistant","uuid":"a1","message":{"id":"msg-1","content":[
                {"type":"tool_use","id":"carried","name":"Bash","input":{"command":"ls"}}]}}),
            stream(json!({"type":"content_block_start","index":2,
                "content_block":{"type":"text","text":"Partial"}})),
        ]);
        receive_all(&mut adapter, frames);
        let ended = adapter
            .receive(match end {
                "result" => {
                    json!({"type":"result","subtype":"success","is_error":false,"result":""})
                }
                // Stop pressed while the call was being written.
                "interrupted" => json!({"type":"result","subtype":"error_during_execution",
                    "is_error":true,"uuid":"r"}),
                _ => stream(json!({"type":"message_stop"})),
            })
            .unwrap()
            .events;
        let removed: Vec<&String> = ended
            .iter()
            .flat_map(|event| match event {
                Event::ItemsRemoved { ids } => ids.as_slice(),
                _ => &[],
            })
            .collect();
        assert_eq!(removed, ["cut"], "{end}");
        assert!(adapter.streams.by_parent.is_empty(), "{end}");
    }
}

/// A command whose block stops before any of its input arrived was cut
/// off: no command has no input. It leaves the transcript rather than
/// becoming a raw "Bash" call. One that an assistant frame carried whole
/// before its stop stays as that frame left it.
#[test]
fn a_command_that_stops_without_input_leaves_until_carried() {
    let mut adapter = Claude::default();
    receive_all(&mut adapter, cut_off_call(None, "msg-1", "tool-1"));
    let stopped = receive_all(
        &mut adapter,
        [stream(json!({"type":"content_block_stop","index":0}))],
    );
    assert_eq!(
        stopped,
        [Event::ItemsRemoved {
            ids: vec!["tool-1".into()]
        }]
    );
    let ended = receive_all(&mut adapter, [stream(json!({"type":"message_stop"}))]);
    assert_eq!(ended, []);

    // Its stop arriving after the frame that carried it changes nothing.
    let mut adapter = Claude::default();
    receive_all(&mut adapter, cut_off_call(None, "msg-1", "tool-1"));
    let carried = receive_all(
        &mut adapter,
        [
            json!({"type":"assistant","uuid":"a1","message":{"id":"msg-1","content":[
            {"type":"tool_use","id":"tool-1","name":"Bash","input":{"command":"ls"}}]}}),
        ],
    );
    assert!(carried.iter().any(|event| matches!(event,
        Event::Item(Item { content: ItemContent::Command { command, .. }, .. }) if command == "ls")));
    let stopped = receive_all(
        &mut adapter,
        [
            stream(json!({"type":"content_block_stop","index":0})),
            stream(json!({"type":"message_stop"})),
        ],
    );
    assert_eq!(stopped, []);
}

fn removed(events: &[Event]) -> Vec<&str> {
    events
        .iter()
        .flat_map(|event| match event {
            Event::ItemsRemoved { ids } | Event::SubagentItemsRemoved { ids, .. } => ids.as_slice(),
            _ => &[],
        })
        .map(String::as_str)
        .collect()
}

/// Whether a call ran is the stream's to say, not the tool cache's: a call
/// its assistant frame carried stays when its message ends, even after the
/// cache, which a history page can fill, has let it go.
#[test]
fn a_carried_call_stays_after_the_tool_cache_lets_it_go() {
    let mut adapter = Claude::default();
    receive_all(&mut adapter, cut_off_call(None, "msg-1", "tool-1"));
    receive_all(
        &mut adapter,
        [
            json!({"type":"assistant","uuid":"a1","message":{"id":"msg-1","content":[
            {"type":"tool_use","id":"tool-1","name":"Bash","input":{"command":"ls"}}]}}),
        ],
    );
    adapter.tools.clear();
    adapter.tool_order.clear();
    adapter.evicted_launches.clear();
    let ended = receive_all(&mut adapter, [stream(json!({"type":"message_stop"}))]);
    assert_eq!(removed(&ended), Vec::<&str>::new());
}

/// Of a message's calls, only the one its stream left unfinished leaves:
/// one whose block stopped stays without an assistant frame, and so does a
/// tool that takes no input and streamed none.
#[test]
fn only_the_unfinished_call_of_a_message_leaves() {
    let mut adapter = Claude::default();
    let mut frames = cut_off_call(None, "msg-1", "cut");
    frames.splice(
        1..1,
        [
            stream(json!({"type":"content_block_start","index":1,
                "content_block":{"type":"tool_use","id":"stopped","name":"Bash","input":{}}})),
            stream(json!({"type":"content_block_delta","index":1,
                "delta":{"type":"input_json_delta","partial_json":"{\"command\":\"ls\"}"}})),
            stream(json!({"type":"content_block_stop","index":1})),
            stream(json!({"type":"content_block_start","index":2,
                "content_block":{"type":"tool_use","id":"no-input","name":"EnterPlanMode","input":{}}})),
            stream(json!({"type":"content_block_stop","index":2})),
        ],
    );
    let streamed = receive_all(&mut adapter, frames);
    assert_eq!(removed(&streamed), Vec::<&str>::new());
    assert!(streamed.iter().any(|event| matches!(event,
        Event::Item(Item { id, content: ItemContent::Command { command, .. }, .. })
            if id == "stopped" && command == "ls")));
    let ended = receive_all(&mut adapter, [stream(json!({"type":"message_stop"}))]);
    assert_eq!(removed(&ended), ["cut"]);
}

/// A call a subagent's assistant frame carried stays in its transcript.
#[test]
fn a_subagents_carried_call_stays_when_its_message_ends() {
    let mut adapter = Claude::default();
    receive_all(&mut adapter, cut_off_call(Some("agent"), "msg-1", "tool-1"));
    let carried = receive_all(
        &mut adapter,
        [
            json!({"type":"assistant","uuid":"a1","parent_tool_use_id":"agent",
            "message":{"id":"msg-1","content":[
                {"type":"tool_use","id":"tool-1","name":"Bash","input":{"command":"ls"}}]}}),
        ],
    );
    assert!(carried.iter().any(|event| matches!(event,
        Event::SubagentItem { item: Item { content: ItemContent::Command { command, .. }, .. }, .. }
            if command == "ls")));
    let ended = receive_all(
        &mut adapter,
        [json!({"type":"stream_event","parent_tool_use_id":"agent",
            "event":{"type":"message_stop"}})],
    );
    assert_eq!(removed(&ended), Vec::<&str>::new());
}

/// A subagent's cut-off call leaves that subagent's transcript.
#[test]
fn a_subagents_unclosed_call_leaves_its_transcript() {
    let mut adapter = Claude::default();
    receive_all(&mut adapter, cut_off_call(Some("agent"), "msg-1", "tool-1"));
    let restarted = receive_all(&mut adapter, cut_off_call(Some("agent"), "msg-2", "tool-2"));
    assert!(restarted.contains(&Event::SubagentItemsRemoved {
        id: "agent".into(),
        ids: vec!["tool-1".into()],
    }));
    let ended = receive_all(
        &mut adapter,
        [json!({"type":"stream_event","parent_tool_use_id":"agent",
            "event":{"type":"message_stop"}})],
    );
    assert_eq!(
        ended,
        [Event::SubagentItemsRemoved {
            id: "agent".into(),
            ids: vec!["tool-2".into()],
        }]
    );
}

/// A message with more blocks than the bound degrades to whole blocks
/// rather than ending the conversation, and the bound still holds.
#[test]
fn a_runaway_message_stops_streaming_without_ending_the_conversation() {
    let mut adapter = Claude::default();
    let mut events = adapter
        .receive(stream(
            json!({"type":"message_start","message":{"id":"msg-1"}}),
        ))
        .unwrap()
        .events;
    for index in 0..MAX_TOOLS + 8 {
        for event in [
            json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":"x"}}),
        ] {
            events.extend(adapter.receive(stream(event)).unwrap().events);
        }
        events.extend(adapter.receive(json!({"type":"assistant","uuid":format!("a{index}"),"message":{"id":"msg-1","content":[{"type":"text","text":"x"}]}})).unwrap().events);
        events.extend(
            adapter
                .receive(stream(json!({"type":"content_block_stop","index":index})))
                .unwrap()
                .events,
        );
    }
    assert_eq!(errors(&events).len(), 1);
    assert_eq!(stream_block_counts(&adapter).0, MAX_TOOLS);
    // The blocks past the bound still arrive whole with their frames.
    let last = format!("msg-1:{}", MAX_TOOLS + 7);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Item(i) if i.id == last))
    );
    adapter
        .receive(stream(json!({"type":"message_stop"})))
        .unwrap();
    assert!(stream_block_counts(&adapter).0 == 0);
    let next = stream_message(
        &mut adapter,
        None,
        "msg-2",
        &[json!({"type":"text","text":"Streams again"})],
    );
    assert_eq!(errors(&next), Vec::<&str>::new());
    assert!(
        next.iter()
            .any(|e| matches!(e, Event::TextDelta { id, .. } if id == "msg-2:0"))
    );
}

/// Other messages' carriers filling the correlation window must not
/// renumber a message whose later blocks are still arriving.
#[test]
fn an_in_flight_message_keeps_its_block_ids_past_the_carrier_window() {
    let mut adapter = Claude::default();
    let block = |carrier: &str, message: &str, text: &str| json!({"type":"assistant","uuid":carrier,"message":{"id":message,"content":[{"type":"text","text":text}]}});
    adapter.receive(block("slow-0", "slow", "First")).unwrap();
    for message in 0..1024 {
        for part in 0..2 {
            adapter
                .receive(block(
                    &format!("c{message}-{part}"),
                    &format!("m{message}"),
                    "Parallel",
                ))
                .unwrap();
        }
    }
    let second = adapter.receive(block("slow-1", "slow", "Second")).unwrap();
    assert!(
        second
            .events
            .iter()
            .any(|e| matches!(e, Event::Item(i) if i.id == "slow:1"))
    );
    assert!(adapter.message_offsets.len() <= 2048 && adapter.carrier_offsets.len() <= 2048);
}

#[test]
fn mid_stream_surviving_background_agent_continues_after_clear_while_root_stream_resets() {
    let mut adapter = Claude::default();
    let session = "00000000-0000-4000-8000-000000000001";
    adapter
        .receive(json!({
            "type":"assistant","uuid":"a-bg","message":{"id":"m-bg","role":"assistant","content":[
                {"type":"tool_use","id":"bg-stream","name":"Agent","input":{"name":"Streamer","description":"Stream work","prompt":"Work","run_in_background":true}}
            ]}
        }))
        .unwrap();
    adapter
        .receive(json!({
            "type":"system","subtype":"task_started","uuid":"ts-bg","session_id":session,
            "task_id":"a-stream","tool_use_id":"bg-stream","task_type":"local_agent",
            "description":"Stream work","is_backgrounded":true,"spawn_depth":1
        }))
        .unwrap();

    // Open a root stream and a surviving background agent's stream.
    adapter
        .receive(stream(
            json!({"type":"message_start","message":{"id":"root-msg"}}),
        ))
        .unwrap();
    adapter.receive(known_block_start(0, "text")).unwrap();
    adapter
        .receive(json!({
            "type":"stream_event","uuid":"child-s0","parent_tool_use_id":"bg-stream",
            "event":{"type":"message_start","message":{"id":"child-msg"}}
        }))
        .unwrap();
    adapter
        .receive(json!({
            "type":"stream_event","uuid":"child-s1","parent_tool_use_id":"bg-stream",
            "event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}
        }))
        .unwrap();
    assert_eq!(stream_block_counts(&adapter), (2, 0));

    // /clear drops the root stream but keeps the surviving agent's open stream.
    adapter
        .receive(json!({"type":"conversation_reset"}))
        .unwrap();
    assert!(!adapter.streams.by_parent.contains_key(""));
    assert!(adapter.streams.by_parent.contains_key("bg-stream"));
    assert_eq!(stream_block_counts(&adapter), (1, 0));

    // Continuing deltas for the surviving background agent succeed cleanly.
    let delta = adapter
        .receive(json!({
            "type":"stream_event","uuid":"child-s2","parent_tool_use_id":"bg-stream",
            "event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"still going"}}
        }))
        .unwrap();
    assert!(delta.events.iter().any(|event| matches!(
        event,
        Event::SubagentTextDelta { id, delta, .. } if id == "bg-stream" && delta == "still going"
    )));
    adapter
        .receive(json!({
            "type":"stream_event","uuid":"child-s3","parent_tool_use_id":"bg-stream",
            "event":{"type":"content_block_stop","index":0}
        }))
        .unwrap();
    adapter
        .receive(json!({
            "type":"stream_event","uuid":"child-s4","parent_tool_use_id":"bg-stream",
            "event":{"type":"message_stop"}
        }))
        .unwrap();
    assert_eq!(stream_block_counts(&adapter), (0, 0));
}
