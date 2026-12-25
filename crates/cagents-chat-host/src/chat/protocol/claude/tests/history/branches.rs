use super::super::*;

#[test]
fn retained_history_publishes_one_complete_address_snapshot() {
    use crate::chat::{
        protocol::TransportSpec,
        runtime::{Handle, Update, preflight},
    };

    const CHILDREN: usize = 256;
    let address = |index| format!("a{index:016x}");
    let tool_id = |index| format!("toolu_agent_{index:04}");
    let frames = (0..CHILDREN)
        .flat_map(|index| {
            let tool = tool_id(index);
            [
                json!({"type":"assistant","message":{"content":[
                    {"type":"tool_use","id":tool,"name":"Agent","input":{"description":"Review changes"}}
                ]}}),
                json!({"type":"user","toolUseResult":{"agentId":address(index)},"message":{"content":[
                    {"type":"tool_result","tool_use_id":tool,"content":"Reviewed"}
                ]}}),
            ]
        })
        .collect();
    let history = correlation_history(frames);
    let cwd = tempfile::tempdir().unwrap();
    let mut spec = ProcessSpec::from(&crate::model::LaunchRecipe {
        program: "unused-history-reader".into(),
        working_directory: cwd.path().into(),
        arguments: Vec::new(),
        environment: Default::default(),
        unset_environment: Default::default(),
    });
    spec.transport = TransportSpec::History;
    let session_id = history.session_id.clone();
    let mut adapter = Claude {
        session_id: Some(session_id.clone()),
        history: Some(history),
        history_only: true,
        forced_history: true,
        ..Claude::default()
    };
    let mut initial = adapter.initialize().unwrap();
    let oldest = tool_id(0);
    let newest = tool_id(CHILDREN - 1);
    assert!(initial.events.iter().any(|event| matches!(
        event,
        Event::History { items, has_earlier: true, .. }
            if items.iter().all(|item| item.id != oldest)
                && items.iter().any(|item| item.id == newest)
    )));

    let store = preflight(&spec, &mut initial).unwrap();
    let (updates, received) = crossbeam_channel::unbounded();
    let handle = Handle::start(
        spec,
        Box::new(adapter),
        initial,
        store,
        Some(session_id),
        move |update| {
            let _ = updates.send(update);
        },
    )
    .unwrap();
    let mut snapshots = Vec::new();
    loop {
        match received.recv_timeout(Duration::from_secs(5)).unwrap() {
            Update::AgentAddresses(addresses) => snapshots.push(addresses),
            Update::Presentation => break,
            _ => {}
        }
    }
    assert_eq!(snapshots.len(), 1);
    let expected: Vec<_> = (0..CHILDREN)
        .map(|index| AgentAddress {
            address: address(index),
            subagent: tool_id(index),
        })
        .collect();
    assert_eq!(snapshots[0], expected);
    assert_eq!(
        handle.agent_addresses(),
        expected,
        "late attach sees every address"
    );

    let oldest_row = (0..10)
        .find_map(|_| {
            let snapshot = handle.snapshot(None).unwrap();
            if let Some(item) = snapshot.items.into_iter().find(|item| item.id == oldest) {
                return Some(item);
            }
            assert!(snapshot.has_earlier);
            handle.command(Command::LoadEarlier).unwrap();
            None
        })
        .expect("paging reaches the oldest launch");
    assert_eq!(
        handle
            .agent_addresses()
            .into_iter()
            .find(|entry| entry.address == address(0))
            .unwrap()
            .subagent,
        oldest_row.id
    );
    handle.close().unwrap();
    assert!(
        received
            .try_iter()
            .all(|update| !matches!(update, Update::AgentAddresses(_))),
        "paging already learned addresses does not republish the map"
    );
}

/// Home in a long conversation: the reader asks for the oldest item there is
/// until there is nothing before it, as fast as they are answered.
#[test]
#[ignore = "timing; run explicitly on fw16 with --ignored --nocapture"]
fn measure_going_back_to_the_start_of_a_long_conversation() {
    use crate::chat::{
        protocol::TransportSpec,
        runtime::{Handle, preflight},
    };

    for turns in [2_500, 10_000] {
        let frames = (0..turns)
            .flat_map(|turn| {
                let call = format!("toolu_{turn}");
                [
                    json!({"type":"assistant","message":{"content":[
                        {"type":"text","text":format!("Reading file {turn} next.")}]}}),
                    json!({"type":"assistant","message":{"content":[
                        {"type":"tool_use","id":call,"name":"Bash","input":{"command":"cat notes.txt"}}]}}),
                    json!({"type":"user","message":{"content":[
                        {"type":"tool_result","tool_use_id":call,"content":"a line of output\n".repeat(60)}]}}),
                    json!({"type":"user","message":{"content":format!("Go on with {turn}")}}),
                ]
            })
            .collect::<Vec<_>>();
        let records = frames.len();
        let history = correlation_history(frames);
        let cwd = tempfile::tempdir().unwrap();
        let mut spec = ProcessSpec::from(&crate::model::LaunchRecipe {
            program: "unused-history-reader".into(),
            working_directory: cwd.path().into(),
            arguments: Vec::new(),
            environment: Default::default(),
            unset_environment: Default::default(),
        });
        spec.transport = TransportSpec::History;
        let session_id = history.session_id.clone();
        let mut adapter = Claude {
            session_id: Some(session_id.clone()),
            history: Some(history),
            history_only: true,
            forced_history: true,
            ..Claude::default()
        };
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle = Handle::start(
            spec,
            Box::new(adapter),
            initial,
            store,
            Some(session_id),
            |_| {},
        )
        .unwrap();
        handle.set_visible(true);
        let started = std::time::Instant::now();
        let mut windows = 0;
        let mut slowest = Duration::ZERO;
        loop {
            let asked = std::time::Instant::now();
            handle.command(Command::Seek { index: 0 }).unwrap();
            let shown = handle.snapshot(None).unwrap();
            windows += 1;
            slowest = slowest.max(asked.elapsed());
            if !shown.has_earlier {
                break;
            }
            handle.command(Command::LoadEarlier).unwrap();
        }
        eprintln!(
            "{records} records: {:?} to the start, {windows} windows, the slowest {slowest:?}",
            started.elapsed()
        );
        handle.close().unwrap();
    }
}

