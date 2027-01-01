//! A long command makes way for a message the running turn is to read. The
//! frames are those of Claude Code 2.1.354.

use super::send_now_tests::queue;
use super::tests::confirm_courier_turn;
use super::*;

const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);

fn init(version: &str) -> Value {
    json!({"type":"system","subtype":"init","claude_code_version":version,
        "capabilities":["interrupt_send_now_v1"]})
}

fn on_version(version: &str) -> Claude {
    let mut adapter = Claude {
        ready: true,
        ..Default::default()
    };
    adapter.receive(init(version)).unwrap();
    confirm_courier_turn(&mut adapter);
    adapter.turn_is_user_prompt = true;
    adapter
        .receive(json!({"type":"stream_event","event":{"type":"message_stop"}}))
        .unwrap();
    adapter
}

fn call(adapter: &mut Claude, id: &str) {
    adapter
        .receive(
            json!({"type":"assistant","uuid":format!("u-{id}"),"message":{
            "id":format!("m-{id}"),"content":[{"type":"tool_use","id":id,"name":"Bash",
            "input":{"command":"./slow.sh","description":"Run it"}}]}}),
        )
        .unwrap();
}

fn reported(id: &str, background: bool) -> Value {
    json!({"type":"system","subtype":"task_started","task_id":format!("task-{id}"),
        "tool_use_id":id,"description":"Run it","is_backgrounded":background,
        "task_type":"local_bash"})
}

fn run(adapter: &mut Claude, id: &str) {
    call(adapter, id);
    adapter.receive(reported(id, false)).unwrap();
}

fn finish(adapter: &mut Claude, id: &str) -> Step {
    adapter
        .receive(
            json!({"type":"user","uuid":format!("r-{id}"),"message":{"role":"user",
            "content":[{"type":"tool_result","tool_use_id":id,"content":"done"}]},
            "tool_use_result":{"stdout":"done","stderr":"","interrupted":false}}),
        )
        .unwrap()
}

/// A turn with one command running.
fn waiting_on_command() -> Claude {
    let mut adapter = on_version("2.1.354");
    run(&mut adapter, "bash");
    adapter
}

fn courier(adapter: &mut Claude, text: &str) {
    let step = adapter
        .courier_steer(Command::Prompt {
            text: text.into(),
            attachments: vec![],
            mode: PromptMode::Steer,
        })
        .unwrap();
    adapter
        .receive(
            json!({"type":"command_lifecycle","command_uuid":step.writes[0]["uuid"],
            "state":"queued"}),
        )
        .unwrap();
}

/// The calls asked to move once `wait` has gone by.
fn moved(adapter: &mut Claude, wait: Duration) -> Vec<Value> {
    let now = Instant::now() + wait;
    let mut calls = Vec::new();
    while let Some(step) = adapter.expire_outcome(now) {
        assert!(step.events.is_empty(), "{:?}", step.events);
        calls.extend(step.writes);
        assert!(calls.len() < 5, "asked over and over");
    }
    calls
}

fn answer(adapter: &mut Claude, request: &Value, response: Value) -> Step {
    let mut answer = json!({"request_id":request["request_id"]});
    answer
        .as_object_mut()
        .unwrap()
        .extend(response.as_object().unwrap().clone());
    adapter
        .receive(json!({"type":"control_response","response":answer}))
        .unwrap()
}

/// Claude Code moved the command and gave the turn its result.
fn backgrounded(adapter: &mut Claude) -> Step {
    let step = adapter
        .receive(
            json!({"type":"system","subtype":"task_updated","task_id":"task-bash",
            "patch":{"is_backgrounded":true}}),
        )
        .unwrap();
    assert!(
        !step
            .events
            .iter()
            .any(|event| matches!(event, Event::Item(item) if item.id != "bash")),
        "its call is its only row: {:?}",
        step.events
    );
    assert!(adapter.background_tasks() > 0, "it keeps the chat open");
    adapter
        .receive(json!({"type":"user","uuid":"r","message":{"role":"user","content":[{
            "type":"tool_result","tool_use_id":"bash","content":"Command was manually backgrounded by user with ID: task-bash. Output is being written to: /tmp/task-bash.output."}]},
            "tool_use_result":{"stdout":"","stderr":"","interrupted":false,
            "backgroundTaskId":"task-bash","backgroundedByUser":true}}))
        .unwrap()
}

fn end_turn(adapter: &mut Claude) {
    adapter
        .receive(json!({"type":"result","uuid":"done","subtype":"success",
            "is_error":false,"result":"Done"}))
        .unwrap();
    assert!(!adapter.activity.is_busy());
}

