//! What a reader's Stop leaves of the queue: Claude Code starts what it still
//! holds once the stopped turn ends, so the Stop takes it out first, and it
//! waits here for the reader.

use super::send_now_tests::{queue, working};
use super::*;

/// The subtype of each control request in `step`, or the text of the message.
fn written(step: &Step) -> Vec<&str> {
    step.writes
        .iter()
        .map(|write| match string(write, "type") {
            "user" => string(&write["message"]["content"][0], "text"),
            _ => string(&write["request"], "subtype"),
        })
        .collect()
}

/// The texts `step` last said are waiting.
fn listed(step: &Step) -> Option<Vec<&str>> {
    step.events.iter().rev().find_map(|event| match event {
        Event::QueueChanged(messages) => Some(
            messages
                .iter()
                .map(|message| message.text.as_str())
                .collect(),
        ),
        _ => None,
    })
}

fn removals(step: &Step) -> Vec<(&str, bool)> {
    step.events
        .iter()
        .filter_map(|event| match event {
            Event::QueueRemoval(removal) => Some((removal.id.as_str(), removal.removed)),
            _ => None,
        })
        .collect()
}

fn lifecycle(adapter: &mut Claude, id: &str, state: &str) -> Step {
    adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":id,"state":state}))
        .unwrap()
}