#[test]
fn history_rewritten_original_root_and_out_of_order_parent_remain_readable() {
    let mut history = correlation_history(vec![
        json!({"type":"user","uuid":"root","parentUuid":null,"message":{"content":"Root"}}),
        json!({"type":"system","subtype":"compact_boundary","uuid":"compact","parentUuid":null,"logicalParentUuid":"root"}),
        json!({"type":"user","uuid":"summary","parentUuid":"compact","isCompactSummary":true,"message":{"content":"Summary"}}),
        json!({"type":"user","uuid":"root","parentUuid":"summary","message":{"content":"Root"}}),
        json!({"type":"user","uuid":"next","parentUuid":"root","message":{"content":"Next"}}),
    ]);
    assert_eq!(
        history
            .page()
            .unwrap()
            .iter()
            .map(|record| record["uuid"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["summary", "root", "next"]
    );
    let mut history = correlation_history(vec![
        json!({"type":"user","uuid":"child","parentUuid":"later-parent","message":{"content":[correlation_result("out-of-order", false)]}}),
        json!({"type":"assistant","uuid":"later-parent","parentUuid":null,"message":{"content":[correlation_call("out-of-order", "/project/out-of-order.rs")]}}),
    ]);
    let page = history.page().unwrap();
    assert_eq!(
        page[0].tool_calls[&0]["input"]["file_path"],
        "/project/out-of-order.rs"
    );
}

fn branch_notification(tool: &str, task: &str, status: &str) -> Value {
    json!({"type":"user","origin":{"kind":"task-notification"},"message":{"content":format!("<task-notification><task-id>{task}</task-id><tool-use-id>{tool}</tool-use-id><status>{status}</status><summary>Task {status}</summary></task-notification>")}})
}

#[test]
fn history_off_chain_unique_background_and_agent_metadata_keep_their_ids() {
    let history = correlation_history(vec![
        json!({"type":"user","uuid":"root","message":{"content":"Root"}}),
        json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"old-command","name":"Bash","input":{"command":"make","run_in_background":true}}]}}),
        json!({"type":"user","toolUseResult":{"backgroundTaskId":"command-task"},"message":{"content":[{"type":"tool_result","tool_use_id":"old-command","content":"Running in background"}]}}),
        json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"old-agent","name":"Agent","input":{"name":"Reviewer","run_in_background":true}}]}}),
        json!({"type":"user","toolUseResult":{"status":"async_launched","agentId":"agent-old"},"message":{"content":[{"type":"tool_result","tool_use_id":"old-agent","content":"Launched"}]}}),
        branch_notification("old-command", "command-task", "completed"),
        branch_notification("old-agent", "agent-old", "killed"),
        json!({"type":"user","parentUuid":"root","message":{"content":"Resumed branch"}}),
    ]);
    assert!(history.tool_identities.values().all(|id| id != "old-agent"));
    assert_eq!(
        history.call_outcomes["old-command"].status,
        ToolStatus::Succeeded
    );
    assert_eq!(history.agent_ids["old-agent"], "agent-old");
    assert_eq!(history.agent_status["old-agent"], ToolStatus::Stopped);
    let mut adapter = Claude {
        history: Some(history),
        ..Claude::default()
    };
    let step = adapter.initialize().unwrap();
    assert!(step.events.iter().any(|event| matches!(event, Event::Subagent { id, status:Some(ToolStatus::Stopped), .. } if id == "old-agent")));
    assert!(step.events.iter().any(|event| matches!(event, Event::History { items, .. } if items.iter().any(|item| item.id == "old-command" && item.content.status() == Some(ToolStatus::Succeeded)))));
}

#[test]
fn history_reused_agent_ids_keep_outcomes_and_sidecars_with_their_occurrence() {
    let mut frames = vec![json!({"type":"user","uuid":"root","message":{"content":"Root"}})];
    for (branch, task, status) in [
        ("earlier", "agentold", "completed"),
        ("current", "agentnew", "killed"),
    ] {
        frames.extend([
            json!({"type":"assistant","uuid":format!("{branch}-call"),"parentUuid":"root","message":{"content":[{"type":"tool_use","id":"reused-agent","name":"Agent","input":{"name":branch,"run_in_background":true}}]}}),
            json!({"type":"user","toolUseResult":{"status":"async_launched","agentId":task},"message":{"content":[{"type":"tool_result","tool_use_id":"reused-agent","content":"Launched"}]}}),
            branch_notification("reused-agent", task, status),
        ]);
    }
    let mut history = correlation_history(frames);
    assert_eq!(history.agent_tools.len(), 2);
    let old = history
        .agent_ids
        .iter()
        .find(|(_, agent)| agent.as_str() == "agentold")
        .unwrap()
        .0
        .clone();
    assert_ne!(old, "reused-agent");
    assert_eq!(history.agent_status[&old], ToolStatus::Succeeded);
    assert_eq!(history.agent_status["reused-agent"], ToolStatus::Stopped);
    let directory = tempfile::tempdir().unwrap();
    for agent in ["agentold", "agentnew"] {
        std::fs::write(
            directory.path().join(format!("agent-{agent}.meta.json")),
            json!({"toolUseId":"reused-agent","agentType":"Explore"}).to_string(),
        )
        .unwrap();
        std::fs::write(directory.path().join(format!("agent-{agent}.jsonl")), format!("{}\n", json!({"type":"assistant","uuid":format!("{agent}-answer"),"sessionId":history.session_id,"agentId":agent,"isSidechain":true,"message":{"content":"Child answer"}}))).unwrap();
    }
    history.subagent_dir = Some(directory.path().into());
    let children = history.subagent_frames().unwrap();
    assert!(
        children
            .iter()
            .all(|(_, _, _, frames, _)| frames.len() == 1)
    );
    let parents = children
        .into_iter()
        .map(|(parent, ..)| parent)
        .collect::<HashSet<_>>();
    assert_eq!(
        parents,
        HashSet::from([old.clone(), "reused-agent".to_owned()])
    );
    let mut adapter = Claude {
        history: Some(history),
        ..Claude::default()
    };
    let rows = adapter
        .initialize()
        .unwrap()
        .events
        .into_iter()
        .filter_map(|event| match event {
            Event::Subagent { id, .. } => Some(id),
            _ => None,
        })
        .collect::<HashSet<_>>();
    assert_eq!(rows, HashSet::from([old, "reused-agent".to_owned()]));
}