/// The tasks a Stop asks Claude Code to end besides the turn.
fn stopped_tasks(step: &Step) -> Vec<&str> {
    step.writes
        .iter()
        .filter(|write| write["request"]["subtype"] == "stop_task")
        .map(|write| string(&write["request"], "task_id"))
        .collect()
}

fn row(step: &Step) -> Option<&ItemContent> {
    step.events.iter().rev().find_map(|event| match event {
        Event::Item(item) if item.id == "bash" => Some(&item.content),
        _ => None,
    })
}

#[test]
fn a_persons_message_moves_the_one_long_command_after_a_few_seconds() {
    let mut adapter = waiting_on_command();
    assert_eq!(adapter.outcome_deadline(), None, "no message waits");
    queue(&mut adapter, "And the docs?", PromptMode::Steer, false);
    assert_eq!(adapter.outcome_deadline(), None, "not yet with Claude Code");

    let mut adapter = waiting_on_command();
    queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
    assert!(moved(&mut adapter, 4 * SECOND).is_empty());
    let asked = moved(&mut adapter, 8 * SECOND);
    assert_eq!(asked.len(), 1);
    assert_eq!(
        asked[0]["request"],
        json!({"subtype":"background_tasks","tool_use_id":"bash"})
    );
    assert_eq!(adapter.outcome_deadline(), None);
}

/// A command that has long run still gets the message's own few seconds.
#[test]
fn a_message_waits_a_moment_even_for_an_old_command() {
    let mut adapter = waiting_on_command();
    queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
    let message = adapter.submissions.values_mut().next().unwrap();
    message.admitted_at = Some(Instant::now() + MINUTE);
    assert!(moved(&mut adapter, MINUTE + 4 * SECOND).is_empty());
    assert_eq!(moved(&mut adapter, MINUTE + 6 * SECOND).len(), 1);
}

#[test]
fn another_agents_message_leaves_a_command_two_minutes() {
    let mut adapter = waiting_on_command();
    courier(&mut adapter, "I rebased main");
    assert!(moved(&mut adapter, 115 * SECOND).is_empty());
    assert_eq!(moved(&mut adapter, 121 * SECOND).len(), 1);

    let mut adapter = waiting_on_command();
    courier(&mut adapter, "I rebased main");
    queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
    assert_eq!(moved(&mut adapter, 8 * SECOND).len(), 1, "the person's");
}

#[test]
fn only_a_message_for_this_turn_moves_a_command() {
    let mut adapter = waiting_on_command();
    queue(&mut adapter, "When you're done", PromptMode::Queue, false);
    assert_eq!(adapter.outcome_deadline(), None, "held for the turn's end");
    assert!(moved(&mut adapter, 60 * MINUTE).is_empty());
    assert_eq!(adapter.held.len(), 1);

    // Claude Code keeps a slash command for the turn's end.
    queue(&mut adapter, "/compact", PromptMode::Steer, true);
    assert!(moved(&mut adapter, 60 * MINUTE).is_empty());

    // One being taken back is not about to be read.
    let id = queue(&mut adapter, "Never mind", PromptMode::Steer, true);
    adapter.command(Command::RemoveQueued { id }).unwrap();
    assert!(moved(&mut adapter, 60 * MINUTE).is_empty());
}

#[test]
fn a_release_it_was_not_tried_with_is_left_alone() {
    for (version, moves) in [
        ("2.1.353", 0),
        ("2.1.354-beta", 0),
        ("2.1.354", 1),
        ("2.1.355-beta", 1),
        ("2.2.0", 1),
    ] {
        let mut adapter = on_version(version);
        run(&mut adapter, "bash");
        queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
        assert_eq!(moved(&mut adapter, MINUTE).len(), moves, "{version}");
    }
}

/// With background tasks turned off, Claude Code reports no task.
#[test]
fn a_command_not_reported_as_a_foreground_task_is_left_alone() {
    for frame in [None, Some(reported("bash", true))] {
        let mut adapter = on_version("2.1.354");
        call(&mut adapter, "bash");
        if let Some(frame) = frame {
            adapter.receive(frame).unwrap();
        }
        queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
        assert!(moved(&mut adapter, 60 * MINUTE).is_empty());
    }
}

/// Moving the first of two commands would start the second.
#[test]
fn a_command_with_another_call_in_its_step_is_left_alone() {
    let mut adapter = waiting_on_command();
    call(&mut adapter, "second");
    queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
    assert!(moved(&mut adapter, 60 * MINUTE).is_empty());

    finish(&mut adapter, "bash");
    adapter.receive(reported("second", false)).unwrap();
    let asked = moved(&mut adapter, 8 * SECOND);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["request"]["tool_use_id"], "second");
}

