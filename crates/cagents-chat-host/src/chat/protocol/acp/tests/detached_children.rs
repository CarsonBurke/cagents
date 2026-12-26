use super::*;

fn project(snapshot: &mut chat::Snapshot, step: Step) {
    chat::runtime::project_events_for_test(snapshot, step.events);
}

#[test]
fn a_child_remains_live_after_parent_replies_and_its_other_request_closes() {
    let mut acp = adapter(&[], None);
    let session = ready(&mut acp);
    let parent = prompt(&mut acp, "Have a child check the build.");
    let mut snapshot = chat::Snapshot::default();
    for frame in [
        invoke("builder", "Builder", "Check the build.", "completed"),
        child_command(CHILD, "check", "make check", "in_progress"),
        child_command(CHILD, "tests", "make test", "in_progress"),
    ] {
        project(&mut snapshot, acp.receive(update(&session, frame)).unwrap());
    }
    let result = || json!({"stopReason": "end_turn"});
    project(
        &mut snapshot,
        acp.receive(reply(&parent, result())).unwrap(),
    );
    assert!(!snapshot.busy);
    assert!(snapshot.subagents[0].background);
    assert_eq!(snapshot.subagent_activity().working, 1);

    let later = prompt(&mut acp, "What else should we check?");
    let approval = acp
        .receive(asks(
            &session,
            "other-approval",
            child_command(CHILD, "other", "make lint", "pending"),
        ))
        .unwrap();
    let answer = request(&approval);
    project(&mut snapshot, approval);
    assert_eq!(snapshot.subagent_activity().waiting, 1);
    let settled = acp.receive(reply(&later, result())).unwrap();
    assert!(
        !settled
            .events
            .iter()
            .any(|event| matches!(event, Event::RequestResolved { .. }))
    );
    project(&mut snapshot, settled);
    let declined = acp
        .command(Command::Answer {
            request_id: answer.id,
            action: "deny".into(),
            answers: Vec::new(),
        })
        .unwrap();
    project(&mut snapshot, declined);
    assert_eq!(snapshot.subagent_activity().working, 1);

    let progress = |call, status| {
        update(
            &session,
            json!({"sessionUpdate":"tool_call_update",
                "toolCallId":format!("{CHILD}:{call}"), "status": status}),
        )
    };
    let finished = acp.receive(progress("check", "completed")).unwrap();
    assert_eq!(child_steps(&finished)[0].2, ToolStatus::Succeeded);
    project(&mut snapshot, finished);
    assert_eq!(snapshot.subagent_activity().working, 1);
    project(
        &mut snapshot,
        acp.receive(progress("tests", "completed")).unwrap(),
    );
    assert_eq!(snapshot.subagents[0].status, ToolStatus::Ended);
    project(
        &mut snapshot,
        acp.receive(progress("check", "in_progress")).unwrap(),
    );
    assert_eq!(snapshot.subagent_activity().working, 0, "late duplicate");

    let report = acp
        .receive(update(
            &session,
            json!({"sessionUpdate":"agent_message_chunk",
                 "content":{"type":"text","text":"The build check passed."}}),
        ))
        .unwrap();
    assert!(report.writes.is_empty());
    assert!(matches!(&items(&report)[0].content,
        ItemContent::Text { text, .. } if text == "The build check passed."));
}

#[test]
fn parent_settlement_keeps_an_active_childs_request_through_its_identity_merge() {
    let mut acp = adapter(&[], None);
    let session = ready(&mut acp);
    let parent = prompt(&mut acp, "Start a builder and a reviewer.");
    let mut snapshot = chat::Snapshot::default();
    for frame in [
        invoke(
            "builder",
            "Builder",
            "Run make check and report.",
            "completed",
        ),
        invoke(
            "reviewer",
            "Reviewer",
            "Read the notes and review.",
            "completed",
        ),
        // Neither invocation identifies this approval at first.
        child_command(CHILD, "unmatched", "make lint", "pending"),
    ] {
        project(&mut snapshot, acp.receive(update(&session, frame)).unwrap());
    }
    let step = acp
        .receive(asks(
            &session,
            "child-approval",
            child_command(CHILD, "unmatched", "make lint", "pending"),
        ))
        .unwrap();
    let question = request(&step);
    project(&mut snapshot, step);
    project(
        &mut snapshot,
        acp.receive(update(
            &session,
            child_command(CHILD, "check", "make check", "in_progress"),
        ))
        .unwrap(),
    );
    assert!(snapshot.subagents.iter().any(|child| child.id == CHILD));

    let step = acp
        .receive(reply(&parent, json!({"stopReason": "end_turn"})))
        .unwrap();
    assert!(step.events.iter().any(|event| matches!(
        event, Event::SubagentMerged { from, into } if from == CHILD && into == "tool:builder"
    )));
    project(&mut snapshot, step);
    assert_eq!(snapshot.requests.len(), 1);
    let builder = snapshot
        .subagents
        .iter()
        .find(|child| child.id == "tool:builder")
        .unwrap();
    assert!(builder.background && builder.waiting);

    let answer = acp
        .command(Command::Answer {
            request_id: question.id,
            action: "deny".into(),
            answers: Vec::new(),
        })
        .unwrap();
    assert_eq!(only_write(&answer)["id"], "child-approval");
    assert_eq!(
        listed(&answer),
        [("tool:builder", "", Some(ToolStatus::Running), Some(false))]
    );
    project(&mut snapshot, answer);
    assert!(snapshot.requests.is_empty());
    assert_eq!(snapshot.subagent_activity().working, 1);
}