#[test]
fn a_named_agents_transcript_and_stop_are_read_back() {
    const AGENT: &str = "acritic-oracle-ea02dd179a17ceeb";
    let mut history = correlation_history(vec![
        json!({"type":"user","uuid":"root","message":{"content":"Root"}}),
        json!({"type":"assistant","uuid":"call","parentUuid":"root","message":{"content":[{"type":"tool_use","id":"named-agent","name":"Agent","input":{"name":"critic-oracle","run_in_background":true}}]}}),
        json!({"type":"user","toolUseResult":{"status":"async_launched","agentId":AGENT},"message":{"content":[{"type":"tool_result","tool_use_id":"named-agent","content":"Launched"}]}}),
    ]);
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join(format!("agent-{AGENT}.meta.json")),
        json!({"toolUseId":"named-agent","stoppedByUser":true}).to_string(),
    )
    .unwrap();
    std::fs::write(directory.path().join(format!("agent-{AGENT}.jsonl")), format!("{}\n", json!({"type":"assistant","uuid":"answer","sessionId":history.session_id,"agentId":AGENT,"isSidechain":true,"message":{"content":"Child answer"}}))).unwrap();
    history.subagent_dir = Some(directory.path().into());
    let children = history.subagent_frames().unwrap();
    assert_eq!(children.len(), 1);
    let (parent, _, _, frames, _) = &children[0];
    assert_eq!((parent.as_str(), frames.len()), ("named-agent", 1));
    history.settle_stopped();
    assert_eq!(history.agent_status["named-agent"], ToolStatus::Stopped);
}

#[test]
fn history_ambiguous_raw_task_notice_does_not_settle_sibling_agents() {
    let mut history = correlation_history(vec![
        json!({"type":"user","uuid":"root","message":{"content":"Root"}}),
        json!({"type":"assistant","uuid":"old","message":{"content":[{"type":"tool_use","id":"shared-agent","name":"Agent","input":{"run_in_background":true}}]}}),
        json!({"type":"user","toolUseResult":{"status":"async_launched","agentId":"old"},"message":{"content":[{"type":"tool_result","tool_use_id":"shared-agent","content":"Launched"}]}}),
        json!({"type":"assistant","uuid":"new","parentUuid":"root","message":{"content":[{"type":"tool_use","id":"shared-agent","name":"Agent","input":{"run_in_background":true}}]}}),
        json!({"type":"user","toolUseResult":{"status":"async_launched","agentId":"new"},"message":{"content":[{"type":"tool_result","tool_use_id":"shared-agent","content":"Launched"}]}}),
        branch_notification("shared-agent", "", "completed"),
    ]);
    assert_eq!(history.agent_status.len(), 2);
    assert!(
        history
            .agent_status
            .values()
            .all(|status| *status == ToolStatus::Running)
    );
    assert!(history.page().is_ok());
}