#[test]
fn a_subagent_or_its_command_is_left_alone() {
    let mut adapter = on_version("2.1.354");
    adapter
        .receive(json!({"type":"assistant","uuid":"a","message":{"id":"m","content":[
            {"type":"tool_use","id":"agent","name":"Agent","input":{"description":"Look","prompt":"Look"}}]}}))
        .unwrap();
    adapter
        .receive(
            json!({"type":"system","subtype":"task_started","task_id":"t","tool_use_id":"agent",
            "description":"Look","is_backgrounded":false,"task_type":"local_agent"}),
        )
        .unwrap();
    queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
    assert!(moved(&mut adapter, 60 * MINUTE).is_empty());

    adapter
        .receive(
            json!({"type":"assistant","uuid":"b","parent_tool_use_id":"agent","message":{
            "id":"n","content":[{"type":"tool_use","id":"bash","name":"Bash",
            "input":{"command":"./slow.sh"}}]}}),
        )
        .unwrap();
    let mut started = reported("bash", false);
    started["owned_by_subagent"] = json!(true);
    adapter.receive(started).unwrap();
    assert!(moved(&mut adapter, 60 * MINUTE).is_empty());
}

#[test]
fn a_turn_that_waits_on_the_person_or_is_being_stopped_moves_nothing() {
    let mut adapter = waiting_on_command();
    queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
    adapter.pending.insert("ask".into(), json!({}));
    assert!(moved(&mut adapter, MINUTE).is_empty());
    adapter.pending.clear();
    adapter.command(Command::Interrupt).unwrap();
    assert!(
        moved(&mut adapter, MINUTE)
            .iter()
            .all(|write| write["request"]["subtype"] != "background_tasks")
    );
}

#[test]
fn a_moved_command_runs_on_while_the_message_is_read_and_then_reports() {
    let mut adapter = waiting_on_command();
    let message = queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
    let asked = moved(&mut adapter, 8 * SECOND);
    let answered = answer(
        &mut adapter,
        &asked[0],
        json!({"subtype":"success","response":{"backgrounded":true}}),
    );
    assert!(answered.writes.is_empty() && answered.events.is_empty());
    let step = backgrounded(&mut adapter);
    assert!(
        matches!(
            row(&step),
            Some(ItemContent::Command { status: ToolStatus::Running, output, .. })
                if output.is_empty()
        ),
        "{:?}",
        row(&step)
    );
    adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":message,"state":"started"}))
        .unwrap();
    assert!(adapter.queued.is_empty());

    // A second message has nothing left to move.
    queue(&mut adapter, "And the tests?", PromptMode::Steer, true);
    assert!(moved(&mut adapter, 60 * MINUTE).is_empty());

    // The chat stays open for it once the turn is over.
    end_turn(&mut adapter);
    assert!(adapter.background_tasks() > 0);

    // Claude Code stops what it moved after 30 minutes in the background.
    let step = adapter
        .receive(json!({"type":"system","subtype":"task_notification","task_id":"task-bash",
            "tool_use_id":"bash","status":"stopped","output_file":"/tmp/task-bash.output",
            "summary":"Background command \"Run it\" was stopped after reaching its background time limit"}))
        .unwrap();
    assert!(
        matches!(
            row(&step),
            Some(ItemContent::Command { status: ToolStatus::Stopped, output, .. })
                if output.contains("background time limit")
        ),
        "{:?}",
        row(&step)
    );
}

/// Claude Code found no such command, or keeps background tasks off.
#[test]
fn a_refusal_shows_nothing_and_is_not_asked_again() {
    for refusal in [
        json!({"subtype":"success","response":{"backgrounded":false}}),
        json!({"subtype":"error","error":"Background tasks are disabled"}),
    ] {
        let mut adapter = waiting_on_command();
        queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
        let asked = moved(&mut adapter, 8 * SECOND);
        let step = answer(&mut adapter, &asked[0], refusal);
        assert!(step.writes.is_empty() && step.events.is_empty(), "{step:?}");
        queue(&mut adapter, "And the tests?", PromptMode::Steer, true);
        assert!(moved(&mut adapter, 60 * MINUTE).is_empty());
        assert_eq!(adapter.queued.len(), 2, "they wait as before");

        // The next command is asked for afresh.
        finish(&mut adapter, "bash");
        run(&mut adapter, "next");
        assert_eq!(moved(&mut adapter, 8 * SECOND).len(), 1);
    }
}

