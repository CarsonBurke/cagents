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

/// A Stop that stands for no reader, such as one for a managed run, is not
/// about what the reader queued.
#[test]
fn a_stop_of_a_run_leaves_the_queue_with_claude() {
    let mut adapter = working();
    queue(&mut adapter, "first", PromptMode::Queue, true);
    assert_eq!(written(&adapter.interrupt(false).unwrap()), ["interrupt"]);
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

/// A command may replace the conversation they were written for.
#[test]
fn a_command_leaves_what_a_stop_left_waiting() {
    let (mut adapter, _) = stopped();
    assert_eq!(written(&send(&mut adapter, "/clear")), ["/clear"]);
    let reset = adapter
        .receive(json!({"type":"conversation_reset","session_id":"s2"}))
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