#[test]
fn history_preserves_manual_compaction_branch_after_earlier_boundary_is_rewritten() {
    let automatic = json!({"type":"system","subtype":"compact_boundary","uuid":"automatic","parentUuid":null,"logicalParentUuid":"root"});
    let summary = json!({"type":"user","uuid":"automatic-summary","parentUuid":"automatic","isCompactSummary":true,"message":{"content":"Automatic summary"}});
    let mut frames = vec![
        json!({"type":"user","uuid":"root","message":{"content":"Root"}}),
        automatic.clone(),
        summary.clone(),
        json!({"type":"system","subtype":"compact_boundary","uuid":"manual","parentUuid":null,"logicalParentUuid":"automatic-summary"}),
        json!({"type":"user","uuid":"manual-summary","parentUuid":"manual","isCompactSummary":true,"message":{"content":"Manual summary"}}),
        json!({"type":"user","uuid":"manual-command","message":{"content":"<command-name>/compact</command-name><command-message>compact</command-message><command-args></command-args>"}}),
    ];
    for index in 0..12 {
        frames.push(json!({"type":"user","uuid":format!("earlier-{index}"),"message":{"content":format!("Earlier prompt {index}")}}));
    }
    frames.extend([automatic, summary,
        json!({"type":"user","uuid":"resumed","parentUuid":"automatic-summary","message":{"content":"Resumed prompt"}})]);
    let mut history = correlation_history(frames);
    let page = history.page().unwrap();
    let ids = page
        .iter()
        .map(|record| record["uuid"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 17);
    assert_eq!(
        ids.iter().filter(|id| **id == "automatic-summary").count(),
        1
    );
    assert!(
        ids.iter().position(|id| *id == "manual-command")
            < ids.iter().position(|id| *id == "manual-summary")
    );
    for index in 0..12 {
        assert!(ids.contains(&format!("earlier-{index}").as_str()));
    }
}

#[test]
fn history_preserves_main_turns_beside_resumed_parent_chain() {
    let mut history = correlation_history(vec![
        json!({"type":"user","uuid":"root","message":{"content":"First prompt"}}),
        json!({"type":"assistant","uuid":"earlier-answer","message":{"content":"Earlier answer"}}),
        json!({"type":"user","uuid":"earlier-followup","message":{"content":"Do the next step"}}),
        json!({"type":"assistant","uuid":"earlier-result","message":{"content":"Earlier result"}}),
        json!({"type":"user","uuid":"resumed-prompt","parentUuid":"root","message":{"content":"Continued after resuming"}}),
        json!({"type":"assistant","uuid":"resumed-answer","message":{"content":"Resumed answer"}}),
        json!({"type":"assistant","uuid":"side","isSidechain":true,"message":{"content":"Private child"}}),
        json!({"type":"assistant","uuid":"team","teamName":"reviewers","message":{"content":"Private teammate"}}),
    ]);
    let page = history.page().unwrap();
    assert_eq!(
        page.iter()
            .map(|record| record["uuid"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "root",
            "earlier-answer",
            "earlier-followup",
            "earlier-result",
            "resumed-prompt",
            "resumed-answer"
        ]
    );
}

#[test]
fn history_legacy_missing_parents_follow_main_messages_but_explicit_roots_do_not() {
    for (explicit_root, rewind, matched) in [
        (false, false, true),
        (true, false, false),
        (false, true, false),
    ] {
        let session = "00000000-0000-4000-8000-000000000001";
        let mut file = tempfile::tempfile().unwrap();
        let mut result = json!({"type":"user","uuid":"result","sessionId":session,"message":{"content":[correlation_result("call", false)]}});
        if explicit_root {
            result["parentUuid"] = Value::Null;
        }
        let mut frames = vec![
            json!({"type":"assistant","uuid":"call","sessionId":session,"message":{"content":[correlation_call("call", "/project/main.rs")]}}),
            json!({"type":"assistant","uuid":"private","isSidechain":true,"sessionId":session,"message":{"content":[correlation_call("call", "/project/private.rs")]}}),
        ];
        if rewind {
            frames.push(json!({"type":"user","uuid":"rewind","parentUuid":null,"sessionId":session,"message":{"content":"New branch"}}));
        }
        frames.push(result);
        for frame in frames {
            writeln!(file, "{frame}").unwrap();
        }
        file.rewind().unwrap();
        let mut history = History::index(file, session).unwrap();
        assert_eq!(!history.result_calls.is_empty(), matched);
        let page = history.page().unwrap();
        assert_eq!(page.len(), if rewind { 3 } else { 2 });
        assert_eq!(
            page.last().unwrap()["message"]["content"][0]["tool_use_id"] == "call",
            matched
        );
    }
}

#[test]
fn history_legacy_rewrites_keep_their_original_omitted_parent() {
    let session = "00000000-0000-4000-8000-000000000001";
    let mut file = tempfile::tempfile().unwrap();
    let call = json!({"type":"assistant","uuid":"call","sessionId":session,"message":{"content":[correlation_call("call", "/project/main.rs")]}});
    for frame in [
        call.clone(),
        json!({"type":"user","uuid":"branch","parentUuid":"call","sessionId":session,"message":{"content":"Continued"}}),
        call,
        json!({"type":"user","uuid":"result","sessionId":session,"message":{"content":[correlation_result("call",false)]}}),
    ] {
        writeln!(file, "{frame}").unwrap();
    }
    file.rewind().unwrap();
    let mut history = History::index(file, session).unwrap();
    assert_eq!(history.result_calls.len(), 1);
    assert_eq!(history.page().unwrap().len(), 3);
}

#[test]
fn history_model_only_result_can_settle_a_visible_agent_without_replaying_its_text() {
    let mut notice = branch_notification("visible-agent", "agent-task", "completed");
    notice["isMeta"] = json!(true);
    let mut history = correlation_history(vec![
        json!({"type":"assistant","uuid":"visible-call","message":{"content":[{"type":"tool_use","id":"visible-agent","name":"Agent","input":{"run_in_background":true}}]}}),
        json!({"type":"user","uuid":"hidden-result","isMeta":true,"toolUseResult":{"status":"async_launched","agentId":"agent-task"},"message":{"content":[{"type":"tool_result","tool_use_id":"visible-agent","content":"Internal launch metadata"}]}}),
        notice,
    ]);
    assert_eq!(history.agent_ids["visible-agent"], "agent-task");
    assert_eq!(history.agent_status["visible-agent"], ToolStatus::Succeeded);
    assert!(
        history
            .page()
            .unwrap()
            .iter()
            .all(|record| record["uuid"] != "hidden-result")
    );
}

#[test]
fn history_one_async_agent_result_with_narration_keeps_its_launch_identity() {
    let history = correlation_history(vec![
        json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"unasked-background","name":"Agent","input":{}}]}}),
        json!({"type":"user","toolUseResult":{"status":"async_launched","agentId":"launched-agent"},"message":{"content":[{"type":"text","text":"The agent is working."},{"type":"tool_result","tool_use_id":"unasked-background","content":"Launched"}]}}),
    ]);
    assert_eq!(history.agent_ids["unasked-background"], "launched-agent");
    assert_eq!(
        history.agent_status["unasked-background"],
        ToolStatus::Running
    );
    let mut adapter = Claude {
        history: Some(history),
        ..Claude::default()
    };
    assert!(adapter.initialize().unwrap().events.iter().any(|event| matches!(event, Event::Subagent { id, status:Some(ToolStatus::Running), .. } if id == "unasked-background")));
}

/// A resumed conversation lists every agent its history launched, though
/// neither the page shown nor the sidecars read reach back to the call. Each
/// keeps the name and task the call gave it rather than going unnamed.
#[test]
fn history_agents_out_of_reach_keep_the_names_their_calls_gave_them() {
    let mut frames = vec![
        json!({"type":"assistant","message":{"content":[
            {"type":"tool_use","id":"described","name":"Agent","input":{"description":"Audit retry limits","subagent_type":"general-purpose","prompt":"Audit them.","run_in_background":true}},
            {"type":"tool_use","id":"named","name":"Agent","input":{"name":"reviewer","description":"Review restart safety","prompt":"Review it."}},
            {"type":"tool_use","id":"typed","name":"Agent","input":{"subagent_type":"Explore","prompt":"Look around."}}
        ]}}),
        json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":"described","content":"Done"},
            {"type":"tool_result","tool_use_id":"named","content":"Done"},
            {"type":"tool_result","tool_use_id":"typed","content":"Done"}
        ]}}),
    ];
    // A page of later conversation, so the calls are out of the page shown,
    // and no sidecar transcripts to name the agents either.
    for index in 0..120 {
        frames.push(json!({"type":"user","uuid":format!("later-{index}"),"message":{"content":format!("Later {index}")}}));
    }
    let mut adapter = Claude {
        history: Some(correlation_history(frames)),
        ..Claude::default()
    };
    let events = adapter.initialize().unwrap().events;
    assert!(
        adapter.history.as_ref().unwrap().offset > 0,
        "the Agent calls are before the page shown"
    );
    // The last thing said of each agent's name and task.
    let labelled = |wanted: &str| {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Subagent {
                    id,
                    kind,
                    description,
                    ..
                } if id == wanted && !kind.is_empty() => Some((kind.clone(), description.clone())),
                _ => None,
            })
            .next_back()
    };
    assert_eq!(
        labelled("described"),
        Some(("Audit retry limits".into(), "Audit retry limits".into()))
    );
    assert_eq!(
        labelled("named"),
        Some(("reviewer".into(), "Review restart safety".into()))
    );
    assert_eq!(labelled("typed"), Some(("Explore".into(), String::new())));
}