#[test]
fn a_command_that_ends_as_the_time_comes_is_not_asked_for() {
    let mut adapter = waiting_on_command();
    queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
    assert!(adapter.outcome_deadline().is_some());
    adapter
        .receive(
            json!({"type":"system","subtype":"task_notification","task_id":"task-bash",
            "tool_use_id":"bash","status":"completed","output_file":"","summary":"Run it"}),
        )
        .unwrap();
    assert!(moved(&mut adapter, MINUTE).is_empty(), "its result is due");

    // Asked just before its end: the result comes all the same.
    let mut adapter = waiting_on_command();
    queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
    let asked = moved(&mut adapter, 8 * SECOND);
    let step = finish(&mut adapter, "bash");
    assert!(matches!(
        row(&step),
        Some(ItemContent::Command {
            status: ToolStatus::Succeeded,
            ..
        })
    ));
    answer(
        &mut adapter,
        &asked[0],
        json!({"subtype":"success","response":{"backgrounded":false}}),
    );
    assert!(moved(&mut adapter, MINUTE).is_empty());
}

/// A restarted daemon resumes the conversation in a new process, which knows
/// the call from its transcript alone. The command went with the old one.
#[test]
fn a_command_from_before_a_restart_is_not_asked_for() {
    let mut adapter = on_version("2.1.354");
    adapter
        .receive(
            json!({"type":"assistant","isReplay":true,"uuid":"old","message":{"id":"m",
            "content":[{"type":"tool_use","id":"bash","name":"Bash",
            "input":{"command":"./slow.sh"}}]}}),
        )
        .unwrap();
    queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
    assert_eq!(adapter.outcome_deadline(), None);
    assert!(moved(&mut adapter, 60 * MINUTE).is_empty());
}