fn send(adapter: &mut Claude, text: &str) -> Step {
    adapter
        .command(Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap()
}

fn end_turn(adapter: &mut Claude) -> Step {
    adapter
        .receive(json!({"type":"result","subtype":"success","is_error":false}))
        .unwrap()
}

/// A stopped conversation at rest with "first" and "second" held, and their
/// IDs.
fn stopped() -> (Claude, [String; 2]) {
    let mut adapter = working();
    let first = queue(&mut adapter, "first", PromptMode::Queue, true);
    let second = queue(&mut adapter, "second", PromptMode::Queue, true);
    adapter.interrupt_by_reader().unwrap();
    for id in [&first, &second] {
        lifecycle(&mut adapter, id, "cancelled");
    }
    end_turn(&mut adapter);
    assert!(!adapter.activity.is_busy());
    (adapter, [first, second])
}

#[test]
fn a_stop_takes_the_queue_from_claude_before_the_turn_ends_and_keeps_it_listed() {
    let mut adapter = working();
    // One Claude Code has yet to say it queued is withdrawn as well.
    let first = queue(&mut adapter, "first", PromptMode::Steer, true);
    let second = queue(&mut adapter, "second", PromptMode::Queue, false);
    let stop = adapter.interrupt_by_reader().unwrap();
    assert_eq!(
        written(&stop),
        ["cancel_async_message", "cancel_async_message", "interrupt"]
    );
    assert_eq!(stop.writes[0]["request"]["message_uuid"], first.as_str());
    assert_eq!(stop.writes[1]["request"]["message_uuid"], second.as_str());
    for id in [&first, &second] {
        let gone = lifecycle(&mut adapter, id, "cancelled");
        assert_eq!(listed(&gone), Some(vec!["first", "second"]));
        assert!(removals(&gone).is_empty(), "nobody took it back");
        assert!(gone.writes.is_empty());
    }
    let ended = end_turn(&mut adapter);
    assert!(ended.writes.is_empty(), "nothing starts by itself");
    assert!(!adapter.activity.is_busy());
    assert!(
        adapter.capabilities().queue_holds,
        "it waits for the reader"
    );
    let kept: Vec<_> = adapter
        .recovery_queue()
        .unwrap()
        .into_iter()
        .map(|message| message.text)
        .collect();
    assert_eq!(kept, ["first", "second"], "and outlives Claude Code");
}

/// What a Stop is taking out of Claude Code's queue waits for the reader from
/// then on, before Claude Code has let go of it, until they write again.
#[test]
fn a_stop_says_the_queue_waits_before_claude_has_let_go_of_it() {
    let holds = |step: &Step| {
        step.events.iter().rev().find_map(|event| match event {
            Event::Capabilities(capabilities) => Some(capabilities.queue_holds),
            _ => None,
        })
    };
    let mut adapter = working();
    queue(&mut adapter, "first", PromptMode::Queue, true);
    let stop = adapter.interrupt_by_reader().unwrap();
    assert_eq!(holds(&stop), Some(true));
    let since = adapter
        .command(Command::Prompt {
            text: "since".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    assert_eq!(holds(&since), Some(false), "written since, it goes");
    let again = adapter.interrupt_by_reader().unwrap();
    assert_eq!(holds(&again), Some(true));

    // Taken back, or gone before the Stop reached it, nothing waits.
    let mut adapter = working();
    let taken = queue(&mut adapter, "first", PromptMode::Queue, true);
    adapter.interrupt_by_reader().unwrap();
    let taken = adapter
        .command(Command::RemoveQueued { id: taken })
        .unwrap();
    assert_eq!(holds(&taken), Some(false));
    let mut adapter = working();
    let started = queue(&mut adapter, "first", PromptMode::Queue, true);
    adapter.interrupt_by_reader().unwrap();
    assert_eq!(
        holds(&lifecycle(&mut adapter, &started, "started")),
        Some(false)
    );
}

/// The daemon stops a turn for an update or a follow-up. Nobody asked for
/// what waits behind it to stop as well.
#[test]
fn a_stop_the_daemon_makes_leaves_the_queue_with_claude() {
    let mut adapter = working();
    queue(&mut adapter, "first", PromptMode::Queue, true);
    let run = crate::model::RunId::new();
    assert_eq!(written(&adapter.interrupt_run(run).unwrap()), ["interrupt"]);
}

/// `cagents agent interrupt` stops the conversation as the window does.
#[test]
fn a_stop_from_the_command_line_takes_the_queue_from_claude() {
    for run in [None, Some(crate::model::RunId::new())] {
        let mut adapter = working();
        queue(&mut adapter, "first", PromptMode::Queue, true);
        let stop = adapter.interrupt_by_owner(run, false).unwrap();
        assert_eq!(written(&stop), ["cancel_async_message", "interrupt"]);
        assert!(
            stop.writes[0]["request"].get("_cagents_hold").is_none(),
            "Claude Code is told nothing it doesn't know"
        );
    }
}

/// A Stop already on its way is not repeated, but what was queued since it
/// is not to start either.
#[test]
fn another_stop_takes_what_was_queued_since_the_first() {
    let mut adapter = working();
    adapter.interrupt_by_reader().unwrap();
    adapter.interrupt_by_reader().unwrap();
    let id = queue(&mut adapter, "since", PromptMode::Queue, true);
    let again = adapter.interrupt_by_reader().unwrap();
    assert_eq!(written(&again), ["cancel_async_message"]);
    lifecycle(&mut adapter, &id, "cancelled");
    assert_eq!(adapter.held.len(), 1);
}

/// Claude Code says a message was not there to cancel either by refusing
/// or in its answer.
#[test]
fn a_message_the_stop_could_not_withdraw_can_still_be_taken_back() {
    let mut adapter = working();
    let id = queue(&mut adapter, "first", PromptMode::Queue, true);
    let stop = adapter.interrupt_by_reader().unwrap();
    let answer = |step: &Step| {
        json!({"type":"control_response","response":{"subtype":"success",
            "request_id":step.writes[0]["request_id"],
            "response":{"cancelled":false,"message_uuid":id}}})
    };
    let kept = adapter.receive(answer(&stop)).unwrap();
    assert!(removals(&kept).is_empty(), "nobody asked for it back");
    let asked = adapter
        .command(Command::RemoveQueued { id: id.clone() })
        .unwrap();
    assert_eq!(written(&asked), ["cancel_async_message"]);
    let kept = adapter.receive(answer(&asked)).unwrap();
    assert_eq!(removals(&kept), [(id.as_str(), false)]);
}

#[test]
fn a_message_claude_started_before_the_stop_stays_the_turn_it_became() {
    let mut adapter = working();
    let id = queue(&mut adapter, "first", PromptMode::Queue, true);
    let stop = adapter.interrupt_by_reader().unwrap();
    let started = lifecycle(&mut adapter, &id, "started");
    assert_eq!(listed(&started), Some(vec![]));
    let refused = adapter
        .receive(
            json!({"type":"control_response","response":{"subtype":"error",
            "request_id":stop.writes[0]["request_id"],"error":"Message not found in queue"}}),
        )
        .unwrap();
    assert!(removals(&refused).is_empty());
    assert!(adapter.held.is_empty());
    assert!(!adapter.capabilities().queue_holds);
}

#[test]
fn the_next_message_takes_what_a_stop_left_along() {
    let (mut adapter, old) = stopped();
    let sent = send(&mut adapter, "third");
    assert_eq!(written(&sent), ["third", "first", "second"]);
    assert_eq!(sent.writes[0]["priority"], "next");
    assert_eq!(sent.writes[1]["priority"], "later");
    // Claude Code has dropped the old IDs, so they go under new ones.
    assert!(old.iter().all(|id| {
        sent.writes[1..]
            .iter()
            .all(|write| write["uuid"] != id.as_str())
    }));
    assert_eq!(listed(&sent), Some(vec!["first", "second"]));
    assert!(adapter.held.is_empty());
    assert!(!adapter.capabilities().queue_holds);
}

/// An agent's or automation's run starts a turn of its own. It is not the
/// reader's word that what they stopped may go.
#[test]
fn a_run_leaves_what_a_stop_left_waiting() {
    let (mut adapter, _) = stopped();
    let sent = adapter
        .command_for_run(
            crate::model::RunId::new(),
            Command::Prompt {
                text: "run".into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    assert_eq!(written(&sent), ["run"]);
    assert_eq!(adapter.held.len(), 2);
}

/// Written while the stopped turn is still ending, or during a turn nobody
/// asked for, a message goes with what Claude Code has let go of and with
/// what it has yet to.
#[test]
fn a_message_queued_since_the_stop_takes_the_rest_along() {
    let mut adapter = working();
    let first = queue(&mut adapter, "first", PromptMode::Queue, true);
    let second = queue(&mut adapter, "second", PromptMode::Queue, true);
    adapter.interrupt_by_reader().unwrap();
    lifecycle(&mut adapter, &first, "cancelled");
    let sent = adapter
        .command(Command::Prompt {
            text: "third".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    assert_eq!(written(&sent), ["first", "third"], "older first");
    assert_eq!(
        listed(&sent),
        Some(vec!["second", "first", "third"]),
        "listed as they go"
    );
    let late = lifecycle(&mut adapter, &second, "cancelled");
    assert_eq!(written(&late), ["second"]);
    assert!(adapter.held.is_empty());
}

/// The reader stops again after writing: that holds everything once more.
#[test]
fn a_second_stop_holds_what_the_message_between_them_let_go() {
    let mut adapter = working();
    let first = queue(&mut adapter, "first", PromptMode::Queue, true);
    adapter.interrupt_by_reader().unwrap();
    let between = queue(&mut adapter, "between", PromptMode::Queue, true);
    adapter.interrupt_by_reader().unwrap();
    for id in [&first, &between] {
        assert!(lifecycle(&mut adapter, id, "cancelled").writes.is_empty());
    }
    assert_eq!(adapter.held.len(), 2);
}

/// A reset leaves nothing of the queue to say what order it was in.
#[test]
fn messages_a_stop_is_still_withdrawing_keep_their_order_over_a_reset() {
    let mut adapter = working();
    let texts: Vec<String> = (0..8).map(|number| format!("message {number}")).collect();
    for text in &texts {
        queue(&mut adapter, text, PromptMode::Queue, true);
    }
    adapter.interrupt_by_reader().unwrap();
    let reset = adapter
        .receive(json!({"type":"conversation_reset","session_id":"5f0c1d52-6a55-4c1e-9b51-0f2f3a7f3c02"}))
        .unwrap();
    assert_eq!(
        listed(&reset),
        Some(texts.iter().map(String::as_str).collect())
    );
}

/// Claude Code 2.1.354 keeps its queue over `/clear` and starts what is in it
/// afterwards, so the person still sees it, and can still take it back.
#[test]
fn messages_queued_behind_a_clear_wait_for_the_next_conversation() {
    let mut adapter = working();
    let first = queue(&mut adapter, "first", PromptMode::Queue, true);
    let second = queue(&mut adapter, "second", PromptMode::Queue, true);
    adapter.attached_files.push_back("/work/notes.txt".into());
    let reset = adapter
        .receive(json!({"type":"conversation_reset","session_id":"5f0c1d52-6a55-4c1e-9b51-0f2f3a7f3c02"}))
        .unwrap();
    assert_eq!(listed(&reset), Some(vec!["first", "second"]));
    assert!(adapter.attached_files.is_empty(), "neither brought a file");
    let place = |wanted: fn(&Event) -> bool| reset.events.iter().position(wanted).unwrap();
    assert!(
        place(|event| matches!(event, Event::Reset { .. }))
            < place(|event| matches!(event, Event::QueueChanged(_))),
        "the reset empties the listing published before it"
    );

    let started = lifecycle(&mut adapter, &first, "started");
    assert_eq!(listed(&started), Some(vec!["second"]));
    assert!(started.events.iter().any(|event| matches!(
        event,
        Event::Item(item) if matches!(&item.content, ItemContent::Text { text, .. } if text == "first")
    )));

    let taken = adapter
        .command(Command::RemoveQueued { id: second.clone() })
        .unwrap();
    assert_eq!(taken.writes[0]["request"]["message_uuid"], second);
    let gone = lifecycle(&mut adapter, &second, "cancelled");
    assert_eq!(listed(&gone), Some(vec![]));
    assert!(adapter.submissions.is_empty());
}

/// A command may replace the conversation they were written for.
#[test]
fn a_command_leaves_what_a_stop_left_waiting() {
    let (mut adapter, _) = stopped();
    assert_eq!(written(&send(&mut adapter, "/clear")), ["/clear"]);
    let reset = adapter
        .receive(json!({"type":"conversation_reset","session_id":"5f0c1d52-6a55-4c1e-9b51-0f2f3a7f3c02"}))
        .unwrap();
    assert_eq!(listed(&reset), Some(vec!["first", "second"]));
    assert_eq!(adapter.held.len(), 2);
}

#[test]
fn send_now_starts_a_turn_with_the_first_message_a_stop_left() {
    let (mut adapter, _) = stopped();
    let sent = adapter.command(Command::SendQueuedNow).unwrap();
    assert_eq!(written(&sent), ["first", "second"]);
    assert_eq!(sent.writes[0]["priority"], "next");
    assert_eq!(sent.writes[1]["priority"], "later");
    assert_eq!(listed(&sent), Some(vec!["second"]));
    assert!(adapter.activity.is_busy());
}

#[test]
fn a_message_a_stop_left_returns_to_whoever_takes_it_back() {
    let (mut adapter, [first, second]) = stopped();
    let taken = adapter
        .command(Command::RemoveQueued { id: first.clone() })
        .unwrap();
    assert!(taken.writes.is_empty(), "Claude Code no longer has it");
    assert_eq!(removals(&taken), [(first.as_str(), true)]);
    assert_eq!(listed(&taken), Some(vec!["second"]));
    let taken = adapter
        .command(Command::RemoveQueued { id: second.clone() })
        .unwrap();
    assert_eq!(removals(&taken), [(second.as_str(), true)]);
    assert!(!adapter.capabilities().queue_holds);
}

/// The window that pressed Stop asks for the queue right behind it, before
/// Claude Code has let go of any of it.
#[test]
fn a_message_taken_back_while_the_stop_withdraws_it_leaves_once() {
    let mut adapter = working();
    let id = queue(&mut adapter, "first", PromptMode::Queue, true);
    adapter.interrupt_by_reader().unwrap();
    let asked = adapter
        .command(Command::RemoveQueued { id: id.clone() })
        .unwrap();
    assert!(asked.writes.is_empty(), "it is on its way out already");
    let gone = lifecycle(&mut adapter, &id, "cancelled");
    assert_eq!(removals(&gone), [(id.as_str(), true)]);
    assert_eq!(listed(&gone), Some(vec![]));
    assert!(adapter.held.is_empty());
}

/// Claude Code says nothing of it, so the release decides whether a Stop
/// leaves background agents at work. One that ends them is confirmed first.
#[test]
fn a_stop_spares_background_agents_where_the_release_can() {
    let release = |version: &str| {
        let mut adapter = working();
        adapter
            .receive(json!({"type":"system","subtype":"init","claude_code_version":version}))
            .unwrap();
        adapter
    };
    let spares = |stop: Step| stop.writes[0]["request"]["spare_background_tasks"] == true;

    // A release that names no version, or none that can be read, is taken to
    // end them, so nobody's subagents end unasked.
    for unknown in ["", "nightly"] {
        assert!(release(unknown).capabilities().interrupt_stops_background);
    }
    let mut unnamed = Claude {
        ready: true,
        ..Default::default()
    };
    unnamed.activity.set_reserved(true);
    assert!(unnamed.capabilities().interrupt_stops_background);
    assert!(!spares(unnamed.interrupt_by_reader().unwrap()));

    let mut older = release("2.1.322");
    assert!(older.capabilities().interrupt_stops_background);
    assert!(!spares(older.interrupt_by_reader().unwrap()));

    let mut current = release("2.1.323");
    assert!(!current.capabilities().interrupt_stops_background);
    assert!(spares(current.interrupt_by_reader().unwrap()));
    for (subagents, spared) in [(false, true), (true, false)] {
        let mut current = release("2.1.323");
        let stop = current.interrupt_by_owner(None, subagents).unwrap();
        assert_eq!(spares(stop), spared, "including subagents: {subagents}");
    }
}

/// Claude Code has accepted a Stop that left the background agents running
/// when someone asks for them to end too: another interrupt has no turn to
/// end, so each is stopped by its own task, once.
#[test]
fn subagents_a_stop_spared_can_still_be_stopped_before_the_turn_ends() {
    let mut adapter = working();
    adapter.receive(json!({"type":"assistant","uuid":"launch","message":{"id":"launch-message","content":[
        {"type":"tool_use","id":"tool-one","name":"Agent","input":{"run_in_background":true}},
        {"type":"tool_use","id":"tool-two","name":"Agent","input":{"run_in_background":true}},
        {"type":"tool_use","id":"tool-done","name":"Agent","input":{"run_in_background":true}}
    ]}})).unwrap();
    for (task, tool) in [
        ("a-one", "tool-one"),
        ("a-two", "tool-two"),
        ("a-done", "tool-done"),
    ] {
        adapter.receive(json!({"type":"user","uuid":format!("launched-{task}"),"tool_use_result":{"status":"async_launched","agentId":task},"message":{"content":[{"type":"tool_result","tool_use_id":tool,"content":"Launched"}]}})).unwrap();
        adapter.receive(json!({"type":"system","subtype":"task_started","task_id":task,"tool_use_id":tool,"task_type":"local_agent"})).unwrap();
    }
    adapter.receive(json!({"type":"system","subtype":"task_notification","uuid":"done","task_id":"a-done","tool_use_id":"tool-done","status":"completed"})).unwrap();

    let stop = adapter.interrupt_by_owner(None, false).unwrap();
    let id = stop.writes[0]["request_id"].clone();
    adapter
        .receive(json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":{}}}))
        .unwrap();
    let again = adapter.interrupt_by_owner(None, false).unwrap();
    assert!(again.writes.is_empty(), "nobody asked for them to end");

    let stopped = adapter.interrupt_by_owner(None, true).unwrap();
    let asked: Vec<_> = stopped
        .writes
        .iter()
        .map(|write| write["request"].clone())
        .collect();
    assert_eq!(
        asked,
        [
            json!({"subtype":"stop_task","task_id":"a-one"}),
            json!({"subtype":"stop_task","task_id":"a-two"}),
        ]
    );
    let again = adapter.interrupt_by_owner(None, true).unwrap();
    assert!(again.writes.is_empty(), "each is on its way out already");
}