#[test]
fn history_many_agent_blocks_keep_order_and_metadata() {
    let blocks = (0..4096).map(|index| json!({"type":"tool_use","id":format!("agent-{index}"),"name":"Agent","input":{"name":format!("Worker {index}"),"run_in_background":true}})).collect::<Vec<_>>();
    let history = correlation_history(vec![
        json!({"type":"assistant","uuid":"many-agents","message":{"content":blocks}}),
    ]);
    assert_eq!(history.agent_tools.len(), 4096);
    assert_eq!(history.agent_tools["agent-4095"], 4095);
    assert_eq!(history.agent_labels["agent-4095"].kind, "Worker 4095");
}

#[test]
fn history_reused_agent_multibody_results_do_not_claim_frame_metadata() {
    let history = correlation_history(vec![
        json!({"type":"user","uuid":"root","message":{"content":"Root"}}),
        json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"shared-agent","name":"Agent","input":{"run_in_background":true}}]}}),
        json!({"type":"user","toolUseResult":{"status":"async_launched","agentId":"old-agent"},"message":{"content":[{"type":"tool_result","tool_use_id":"shared-agent","content":"Launched"}]}}),
        json!({"type":"assistant","parentUuid":"root","message":{"content":[{"type":"tool_use","id":"shared-agent","name":"Agent","input":{"run_in_background":true}}]}}),
        json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"unrelated","name":"Agent","input":{"run_in_background":true}}]}}),
        json!({"type":"user","toolUseResult":{"status":"async_launched","agentId":"unattributed-agent"},"message":{"content":[{"type":"tool_result","tool_use_id":"shared-agent","content":"Launched"},{"type":"tool_result","tool_use_id":"unrelated","content":"Launched"}]}}),
        branch_notification("shared-agent", "unattributed-agent", "completed"),
    ]);
    assert!(
        history
            .agent_ids
            .values()
            .all(|agent| agent != "unattributed-agent")
    );
    assert_eq!(history.agent_status["shared-agent"], ToolStatus::Running);
}

#[test]
fn history_uuidless_task_notice_settles_its_reused_call_occurrence() {
    let session = "00000000-0000-4000-8000-000000000001";
    let mut file = tempfile::tempfile().unwrap();
    for frame in [
        json!({"type":"user","uuid":"root","parentUuid":null,"message":{"content":"Root"}}),
        json!({"type":"assistant","uuid":"old-call","parentUuid":"root","message":{"content":[{"type":"tool_use","id":"shared-agent","name":"Agent","input":{"run_in_background":true}}]}}),
        json!({"type":"user","uuid":"old-result","parentUuid":"old-call","toolUseResult":{"status":"async_launched","agentId":"old-agent"},"message":{"content":[{"type":"tool_result","tool_use_id":"shared-agent","content":"Launched"}]}}),
        json!({"type":"assistant","uuid":"current-call","parentUuid":"root","message":{"content":[{"type":"tool_use","id":"shared-agent","name":"Agent","input":{"run_in_background":true}}]}}),
        json!({"type":"user","uuid":"current-result","parentUuid":"current-call","toolUseResult":{"status":"async_launched","agentId":"current-agent"},"message":{"content":[{"type":"tool_result","tool_use_id":"shared-agent","content":"Launched"}]}}),
        json!({"type":"system","subtype":"task_notification","tool_use_id":"shared-agent","task_id":"old-agent","status":"completed"}),
    ] {
        let mut frame = frame;
        frame["sessionId"] = json!(session);
        writeln!(file, "{frame}").unwrap();
    }
    file.rewind().unwrap();
    let history = History::index(file, session).unwrap();
    let old = history
        .agent_ids
        .iter()
        .find(|(_, agent)| agent.as_str() == "old-agent")
        .unwrap()
        .0;
    assert_eq!(history.agent_status[old], ToolStatus::Succeeded);
    assert_eq!(history.agent_status["shared-agent"], ToolStatus::Running);
}

#[test]
fn history_excluded_agent_calls_cannot_reappear_through_metadata_or_sidecars() {
    let mut frames = vec![json!({"type":"user","uuid":"root","message":{"content":"Root"}})];
    for (id, flag) in [("meta", "isMeta"), ("side", "isSidechain")] {
        let mut frame = json!({"type":"assistant","uuid":id,"parentUuid":"root","message":{"content":[{"type":"tool_use","id":id,"name":"Agent","input":{"run_in_background":true}}]}});
        frame[flag] = json!(true);
        frames.push(frame);
    }
    frames.extend([
        json!({"type":"assistant","uuid":"team","parentUuid":"root","teamName":"private","message":{"content":[{"type":"tool_use","id":"team","name":"Agent","input":{}}]}}),
        json!({"type":"assistant","uuid":"retracted","parentUuid":"root","message":{"content":[{"type":"tool_use","id":"retracted","name":"Agent","input":{}}]}}),
        json!({"type":"user","parentUuid":"root","supersedes":["retracted"],"message":{"content":"Current prompt"}}),
    ]);
    let mut history = correlation_history(frames);
    assert!(history.agent_tools.is_empty());
    let directory = tempfile::tempdir().unwrap();
    for agent in ["meta", "side", "team", "retracted"] {
        std::fs::write(
            directory.path().join(format!("agent-{agent}.meta.json")),
            json!({"toolUseId":agent,"agentType":"Private"}).to_string(),
        )
        .unwrap();
        std::fs::write(directory.path().join(format!("agent-{agent}.jsonl")), format!("{}\n",json!({"type":"assistant","uuid":format!("{agent}-answer"),"sessionId":history.session_id,"agentId":agent,"isSidechain":true,"message":{"content":"Private child answer"}}))).unwrap();
    }
    history.subagent_dir = Some(directory.path().into());
    assert!(history.subagent_frames().unwrap().is_empty());
    let mut adapter = Claude {
        history: Some(history),
        ..Claude::default()
    };
    assert!(
        adapter
            .initialize()
            .unwrap()
            .events
            .iter()
            .all(|event| !matches!(event, Event::Subagent { .. } | Event::SubagentItem { .. }))
    );
}