/// A run ends with its turn, and with a bot's run the chat may close and take
/// the command along.
#[test]
fn a_runs_command_is_left_alone() {
    let mut adapter = Claude {
        ready: true,
        ..Default::default()
    };
    adapter.receive(init("2.1.354")).unwrap();
    let sent = adapter
        .command_for_run(
            crate::model::RunId::new(),
            Command::Prompt {
                text: "Build it".into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    adapter
        .receive(
            json!({"type":"command_lifecycle","command_uuid":sent.writes[0]["uuid"],
            "state":"started"}),
        )
        .unwrap();
    for event in [
        json!({"type":"message_start","message":{"id":"m"}}),
        json!({"type":"message_stop"}),
    ] {
        adapter
            .receive(json!({"type":"stream_event","event":event}))
            .unwrap();
    }
    run(&mut adapter, "bash");
    courier(&mut adapter, "I rebased main");
    queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
    assert!(moved(&mut adapter, 60 * MINUTE).is_empty());

    // It is the run that keeps the command where it is.
    adapter.execution.take().expect("the run goes on");
    assert_eq!(moved(&mut adapter, 60 * MINUTE).len(), 1);
}

/// After a bot's run its chat stays open for what its subagents still report,
/// and closes with the turn Claude starts for the last of them.
#[test]
fn another_agents_message_leaves_a_turn_claude_started_alone() {
    let mut adapter = on_version("2.1.354");
    end_turn(&mut adapter);
    adapter
        .receive(
            json!({"type":"user","uuid":"report","origin":{"kind":"task-notification"},
            "message":{"role":"user","content":"<task-notification>\n<task-id>agent</task-id>\n<status>completed</status>\n<summary>Agent \"Look\" completed</summary>\n</task-notification>"}}),
        )
        .unwrap();
    confirm_courier_turn(&mut adapter);
    adapter
        .receive(json!({"type":"stream_event","event":{"type":"message_stop"}}))
        .unwrap();
    run(&mut adapter, "build");
    courier(&mut adapter, "I rebased main");
    assert!(moved(&mut adapter, 60 * MINUTE).is_empty());

    let person = queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
    assert_eq!(moved(&mut adapter, 8 * SECOND).len(), 1, "the person's");

    // Once read, that message doesn't make the turn the person's.
    adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":person,"state":"started"}))
        .unwrap();
    finish(&mut adapter, "build");
    run(&mut adapter, "again");
    assert!(moved(&mut adapter, 60 * MINUTE).is_empty());

    // It is whose turn it is that keeps the command where it is.
    adapter.turn_is_user_prompt = true;
    assert_eq!(moved(&mut adapter, 60 * MINUTE).len(), 1);
}

#[test]
fn send_now_in_flight_leaves_the_command_to_it() {
    let mut adapter = waiting_on_command();
    queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    assert!(
        asked
            .writes
            .iter()
            .any(|w| w["request"]["send_now"] == true)
    );
    assert_eq!(adapter.command_move_deadline(), None);
}

/// Claude Code never answers: the request holds nothing up, and an answer
/// after all changes nothing.
#[test]
fn an_unanswered_request_does_not_hold_the_chat_open() {
    let mut adapter = waiting_on_command();
    queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
    let asked = moved(&mut adapter, 8 * SECOND);
    assert_eq!(asked.len(), 1);
    assert!(!adapter.control_pending());
    finish(&mut adapter, "bash");
    let step = answer(
        &mut adapter,
        &asked[0],
        json!({"subtype":"error","error":"Too late"}),
    );
    assert!(step.writes.is_empty() && step.events.is_empty(), "{step:?}");
}

/// Without the move, Stop would have ended the command with the turn.
#[test]
fn stop_ends_a_command_moved_during_the_turn() {
    for (already_moved, subagents) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut adapter = waiting_on_command();
        queue(&mut adapter, "Wrong folder", PromptMode::Steer, true);
        assert_eq!(moved(&mut adapter, 8 * SECOND).len(), 1);
        if already_moved {
            backgrounded(&mut adapter);
        }
        let step = if subagents {
            adapter.interrupt_by_owner(None, true).unwrap()
        } else {
            adapter.interrupt_by_reader().unwrap()
        };
        assert_eq!(
            stopped_tasks(&step),
            ["task-bash"],
            "{already_moved} {subagents}"
        );
        let interrupt = step
            .writes
            .iter()
            .position(|write| write["request"]["subtype"] == "interrupt");
        assert!(interrupt.is_some_and(|at| at + 1 < step.writes.len()));
        for _ in 0..3 {
            let again = adapter.interrupt_by_reader().unwrap();
            assert!(stopped_tasks(&again).is_empty(), "asked once");
        }
        // The move, the stopped turn's end and the command's own.
        let mut ending = Vec::new();
        if !already_moved {
            ending.extend(backgrounded(&mut adapter).events);
        }
        for frame in [
            json!({"type":"user","uuid":"stop","message":{"role":"user",
                "content":[{"type":"text","text":"[Request interrupted by user]"}]}}),
            json!({"type":"result","uuid":"stopped","subtype":"error_during_execution",
                "is_error":true,"terminal_reason":"aborted_streaming"}),
            json!({"type":"system","subtype":"task_updated","task_id":"task-bash",
                "patch":{"status":"killed"}}),
            json!({"type":"system","subtype":"task_notification","task_id":"task-bash",
                "tool_use_id":"bash","status":"stopped","output_file":"","summary":"Run it"}),
        ] {
            ending.extend(adapter.receive(frame).unwrap().events);
        }
        assert!(
            !ending.iter().any(
                |event| matches!(event, Event::Item(item) if item.id.starts_with("claude-task:"))
            ),
            "its call is its only row: {ending:?}"
        );
        let ending = Step {
            events: ending,
            ..Step::default()
        };
        assert_eq!(
            row(&ending).and_then(ItemContent::status),
            Some(ToolStatus::Stopped)
        );
        assert!(!adapter.activity.is_busy());
    }
}

#[test]
fn stop_spares_every_other_background_command() {
    // Claude moved it itself.
    let mut adapter = waiting_on_command();
    backgrounded(&mut adapter);
    let step = adapter.interrupt_by_reader().unwrap();
    assert!(stopped_tasks(&step).is_empty());

    // The turn it was moved in is over.
    let mut adapter = waiting_on_command();
    queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
    moved(&mut adapter, 8 * SECOND);
    backgrounded(&mut adapter);
    end_turn(&mut adapter);
    confirm_courier_turn(&mut adapter);
    let step = adapter.interrupt_by_reader().unwrap();
    assert!(stopped_tasks(&step).is_empty());

    // It has ended.
    let mut adapter = waiting_on_command();
    queue(&mut adapter, "And the docs?", PromptMode::Steer, true);
    moved(&mut adapter, 8 * SECOND);
    backgrounded(&mut adapter);
    adapter
        .receive(
            json!({"type":"system","subtype":"task_notification","task_id":"task-bash",
            "tool_use_id":"bash","status":"completed","output_file":"","summary":"Run it"}),
        )
        .unwrap();
    let step = adapter.interrupt_by_reader().unwrap();
    assert!(stopped_tasks(&step).is_empty());
}
