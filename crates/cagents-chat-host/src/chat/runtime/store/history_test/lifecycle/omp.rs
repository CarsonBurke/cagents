use super::*;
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

/// A new process numbers its requests from the start again. Its runs must
/// still be told from the last one's, or they end without a notification.
#[test]
fn a_reopened_omp_conversation_names_its_runs_apart_from_the_last_process() {
    let directory = tempfile::tempdir().unwrap();
    let started = || {
        let mut reopened = Replay::new(Provider::Omp, directory.path(), Some(SESSION));
        let first_page = open(&mut reopened);
        reopened.receive(page(&first_page, &[], None));
        reopened.start_run(RunId::new(), FIRST_PROMPT);
        match reopened.execution.as_slice() {
            [(_, ProviderEvent::Started { key })] => key.clone(),
            other => panic!("one run starts: {other:?}"),
        }
    };
    assert_ne!(started(), started());
}

#[test]
fn legacy_omp_independent_turn_does_not_finish_a_pending_extension_command() {
    independent_turn_does_not_finish_extension(false);
}

#[test]
fn modern_omp_independent_turn_waits_for_the_extension_receipt() {
    independent_turn_does_not_finish_extension(true);
}

fn independent_turn_does_not_finish_extension(modern: bool) {
    let directory = tempfile::tempdir().unwrap();
    let mut live = Replay::new(Provider::Omp, directory.path(), None);
    let first_page = open(&mut live);
    live.receive(page(&first_page, &[], None));
    live.receive(json!({"type": "available_commands_update",
        "commands": [{"name": "wait-for-extension", "source": "extension"}]}));

    let run = RunId::new();
    let writes = live.start_run(run, "/wait-for-extension");
    let prompt = request(&writes, "type", "prompt");
    let id = prompt["id"].as_str().unwrap();
    let key = format!("omp-request:{id}");
    live.receive(reply(prompt, json!({})));

    let delivery = json!({"role": "custom", "customType": "extension-delivery", "display": true,
        "timestamp": 1, "content": "Independent extension delivery"});
    let answer = json!({"role": "assistant", "timestamp": 2, "stopReason": "stop",
        "content": [{"type": "text", "text": "Independent extension reply"}],
        "usage": {"input": 31, "output": 17, "cost": {"total": 0.001}}});
    live.receive(json!({"type": "agent_start"}));
    for message in [&delivery, &answer] {
        for kind in ["message_start", "message_end"] {
            live.receive(json!({"type": kind, "message": message}));
        }
    }
    let reads = live
        .receive(json!({"type": "agent_end", "isTerminal": true, "messages": [delivery, answer]}));
    let probe = request(&reads, "type", "get_state");
    assert!(live.stored.completions.is_empty());
    assert_eq!(
        live.execution,
        [
            (run, ProviderEvent::Started { key: key.clone() }),
            (run, ProviderEvent::Settled),
        ],
        "a provisional exchange must leave the command's outcome pending"
    );

    let mut state = idle(probe);
    if modern {
        state["data"]["isSettled"] = false.into();
    }
    live.receive(state);
    assert!(!live.stored.busy);
    let interrupted = (
        run,
        ProviderEvent::Finished {
            outcome: Kind::Interrupted,
        },
    );
    if modern {
        assert_eq!(live.execution.len(), 2);
    } else {
        assert_eq!(live.execution.last(), Some(&interrupted));
    }

    let consumed = json!({"type": "prompt_result", "id": id, "agentInvoked": false});
    live.receive(consumed.clone());
    live.receive(consumed);
    if modern {
        live.assert_execution_finished(run, &key);
    } else {
        assert_eq!(live.execution.len(), 3);
        assert_eq!(live.execution.last(), Some(&interrupted));
    }
    assert!(matches!(
        live.stored.completions.as_slice(),
        [
            Event::TurnFinished {
                key: None,
                outcome: Kind::Succeeded
            },
            Event::Execution { .. }
        ]
    ));
    let mut saved = Replay::new(Provider::Omp, directory.path(), Some(SESSION));
    let first_page = open(&mut saved);
    saved.receive(page(&first_page, &[delivery, answer], None));
    live.stored.assert_matches(&mut saved.stored);
    assert_eq!(live.stored.items().len(), 2);
}