#[test]
fn a_child_starting_between_parent_prompts_is_live_until_a_session_stop() {
    let mut acp = adapter(&[], None);
    let session = ready(&mut acp);
    settle_parent_with_child(&mut acp, &session);
    let progress = |status| {
        update(
            &session,
            json!({"sessionUpdate":"tool_call_update",
                "toolCallId":format!("{CHILD}:call_2"), "status": status}),
        )
    };
    assert!(listed(&acp.receive(progress("pending")).unwrap()).is_empty());
    let running = acp.receive(progress("in_progress")).unwrap();
    assert_eq!(child_steps(&running)[0].2, ToolStatus::Running);
    assert_eq!(
        listed(&running),
        [("tool:call_1", "", Some(ToolStatus::Running), Some(false))]
    );
    assert!(statuses(&running).is_empty());
    assert!(listed(&acp.receive(progress("in_progress")).unwrap()).is_empty());

    let parent = prompt(&mut acp, "Summarize the build.");
    acp.command(Command::Interrupt).unwrap();
    let stopped = acp
        .receive(reply(&parent, json!({"stopReason":"cancelled"})))
        .unwrap();
    assert_eq!(child_steps(&stopped)[0].2, ToolStatus::Stopped);
    assert_eq!(
        listed(&stopped),
        [("tool:call_1", "", Some(ToolStatus::Stopped), Some(false))]
    );
    let late = acp.receive(progress("in_progress")).unwrap();
    assert_eq!(child_steps(&late)[0].2, ToolStatus::Stopped);
    assert!(listed(&late).is_empty());
}

#[test]
fn live_child_updates_correct_an_inferred_stop_at_parent_reply() {
    for report_start in [false, true] {
        let mut acp = adapter(&[], None);
        let session = ready(&mut acp);
        let parent = prompt(&mut acp, "Have a subagent check the build.");
        acp.receive(update(
            &session,
            invoke("builder", "Builder", "Make the checks.", "completed"),
        ))
        .unwrap();
        acp.receive(update(
            &session,
            child_command(CHILD, "check", "make check", "pending"),
        ))
        .unwrap();
        let reply = acp
            .receive(reply(&parent, json!({"stopReason": "end_turn"})))
            .unwrap();
        assert_eq!(child_steps(&reply)[0].2, ToolStatus::Stopped);

        let progress = |status| {
            update(
                &session,
                json!({"sessionUpdate":"tool_call_update",
                    "toolCallId":format!("{CHILD}:check"), "status": status}),
            )
        };
        let duplicate = acp.receive(progress("pending")).unwrap();
        assert_eq!(child_steps(&duplicate)[0].2, ToolStatus::Stopped);
        assert!(listed(&duplicate).is_empty());
        if report_start {
            let running = acp.receive(progress("in_progress")).unwrap();
            assert_eq!(child_steps(&running)[0].2, ToolStatus::Running);
            assert_eq!(
                listed(&running),
                [("tool:builder", "", Some(ToolStatus::Running), Some(false))]
            );
        }
        let finished = acp.receive(progress("completed")).unwrap();
        assert_eq!(child_steps(&finished)[0].2, ToolStatus::Succeeded);
        if report_start {
            assert_eq!(
                listed(&finished),
                [("tool:builder", "", Some(ToolStatus::Ended), Some(false))]
            );
        }
        let stale = acp.receive(progress("in_progress")).unwrap();
        assert_eq!(child_steps(&stale)[0].2, ToolStatus::Succeeded);
        assert!(listed(&stale).is_empty());
    }
}

