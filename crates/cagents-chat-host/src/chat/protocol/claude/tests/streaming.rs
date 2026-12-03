use super::*;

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
        assert_eq!(adapter.blocks.len(), 1);
        assert!(adapter.ignored_blocks.is_empty());
        assert!(matches!(
            &adapter.blocks[&(ScopedId::new(None, "m"), 0)].item.content,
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
    assert_eq!(adapter.ignored_blocks.len(), MAX_TOOLS);
}

#[test]
fn known_stream_tool_metadata_is_validated_before_the_block_budget() {
    for (retained_type, count) in [
        ("future_content", 0),
        ("future_content", MAX_TOOLS - 1),
        ("future_content", MAX_TOOLS),
        ("text", MAX_TOOLS),
    ] {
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
                    let mut adapter = Claude::default();
                    adapter
                        .receive(stream(json!({"type":"message_start","message":{"id":"m"}})))
                        .unwrap();
                    for index in 0..count {
                        adapter
                            .receive(stream(json!({"type":"content_block_start","index":index,
                                "content_block":{"type":retained_type,"text":""}})))
                            .unwrap();
                    }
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
                    assert_eq!(adapter.blocks.len() + adapter.ignored_blocks.len(), count);
                    assert!(!adapter.streams[""].truncated);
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
                let mut adapter = Claude::default();
                adapter
                    .receive(stream(json!({"type":"message_start","message":{"id":"m"}})))
                    .unwrap();
                for index in 0..count {
                    adapter
                        .receive(stream(json!({"type":"content_block_start","index":index,
                            "content_block":{"type":retained_type,"text":""}})))
                        .unwrap();
                }
                let mut events = Vec::new();
                for index in count..MAX_TOOLS + 2 {
                    events.extend(
                        adapter
                            .receive(stream(json!({"type":"content_block_start","index":index,
                                "content_block":{"type":block_type,"id":format!("tool-{index}"),"name":"Bash"}})))
                            .unwrap()
                            .events,
                    );
                    assert_eq!(
                        adapter.blocks.len() + adapter.ignored_blocks.len(),
                        MAX_TOOLS
                    );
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
                assert!(adapter.busy && adapter.streams[""].truncated);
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
            for payload in [
                None,
                Some(Value::Null),
                Some(json!(false)),
                Some(json!(7)),
                Some(json!({})),
                Some(json!([])),
            ] {
                let mut adapter = Claude::default();
                adapter
                    .receive(stream(json!({"type":"message_start","message":{"id":"m"}})))
                    .unwrap();
                for index in 0..count {
                    adapter
                        .receive(stream(json!({"type":"content_block_start","index":index,
                            "content_block":{"type":"future_content"}})))
                        .unwrap();
                }
                let block = match block_type {
                    "text" => json!({"type":"text","text":""}),
                    "thinking" => json!({"type":"thinking","thinking":""}),
                    _ => json!({"type":block_type,"id":"tool","name":"Opaque"}),
                };
                adapter
                    .receive(stream(json!({"type":"content_block_start","index":count,
                        "content_block":block})))
                    .unwrap();
                assert_eq!(adapter.streams[""].truncated, count == MAX_TOOLS);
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
                assert_eq!(
                    adapter.blocks.len() + adapter.ignored_blocks.len(),
                    MAX_TOOLS
                );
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
            let mut adapter = Claude::default();
            adapter
                .receive(stream(json!({"type":"message_start","message":{"id":"m"}})))
                .unwrap();
            for index in 0..count {
                adapter
                    .receive(stream(json!({"type":"content_block_start","index":index,
                        "content_block":{"type":"future_content"}})))
                    .unwrap();
            }
            let block = match block_type {
                "text" => json!({"type":"text","text":""}),
                "thinking" => json!({"type":"thinking","thinking":""}),
                _ => json!({"type":block_type,"id":"tool","name":"Opaque"}),
            };
            let start = adapter
                .receive(stream(json!({"type":"content_block_start","index":count,
                    "content_block":block})))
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
                        Event::Item(Item {
                            content: ItemContent::Tool { input, .. },
                            ..
                        }) => input == payload,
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
            assert_eq!(
                adapter.blocks.len() + adapter.ignored_blocks.len(),
                MAX_TOOLS
            );
        }
    }
}

/// Claude Code 2.1.296 sends `post_turn_summary` before every result; the
/// frame below keeps a live haiku turn's fields with fixture identifiers.
#[test]
fn a_post_turn_summary_does_not_fail_the_turn() {
    let mut adapter = Claude {
        busy: true,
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
    assert!(!adapter.busy);
}

#[test]
fn unknown_frames_do_not_interrupt_a_streamed_turn() {
    let mut adapter = Claude {
        busy: true,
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
    assert!(!adapter.busy);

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
    assert!(!adapter.blocks.contains_key(&(ScopedId::new(None, "m"), 0)));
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
    assert!(adapter.ignored_blocks.is_empty());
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
        adapter.ignored_blocks.is_empty(),
        "a new message settles the abandoned stream"
    );
    assert!(adapter.blocks.is_empty());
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
    assert_eq!(adapter.ignored_blocks.len(), MAX_TOOLS);
    // Replacement at a full budget releases only that exact index.
    adapter.receive(json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"known"}}})).unwrap();
    assert_eq!(adapter.blocks.len(), 1);
    assert_eq!(adapter.ignored_blocks.len(), MAX_TOOLS - 1);
    adapter.receive(json!({"type":"stream_event","event":{"type":"content_block_start","index":MAX_TOOLS,"content_block":{"type":"future_content"}}})).unwrap();
    assert_eq!(
        adapter.blocks.len() + adapter.ignored_blocks.len(),
        MAX_TOOLS
    );
    adapter
        .receive(json!({"type":"conversation_reset"}))
        .unwrap();
    assert!(adapter.blocks.is_empty() && adapter.ignored_blocks.is_empty());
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
        assert!(adapter.blocks.is_empty());
    }
    assert!(adapter.streams.is_empty());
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
    assert_eq!(adapter.streams.len(), 1);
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
    assert!(adapter.streams.is_empty());
    assert!(adapter.blocks.is_empty());
    assert!(!adapter.busy);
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
    assert!(adapter.blocks.is_empty());
    let events = stream_message(
        &mut adapter,
        None,
        "msg-2",
        &[json!({"type":"text","text":"Retried"})],
    );
    assert_eq!(errors(&events), Vec::<&str>::new());
    assert!(adapter.blocks.is_empty() && adapter.streams.is_empty());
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
    assert!(adapter.blocks.is_empty() && adapter.streams.is_empty());
    let events = stream_message(
        &mut adapter,
        None,
        "msg-2",
        &[json!({"type":"tool_use","id":"tool-2","name":"Bash","input":{"command":"ls"}})],
    );
    assert_eq!(errors(&events), Vec::<&str>::new());
    assert!(adapter.blocks.is_empty());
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
    assert_eq!(adapter.blocks.len(), MAX_TOOLS);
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
    assert!(adapter.blocks.is_empty());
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
