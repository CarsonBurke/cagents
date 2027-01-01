use super::*;

fn listed_helper(status: ToolStatus, waiting: bool) -> chat::Subagent {
    chat::Subagent {
        id: "toolu_step".into(),
        kind: String::new(),
        description: "Survey the suites".into(),
        status,
        model: None,
        waiting,
        detail: String::new(),
        background: true,
        items: vec![std::sync::Arc::new(chat::Item {
            id: "child".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Text {
                text: "Looking.".into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            started_at: None,
            at: None,
        })],
    }
}

/// A launch that waited for its agent says so again once a message has set
/// the agent back to work, and otherwise says how the launch itself went.
#[test]
fn a_waited_for_agent_sent_back_to_work_reads_running_again() {
    let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let step = claude_step(
        "Agent",
        serde_json::json!({"description": "Survey the suites", "prompt": "Survey them.", "run_in_background": false}),
        "No other suite has it.",
    );
    let Kind::Spawn(spawn) = step.step().reading.kind.clone() else {
        panic!("an Agent call starts an agent");
    };
    assert!(spawn.waits);
    for (agent, call, verb, detail) in [
        (
            ToolStatus::Running,
            ToolStatus::Running,
            "Running",
            "Working",
        ),
        (
            ToolStatus::Succeeded,
            ToolStatus::Succeeded,
            "Started",
            "Finished",
        ),
        (
            ToolStatus::Running,
            ToolStatus::Succeeded,
            "Running",
            "Working",
        ),
        (
            ToolStatus::Waiting,
            ToolStatus::Succeeded,
            "Running",
            "Waiting on background work",
        ),
    ] {
        std::sync::Arc::make_mut(&mut runtime.snapshot).subagents =
            vec![listed_helper(agent, false)];
        let row = runtime.spawn_row(step.step(), &spawn, call, "");
        assert_eq!(row.verb, verb, "{agent:?} {call:?}");
        assert_eq!(row.state.text, detail, "{agent:?} {call:?}");
    }
}

/// A launch's row says the agent it started is running while it is at it,
/// as a running step's row does, and that it started it once it is done.
#[test]
fn a_background_agents_row_reads_running_while_it_is_at_it() {
    let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let step = claude_step(
        "Agent",
        serde_json::json!({"description": "Survey the suites", "prompt": "Survey them.", "run_in_background": true}),
        "Async agent launched successfully.",
    );
    let Kind::Spawn(spawn) = step.step().reading.kind.clone() else {
        panic!("an Agent call starts an agent");
    };
    for (status, waiting, verb) in [
        (ToolStatus::Running, false, "Running"),
        // Asking the person, or waiting on its own background work.
        (ToolStatus::Running, true, "Running"),
        (ToolStatus::Waiting, false, "Running"),
        (ToolStatus::Succeeded, false, "Started"),
        (ToolStatus::Failed, false, "Started"),
        (ToolStatus::Stopped, false, "Started"),
    ] {
        std::sync::Arc::make_mut(&mut runtime.snapshot).subagents =
            vec![listed_helper(status, waiting)];
        let row = runtime.spawn_row(step.step(), &spawn, ToolStatus::Succeeded, "");
        assert_eq!(row.verb, verb, "{status:?} {waiting}");
        assert_eq!(row.shown, "Survey the suites");
    }
}

/// A background agent's failure comes with its report, after its launch went
/// through. Its row says why in its tooltip and its accessible name, where the
/// provider tells.
#[test]
fn a_background_agents_row_says_why_it_failed() {
    let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let step = claude_step(
        "Agent",
        serde_json::json!({"description": "Survey the suites", "prompt": "Survey them.", "run_in_background": true}),
        "Async agent launched successfully.",
    );
    let Kind::Spawn(spawn) = step.step().reading.kind.clone() else {
        panic!("an Agent call starts an agent");
    };
    let fails_with = |runtime: &mut Runtime, detail: &str| {
        Arc::make_mut(&mut runtime.snapshot).subagents = vec![chat::Subagent {
            detail: detail.into(),
            ..listed_helper(ToolStatus::Failed, false)
        }];
        runtime.spawn_row(step.step(), &spawn, ToolStatus::Succeeded, "")
    };
    for (detail, why) in [
        ("The suites can't be read.", "The suites can't be read."),
        // As the inspector words it.
        (
            "Agent terminated early due to an API error: Request rejected (error type rate_limit, HTTP 429)",
            "Claude usage limit reached",
        ),
    ] {
        let row = fails_with(&mut runtime, detail);
        // The row draws only that it failed, by its leading glyph.
        assert_eq!(row.state.trailing(None), disclosure::Trailing::default());
        let (tip, name) = row.described();
        let tip = tip.plain();
        assert!(tip.contains(&format!("Failed: {why}")), "{tip}");
        assert!(name.contains(&format!("Failed · {why}")), "{name}");
    }
    // The inspector counts the days to a reset, which a row drawn once can't.
    let limit = "You've hit your weekly limit · resets Jan 3, 2999 8am (UTC)";
    let row = fails_with(&mut runtime, limit);
    let inspector = runtime.child_detail(&runtime.snapshot.subagents[0]);
    assert!(inspector.is_some_and(|words| words.contains(" · resets ")));
    assert_eq!(
        row.state.detail.as_deref(),
        Some("Claude weekly limit reached")
    );
    // Codex says there how its connection stands, not what went wrong.
    runtime.session.launch.provider = Provider::Codex;
    for stands in [chat::TURN_FAILED, "Agent disconnected"] {
        let row = fails_with(&mut runtime, stands);
        assert_eq!((&*row.state.text, row.state.detail), ("Failed", None));
    }
}

/// A type someone chose follows the agent's name after the row's
/// separator, so it does not read as part of the name; the default type
/// is left off, and a type that is the agent's only name is not repeated.
#[test]
fn an_agent_row_sets_a_chosen_type_apart_from_its_name() {
    let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let row = |runtime: &mut Runtime, input: serde_json::Value, status: ToolStatus| {
        let step = claude_step("Agent", input, "");
        let Kind::Spawn(spawn) = step.step().reading.kind.clone() else {
            panic!("an Agent call starts an agent");
        };
        std::sync::Arc::make_mut(&mut runtime.snapshot)
            .subagents
            .clear();
        runtime.spawn_row(step.step(), &spawn, status, "")
    };
    let chosen = row(
        &mut runtime,
        serde_json::json!({"description": "Find callers", "prompt": "Find them.", "subagent_type": "**Explore**"}),
        ToolStatus::Running,
    );
    // At work, it reads as a running step does.
    assert_eq!(
        (chosen.verb.as_ref(), chosen.shown.as_str()),
        ("Running", "Find callers")
    );
    assert_eq!(chosen.preview, "");
    let kind = chosen.agent_type.as_ref().unwrap();
    assert_eq!(kind.drawn().as_deref(), Some("· Explore"));
    assert!(chosen.described().1.ends_with(" · Explore"));

    // Refused, the row reads "Couldn't start Review the change", with
    // nothing run on after the name.
    for (status, verb) in [
        (ToolStatus::Running, "Running"),
        (ToolStatus::Failed, "Couldn't start"),
    ] {
        let step = claude_step(
            "Agent",
            serde_json::json!({"description": "Review the change", "prompt": "Review it.", "subagent_type": "general-purpose"}),
            "",
        );
        let Kind::Spawn(spawn) = step.step().reading.kind.clone() else {
            panic!("an Agent call starts an agent");
        };
        // A launch Claude Code refused leaves no agent listed.
        std::sync::Arc::make_mut(&mut runtime.snapshot).subagents = if status == ToolStatus::Failed
        {
            Vec::new()
        } else {
            vec![chat::Subagent {
                id: "toolu_step".into(),
                kind: String::new(),
                description: "Review the change".into(),
                status,
                model: None,
                waiting: false,
                detail: String::new(),
                background: true,
                items: Vec::new(),
            }]
        };
        let default = runtime.spawn_row(step.step(), &spawn, status, "");
        assert_eq!(
            (default.verb.as_ref(), default.shown.as_str()),
            (verb, "Review the change")
        );
        assert_eq!(default.preview, "");
        assert_eq!(default.agent_type.as_ref().unwrap().drawn(), None);
        let (tip, name) = default.described();
        let tip = tip.plain();
        assert!(tip.contains("general-purpose"), "{tip}");
        assert!(name.contains("general-purpose"), "{name}");
    }

    let unnamed = row(
        &mut runtime,
        serde_json::json!({"prompt": "", "subagent_type": "Explore"}),
        ToolStatus::Running,
    );
    assert_eq!(unnamed.label, "Explore");
    assert_eq!(unnamed.agent_type, None);
}

#[test]
fn cli_spawn_preview_names_the_destination_without_repeating_the_task() {
    let (runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let name = "cross-project-reviewer-with-a-distinctive-name";
    // Longer than the task preview, within the channel title's limit.
    let long_task = "Review the deployment carefully. ".repeat(7);
    let long_destination = format!("in channel “{}”", long_task.trim());
    let oversized_task = "x".repeat(TIP_CHARS + 100);
    // A task is previewed as a conversation title would be.
    let oversized_preview = format!("in channel “Release” · {}", "x".repeat(80));
    for (name, placed, title, task, expected) in [
        (
            name,
            true,
            Some("Release"),
            "Review deployment",
            "in channel “Release” · Review deployment",
        ),
        (
            name,
            true,
            Some("Review the cards"),
            "Review the cards",
            "in channel “Review the cards”",
        ),
        (
            name,
            true,
            Some("Review the cards"),
            "Review  the cards",
            "in channel “Review the cards”",
        ),
        (
            name,
            true,
            Some("Review the cards"),
            "\n Review the cards \nKeep the details",
            "in channel “Review the cards”",
        ),
        (name, true, Some("Release"), "", "in channel “Release”"),
        (
            name,
            true,
            None,
            "Review deployment",
            "in another channel · Review deployment",
        ),
        (name, false, None, "Review deployment", "Review deployment"),
        (
            name,
            true,
            Some(long_task.trim()),
            long_task.as_str(),
            long_destination.as_str(),
        ),
        (
            name,
            true,
            Some("Release"),
            oversized_task.as_str(),
            oversized_preview.as_str(),
        ),
        // An agent started without a name goes by its task, so a
        // channel titled for that task is only another channel.
        (
            "",
            true,
            Some("Review the cards"),
            "Review the cards\nKeep the details",
            "in another channel",
        ),
        (
            "",
            true,
            Some("Release"),
            "Review deployment",
            "in channel “Release”",
        ),
        ("", true, None, "Review deployment", "in another channel"),
        // A long task is cut as the name, so the destination still shows.
        (
            "",
            true,
            Some("Release"),
            long_task.as_str(),
            "in channel “Release”",
        ),
        ("", false, None, "Review deployment", ""),
    ] {
        let spawn = Spawn {
            agents: vec![crate::chat::coordination::Delegate {
                name: name.into(),
                kind: String::new(),
                description: String::new(),
                prompt: Text::Inline(task.into()),
            }],
            ..Default::default()
        };
        let reading = Coordinated::new(Coordination {
            kind: Kind::Spawn(spawn.clone()),
            outcome: crate::chat::coordination::Outcome {
                run: Some(Run {
                    agent: "1a2b3c4d".into(),
                    placed_in: placed.then(|| crate::control::PlacedIn {
                        channel: crate::model::ChannelId::new(),
                        title: title.map(str::to_owned),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            subagents: Vec::new(),
            cli: true,
            sequence: None,
        });
        let row = runtime.spawn_row(reading.step(), &spawn, ToolStatus::Succeeded, "");
        assert_eq!(row.verb, "Started");
        if name.is_empty() {
            let task = crate::workspace_model::request_title(task).unwrap();
            assert_eq!(row.shown, Runtime::shown_whole(&task));
        } else {
            assert_eq!(row.shown, name, "the name stays whole in either layout");
        }
        assert_eq!(row.preview, expected);
        assert_eq!(row.state.text, "Launch accepted");
        let (tip, accessible) = row.described();
        let tip = tip.plain();
        assert!(accessible.contains(expected));
        if placed {
            let destination = expected.split(" · ").next().unwrap();
            assert!(tip.contains(destination), "{tip}");
        }
    }
}

fn running_command(id: &str, command: &str) -> chat::Item {
    chat::Item {
        id: id.into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: "Run the check".into(),
            command: command.into(),
            working_directory: String::new(),
            action: chat::CommandAction::Run,
            status: ToolStatus::Running,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
        },
        started_at: None,
        at: None,
    }
}

/// A background agent's row says what it waits on in the words its tab
/// uses, and leaves off the type it was started as by default.
#[test]
fn a_waiting_agents_row_names_what_it_waits_on_and_leaves_off_the_default_type() {
    let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let reading = claude_step(
        "Agent",
        serde_json::json!({
            "description": "Review restart safety",
            "subagent_type": "general-purpose",
            "prompt": "Review restart safety.",
            "run_in_background": true
        }),
        "Async agent launched successfully.",
    );
    let Kind::Spawn(spawn) = reading.step().reading.kind.clone() else {
        panic!("an Agent call starts an agent");
    };
    std::sync::Arc::make_mut(&mut runtime.snapshot).subagents = vec![chat::Subagent {
        id: "toolu_step".into(),
        kind: String::new(),
        description: "Review restart safety".into(),
        status: ToolStatus::Waiting,
        model: None,
        waiting: false,
        detail: String::new(),
        background: true,
        items: vec![running_command("check", "scripts/restart-check\n--verbose").into()],
    }];
    // Each change arrives as a publication, which names what each agent
    // waits on once; drawing only looks it up.
    let observe = |runtime: &mut Runtime| {
        let mut snapshot = (*runtime.snapshot).clone();
        snapshot.generation += 1;
        runtime.install_snapshot(std::sync::Arc::new(snapshot), None);
    };
    observe(&mut runtime);
    let row =
        |runtime: &Runtime| runtime.spawn_row(reading.step(), &spawn, ToolStatus::Succeeded, "");
    let started = row(&runtime);
    assert_eq!(started.shown, "Review restart safety");
    // Claude Code's default type says nothing on the row, but the
    // tooltip and the accessible name still give it.
    assert_eq!(started.preview, "");
    let kind = started.agent_type.as_ref().expect("the agent has a type");
    assert_eq!(kind.name, "general-purpose");
    assert_eq!(kind.drawn(), None);
    let (tip, name) = started.described();
    let tip = tip.plain();
    assert!(tip.contains("general-purpose"), "{tip}");
    assert!(name.ends_with(" · general-purpose"), "{name}");
    assert_eq!(started.state.text, "Waiting on scripts/restart-check");
    let agent = &runtime.snapshot.subagents[0];
    assert_eq!(
        runtime.native_child_status(agent),
        started.state.text,
        "the row and the agent's tab say the same"
    );
    // The same publication installed again is not scanned again, though
    // what is shown of it is its prose joined, not the publication.
    let mut again = (*runtime.snapshot).clone();
    again.generation += 1;
    let message = "joined ".repeat(chat::TRANSCRIPT_PART_BYTES / 3);
    let cut = super::super::logical_prose::parts("answer", &message, 0..usize::MAX);
    assert!(cut.len() > 1, "the message is held in parts");
    let source = chat::TextCopySource {
        cache: uuid::Uuid::from_u128(7),
        scope: chat::TextCopyScope::Conversation,
        token: 3,
        revision: 1,
        bytes: message.len() as u64,
    };
    again.text_copy_sources.conversation = vec![Some(source); cut.len()];
    again.items = cut;
    let again = std::sync::Arc::new(again);
    runtime.install_snapshot(again.clone(), None);
    assert!(
        !std::sync::Arc::ptr_eq(&runtime.snapshot, &again),
        "the shown publication is the joined one"
    );
    runtime.agent_work = Default::default();
    runtime.install_snapshot(again, None);
    assert_eq!(runtime.agent_work.get("toolu_step"), None);
    // Several commands are counted, and work it never showed is unnamed.
    std::sync::Arc::make_mut(&mut runtime.snapshot).subagents[0]
        .items
        .push(running_command("soak", "scripts/soak").into());
    observe(&mut runtime);
    assert_eq!(row(&runtime).state.text, "Waiting on 2 commands");
    // Drawn muted after the agent's name, beside the mark of waiting on
    // its own work, reading on from the name.
    assert_eq!(
        row(&runtime).state.trailing(None),
        disclosure::Trailing {
            detail: Some("waiting on 2 commands".into()),
            mark: Some(disclosure::Mark::WaitingOnBackgroundWork),
            elapsed: None,
        }
    );
    // A long command reaches the row whole, for the row to fade where it
    // runs past what the row shows, as the tab fades it.
    std::sync::Arc::make_mut(&mut runtime.snapshot).subagents[0].items =
        vec![running_command("long", "scripts/restart-check-every-release-path").into()];
    observe(&mut runtime);
    let long = row(&runtime).state.text;
    assert_eq!(long, "Waiting on scripts/restart-check-every-release-path");
    assert!(long.chars().count() > disclosure::STATUS_CHARS);
    std::sync::Arc::make_mut(&mut runtime.snapshot).subagents[0]
        .items
        .clear();
    observe(&mut runtime);
    assert_eq!(row(&runtime).state.text, "Waiting on background work");
    // Work it does not name is told by the mark alone.
    assert_eq!(row(&runtime).state.trailing(None).detail, None);
    // Known only from a listing, it is neither working nor finished.
    for (status, detail) in [
        (ToolStatus::Running, chat::UNLOADED_CHILD_RUNNING),
        (ToolStatus::Succeeded, chat::UNLOADED_CHILD),
    ] {
        let agent = &mut std::sync::Arc::make_mut(&mut runtime.snapshot).subagents[0];
        agent.status = status;
        agent.detail = detail.into();
        observe(&mut runtime);
        assert_eq!(row(&runtime).state.text, detail);
        assert_eq!(
            row(&runtime).state.trailing(None).mark,
            Some(disclosure::Mark::NotLoaded)
        );
    }
    std::sync::Arc::make_mut(&mut runtime.snapshot).subagents[0]
        .detail
        .clear();
    // Settled, it names no work.
    std::sync::Arc::make_mut(&mut runtime.snapshot).subagents[0].status = ToolStatus::Succeeded;
    observe(&mut runtime);
    assert_eq!(row(&runtime).state.text, "Finished");
    assert_eq!(
        row(&runtime).state.trailing(Some("4m 2s".into())),
        disclosure::Trailing {
            detail: None,
            mark: Some(disclosure::Mark::Finished),
            elapsed: Some("4m 2s".into()),
        }
    );
}

/// A row for several agents names what one waits on only when it is the
/// one waiting; the work of several is theirs to say on their own tabs.
#[test]
fn a_row_for_several_agents_names_work_only_when_one_waits() {
    let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let agent = |id: &str, status: ToolStatus, command: &str| chat::Subagent {
        id: id.into(),
        kind: id.into(),
        description: String::new(),
        status,
        model: None,
        waiting: false,
        detail: String::new(),
        background: true,
        items: vec![running_command(&format!("{id}-check"), command).into()],
    };
    let delegate = |name: &str| crate::chat::coordination::Delegate {
        name: name.into(),
        kind: String::new(),
        description: String::new(),
        prompt: Text::Inline(String::new()),
    };
    let reading = Coordinated::new(Coordination {
        kind: Kind::Spawn(Spawn {
            agents: vec![delegate("docs"), delegate("tests")],
            ..Default::default()
        }),
        outcome: Default::default(),
        subagents: vec!["docs".into(), "tests".into()],
        cli: false,
        sequence: None,
    });
    let mut state = |docs: ToolStatus, tests: ToolStatus| {
        std::sync::Arc::make_mut(&mut runtime.snapshot).subagents = vec![
            agent("docs", docs, "scripts/build-docs"),
            agent("tests", tests, "scripts/test"),
        ];
        runtime.agent_work.observe(&runtime.snapshot.subagents);
        runtime
            .background_state(reading.step())
            .map(|state| state.caption().into_owned())
    };
    assert_eq!(
        state(ToolStatus::Waiting, ToolStatus::Succeeded).as_deref(),
        Some("Waiting on scripts/build-docs")
    );
    assert_eq!(
        state(ToolStatus::Waiting, ToolStatus::Waiting).as_deref(),
        Some("Waiting on background work")
    );
    // A refused agent reads as its tab says, not as a stopped one.
    assert_eq!(
        state(ToolStatus::Denied, ToolStatus::Succeeded).as_deref(),
        Some("Denied")
    );
    assert_eq!(
        state(ToolStatus::Denied, ToolStatus::Stopped).as_deref(),
        Some("Stopped")
    );
}

fn claude_step(name: &str, input: serde_json::Value, output: &str) -> Coordinated {
    let item = chat::Item {
        id: "toolu_step".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Tool {
            name: name.into(),
            input: input.to_string(),
            output: output.into(),
            status: ToolStatus::Succeeded,
        },
        started_at: None,
        at: None,
    };
    Coordinated::of(chat::coordination::recognize(&item, Provider::Claude))
}

/// An answered plan is one row named by its title, saying how it was
/// answered, which opens to the plan and what was asked to change rather
/// than the call: keeping it planning is no failure.
#[test]
fn an_answered_plan_reads_as_its_title_and_answer() {
    let plan = "# Retry failed uploads\n\nThe worker gives up after one error.\n\n1. Retry";
    let row = |output: &str, status: ToolStatus| {
        let step = claude_step("ExitPlanMode", serde_json::json!({ "plan": plan }), output);
        let Kind::Plan(reading) = &step.step().reading.kind else {
            panic!("{:?}", step.step().reading.kind);
        };
        assert!(step.is_card() && !step.step().reading.involves_agents());
        assert_eq!(step.glyph(), Some(Icon::List));
        assert_eq!(step.summary(), "Proposed a plan");
        assert_eq!(step.copy_text().as_deref(), Some(plan));
        Runtime::plan_row(step.step(), reading, status, output)
    };
    let approved = row("Approved · auto-accept edits", ToolStatus::Succeeded);
    assert_eq!(
        (
            approved.verb.as_ref(),
            approved.label.as_str(),
            approved.preview.as_str()
        ),
        ("Proposed a plan", "Retry failed uploads", "")
    );
    assert!(
        approved
            .full
            .starts_with("The worker gives up after one error."),
        "the tooltip gives what it says: {}",
        approved.full
    );
    assert_eq!(approved.state.text, "Approved, auto-accept edits");
    assert_eq!(approved.state.tone, Tone::Plain);
    assert!(approved.open.is_none(), "pressing it shows the plan");
    assert_eq!(approved.copy, "Copy plan");

    let kept = row("Kept planning\n\nSmaller steps", ToolStatus::Succeeded);
    assert_eq!(kept.state.text, "Kept planning");
    assert_eq!(kept.state.tone, Tone::Plain, "no failure");
    assert_eq!(kept.preview, "Smaller steps", "what was asked to change");

    let waiting = row("", ToolStatus::Running);
    assert_eq!(waiting.state.text, "Waiting for you to review a plan");
    assert_eq!(
        row("[Request interrupted by user]", ToolStatus::Stopped)
            .state
            .text,
        "Not answered"
    );
    let failed = row("You are not in plan mode.", ToolStatus::Failed);
    assert_eq!(failed.state.tone, Tone::Error);
    assert_eq!(
        failed.state.detail.as_deref(),
        Some("You are not in plan mode.")
    );
    // Refused by the person: their answer, said plainly, not a failure.
    let denied = row("The user doesn't want to proceed.", ToolStatus::Denied);
    assert_eq!(
        (denied.state.text.as_ref(), denied.state.tone),
        ("Denied", Tone::Plain)
    );
    assert_eq!(denied.state.mark, Some(disclosure::Mark::Denied));

    // The plan and what was asked are prepared to draw, folded.
    let step = claude_step(
        "ExitPlanMode",
        serde_json::json!({ "plan": plan }),
        "Kept planning\n\nSmaller steps",
    );
    assert_eq!(step.contents().count(), 2);
}

/// An agent Claude refused to start, past its limit of agents at once,
/// says so where it was asked for, and pressing it shows why. One that is
/// listed ran and is still an agent to open, though a chat with many agents
/// keeps the steps of only the newest.
#[test]
fn a_refused_launch_reads_as_one_that_never_started() {
    let refusal =
        "Concurrent subagent limit reached. You can run 20 subagents at once. Do not retry.";
    let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let step = claude_step(
        "Agent",
        serde_json::json!({"description": "Review the change", "prompt": "Review the change on this branch.", "subagent_type": "general-purpose"}),
        refusal,
    );
    let Kind::Spawn(spawn) = &step.step().reading.kind else {
        panic!("an Agent call starts an agent");
    };
    for (started, kept) in [(false, false), (true, false), (true, true)] {
        let items = if kept {
            vec![std::sync::Arc::new(chat::Item {
                id: "child".into(),
                role: chat::Role::Assistant,
                content: ItemContent::Text {
                    text: "Reading the diff.".into(),
                    thinking: false,
                    phase: chat::Phase::Final,
                },
                started_at: None,
                at: None,
            })]
        } else {
            Vec::new()
        };
        let agent = chat::Subagent {
            id: "toolu_step".into(),
            kind: "general-purpose".into(),
            description: "Review the change".into(),
            status: ToolStatus::Failed,
            model: None,
            waiting: false,
            detail: refusal.into(),
            background: false,
            items,
        };
        std::sync::Arc::make_mut(&mut runtime.snapshot).subagents =
            started.then_some(agent).into_iter().collect();
        let row = runtime.spawn_row(step.step(), spawn, ToolStatus::Failed, refusal);
        let (tip, accessible) = row.described();
        let tip = tip.plain();
        assert!(tip.contains(refusal), "{started}: {tip}");
        assert!(accessible.contains(refusal), "{started}: {accessible}");
        if started {
            assert_eq!(row.verb, "Started");
            assert_eq!(row.state.text, "Failed");
            // Its failure is marked once, by the row's leading glyph.
            assert_eq!(row.state.trailing(None), disclosure::Trailing::default());
            // The tooltip names the agent whole, then how it stands.
            assert!(
                tip.starts_with(&format!("Started {}\nFailed: {refusal}", row.label)),
                "{tip}"
            );
            assert!(row.open.is_some(), "its transcript opens");
        } else {
            assert_eq!(row.verb, "Couldn't start");
            assert_eq!(row.state.text, "", "the verb says it failed");
            assert!(row.open.is_none(), "there is no agent to open");
            assert!(accessible.starts_with("Couldn't start "), "{accessible}");
            assert_eq!(tip.matches(refusal).count(), 1, "the reason once: {tip}");
            // A state with no words gives its bare reason, not ": reason",
            // after what could not start.
            assert!(
                tip.starts_with(&format!("Couldn't start {}\n{refusal}", row.label)),
                "{tip}"
            );
        }
    }
}

/// An agent started inside another is in no list, so its launch failing
/// there doesn't say that it never ran.
#[test]
fn a_failed_launch_inside_an_agent_is_not_said_to_have_started_none() {
    let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let input = r#"{"description":"Audit","prompt":"Audit it."}"#;
    let item = tool("Agent", input, "The audit failed.", ToolStatus::Failed);
    let row = |runtime: &Runtime| {
        only_row(
            runtime,
            &item,
            chat::coordination::recognize(&item, Provider::Claude),
        )
    };
    assert_eq!(row(&runtime).verb, "Couldn't start");
    Arc::make_mut(&mut runtime.snapshot).subagents = vec![super::super::tests::subagent(
        "outer",
        ToolStatus::Running,
        vec![Arc::new(item.clone())],
    )];
    let nested = row(&runtime);
    assert_eq!(nested.verb, "Started");
    assert_eq!(nested.state.text, "Failed");
}

/// The daemon drops the oldest finished agents of a long list, so that one
/// isn't in it doesn't say that it never ran.
#[test]
fn a_failed_launch_missing_from_a_long_list_is_not_said_to_have_started_none() {
    let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let input = r#"{"description":"Audit","prompt":"Audit it."}"#;
    for (status, listed, verb) in [
        (ToolStatus::Failed, 2, "Couldn't start"),
        (ToolStatus::Stopped, 2, "Didn't start"),
        (ToolStatus::Failed, 256, "Started"),
        (ToolStatus::Stopped, 256, "Started"),
    ] {
        let item = tool("Agent", input, "The audit ended.", status);
        Arc::make_mut(&mut runtime.snapshot).subagents = (0..listed)
            .map(|index| {
                super::super::tests::subagent(
                    format!("other-{index}"),
                    ToolStatus::Succeeded,
                    Vec::new(),
                )
            })
            .collect();
        let row = only_row(
            &runtime,
            &item,
            chat::coordination::recognize(&item, Provider::Claude),
        );
        assert_eq!(row.verb, verb, "{status:?}, {listed} listed");
    }
}

/// The CLI names the agent a launch started, so a launch that failed and
/// names none started none.
#[test]
fn a_failed_cli_launch_started_an_agent_only_if_it_names_one() {
    let (runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let spawn = Spawn {
        agents: vec![crate::chat::coordination::Delegate {
            name: "Reviewer".into(),
            kind: String::new(),
            description: String::new(),
            prompt: Text::Inline("Review the change".into()),
        }],
        ..Default::default()
    };
    for (run, verb) in [
        (None, "Couldn't start"),
        (
            Some(Run {
                agent: "1a2b3c4d".into(),
                ..Default::default()
            }),
            "Started",
        ),
    ] {
        let named = run.is_some();
        let reading = Coordinated::new(Coordination {
            kind: Kind::Spawn(spawn.clone()),
            outcome: crate::chat::coordination::Outcome {
                run,
                ..Default::default()
            },
            subagents: Vec::new(),
            cli: true,
            sequence: None,
        });
        let row = runtime.spawn_row(
            reading.step(),
            &spawn,
            ToolStatus::Failed,
            "cagents: no such account",
        );
        assert_eq!(row.verb, verb);
        assert_eq!(row.open.is_some(), named, "{verb}");
    }
}

/// #3818: an agent the person refused to start is their settled answer.
/// Its row says "Denied" in plain words with the mark its tab carries,
/// never "Failed" in the error tone, whether or not its provider listed
/// it.
#[test]
fn a_denied_launch_reads_as_the_persons_answer_not_a_failure() {
    let reason = "The user doesn't want to proceed with this tool use.";
    let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let step = claude_step(
        "Agent",
        serde_json::json!({"description": "Review the change", "prompt": "Review the change on this branch.", "subagent_type": "general-purpose"}),
        reason,
    );
    let Kind::Spawn(spawn) = &step.step().reading.kind else {
        panic!("an Agent call starts an agent");
    };
    let denied_child = || chat::Subagent {
        id: "toolu_step".into(),
        kind: "general-purpose".into(),
        description: "Review the change".into(),
        status: ToolStatus::Denied,
        model: None,
        waiting: false,
        detail: reason.into(),
        background: false,
        items: Vec::new(),
    };
    for listed in [false, true] {
        std::sync::Arc::make_mut(&mut runtime.snapshot).subagents = if listed {
            vec![denied_child()]
        } else {
            Vec::new()
        };
        let row = runtime.spawn_row(step.step(), spawn, ToolStatus::Denied, reason);
        assert_eq!(row.verb, "Didn't start", "listed: {listed}");
        assert_eq!(row.state.text, "Denied");
        assert_eq!(row.state.tone, Tone::Plain, "no error tone");
        assert_eq!(row.state.mark, Some(disclosure::Mark::Denied));
        assert_eq!(
            row.state.trailing(None).detail.as_deref(),
            Some("denied"),
            "the row says it in words beside its mark"
        );
        assert!(row.open.is_none(), "there is no agent to open");
        let (tip, accessible) = row.described();
        let tip = tip.plain();
        assert!(!tip.contains("Failed") && !accessible.contains("Failed"));
        // A plain state's tooltip gives the person's answer as it came.
        assert!(
            tip.starts_with(&format!("Didn't start {}\n{reason}", row.label)),
            "{tip}"
        );
    }
}

/// However long an agent's name or a step's text, its row stays one line
/// in a narrow pane, as tall as a row with short ones. The row's
/// accessible name keeps the agent whole, and drawing the row leaves the
/// transcript item as it was.
#[test]
fn a_narrow_row_stays_one_line_and_names_its_agent_whole() {
    use iced::advanced::{Layout, layout, widget::Tree};
    use iced_accessibility::accesskit::Role;

    let rows = |name: &str, task: &str, message: &str| {
        let items = [
            (
                "spawn",
                "Agent",
                serde_json::json!({
                    "subagent_type": name,
                    "description": task,
                    "prompt": message
                }),
            ),
            (
                "message",
                "SendMessage",
                serde_json::json!({
                    "to": "spawn",
                    "message": message,
                    "summary": "Review request"
                }),
            ),
        ]
        .map(|(id, tool, input)| chat::Item {
            id: id.into(),
            role: chat::Role::Assistant,
            content: ItemContent::Tool {
                name: tool.into(),
                input: input.to_string(),
                output: String::new(),
                status: ToolStatus::Succeeded,
            },
            started_at: None,
            at: None,
        });
        let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&items);
        Arc::make_mut(&mut runtime.snapshot)
            .subagents
            .push(chat::Subagent {
                id: "spawn".into(),
                kind: name.into(),
                description: task.into(),
                status: ToolStatus::Succeeded,
                model: None,
                waiting: false,
                detail: String::new(),
                background: false,
                items: Vec::new(),
            });
        let renderer = crate::app::tests::headless_renderer();
        items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let cached = &runtime.cache[&item.id];
                let coordinated = cached.coordination.as_deref().unwrap();
                let settings =
                    design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
                let mut element = runtime.coordination_card(item, cached, coordinated, settings);
                let mut tree = Tree::new(element.as_widget());
                let node = element.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(iced::Size::ZERO, iced::Size::new(200.0, 800.0)),
                );
                let accessible = element.as_widget().a11y_nodes(
                    Layout::new(&node),
                    &tree,
                    iced::mouse::Cursor::Unavailable,
                );
                let named = accessible
                    .root()
                    .iter()
                    .chain(accessible.children())
                    .filter(|node| node.node().role() == Role::Button)
                    .filter_map(|node| node.node().label().map(str::to_owned))
                    .collect::<Vec<_>>();
                assert_eq!(runtime.snapshot.items[index].as_ref(), item);
                (node.size(), named)
            })
            .collect::<Vec<_>>()
    };
    let name = format!("Reviewer {}", "界".repeat(300));
    let task = format!("Verify {}\nRetain the full task", "permissions ".repeat(80));
    let long = rows(&name, &task, &"Review the fixture ".repeat(200));
    let short = rows("Reviewer", "Verify", "Review the fixture");
    for ((long_size, named), (short_size, _)) in long.iter().zip(&short) {
        assert_eq!(long_size.width, 200.0);
        assert_eq!(
            long_size.height, short_size.height,
            "a long name or text must not wrap the row"
        );
        assert!(
            matches!(named.as_slice(), [label] if label.contains(&name)),
            "the row is one control named with its agent whole: {named:?}"
        );
    }
}

/// A row says what its step did as every step's row does, in one run
/// of the row's words: the verb and whom, any agent type, then what was
/// said after a colon, or what else it did after the row's separator.
/// What the row's state gives way to is the verb, the name and the
/// number that tells two agents of one name apart, never what follows
/// them, and a long name only as far as a recipient's would be kept.
#[test]
fn a_rows_words_are_one_line_whose_start_its_state_gives_way_to() {
    let row = |shown: &str, tag: &str, preview: &str, quoted: bool| Row {
        place: None,
        glyph: Icon::Agent,
        verb: "Started".into(),
        label: shown.to_owned(),
        shown: shown.to_owned(),
        tag: tag.to_owned(),
        preview: preview.to_owned(),
        quoted,
        agent_type: None,
        full: String::new(),
        runs_on: String::new(),
        state: RowStatus::plain("Queued", disclosure::Mark::Pending),
        elapsed: None,
        open: None,
        several: false,
        copy: "Copy prompt",
    };
    let line = |row: &Row| match row.headline() {
        disclosure::Headline::Line { text, kept } => (text, kept),
        _ => panic!("a row is one line"),
    };
    let typed = Row {
        agent_type: Some(AgentType::of(Provider::Claude, "Explore")),
        ..row("Review restart safety", " 2", "", false)
    };
    assert_eq!(
        line(&typed),
        (
            "Started Review restart safety 2 · Explore".to_owned(),
            "Started Review restart safety 2".to_owned()
        )
    );
    // Claude's default type tells the reader nothing, so is left off.
    let default = Row {
        agent_type: Some(AgentType::of(Provider::Claude, AgentType::CLAUDE_DEFAULT)),
        ..row("Review restart safety", "", "", false)
    };
    assert_eq!(line(&default).0, "Started Review restart safety");
    // What was said follows a colon; anything else the separator.
    let said = Row {
        verb: "Message to".into(),
        ..row("reviewer", "", "The repo moved", true)
    };
    assert_eq!(line(&said).0, "Message to reviewer: The repo moved");
    assert_eq!(
        line(&row("Docs", "", "in another channel", false)).0,
        "Started Docs · in another channel"
    );
    // A long name is drawn whole, to fade, and kept in view only as far as
    // a recipient's would be.
    let long = "Confirm every supported upgrade path still migrates from the oldest release";
    let (text, kept) = line(&row(long, "", "", false));
    assert_eq!(text, format!("Started {long}"));
    assert_eq!(kept, format!("Started {}", kept_name(long)));
    assert!(!kept.contains('…'), "{kept}");
    // A row with no name, as a plan with no title, is its verb and text.
    let untitled = Row {
        verb: PLAN_VERB.into(),
        ..row("", "", "Move the parser", false)
    };
    assert_eq!(
        line(&untitled),
        (
            format!("{PLAN_VERB} · Move the parser"),
            PLAN_VERB.to_owned()
        )
    );
}

/// A row's detail opens with how its step went, in one sentence: the
/// reason goes on from the state's words, or follows them.
#[test]
fn a_rows_detail_tells_how_it_went_in_a_sentence() {
    let queued = RowStatus {
        detail: Some("Queued for its next step".into()),
        ..RowStatus::plain("Queued", disclosure::Mark::Pending)
    };
    assert_eq!(queued.told(), "Queued for its next step");
    let refused = RowStatus {
        detail: Some("No agent named 'docs' is reachable.".into()),
        ..RowStatus::error("Not sent")
    };
    assert_eq!(
        refused.told(),
        "Not sent: No agent named 'docs' is reachable."
    );
    let unstarted = RowStatus {
        detail: Some("Too many agents.".into()),
        ..RowStatus::error("")
    };
    assert_eq!(unstarted.told(), "Too many agents.");
    assert_eq!(
        RowStatus::plain("Delivered", disclosure::Mark::Finished).told(),
        "Delivered"
    );
}

/// A delivered message says so as a finished step does, by its mark
/// beside the time alone; one still waiting for its recipient keeps its
/// word there, in the same muted caption, beside a clock that stays
/// where a narrow row's words give way.
#[test]
fn a_delivered_message_is_marked_as_a_finished_step_and_a_queued_one_says_so() {
    let delivered = received(Arrival::Started).trailing(None);
    assert_eq!(delivered.detail, None);
    assert_eq!(delivered.mark, Some(disclosure::Mark::Finished));
    let queued = received(Arrival::WhenIdle).trailing(None);
    assert_eq!(queued.detail.as_deref(), Some("queued"));
    assert_eq!(queued.mark, Some(disclosure::Mark::Pending));
}

/// A start's output keeps the state its run had then. The run may have
/// finished since, so a row never says it is still queued.
#[test]
fn a_run_its_command_left_accepted_reads_as_one_with_no_state() {
    let accepted = run_status(&Run {
        state: Some(State::Accepted),
        ..Run::default()
    });
    let unknown = run_status(&Run::default());
    assert_eq!(accepted.told(), "Launch accepted");
    assert_eq!(accepted.told(), unknown.told());
    assert_eq!(accepted.trailing(None), unknown.trailing(None));
    assert_eq!(
        accepted.trailing(None).mark,
        Some(disclosure::Mark::Pending)
    );
}

/// How a message can have arrived, and a run or a provider's own agent can
/// stand.
fn every_state() -> Vec<RowStatus> {
    let arrivals = [
        Arrival::WhenIdle,
        Arrival::Steered,
        Arrival::Prompted,
        Arrival::NextStep,
        Arrival::Handed,
        Arrival::Inbox,
        Arrival::Hooked,
        Arrival::HookedWhenWorking,
        Arrival::NextSession,
        Arrival::User,
        Arrival::Started,
        Arrival::Queued,
        Arrival::Behind,
        Arrival::NoSlot,
        Arrival::Ended,
        Arrival::Unknown,
        Arrival::Read,
    ];
    let states = [
        State::Accepted,
        State::Running,
        State::Waiting,
        State::Succeeded,
        State::Failed,
        State::Cancelled,
        State::Interrupted,
    ];
    let background = [
        BackgroundState::Working,
        BackgroundState::Waiting,
        BackgroundState::OnBackgroundWork(None),
        BackgroundState::OnBackgroundWork(Some("Waiting on cargo test")),
        BackgroundState::Failed,
        BackgroundState::Stopped,
        BackgroundState::Denied,
        BackgroundState::Ended,
        BackgroundState::Finished,
        BackgroundState::Unloaded(crate::chat::UNLOADED_CHILD),
    ];
    let run = |state| Run {
        state: Some(state),
        ..Run::default()
    };
    arrivals
        .into_iter()
        .map(received)
        .chain(states.into_iter().map(|state| run_status(&run(state))))
        .chain([run_status(&Run::default())])
        .chain(background.into_iter().map(BackgroundState::status))
        .collect()
}

/// #8210: every state a row tells in words also has a mark, or is a
/// failure, which the row's leading glyph marks. A narrow row keeps only
/// the mark, so a state without one would leave its slot empty, as a
/// queued message's did.
#[test]
fn every_state_a_row_words_keeps_a_mark_where_the_words_give_way() {
    for state in every_state() {
        let trailing = state.trailing(None);
        assert!(
            trailing.mark.is_some() || state.tone == Tone::Error,
            "{:?} leaves a narrow row's slot empty",
            state.text
        );
    }
}

/// A run that was cancelled or cut off stays in the conversation, with nothing
/// for anyone to do about it there. Yellow is for what waits on the person, and
/// for a message that may be lost.
#[test]
fn only_what_asks_for_the_person_is_yellow() {
    let states = every_state();
    let yellow: Vec<_> = states
        .iter()
        .filter(|state| state.tone == Tone::Warning)
        .map(|state| state.text.as_ref())
        .collect();
    assert_eq!(yellow, ["Not confirmed", "Waiting"]);
}

/// #8210: "resumed" and "answered" say more than that a message went -
/// it woke an agent that had stopped, or it has an answer to read - so
/// their words stay beside the finish mark, where "delivered" is told
/// by the mark alone.
#[test]
fn a_message_that_resumed_an_agent_or_was_answered_says_so_beside_its_finish() {
    let resumed = claude_step(
        "SendMessage",
        serde_json::json!({"to": "a77f00d1e2b3c4d5a", "message": "Resume the audit."}),
        r#"{"success":true,"message":"Resuming agent a77f00d","resumedAgentId":"a77f00d1e2b3c4d5a"}"#,
    );
    let step = resumed.step();
    let Kind::Message(message) = &step.reading.kind else {
        panic!("a message");
    };
    let state = message_state(&step.reading, message, ToolStatus::Succeeded, "");
    let trailing = state.trailing(None);
    assert_eq!(trailing.detail.as_deref(), Some("resumed"));
    assert_eq!(trailing.mark, Some(disclosure::Mark::Finished));

    let mut item = running_command("asked", "cagents ask peer 'ok?'");
    if let ItemContent::Command {
        status,
        exit_code,
        output,
        ..
    } = &mut item.content
    {
        *status = ToolStatus::Succeeded;
        *exit_code = Some(0);
        *output = "ab12  from session 95fcd1b9\n  Yes, it is ready.\n".into();
    }
    let asked = Coordinated::of(chat::coordination::recognize(&item, Provider::Claude));
    let step = asked.step();
    let Kind::Message(message) = &step.reading.kind else {
        panic!("a message");
    };
    let (status, output) = reported(&item, step);
    let trailing = message_state(&step.reading, message, status, output).trailing(None);
    assert_eq!(trailing.detail.as_deref(), Some("answered"));
    assert_eq!(trailing.mark, Some(disclosure::Mark::Finished));

    let delivered = received(Arrival::Prompted).trailing(None);
    assert_eq!(
        (delivered.detail, delivered.mark),
        (None, Some(disclosure::Mark::Finished))
    );
}

/// A prompt an agent took was sent, whatever the command that waited for its
/// answer ended with: "Not sent" has it sent, and paid for, again.
#[test]
fn a_waited_prompt_whose_wait_fails_still_reads_as_sent() {
    let failed = |id: &str, command: &str, said: &str| {
        let mut item = running_command(id, command);
        if let ItemContent::Command {
            status,
            exit_code,
            output,
            ..
        } = &mut item.content
        {
            *status = ToolStatus::Failed;
            *exit_code = Some(4);
            *output = said.into();
        }
        item
    };
    let read =
        |item: &chat::Item| Coordinated::of(chat::coordination::recognize(item, Provider::Claude));
    let prompt = "cagents agent send 1a2b3c4d --wait 'Fix the build'";
    let id = "1a2b3c4d-0000-4000-8000-000000000001";
    let lost = format!(
        "cagents: The background service closed the connection{}{id} run {id} with idempotency key \"k\"; recover with cagents agent wait {id}",
        crate::control::transcript_output::WORK_ACCEPTED
    );
    let run = "agent 1a2b3c4d (codex) run 5e6f7a8b";
    for (output, text, tone) in [
        (
            format!("{run} Failed\n\nThe build is broken."),
            "Failed",
            Tone::Error,
        ),
        (
            format!("{run} Running (wait timed out)"),
            "No answer yet",
            Tone::Plain,
        ),
        (
            format!(
                "{run} Running\n\nMessages arrived while waiting:\n\nab12  from the user\n  hi"
            ),
            "No answer yet",
            Tone::Plain,
        ),
        (
            format!("{run} Waiting"),
            "Waiting for an answer",
            Tone::Plain,
        ),
        (lost.clone(), "No answer yet", Tone::Plain),
        (
            format!(
                "cagents: The background service didn't answer, so {}. Check with its recipient before you send it again. (an older background service took over)",
                crate::control::transcript_output::MAY_HAVE_BEEN_SENT
            ),
            "Not confirmed",
            Tone::Warning,
        ),
        (
            "cagents: No such agent 1a2b3c4d".to_owned(),
            "Not sent",
            Tone::Error,
        ),
    ] {
        let item = failed("waited", prompt, &output);
        let coordinated = read(&item);
        let step = coordinated.step();
        let Kind::Message(message) = &step.reading.kind else {
            panic!("a message");
        };
        let (status, printed) = reported(&item, step);
        assert_eq!(status, ToolStatus::Failed);
        let state = message_state(&step.reading, message, status, printed);
        assert_eq!((state.text.as_ref(), state.tone), (text, tone), "{output}");
        // With the service gone, nothing tells whether the turn goes on.
        let goes_on = state
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("goes on"));
        assert_eq!(goes_on, output.contains(" Running"), "{output}");
    }

    // Folded with others, a run that failed is not a message that didn't go.
    let items = [
        failed("failed", prompt, &format!("{run} Failed\n\nNo.")),
        failed("late", prompt, &format!("{run} Running (wait timed out)")),
        failed("refused", prompt, "cagents: No such agent 1a2b3c4d"),
    ];
    let sent: Vec<Coordinated> = items.iter().map(read).collect();
    let group = MessageRun::of(
        items
            .iter()
            .zip(&sent)
            .map(|(item, coordinated)| (item, coordinated.step())),
        &|_| None,
    )
    .expect("messages");
    assert!(group.count.starts_with("2 of 3"), "{}", group.count);
    assert_eq!(group.state.text, "1 failed · 1 no answer yet");
    assert_eq!(group.status, Some(disclosure::Status::PartlyFailed));

    // An agent started and waited for is at work once the wait gives up.
    let (runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    for output in [format!("{run} Running (wait timed out)"), lost] {
        let item = failed(
            "spawned",
            "cagents agent spawn --wait 'Fix the build'",
            &output,
        );
        let coordinated = read(&item);
        let step = coordinated.step();
        let Kind::Spawn(spawn) = &step.reading.kind else {
            panic!("a launch");
        };
        let (status, printed) = reported(&item, step);
        let row = runtime.spawn_row(step, spawn, status, printed);
        assert_eq!(
            (row.verb.as_ref(), row.state.text.as_ref()),
            ("Started", "No answer yet"),
            "{output}"
        );
    }
}

/// #8210: a folded group of messages counts how the messages that went
/// stand, in whole counts that fit a row's state, the verb counting the
/// one not sent and the leading glyph marking it; its accessible name
/// still counts every one.
#[test]
fn a_message_groups_state_counts_what_its_verb_does_not_and_fits_its_row() {
    let queued = r#"{"success":true,"message":"Message queued for delivery to a1892b93e88999a7d at its next tool round."}"#;
    let items: Vec<chat::Item> = [
        ("a1892b93e88999a7d", queued),
        ("a1892b93e88999a7d", queued),
        (
            "release-notes",
            r#"{"success":false,"message":"No agent named 'release-notes' is reachable."}"#,
        ),
        (
            "a77f00d1e2b3c4d5a",
            r#"{"success":true,"message":"Resuming agent a77f00d","resumedAgentId":"a77f00d1e2b3c4d5a"}"#,
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (to, output))| chat::Item {
        id: format!("toolu_send_{index}"),
        role: chat::Role::Assistant,
        content: ItemContent::Tool {
            name: "SendMessage".into(),
            input: serde_json::json!({"to": to, "message": "The repo moved."}).to_string(),
            output: output.into(),
            status: ToolStatus::Succeeded,
        },
        started_at: None,
        at: None,
    })
    .collect();
    let sent: Vec<Coordinated> = items
        .iter()
        .map(|item| Coordinated::of(chat::coordination::recognize(item, Provider::Claude)))
        .collect();
    let run = MessageRun::of(
        items
            .iter()
            .zip(&sent)
            .map(|(item, coordinated)| (item, coordinated.step())),
        &|_| None,
    )
    .expect("messages");
    assert_eq!((run.verb, run.count.as_str()), ("Sent", "3 of 4 messages"));
    assert_eq!(run.state.text, "2 queued · 1 resumed");
    assert_eq!(run.status, Some(disclosure::Status::PartlyFailed));
    assert_eq!(
        run.state.trailing(None).mark,
        Some(disclosure::Mark::Pending)
    );
    assert!(run.line().ends_with("· 1 not sent · 2 queued · 1 resumed"));
    // However many ways they stand, the row's state is whole counts
    // that fit it, the rest in the tooltip.
    let many = rollup(vec![
        RowStatus::warning("Not confirmed"),
        RowStatus::plain("Queued", disclosure::Mark::Pending),
        RowStatus::plain("In inbox", disclosure::Mark::Pending),
        RowStatus::plain("Handed over", disclosure::Mark::Pending),
        RowStatus::plain("Delivered", disclosure::Mark::Finished).quiet(),
    ]);
    assert!(many.text.chars().count() <= disclosure::STATUS_CHARS);
    assert_eq!(many.text, "1 not confirmed · 1 queued");
    assert_eq!(many.trailing(None).mark, Some(disclosure::Mark::Attention));
    // What isn't over comes before what is, so it is not what is cut.
    let waited = rollup(vec![
        RowStatus::plain("Answered", disclosure::Mark::Finished),
        no_answer_yet("Its work goes on."),
    ]);
    assert_eq!(waited.text, "1 no answer yet · 1 answered");
    assert_eq!(waited.trailing(None).mark, Some(disclosure::Mark::Pending));
}

/// A folded group's messages share their words, so its Copy takes them once,
/// also where its first command sent several of them.
#[test]
fn copying_a_group_of_messages_takes_their_words_once() {
    let send = |id, line| {
        let mut item = running_command(id, line);
        if let ItemContent::Command { status, .. } = &mut item.content {
            *status = ToolStatus::Succeeded;
        }
        item
    };
    let (runtime, _handle) = super::super::view::prepared_runtime_for_test(&[
        send(
            "both",
            "cagents send bf9d5bc6 'Built' && cagents send 85652355 'Built'",
        ),
        send("third", "cagents send 0badc0de 'Built'"),
    ]);
    for item in &runtime.snapshot.items {
        let first = runtime.row_target(item);
        let command = RunCommand {
            target: runtime.target,
            key: "run",
            first: &first,
            copy: true,
        };
        let Message::ChatUi(Action::Copy(_, row, part)) = widget::menu::Action::message(&command)
        else {
            panic!("a copy");
        };
        assert_eq!(
            runtime.inline_copy_text(&row, part).as_deref(),
            Some("Built")
        );
    }
}

/// A message that went says so, though the command that sent it was then
/// stopped at something else.
#[test]
fn a_message_that_went_is_not_said_to_be_unsent() {
    let mut item = running_command("sent", "cagents send bf9d5bc6 'Built' && sleep 300");
    if let ItemContent::Command { status, output, .. } = &mut item.content {
        *status = ToolStatus::Failed;
        *output =
            "Sent 24aaf6b8 to session bf9d5bc6; it arrives as soon as that conversation is idle\n"
                .into();
    }
    let coordinated = Coordinated::of(chat::coordination::recognize(&item, Provider::Claude));
    let step = coordinated.step();
    let (status, output) = reported(&item, step);
    let Kind::Message(message) = &step.reading.kind else {
        panic!("a message");
    };
    let stands = message_state(&step.reading, message, status, output);
    assert_eq!(
        (stands.text.as_ref(), stands.detail.as_deref()),
        ("Queued", Some("Arrives when they are idle"))
    );
}

/// A prompt whose sender waits for its run went, however the wait ended.
#[test]
fn a_prompt_that_waited_says_how_its_run_stood() {
    let running = "agent 1a2b3c4d (codex) run 5e6f7a8b Running (wait timed out)\n";
    let failed = "agent 1a2b3c4d (codex) run 5e6f7a8b Failed\n";
    for (ended, printed, says) in [
        (
            ToolStatus::Stopped,
            "Accepted agent 1a2b3c4d run 5e6f7a8b\n",
            RowStatus::plain("Stopped waiting", disclosure::Mark::Stopped),
        ),
        (
            ToolStatus::Failed,
            running,
            no_answer_yet("The wait ended before the agent answered; its work goes on."),
        ),
        (
            ToolStatus::Failed,
            failed,
            RowStatus::error(state_phrase(State::Failed)).quiet(),
        ),
    ] {
        let mut item = running_command("sent", "cagents agent send 1a2b3c4d --wait Continue");
        if let ItemContent::Command { status, output, .. } = &mut item.content {
            *status = ended;
            *output = printed.into();
        }
        let coordinated = Coordinated::of(chat::coordination::recognize(&item, Provider::Claude));
        let step = coordinated.step();
        let (status, output) = reported(&item, step);
        let Kind::Message(message) = &step.reading.kind else {
            panic!("a message");
        };
        assert_eq!(status, ended, "{printed}");
        assert_eq!(
            message_state(&step.reading, message, status, output),
            says,
            "{printed}"
        );
    }
}

/// Prompts whose runs failed were sent: their folded row says so, beside how
/// the runs went, and each still opens the agent it went to.
#[test]
fn prompts_whose_runs_failed_fold_as_sent_and_open_their_agents() {
    let prompt = |id: &str, agent: &str, ended, state: &str| {
        let mut item = running_command(id, &format!("cagents agent send {agent} --wait Continue"));
        if let ItemContent::Command { status, output, .. } = &mut item.content {
            *status = ended;
            *output = format!("agent {agent} (codex) run 5e6f7a8b {state}\n");
        }
        item
    };
    let failed = |id, agent| prompt(id, agent, ToolStatus::Failed, "Failed");
    let finished = prompt("done", "9c8d7e6f", ToolStatus::Succeeded, "Succeeded");
    for (items, state, status) in [
        (
            [failed("one", "1a2b3c4d"), failed("two", "5e6f7a8b")],
            "Failed",
            Some(ToolStatus::Failed.into()),
        ),
        (
            [failed("one", "1a2b3c4d"), finished],
            "1 failed · 1 finished",
            Some(disclosure::Status::PartlyFailed),
        ),
    ] {
        let sent: Vec<Coordinated> = items
            .iter()
            .map(|item| Coordinated::of(chat::coordination::recognize(item, Provider::Claude)))
            .collect();
        let run = MessageRun::of(
            items
                .iter()
                .zip(&sent)
                .map(|(item, coordinated)| (item, coordinated.step())),
            &|_| None,
        )
        .expect("messages");
        assert_eq!((run.verb, run.count.as_str()), ("Messaged", "2 agents"));
        assert_eq!(run.state.text, state);
        assert_eq!(run.status, status);

        let (runtime, _handle) = super::super::view::prepared_runtime_for_test(&items);
        let step = sent[0].step();
        let (status, output) = reported(&items[0], step);
        let Kind::Message(message) = &step.reading.kind else {
            panic!("a message");
        };
        assert!(matches!(
            runtime.message_row(step, message, status, output).open,
            Some(Opens::Session(session)) if session == "1a2b3c4d"
        ));
    }
}

/// Claude addresses an agent by the agent ID it gave it, never by the
/// call that started it: the card names the agent as its tab does, and
/// one the conversation does not list without showing its ID.
/// A command that ran several `cagents` invocations reads as each of
/// them in order: a row each, its own status from its own lines of the
/// output, its own words to copy, and one line that tells them all.
#[test]
fn a_command_of_several_invocations_draws_each_in_order() {
    let (runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let command = "cagents send bf9d5bc6 - <<'EOF'\nHeads-up: **build** fixed\nEOF\n\
                       cagents send 85652355 - <<'EOF'\nThought: rank by recency\nEOF\n\
                       cagents send 0badc0de - <<'EOF'\nNever sent\nEOF";
    let item = |status: ToolStatus, output: &str| {
        let mut item = running_command("multi", command);
        if let ItemContent::Command {
            status: kept,
            output: printed,
            ..
        } = &mut item.content
        {
            *kept = status;
            *printed = output.to_owned();
        }
        item
    };
    let first = "Sent 24aaf6b8 to session bf9d5bc6 \"Fix the build\"; it arrives as soon as that conversation is idle\n";
    let refused = "cagents: no session 85652355\n";
    let failed = item(ToolStatus::Failed, &format!("{first}{refused}"));
    let coordinated = Coordinated::of(chat::coordination::recognize(&failed, Provider::Claude));
    let steps = coordinated.steps();
    assert_eq!(steps.len(), 3);
    assert!(coordinated.is_card() && coordinated.is_message());
    assert_eq!(coordinated.rows(), 3);
    // Each step reads its own lines and stands as they say.
    let stood: Vec<(RowStatus, &str)> = steps
        .iter()
        .map(|step| {
            let (status, output) = reported(&failed, step);
            let Kind::Message(message) = &step.reading.kind else {
                panic!("a message");
            };
            (
                message_state(&step.reading, message, status, output),
                output,
            )
        })
        .collect();
    assert_eq!(stood[0].1, first);
    assert_eq!(stood[0].0.text, "Queued");
    assert_eq!(stood[1].1, refused);
    assert_eq!(
        (stood[1].0.text.as_ref(), stood[1].0.detail.as_deref()),
        ("Not sent", Some("no session 85652355"))
    );
    // The refused session's row opens why rather than a session that
    // may not exist; the sent one's opens its session.
    let opens = |place: usize| {
        let (status, output) = reported(&failed, &steps[place]);
        let Kind::Message(message) = &steps[place].reading.kind else {
            panic!("a message");
        };
        runtime
            .message_row(&steps[place], message, status, output)
            .open
            .is_some()
    };
    assert_eq!((opens(0), opens(1)), (true, false));
    // The send the command never reached was not refused: it did not run.
    let (status, output) = reported(&failed, &steps[2]);
    let not_run = unreached(&steps[2], status, output, false).expect("not reached");
    assert_eq!(
        (
            not_run.text.as_ref(),
            not_run.tone,
            not_run.detail.as_deref()
        ),
        ("Not run", Tone::Plain, Some(NOT_REACHED)),
    );
    assert!(unreached(&steps[1], ToolStatus::Failed, refused, false).is_none());
    // How the item stands is the step that needs the reader first.
    assert_eq!(coordinated.status(ToolStatus::Failed), ToolStatus::Failed);
    // Each row copies its own words; the card's copy is all of them.
    assert_eq!(
        (0..3)
            .map(|place| coordinated.copy_step_text(place))
            .collect::<Vec<_>>(),
        [
            Some("Heads-up: **build** fixed\n".to_owned()),
            Some("Thought: rank by recency\n".to_owned()),
            Some("Never sent\n".to_owned()),
        ]
    );
    assert_eq!(
        coordinated.copy_text().as_deref(),
        Some("Heads-up: **build** fixed\n\n\nThought: rank by recency\n\n\nNever sent\n")
    );
    // Their folds are kept apart.
    assert_eq!(
        steps
            .iter()
            .map(|step| step.part("body"))
            .collect::<Vec<_>>(),
        ["0/body", "1/body", "2/body"]
    );
    assert_eq!(
        coordinated.summary(),
        "Message to Fix the build, then message to session 85652355, then message to session 0badc0de"
    );
    // The run counts only the message that went; the verb counts the
    // one refused, and the leading glyph marks it.
    let run =
        MessageRun::of(steps.iter().map(|step| (&failed, step)), &|_| None).expect("messages");
    assert_eq!((run.verb, run.count.as_str()), ("Sent", "1 of 3 messages"));
    assert_eq!(run.state.text, "1 queued · 1 not run");
    assert_eq!(run.status, Some(disclosure::Status::PartlyFailed));
    // A row each, in order, as one card.
    let sent = item(ToolStatus::Running, first);
    let coordinated = Coordinated::of(chat::coordination::recognize(&sent, Provider::Claude));
    let mut behind = false;
    let rows: Vec<String> = coordinated
        .steps()
        .iter()
        .map(|step| {
            let (status, output) = reported(&sent, step);
            let Kind::Message(message) = &step.reading.kind else {
                panic!("a message");
            };
            let row = runtime.message_row(step, message, status, output);
            let state = unreached(step, status, output, behind).unwrap_or(row.state);
            behind |= status == ToolStatus::Running;
            format!(
                "{} {} · {} · {:?}",
                row.verb, row.label, state.text, row.place
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            "Message to Fix the build · Queued · Some(0)",
            "Message to session 85652355 · Sending · Some(1)",
            "Message to session 0badc0de · Pending · Some(2)",
        ],
        "while it runs, the next send is going and those after it wait"
    );
    // A send whose output went elsewhere shows nothing either way, so
    // it is not confirmed, rather than delivered or never run.
    let mut quiet = running_command(
        "quiet",
        "cagents send a1b2c3d4 hi >/dev/null 2>&1; cagents send 85652355 hi",
    );
    if let ItemContent::Command { status, output, .. } = &mut quiet.content {
        *status = ToolStatus::Succeeded;
        *output = first.replace("bf9d5bc6", "85652355");
    }
    let coordinated = Coordinated::of(chat::coordination::recognize(&quiet, Provider::Claude));
    let (status, output) = reported(&quiet, &coordinated.steps()[0]);
    let hidden = unreached(&coordinated.steps()[0], status, output, false).expect("hidden");
    assert_eq!(
        (hidden.text.as_ref(), hidden.tone, hidden.detail.as_deref()),
        ("Not confirmed", Tone::Warning, Some(HIDDEN))
    );
    let (status, output) = reported(&quiet, &coordinated.steps()[1]);
    assert!(unreached(&coordinated.steps()[1], status, output, false).is_none());
    // The same message said again is counted.
    let twice = running_command(
        "twice",
        "for s in a b; do cagents send main \"Rebased\"; done",
    );
    let twice = Coordinated::of(chat::coordination::recognize(&twice, Provider::Claude));
    assert_eq!(twice.summary(), "Message to main twice");
}

#[test]
fn a_message_names_its_recipient_as_the_agent_tab_does() {
    let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    std::sync::Arc::make_mut(&mut runtime.snapshot).subagents = vec![chat::Subagent {
        id: "toolu_relocate".into(),
        kind: "general-purpose".into(),
        description: "Relocate the repo".into(),
        status: ToolStatus::Running,
        model: None,
        waiting: false,
        detail: String::new(),
        background: true,
        items: Vec::new(),
    }];
    // As the daemon says the provider addresses it.
    runtime.agent_addresses =
        std::sync::Arc::new([("a1892b93e88999a7d".into(), "toolu_relocate".into())].into());
    let listed = |id: &str| runtime.listed_agent_name(id);
    let send = |to: &str, output: &str| {
        claude_step(
            "SendMessage",
            serde_json::json!({"to": to, "message": "The repo moved", "summary": "repo moved"}),
            output,
        )
    };
    let line = |coordinated: &Coordinated| {
        let (verb, label) = coordinated.line(&listed);
        format!("{verb} {label}")
    };
    let matched = send("a1892b93e88999a7d", "");
    assert_eq!(line(&matched), "Message to general-purpose");
    assert_eq!(
        runtime
            .listed_subagents(matched.step())
            .map(|agent| agent.id.as_str())
            .collect::<Vec<_>>(),
        ["toolu_relocate"],
        "the card links the transcript of the agent it reached"
    );
    // An agent from an earlier transcript, or one this conversation does
    // not list, is not named by its ID.
    let unmatched = send("a77f00d1e2b3c4d5a", "");
    assert_eq!(line(&unmatched), "Message to an agent");
    assert_eq!(runtime.listed_subagents(unmatched.step()).count(), 0);
    // A name is the agent's own word for it, until the result pins it.
    assert_eq!(line(&send("release-notes", "")), "Message to release-notes");
    let pinned = send(
        "relocate",
        r#"{"success":true,"message":"Message queued for delivery to relocate at its next tool round.","pin":{"id":"a1892b93e88999a7d","name":"relocate"}}"#,
    );
    assert_eq!(line(&pinned), "Message to general-purpose");
    assert_eq!(line(&send("*", "")), "Message to every teammate");
    assert_eq!(
        line(&send("uds:/run/user/1000/cc-socks/1.sock", "")),
        "Message to another chat"
    );
    // A background agent's task is its agent ID; a shell's says nothing.
    let stop = |task: &str| {
        line(&claude_step(
            "TaskStop",
            serde_json::json!({"task_id": task}),
            "",
        ))
    };
    assert_eq!(stop("a1892b93e88999a7d"), "Stopped general-purpose");
    assert_eq!(stop("bq3x9k2f1"), "Stopped a background task");
}

#[test]
fn agents_a_step_cannot_name_are_counted() {
    let listed = |id: &str| (id == "thread-a").then(|| "reviewer".to_owned());
    let agents = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
    let phrase = |ids: &[&str]| agents_phrase(&agents(ids), &listed);
    assert_eq!(phrase(&["thread-a"]), "reviewer");
    assert_eq!(
        phrase(&["thread-a", "019a4c2e-7f10-7c3e-9b1d-2f5e8a6c4d01"]),
        "reviewer and another agent"
    );
    assert_eq!(
        phrase(&["019a4c2e-7f10", "019a4c2e-7f11", "thread-a"]),
        "reviewer and 2 other agents"
    );
    assert_eq!(phrase(&["019a4c2e-7f10", "019a4c2e-7f11"]), "2 agents");
    // A `cagents` agent the conversation does not list is known only by
    // its ID, an address rather than a name, so it is counted too.
    assert_eq!(phrase(&["95fcd1b9e0aa"]), "an agent");
}

#[test]
fn a_message_taken_as_a_run_reads_as_queued_or_delivered_and_an_unknown_end_is_unconfirmed() {
    let word = |arrival| {
        let status = received(arrival);
        (status.text.into_owned(), status.tone == Tone::Warning)
    };
    for waiting in [Arrival::Queued, Arrival::Behind, Arrival::NoSlot] {
        assert_eq!(word(waiting), ("Queued".to_owned(), false));
    }
    for given in [Arrival::Started, Arrival::Ended, Arrival::Read] {
        assert_eq!(word(given), ("Delivered".to_owned(), false));
    }
    assert_eq!(word(Arrival::Unknown), ("Not confirmed".to_owned(), true));
    assert_eq!(
        received(Arrival::Unknown).detail.as_deref(),
        Some(arrival(Arrival::Unknown))
    );
}

#[test]
fn a_message_a_conversation_already_received_reads_as_delivered_with_how() {
    for given in [Arrival::Steered, Arrival::Prompted] {
        let status = received(given);
        assert_eq!(status.text, "Delivered");
        assert_eq!(status.detail.as_deref(), Some(arrival(given)));
    }
    assert_eq!(received(Arrival::WhenIdle).text, "Queued");
}

#[test]
fn a_message_left_in_a_terminal_sessions_inbox_does_not_read_as_delivered() {
    let status = received(Arrival::Inbox);
    assert_eq!(status.text, "In inbox");
    assert_eq!(status.mark, Some(disclosure::Mark::Pending));
    assert_eq!(status.detail.as_deref(), Some(arrival(Arrival::Inbox)));
}

#[test]
fn a_message_a_terminal_agents_hook_takes_reads_as_queued() {
    for hooked in [Arrival::Hooked, Arrival::HookedWhenWorking] {
        let status = received(hooked);
        assert_eq!(status.text, "Queued");
        assert_eq!(status.mark, Some(disclosure::Mark::Pending));
        assert_eq!(status.detail.as_deref(), Some(arrival(hooked)));
    }
}

#[test]
fn a_rows_text_reads_as_the_message_without_its_markdown() {
    let message = "The checkout moved, so **a few things** need to follow it:\n\n\
            1. The repository is now at `/srv/repos/t3code`.\n\
            2. Re-run `pnpm install` [there](https://example.com).\n\n\
            - keep `.env.local`\n\n\
            ```sh\ncd /srv/repos/t3code\n```\n\nThen report back.";
    assert_eq!(
        plain(message),
        "The checkout moved, so a few things need to follow it:\n\n\
             1. The repository is now at /srv/repos/t3code.\n\
             2. Re-run pnpm install there.\n\n\
             • keep .env.local\n\n\
             cd /srv/repos/t3code\n\n\
             Then report back."
    );
    assert_eq!(
        one_line_of(&plain(message)),
        "The checkout moved, so a few things need to follow it: 1. The repository is \
             now at /srv/repos/t3code. 2. Re-run pnpm install there. • keep .env.local cd \
             /srv/repos/t3code Then report back."
    );
    // Only what a tooltip can show is read.
    assert!(plain(&"word ".repeat(10_000)).len() <= 4 * TIP_CHARS);
    // A span that goes on past what is read shows no marker (#8816).
    let read = plain(&format!("Run `{}` now", "cargo test ".repeat(300)));
    assert!(read.starts_with("Run cargo test"), "{read}");
    assert!(!read.contains('`'), "{read}");
}

#[test]
fn launches_describe_only_what_was_reported() {
    let mut spawn = Spawn::default();
    let mut reading = Coordination {
        kind: Kind::Spawn(spawn.clone()),
        outcome: Default::default(),
        subagents: Vec::new(),
        cli: false,
        sequence: None,
    };
    assert_eq!(spawn_details(&reading, &spawn, &runs_on(&spawn, None)), "");
    assert_eq!(
        spawn_details(
            &reading,
            &spawn,
            &runs_on(&spawn, Some("gpt-child-reported"))
        ),
        "gpt-child-reported"
    );
    spawn.agents.push(crate::chat::coordination::Delegate {
        name: String::new(),
        kind: "general-purpose".into(),
        description: "Relocate the repo".into(),
        prompt: Text::Inline("Move it".into()),
    });
    assert_eq!(
        spawn_details(&reading, &spawn, &runs_on(&spawn, None)),
        "general-purpose"
    );
    spawn.agents.clear();
    reading.cli = true;
    assert_eq!(
        spawn_details(&reading, &spawn, &runs_on(&spawn, None)),
        "cagents agent"
    );
    spawn.provider = "codex".into();
    spawn.model = "gpt-reported".into();
    spawn.effort = "low".into();
    let channel = crate::model::ChannelId::new();
    spawn.channel = Some(channel);
    assert_eq!(
        spawn_details(&reading, &spawn, &runs_on(&spawn, None)),
        "cagents agent · Codex · gpt-reported · Low effort",
        "a channel's ID is no name to show"
    );
    spawn.placement = Some(crate::agent_execution::Placement::Worktree {
        repository: "/repo".into(),
        path: "/repo/tree".into(),
    });
    spawn.directory = "/repo".into();
    assert_eq!(
        spawn_details(&reading, &spawn, &runs_on(&spawn, None)),
        "cagents agent · Codex · gpt-reported · Low effort · Worktree view /repo/tree · in /repo"
    );
}

#[test]
fn runs_on_uses_human_provider_model_and_effort_names() {
    let mut catalogs_map = BTreeMap::new();
    catalogs_map.insert(
        Provider::Antigravity,
        vec![chat::Model {
            id: "gemini-4-neon".into(),
            label: "Gemini 4 Neon".into(),
            reasoning: vec!["low".into(), "high".into(), "xhigh".into()],
        }],
    );
    let catalogs = view::ModelCatalogs::new(1, catalogs_map);

    let spawn = Spawn {
        provider: "agy".into(),
        model: "gemini-4-neon-xhigh".into(),
        effort: String::new(),
        ..Spawn::default()
    };
    assert_eq!(
        runs_on_with(&spawn, None, &catalogs, &[], None),
        ["Antigravity", "Gemini 4 Neon", "Extra high effort"]
    );

    // An explicit effort matching the split suffix is not repeated twice.
    let with_explicit_effort = Spawn {
        effort: "xhigh".into(),
        ..spawn
    };
    assert_eq!(
        runs_on_with(&with_explicit_effort, None, &catalogs, &[], None),
        ["Antigravity", "Gemini 4 Neon", "Extra high effort"]
    );

    let omp = Spawn {
        provider: "omp".into(),
        model: "custom-model".into(),
        effort: "medium".into(),
        ..Spawn::default()
    };
    assert_eq!(
        runs_on_with(&omp, None, &catalogs, &[], None),
        ["Oh My Pi", "custom-model", "Medium effort"]
    );

    // An unrecognized explicit provider must not fall back to the parent
    // provider's catalog.
    let unknown_provider = Spawn {
        provider: "custom-cli".into(),
        model: "gemini-4-neon-xhigh".into(),
        effort: String::new(),
        ..Spawn::default()
    };
    assert_eq!(
        runs_on_with(
            &unknown_provider,
            None,
            &catalogs,
            &[],
            Some(Provider::Antigravity),
        ),
        ["custom-cli", "gemini-4-neon-xhigh"]
    );
}

#[test]
fn a_rows_tooltip_names_a_cut_agent_whole_and_where_several_agents_open() {
    let row = |label: &str, shown: &str, open: Option<Opens>, state: RowStatus| Row {
        place: None,
        glyph: Icon::Send,
        verb: "Message to".into(),
        label: label.to_owned(),
        shown: shown.to_owned(),
        tag: String::new(),
        preview: "The repo is now at /srv".to_owned(),
        quoted: true,
        agent_type: None,
        full: "The repo is now at /srv/repos/t3code.".to_owned(),
        runs_on: String::new(),
        state,
        elapsed: None,
        open,
        several: false,
        copy: "Copy message",
    };
    let long = "Relocate the t3code checkout and every worktree";
    let shown = Runtime::short_description(long, 24);
    let opens = row(
        long,
        &shown,
        Some(Opens::Session("95fcd1b9".into())),
        RowStatus::plain("Queued", disclosure::Mark::Pending),
    );
    let (tip, name) = opens.described();
    let tip = tip.plain();
    assert_eq!(
        tip,
        format!("Message to {long}\nThe repo is now at /srv/repos/t3code.")
    );
    assert_eq!(
        name,
        format!("Message to {long} · Queued · The repo is now at /srv")
    );
    // A short name is named whole too: the row may still fade it where
    // the pane runs short.
    let (tip, _) = row(
        "reviewer",
        "reviewer",
        opens.open.clone(),
        RowStatus::plain("Queued", disclosure::Mark::Pending),
    )
    .described();
    let tip = tip.plain();
    assert_eq!(
        tip,
        "Message to reviewer\nThe repo is now at /srv/repos/t3code."
    );

    // A row with no agent to open gives the outcome's reason.
    let refused = || RowStatus {
        detail: Some("No agent named 'release-notes' is reachable.".into()),
        ..RowStatus::error("Not sent")
    };
    let (tip, name) = row("release-notes", "release-notes", None, refused()).described();
    let tip = tip.plain();
    assert_eq!(
        tip,
        "Message to release-notes\n\
             Not sent: No agent named 'release-notes' is reachable.\n\
             The repo is now at /srv/repos/t3code."
    );
    assert_eq!(
        name,
        "Message to release-notes · Not sent · No agent named 'release-notes' is \
             reachable. · The repo is now at /srv"
    );
    // One that reached several agents does not claim there is none.
    let several = Row {
        several: true,
        ..row(
            "Docs, Tests",
            "Docs, Tests",
            None,
            RowStatus::plain("Delivered", disclosure::Mark::Finished),
        )
    };
    assert!(several.described().0.plain().contains(OPENS_SEVERAL));
}

/// Two agents given one task keep the number that tells them apart; a
/// session a row messaged keeps the ID that tells it apart, however long its
/// title.
#[test]
fn a_rows_name_keeps_what_tells_its_agent_apart() {
    let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let task = "Investigate the flaky test in the parser module";
    let agent = |id: &str| chat::Subagent {
        id: id.into(),
        kind: task.into(),
        description: task.into(),
        status: ToolStatus::Running,
        model: None,
        waiting: false,
        detail: String::new(),
        background: true,
        items: Vec::new(),
    };
    std::sync::Arc::make_mut(&mut runtime.snapshot).subagents =
        vec![agent("toolu_first"), agent("toolu_second")];
    let second = &runtime.snapshot.subagents[1];
    // The number stays apart from the name, whole where the name fades.
    assert_eq!(
        runtime.row_agent_name(second),
        (task.to_owned(), " 2".to_owned())
    );

    let titled = Recipient {
        name: "A session whose title runs on well past a row".into(),
        session: Some("95fcd1b9e3a4".into()),
        live: true,
    };
    // The row shows a session's title alone, and a session with none by
    // its short ID, which tells it apart.
    // The title is drawn whole, for the row to fade where it runs short.
    let shown = titled.shown();
    assert!(!shown.contains("95fcd1b9"), "{shown}");
    assert_eq!(shown, titled.name);
    let untitled = Recipient {
        name: String::new(),
        ..titled
    };
    assert_eq!(untitled.shown(), "session 95fcd1b9");
    // A phrase the row draws whole.
    let report = Recipient {
        name: "the chat that started it".into(),
        session: None,
        live: false,
    };
    assert_eq!(report.shown(), report.name);
}

/// A launch that gave its result has an agent that finished, not one still
/// starting.
#[test]
fn a_launch_that_gave_its_result_reads_as_finished() {
    let (runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let input = r#"{"description":"Review the change","prompt":"Review it."}"#;
    let item = tool(
        "Agent",
        input,
        "The change is sound.",
        ToolStatus::Succeeded,
    );
    let reading = chat::coordination::recognize(&item, Provider::Claude);
    assert_eq!(
        only_row(&runtime, &item, reading).state,
        RowStatus::plain("Finished", disclosure::Mark::Finished).quiet()
    );
}

/// A failed Codex launch gives what Codex said of its agent as the reason,
/// never the record of the agent's state.
#[test]
fn a_failed_codex_launch_gives_its_reason_and_not_its_record() {
    let (runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let quota = "Model quota exceeded";
    let output = format!(r#"{{"thread-a":{{"status":"errored","message":"{quota}"}}}}"#);
    let item = tool("spawnAgent", "", &output, ToolStatus::Failed);
    let reading = chat::coordination::recognize(&item, Provider::Codex);
    let (tip, accessible) = only_row(&runtime, &item, reading).described();
    let tip = tip.plain();
    assert!(tip.contains(quota), "{tip}");
    assert!(
        !tip.contains("thread-a") && !accessible.contains("thread-a"),
        "{tip} / {accessible}"
    );
}

/// An agent Codex couldn't start, and gave no reason for, says so where its
/// row opens, rather than opening on nothing; what it would have run on is
/// not said of an agent that never ran. One whose thread Codex's record names
/// was made, so it failed, and opens.
#[test]
fn a_launch_that_failed_without_a_reason_says_so() {
    let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    runtime.session.launch.provider = Provider::Codex;
    Arc::make_mut(&mut runtime.snapshot).subagents = vec![super::super::tests::subagent(
        "thread-a",
        ToolStatus::Failed,
        Vec::new(),
    )];
    for (output, started) in [
        (
            r#"{"thread-a":{"status":"errored","model":"gpt-5.5"}}"#,
            true,
        ),
        ("{}", false),
    ] {
        let item = tool("spawnAgent", "", output, ToolStatus::Failed);
        let mut reading = chat::coordination::recognize(&item, Provider::Codex);
        for step in &mut reading {
            if let Kind::Spawn(spawn) = &mut step.kind {
                spawn.model = "gpt-5.5".into();
            }
        }
        let row = only_row(&runtime, &item, reading);
        assert_eq!(row.open.is_some(), started, "{output}");
        if started {
            assert_eq!(row.verb, "Started");
            assert_eq!(row.state.text, "Failed");
            continue;
        }
        assert_eq!(row.verb, "Couldn't start", "{output}");
        assert_eq!(row.state.told(), NO_REASON, "{output}");
        assert_eq!(row.runs_on, "", "{output}");
        assert!(!row.full.contains("gpt-5.5"), "{output}: {}", row.full);
    }
}

/// A launch that left its agent running says the agent finished only where
/// the conversation still tracks it: its own result tells only that it
/// started.
#[test]
fn a_background_launch_whose_agent_is_no_longer_listed_is_not_finished() {
    let (runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let input = r#"{"description":"Audit","prompt":"Audit it.","run_in_background":true}"#;
    for (provider, name, input, output) in [
        (
            Provider::Claude,
            "Agent",
            input,
            "Async agent launched successfully.",
        ),
        (
            Provider::Codex,
            "spawnAgent",
            "Audit it.",
            r#"{"thread-a":{"status":"running"}}"#,
        ),
    ] {
        let item = tool(name, input, output, ToolStatus::Succeeded);
        let row = only_row(
            &runtime,
            &item,
            chat::coordination::recognize(&item, provider),
        );
        assert_eq!(row.state.told(), "Launch accepted", "{name}");
    }
    // OMP's doesn't say whether it waited, so its result is all there is.
    let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    runtime.session.launch.provider = Provider::Omp;
    let item = tool("task", r#"{"task":"Audit it."}"#, "", ToolStatus::Succeeded);
    let reading = chat::coordination::recognize(&item, Provider::Omp);
    assert_eq!(only_row(&runtime, &item, reading).state.told(), "Finished");
}

/// The reason a refused launch gives, which its row says, is not said again
/// as a result; an agent's own answer is.
#[test]
fn a_refused_launchs_reason_is_not_also_its_result() {
    let input = r#"{"description":"Audit","prompt":"Audit it."}"#;
    let said = "Agent type 'reviewer' not found";
    for (status, told) in [
        (ToolStatus::Failed, true),
        (ToolStatus::Denied, true),
        (ToolStatus::Succeeded, false),
    ] {
        let item = tool("Agent", input, said, status);
        let coordinated = Coordinated::of(chat::coordination::recognize(&item, Provider::Claude));
        assert_eq!(
            told_as_failure(&item, &coordinated.steps()[0].reading, said),
            told,
            "{status:?}"
        );
        // What the row's one line leaves out is still shown.
        assert!(!told_as_failure(
            &item,
            &coordinated.steps()[0].reading,
            "More. And why."
        ));
    }
}

fn tool(name: &str, input: &str, output: &str, status: ToolStatus) -> chat::Item {
    chat::Item {
        id: "launch".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Tool {
            name: name.into(),
            input: input.into(),
            output: output.into(),
            status,
        },
        started_at: None,
        at: None,
    }
}

fn only_row(runtime: &Runtime, item: &chat::Item, reading: Vec<Coordination>) -> Row {
    runtime
        .step_rows(item, &Coordinated::of(reading))
        .next()
        .and_then(|(_, row)| row)
        .expect("a launch is a row")
}

/// A bot that a command changed has a row that says what about it, and opens
/// the difference on its page.
#[test]
fn a_changed_bot_is_a_row_that_opens_what_changed() {
    let (runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let id = uuid::Uuid::from_u128(3);
    let said = format!(
        "{id}\t2\tOn\nDaily review\nChanged by the agent “Tidy” just now: instructions, model\n"
    );
    let command = format!("cagents automation edit {id} --revision 1 --definition edit.json");
    let mut item = running_command("changed-bot", &command);
    if let ItemContent::Command {
        status,
        exit_code,
        output,
        ..
    } = &mut item.content
    {
        *status = ToolStatus::Succeeded;
        *exit_code = Some(0);
        *output = said;
    }
    let reading = chat::coordination::recognize(&item, Provider::Claude);
    let row = only_row(&runtime, &item, reading);
    assert_eq!(
        (row.verb.as_ref(), row.label.as_str()),
        ("Changed", "Daily review")
    );
    assert_eq!(row.preview, "instructions, model");
    assert!(matches!(row.open, Some(Opens::Bot(bot)) if bot == id));
}

/// An unnamed CLI spawn whose prompt came from a file has no inline text on
/// its tool call, so the row borrows the daemon's task label from the live
/// child listing instead of falling back to `"an agent"`.
#[test]
fn unnamed_file_prompt_cli_spawn_uses_live_child_task_label() {
    use crate::agent_execution::{
        Placement, State, Surface,
        children::{Child, ChildRun},
    };
    use crate::chat::coordination::{Delegate, Kind, Outcome, Run, Spawn, Text};
    use crate::model::{AgentId, ChannelId, RunId};

    let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
    let agent_id = AgentId::new();
    let short_id = agent_id.to_string()[..8].to_owned();
    let item = tool(
        "Bash",
        r#"{"command":"cagents agent spawn --provider claude --prompt-file brief.md"}"#,
        "",
        ToolStatus::Succeeded,
    );
    let reading = Coordination {
        kind: Kind::Spawn(Spawn {
            agents: vec![Delegate {
                name: String::new(),
                kind: String::new(),
                description: String::new(),
                prompt: Text::File("brief.md".into()),
            }],
            ..Spawn::default()
        }),
        outcome: Outcome {
            run: Some(Run {
                agent: short_id,
                ..Run::default()
            }),
            ..Outcome::default()
        },
        subagents: Vec::new(),
        cli: true,
        sequence: None,
    };

    // Before the daemon listing arrives, there is no inline prompt text.
    let before = only_row(&runtime, &item, vec![reading.clone()]);
    assert_eq!(before.label, "an agent");

    // Once the live child listing arrives, the spawn row adopts its task label.
    runtime.set_activity(Arc::new(crate::app::chat_activity::Listing {
        children: vec![Child {
            agent: agent_id,
            name: None,
            task: Some("Audit settings validation".into()),
            provider: Provider::Claude,
            model: None,
            reasoning_effort: None,
            surface: Surface::Chat,
            placement: Placement::Channel(ChannelId::new()),
            session: None,
            created_ms: 1,
            closed: false,
            run: ChildRun {
                id: RunId::new(),
                state: State::Running,
                accepted_ms: 1,
                started_ms: Some(1),
                finished_ms: None,
                report: String::new(),
                report_truncated: false,
                diagnostic: None,
                input_tokens: 0,
                output_tokens: 0,
            },
        }],
        children_truncated: false,
        automations: Vec::new(),
        automations_truncated: false,
    }));
    let after = only_row(&runtime, &item, vec![reading]);
    assert_eq!(after.label, "Audit settings validation");
}