#[test]
fn a_session_stop_finalizes_an_earlier_inferred_stop() {
    let mut acp = adapter(&[], None);
    let session = ready(&mut acp);
    settle_parent_with_child(&mut acp, &session);
    let parent = prompt(&mut acp, "Summarize the build.");
    acp.command(Command::Interrupt).unwrap();
    acp.receive(reply(&parent, json!({"stopReason": "cancelled"})))
        .unwrap();
    let late = acp
        .receive(update(
            &session,
            child_command(CHILD, "call_2", "make install", "in_progress"),
        ))
        .unwrap();
    assert_eq!(child_steps(&late)[0].2, ToolStatus::Stopped);
    assert!(listed(&late).is_empty());
}

#[test]
fn a_replayed_tool_start_does_not_make_a_child_live() {
    let session = "c25e32a9-5629-4617-889f-844d0916b3ff";
    let mut acp = adapter(&[], Some(session));
    let initialize = acp.initialize().unwrap();
    let step = acp
        .receive(reply(only_write(&initialize), muse_initialize()))
        .unwrap();
    let load = only_write(&step).clone();
    let replay = acp
        .receive(update(
            session,
            child_command(CHILD, "earlier", "make lint", "in_progress"),
        ))
        .unwrap();
    assert_eq!(
        listed(&replay),
        [(CHILD, "", Some(ToolStatus::Ended), Some(false))]
    );
    acp.receive(reply(&load, muse_new())).unwrap();
    let sparse = acp
        .receive(update(
            session,
            json!({"sessionUpdate":"tool_call_update",
        "toolCallId":format!("{CHILD}:earlier"), "content":[]}),
        ))
        .unwrap();
    assert!(listed(&sparse).is_empty());
}

#[test]
fn forgetting_a_detached_child_ends_its_observed_work() {
    let mut acp = adapter(&[], None);
    let session = ready(&mut acp);
    let mut snapshot = chat::Snapshot::default();
    for n in 1..=subagents::MAX_CHILDREN + 1 {
        let child = uuid::Uuid::from_u128(n as u128).to_string();
        let step = acp
            .receive(update(
                &session,
                child_command(&child, "check", "make check", "in_progress"),
            ))
            .unwrap();
        project(&mut snapshot, step);
    }
    assert_eq!(
        snapshot.subagent_activity().working,
        subagents::MAX_CHILDREN
    );
    let first = uuid::Uuid::from_u128(1).to_string();
    let row = snapshot
        .subagents
        .iter()
        .find(|row| row.id == first)
        .unwrap();
    assert_eq!(row.status, ToolStatus::Ended);
    assert!(matches!(
        row.items[0].content,
        ItemContent::Command {
            status: ToolStatus::Ended,
            ..
        }
    ));
}

#[test]
fn a_child_retains_an_observed_tool_across_inactive_call_eviction() {
    let mut acp = adapter(&[], None);
    let session = ready(&mut acp);
    acp.receive(update(
        &session,
        child_command(CHILD, "long", "make check", "in_progress"),
    ))
    .unwrap();
    for n in 0..=tools::MAX_CALLS {
        let step = acp
            .receive(update(
                &session,
                child_command(CHILD, &format!("read-{n}"), "pwd", "completed"),
            ))
            .unwrap();
        assert!(listed(&step).is_empty(), "forget an inactive call first");
    }
    let finished = acp
        .receive(update(
            &session,
            child_command(CHILD, "long", "make check", "completed"),
        ))
        .unwrap();
    assert_eq!(
        listed(&finished),
        [(CHILD, "", Some(ToolStatus::Ended), Some(false))]
    );
}

/// The process a permission mode replaces takes its subagents with it, and
/// the chat says so.
#[test]
fn a_restart_for_a_mode_ends_a_child_left_at_work() {
    let (_directories, mut acp) = restartable();
    let session = ready(&mut acp);
    let mut snapshot = chat::Snapshot::default();
    project(
        &mut snapshot,
        acp.receive(update(
            &session,
            child_command(CHILD, "check", "make check", "in_progress"),
        ))
        .unwrap(),
    );
    assert_eq!(snapshot.subagent_activity().working, 1);

    acp.command(Command::SetPermissionMode {
        mode: BYPASS.into(),
    })
    .unwrap();
    let restart = acp.take_restart().unwrap().unwrap();
    project(&mut snapshot, restart.initial);
    assert_eq!(snapshot.subagent_activity().working, 0);
    assert_eq!(snapshot.subagents[0].status, ToolStatus::Stopped);
}