#[test]
fn history_three_sibling_calls_with_one_raw_id_keep_distinct_items() {
    let mut frames = vec![json!({"type":"user","uuid":"root","message":{"content":"Root"}})];
    for (branch, failed) in [("first", false), ("second", false), ("current", false)] {
        frames.extend([
            json!({"type":"assistant","uuid":format!("{branch}-call"),"parentUuid":"root","message":{"content":[correlation_call("shared", &format!("/project/{branch}.rs"))]}}),
            json!({"type":"user","message":{"content":[correlation_result("shared", failed)]}}),
        ]);
    }
    let mut adapter = Claude {
        history: Some(correlation_history(frames)),
        ..Claude::default()
    };
    let step = adapter.initialize().unwrap();
    let items = step
        .events
        .into_iter()
        .filter_map(|event| match event {
            Event::History { items, .. } => Some(items),
            _ => None,
        })
        .flatten()
        .collect::<Vec<_>>();
    let tools = items
        .iter()
        .filter(|item| matches!(item.content, ItemContent::Changes { .. }))
        .collect::<Vec<_>>();
    assert_eq!(tools.len(), 3);
    assert_eq!(
        tools
            .iter()
            .map(|item| &item.id)
            .collect::<HashSet<_>>()
            .len(),
        3
    );
    assert_eq!(
        tools
            .iter()
            .filter(|item| item.content.status() == Some(ToolStatus::Succeeded))
            .count(),
        3
    );
    assert_eq!(
        tools
            .iter()
            .filter(|item| item.content.status() == Some(ToolStatus::Failed))
            .count(),
        0
    );
}

#[test]
fn history_resume_branches_keep_tool_items_and_context_distinct_across_pages() {
    let mut frames = vec![
        json!({"type":"user","uuid":"root","message":{"content":"First prompt"}}),
        json!({"type":"assistant","uuid":"earlier-call","message":{"content":[correlation_call("reused", "/project/earlier.rs")]}}),
    ];
    for index in 0..110 {
        frames.push(json!({"type":"user","uuid":format!("earlier-prompt-{index}"),"message":{"content":format!("Earlier prompt {index}")}}));
    }
    frames.extend([
        json!({"type":"user","uuid":"earlier-result","message":{"content":[correlation_result("reused", false)]}}),
        json!({"type":"user","uuid":"resumed-prompt","parentUuid":"root","message":{"content":"Resumed prompt"}}),
        json!({"type":"user","uuid":"unmatched-result","message":{"content":[correlation_result("reused", false)]}}),
        json!({"type":"assistant","uuid":"current-call","message":{"content":[correlation_call("reused", "/project/current.rs")]}}),
        json!({"type":"user","uuid":"current-result","message":{"content":[correlation_result("reused", false)]}}),
    ]);
    let mut adapter = Claude {
        history: Some(correlation_history(frames)),
        ..Claude::default()
    };
    let mut items = HashMap::new();
    let mut pages = 0;
    while adapter.history.as_ref().unwrap().offset > 0 {
        let step = adapter.command(Command::LoadEarlier).unwrap();
        pages += 1;
        for event in step.events {
            if let Event::History { items: page, .. } = event {
                for item in page {
                    items.entry(item.id.clone()).or_insert(item);
                }
            }
        }
    }
    assert!(pages >= 2);
    let paths = items
        .values()
        .filter_map(|item| match &item.content {
            ItemContent::Changes {
                changes,
                status: ToolStatus::Succeeded,
            } => Some(changes.iter().map(|change| change.path.clone())),
            _ => None,
        })
        .flatten()
        .collect::<HashSet<_>>();
    assert_eq!(
        paths,
        HashSet::from([
            "/project/earlier.rs".to_owned(),
            "/project/current.rs".to_owned()
        ])
    );
    assert!(
        matches!(&items["reused"].content, ItemContent::Changes { changes, .. } if changes[0].path == "/project/current.rs")
    );
    assert_eq!(items.values().filter(|item| matches!(&item.content, ItemContent::Tool { name, input, .. } if name == "Tool" && input.is_empty())).count(), 1,
        "an unmatched sibling result must not inherit another branch's tool");
    // Active-chain IDs still overlap the live provider's next observation.
    let mut live = Step::default();
    adapter.message(&json!({"type":"user","uuid":"live-result","message":{"content":[correlation_result("reused", false)]}}), &mut live).unwrap();
    assert!(live.events.iter().any(|event| matches!(event, Event::Item(item) if item.id == "reused" && matches!(&item.content, ItemContent::Changes { changes, .. } if changes[0].path == "/project/current.rs"))));
}