#[test]
fn legacy_omp_model_invocations_keep_the_terminal_and_idle_fallback() {
    let directory = tempfile::tempdir().unwrap();
    let mut live = Replay::new(Provider::Omp, directory.path(), None);
    let first_page = open(&mut live);
    live.receive(page(&first_page, &[], None));
    live.receive(
        json!({"type": "response", "command": "get_available_commands", "success": true,
        "data": {"commands": [
            {"name": "skill:review", "source": "skill"},
            {"name": "model-extension", "source": "extension"}
        ]}}),
    );

    // A legacy peer's bare ACK cannot attribute a slash command's turn, since
    // the catalog may be stale; that path ends Interrupted, as in
    // `stale_legacy_catalog_cannot_attach_an_independent_reply_to_a_run`.
    // A prompt that starts with a path is not a command.
    for (index, (input, ack, late_ack)) in [
        ("/skill:review", json!({"agentInvoked": true}), false),
        ("/tmp/log.txt summarize this", json!({}), false),
        ("/model-extension", json!({"agentInvoked": true}), true),
    ]
    .into_iter()
    .enumerate()
    {
        live.execution.clear();
        live.stored.completions.clear();
        let run = RunId::new();
        let writes = live.start_run(run, input);
        let prompt = request(&writes, "type", "prompt");
        let key = format!("omp-request:{}", prompt["id"].as_str().unwrap());
        if !late_ack {
            live.receive(reply(prompt, ack.clone()));
        }
        live.receive(json!({"type": "agent_start"}));
        let answer = json!({"role": "assistant", "timestamp": index, "stopReason": "stop",
            "content": [{"type": "text", "text": FIRST_ANSWER}],
            "usage": {"input": 3, "output": 5}});
        live.receive(json!({"type": "message_end", "message": answer}));
        let reads = live.receive(json!({"type": "agent_end", "messages": [answer]}));
        let reads = if late_ack {
            live.receive(json!({"type": "auto_compaction_start"}));
            let pending = live.receive(reply(prompt, ack));
            let mut state = idle(request(&pending, "type", "get_state"));
            state["data"]["isCompacting"] = true.into();
            live.receive(state);
            assert_eq!(live.execution.len(), 2);
            live.receive(json!({"type": "auto_compaction_end"}))
        } else {
            reads
        };
        live.receive(idle(request(&reads, "type", "get_state")));
        live.assert_execution_finished(run, &key);
        assert_eq!(
            live.stored
                .completions
                .iter()
                .filter(|event| matches!(event, Event::TurnFinished { .. }))
                .count(),
            1,
            "{input}"
        );
    }
}

#[test]
fn legacy_omp_stop_interrupts_a_yielded_run_and_admits_the_next_prompt() {
    for (late_ack, stop_during_loop) in [(false, false), (true, false), (false, true)] {
        assert_legacy_stop_releases_the_run(late_ack, stop_during_loop);
    }
}

fn assert_legacy_stop_releases_the_run(late_ack: bool, stop_during_loop: bool) {
    let directory = tempfile::tempdir().unwrap();
    let mut live = Replay::new(Provider::Omp, directory.path(), None);
    let first_page = open(&mut live);
    assert!(live.receive(page(&first_page, &[], None)).is_empty());

    let run = RunId::new();
    let writes = live.start_run(run, FIRST_PROMPT);
    let prompt = request(&writes, "type", "prompt");
    let key = format!("omp-request:{}", prompt["id"].as_str().unwrap());
    let accepted = reply(prompt, json!({}));
    if !late_ack {
        assert!(live.receive(accepted.clone()).is_empty());
    }
    assert!(live.receive(json!({"type": "agent_start"})).is_empty());
    if late_ack {
        assert!(live.receive(accepted).is_empty());
    }
    let pause = |live: &mut Replay| {
        let step = live
            .adapter
            .receive(json!({"type": "agent_end", "isTerminal": false, "messages": []}))
            .unwrap();
        if late_ack {
            assert!(!step.events.contains(&Event::Execution {
                run,
                event: ProviderEvent::Scope,
            }));
        }
        assert!(live.apply(step).is_empty());
    };
    if !stop_during_loop {
        pause(&mut live);
    }

    let refresh = live.adapter.command(Command::Refresh).unwrap();
    let reads = live.apply(refresh);
    let earlier_state = request(&reads, "type", "get_state");
    let interrupt = live.adapter.command(Command::Interrupt).unwrap();
    let writes = live.apply(interrupt);
    let abort = request(&writes, "type", "abort");
    if stop_during_loop {
        pause(&mut live);
    }
    let ack = reply(abort, json!({}));
    let checks = live.receive(ack.clone());
    let probe = request(&checks, "type", "get_state");
    assert!(live.receive(idle(earlier_state)).is_empty());
    assert!(live.stored.busy);
    assert!(live.stored.completions.is_empty());

    let mut stopped = idle(probe);
    // OMP can leave its separate follow-up queue parked after Stop.
    stopped["data"]["queuedMessageCount"] = 1.into();
    assert!(live.receive(stopped).is_empty());
    assert!(!live.stored.busy);
    assert_eq!(
        live.execution.as_slice(),
        [
            (run, ProviderEvent::Started { key }),
            (
                run,
                ProviderEvent::Finished {
                    outcome: Kind::Interrupted
                }
            ),
        ]
    );
    // The paused prompt may have finished before OMP rewrote its end, so
    // its turn ends with an unknown outcome, which the reader is told.
    assert_eq!(
        live.stored
            .completions
            .iter()
            .filter_map(|event| match event {
                Event::TurnFinished {
                    key: Some(_),
                    outcome,
                } => Some(*outcome),
                _ => None,
            })
            .collect::<Vec<_>>(),
        [Kind::Interrupted]
    );
    let completions = live.stored.completions.len();

    let next = RunId::new();
    let writes = live.start_run(next, "Follow up after Stop");
    let next_prompt = request(&writes, "type", "prompt");
    assert!(live.receive(reply(next_prompt, json!({}))).is_empty());
    assert!(live.receive(json!({"type": "agent_start"})).is_empty());
    assert!(live.receive(ack).is_empty());
    assert!(live.receive(idle(probe)).is_empty());
    assert!(live.stored.busy);
    assert_eq!(live.execution.len(), 3);
    assert_eq!(live.stored.completions.len(), completions);

    let next_id = &next_prompt["id"];
    assert!(
        live.receive(json!({"type": "agent_end", "isTerminal": true}))
            .iter()
            .any(|frame| frame["type"] == "get_state")
    );
    assert!(
        live.receive(json!({"type": "prompt_result", "id": next_id, "status": "completed"}))
            .is_empty()
    );
    assert_eq!(
        &live.execution[3..],
        [
            (next, ProviderEvent::Settled),
            (
                next,
                ProviderEvent::Finished {
                    outcome: Kind::Succeeded
                }
            )
        ]
    );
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
    live.assert_plain_success(run, &key, &mut saved);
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
}

/// Reopened, a compacted conversation starts at the summary. A search that
/// comes to it reads on through what the session file has from before.
#[test]
fn find_reaches_words_from_before_an_omp_compaction() {
    use crate::chat::find::{Earlier, Request, Start};

    let directory = tempfile::tempdir().unwrap();
    let sessions = directory.path().join("agent/sessions/project");
    std::fs::create_dir_all(&sessions).unwrap();
    let file = sessions.join("saved.jsonl");
    let entries = [
        json!({"type": "session", "id": SESSION}),
        json!({"type": "message", "id": "asked", "parentId": null,
            "timestamp": "2026-01-02T03:04:05.000Z", "message": {
                "role": "user", "timestamp": 1_767_323_045_000_i64,
                "content": "Paint the lighthouse"}}),
        json!({"type": "compaction", "id": "compacted", "parentId": "asked",
            "timestamp": "2026-01-02T03:05:00.250Z", "summary": "Painting was planned."}),
    ];
    let lines: String = entries.iter().map(|entry| format!("{entry}\n")).collect();
    std::fs::write(&file, lines).unwrap();

    let mut saved = Replay::new(Provider::Omp, directory.path(), Some(SESSION));
    assert!(saved.initialize().is_empty());
    let negotiate = saved.receive(json!({"type": "ready"}));
    let refresh = saved.receive(reply(
        request(&negotiate, "type", "negotiate_protocol"),
        json!({"protocolVersion": 2}),
    ));
    let mut state = idle(request(&refresh, "type", "get_state"));
    state["data"]["sessionFile"] = file.to_str().unwrap().into();
    let pages = saved.receive(state);
    let summary = json!({"role": "compactionSummary", "timestamp": 1_767_323_100_250_i64,
        "summary": "Painting was planned."});
    saved.receive(page(
        request(&pages, "type", "get_messages_page"),
        &[summary],
        None,
    ));

    // One answer can run out of time before it has read both rows.
    let matches = |saved: &mut Replay| {
        let mut search = Request {
            chat: crate::model::TerminalId::new(),
            query: "lighthouse".into(),
            from: Start::Newest,
            directory: String::new(),
            home: None,
            retry: false,
            known: None,
            words: false,
            message: None,
        };
        let mut matches = 0;
        loop {
            let found = saved.stored.store.reader().unwrap().find(&search).unwrap();
            matches += found.matches.len();
            if found.done {
                return matches;
            }
            search.from = Start::Before(found.next);
        }
    };
    assert_eq!(matches(&mut saved), 0);
    assert_eq!(
        saved.stored.store.earlier_for_find(true, false),
        Earlier::Loading
    );

    assert!(saved.stored.store.fill());
    let asked = saved.adapter.command(Command::LoadEarlier).unwrap();
    assert!(saved.apply(asked).is_empty());
    assert!(saved.stored.history_loading);
    let answered = saved.adapter.refresh_metadata().unwrap();
    assert!(saved.apply(answered).is_empty());
    assert!(!saved.stored.history_loading);

    assert_eq!(matches(&mut saved), 1);
    assert_eq!(
        saved.stored.store.earlier_for_find(true, false),
        Earlier::None
    );
}