#[test]
fn history_reads_back_across_compaction_without_sidechain() {
    let id = "00000000-0000-4000-8000-000000000001";
    let mut file = tempfile::tempfile().unwrap();
    for value in [
        json!({"type":"user","uuid":"old","parentUuid":null,"sessionId":id,"message":{"content":"old"}}),
        json!({"type":"system","subtype":"compact_boundary","uuid":"compact","parentUuid":null,"logicalParentUuid":"old","sessionId":id}),
        json!({"type":"user","uuid":"summary","parentUuid":"compact","isCompactSummary":true,"sessionId":id,"message":{"content":"summary"}}),
        json!({"type":"assistant","uuid":"a1","parentUuid":"summary","sessionId":id,"message":{"id":"m1","content":[{"type":"thinking","thinking":"Consider"}]}}),
        json!({"type":"assistant","uuid":"a2","parentUuid":"a1","sessionId":id,"message":{"id":"m1","content":[{"type":"text","text":"Answer"}]}}),
        json!({"type":"assistant","uuid":"side","parentUuid":"summary","isSidechain":true,"sessionId":id,"message":{"content":"private sidechain"}}),
    ] {
        writeln!(file, "{value}").unwrap();
    }
    file.rewind().unwrap();
    let mut history = History::index(file, id).unwrap();
    let page = history.page().unwrap();
    assert_eq!(
        page.iter()
            .map(|v| v["uuid"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["old", "summary", "a1", "a2"],
        "the turns before the compaction are part of the conversation"
    );
    assert_eq!(page[3]["_cagents_block_base"], 1);
    let mut adapter = Claude::default();
    let step = adapter.replay_history_page(&page).unwrap();
    let delivered = deliveries(&step);
    assert!(
        matches!(&delivered[0], (Role::User, ItemContent::Text { text, .. }) if text == "old"),
        "{delivered:#?}"
    );
    assert_eq!(
        delivered[1],
        (
            Role::System,
            compaction_item("summary:0".into(), "summary".into()).content
        ),
        "the summary marks where the context restarted"
    );
}

#[test]
fn a_reopened_manual_compaction_reads_as_the_command_the_user_typed() {
    // After its summary the transcript records /compact as a command
    // run in the terminal, and output that repeats the summary. An
    // automatic compaction has no command, so its summary stays put.
    for (args, typed) in [
        ("", "/compact"),
        ("keep the API notes", "/compact keep the API notes"),
    ] {
        let command = format!(
            "<command-name>/compact</command-name>\n            <command-message>compact</command-message>\n            <command-args>{args}</command-args>"
        );
        let mut history = correlation_history(vec![
            json!({"type":"user","uuid":"summary","isCompactSummary":true,"isVisibleInTranscriptOnly":true,"message":{"role":"user","content":"Summary"}}),
            json!({"type":"user","uuid":"caveat","isMeta":true,"message":{"role":"user","content":"<local-command-caveat>Caveat</local-command-caveat>"}}),
            json!({"type":"user","uuid":"command","message":{"role":"user","content":command}}),
            json!({"type":"user","uuid":"output","repeatsCompactSummary":true,"message":{"role":"user","content":"<local-command-stdout>Compacted </local-command-stdout>"}}),
            json!({"type":"user","uuid":"next","message":{"role":"user","content":"Next"}}),
        ]);
        let mut adapter = Claude::default();
        let step = adapter
            .replay_history_page(&history.page().unwrap())
            .unwrap();
        // The command comes first, as the user saw it live.
        let delivered = deliveries(&step);
        assert_eq!(delivered.len(), 3, "{delivered:#?}");
        assert!(
            matches!(&delivered[0], (Role::User, ItemContent::Text { text, .. }) if text == typed),
            "{delivered:#?}"
        );
        assert_eq!(
            delivered[1],
            (
                Role::System,
                compaction_item("summary:0".into(), "Summary".into()).content
            )
        );
        assert!(
            matches!(&delivered[2], (Role::User, ItemContent::Text { text, .. }) if text == "Next"),
            "{delivered:#?}"
        );
    }
}

#[test]
fn history_pages_back_through_every_compaction() {
    // Real transcripts compact repeatedly; each boundary starts a chain
    // whose only link back is its logical parent. Pages are bounded by
    // record count, so the earliest turns arrive through later pages.
    let id = "00000000-0000-4000-8000-000000000001";
    let mut file = tempfile::tempfile().unwrap();
    let mut parent = Value::Null;
    let mut prompts = Vec::new();
    for round in 0..3 {
        if round > 0 {
            let boundary = format!("boundary-{round}");
            writeln!(file, "{}", json!({"type":"system","subtype":"compact_boundary","uuid":boundary,"parentUuid":null,"logicalParentUuid":parent,"sessionId":id})).unwrap();
            // Claude Code records attachments between the boundary and
            // its summary.
            writeln!(file, "{}", json!({"type":"attachment","uuid":format!("attachment-{round}"),"parentUuid":boundary,"sessionId":id})).unwrap();
            let summary = format!("summary-{round}");
            writeln!(file, "{}", json!({"type":"user","uuid":summary,"parentUuid":format!("attachment-{round}"),"isCompactSummary":true,"isVisibleInTranscriptOnly":true,"sessionId":id,"message":{"content":format!("Summary {round}")}})).unwrap();
            parent = json!(summary);
            prompts.push(format!("summary-{round}"));
        }
        for turn in 0..70 {
            let uuid = format!("prompt-{round}-{turn}");
            writeln!(file, "{}", json!({"type":"user","uuid":uuid,"parentUuid":parent,"sessionId":id,"message":{"content":format!("Prompt {round}.{turn}")}})).unwrap();
            parent = json!(uuid);
            prompts.push(uuid);
        }
    }
    file.rewind().unwrap();
    let mut history = History::index(file, id).unwrap();
    let mut read = Vec::new();
    while history.offset > 0 {
        let page = history.page().unwrap();
        assert!(!page.is_empty());
        let mut earlier = page
            .iter()
            .map(|v| v["uuid"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        earlier.append(&mut read);
        read = earlier;
    }
    assert_eq!(read, prompts, "every turn, in order, once");
}

#[test]
fn a_compaction_naming_no_earlier_parent_continues_from_the_record_before_it() {
    // Claude Code sometimes names a logical parent recorded after its
    // boundary, inside the new chain, or one it never kept.
    let id = "00000000-0000-4000-8000-000000000001";
    for logical in [json!("tail"), json!("absent")] {
        let mut file = tempfile::tempfile().unwrap();
        for value in [
            json!({"type":"user","uuid":"question","parentUuid":null,"sessionId":id,"message":{"content":"Question"}}),
            json!({"type":"assistant","uuid":"answer","parentUuid":"question","sessionId":id,"message":{"content":"Answer"}}),
            json!({"type":"assistant","uuid":"side","parentUuid":"answer","isSidechain":true,"sessionId":id,"message":{"content":"private sidechain"}}),
            json!({"type":"attachment","uuid":"context","parentUuid":"answer","sessionId":id}),
            json!({"type":"system","subtype":"compact_boundary","uuid":"compact","parentUuid":null,"logicalParentUuid":logical,"sessionId":id}),
            json!({"type":"user","uuid":"summary","parentUuid":"compact","isCompactSummary":true,"sessionId":id,"message":{"content":"summary"}}),
            json!({"type":"attachment","uuid":"tail","parentUuid":"summary","sessionId":id}),
            json!({"type":"user","uuid":"next","parentUuid":"tail","sessionId":id,"message":{"content":"Next"}}),
        ] {
            writeln!(file, "{value}").unwrap();
        }
        file.rewind().unwrap();
        let mut history = History::index(file, id).unwrap();
        assert_eq!(
            history
                .page()
                .unwrap()
                .iter()
                .map(|v| v["uuid"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["question", "answer", "summary", "next"],
            "{logical}"
        );
    }
}

#[test]
fn a_resume_that_rewrites_the_kept_messages_still_reads_the_turns_before_them() {
    // On resume Claude Code appends the boundary, its summary and the
    // messages the compaction kept again, now with the summary as the
    // kept messages' parent, so the boundary's logical parent is
    // already read when the walk reaches it.
    let id = "00000000-0000-4000-8000-000000000001";
    let mut file = tempfile::tempfile().unwrap();
    let boundary = json!({"type":"system","subtype":"compact_boundary","uuid":"compact","parentUuid":null,"logicalParentUuid":"kept-answer","sessionId":id});
    let summary = json!({"type":"user","uuid":"summary","parentUuid":"compact","isCompactSummary":true,"sessionId":id,"message":{"content":"summary"}});
    for value in [
        json!({"type":"user","uuid":"question","parentUuid":null,"sessionId":id,"message":{"content":"Question"}}),
        json!({"type":"assistant","uuid":"answer","parentUuid":"question","sessionId":id,"message":{"content":"Answer"}}),
        json!({"type":"user","uuid":"kept-question","parentUuid":"answer","sessionId":id,"message":{"content":"Kept question"}}),
        json!({"type":"assistant","uuid":"kept-answer","parentUuid":"kept-question","sessionId":id,"message":{"content":"Kept answer"}}),
        boundary.clone(),
        summary.clone(),
        boundary,
        summary,
        json!({"type":"user","uuid":"kept-question","parentUuid":"summary","sessionId":id,"message":{"content":"Kept question"}}),
        json!({"type":"assistant","uuid":"kept-answer","parentUuid":"kept-question","sessionId":id,"message":{"content":"Kept answer"}}),
        json!({"type":"user","uuid":"next","parentUuid":"kept-answer","sessionId":id,"message":{"content":"Next"}}),
    ] {
        writeln!(file, "{value}").unwrap();
    }
    file.rewind().unwrap();
    let mut history = History::index(file, id).unwrap();
    assert_eq!(
        history
            .page()
            .unwrap()
            .iter()
            .map(|v| v["uuid"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec![
            "question",
            "answer",
            "summary",
            "kept-question",
            "kept-answer",
            "next"
        ],
        "every turn once, the kept ones where the summary put them"
    );
}

#[test]
fn a_compaction_link_back_into_the_current_chain_keeps_the_turns_found() {
    let id = "00000000-0000-4000-8000-000000000001";
    let mut file = tempfile::tempfile().unwrap();
    for value in [
        json!({"type":"system","subtype":"compact_boundary","uuid":"compact","parentUuid":null,"logicalParentUuid":"answer","sessionId":id}),
        json!({"type":"user","uuid":"summary","parentUuid":"compact","isCompactSummary":true,"sessionId":id,"message":{"content":"summary"}}),
        json!({"type":"assistant","uuid":"answer","parentUuid":"summary","sessionId":id,"message":{"content":"Answer"}}),
    ] {
        writeln!(file, "{value}").unwrap();
    }
    file.rewind().unwrap();
    let mut history = History::index(file, id).unwrap();
    assert_eq!(
        history
            .page()
            .unwrap()
            .iter()
            .map(|v| v["uuid"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["summary", "answer"]
    );
}

#[test]
fn metadata_leaf_falls_back_to_latest_chain_and_filters_invisible_ancestors() {
    let id = "00000000-0000-4000-8000-000000000001";
    let mut file = tempfile::tempfile().unwrap();
    for value in [
        json!({"type":"user","uuid":"root","parentUuid":null,"sessionId":id,"message":{"content":"Question"}}),
        json!({"type":"assistant","uuid":"side","parentUuid":"root","isSidechain":true,"sessionId":id,"message":{"content":"Side branch"}}),
        json!({"type":"user","uuid":"hidden","parentUuid":"root","isMeta":true,"sessionId":id,"message":{"content":"<system-reminder>Internal</system-reminder>"}}),
        json!({"type":"assistant","uuid":"answer","parentUuid":"hidden","sessionId":id,"message":{"content":"Answer"}}),
        json!({"type":"user","uuid":"meta","parentUuid":"answer","isMeta":true,"sessionId":id,"message":{"content":"[Image: source: /tmp/internal-tail.png]"}}),
        json!({"type":"progress","uuid":"progress","parentUuid":"meta","sessionId":id}),
    ] {
        writeln!(file, "{value}").unwrap();
    }
    file.rewind().unwrap();
    let mut history = History::index(file, id).unwrap();
    assert_eq!(
        history
            .page()
            .unwrap()
            .iter()
            .map(|value| value["uuid"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["root", "answer"]
    );
}
