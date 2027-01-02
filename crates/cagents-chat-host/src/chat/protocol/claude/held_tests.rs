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
    end_turn(&mut adapter);
    assert!(!adapter.activity.is_busy());
    assert!(adapter.capabilities().queue_holds);
    (adapter, [first, second])
}

#[test]
fn a_stop_takes_the_queue_from_claude_before_the_turn_ends_and_keeps_it_listed() {
    let mut adapter = working();
    // An in-flight Steer is withdrawn from Claude Code; a locally buffered
    // Queue message is held immediately with zero wire traffic.
    let first = queue(&mut adapter, "first", PromptMode::Steer, true);
    let _second = queue(&mut adapter, "second", PromptMode::Queue, false);
    let stop = adapter.interrupt_by_reader().unwrap();
    assert_eq!(written(&stop), ["cancel_async_message", "interrupt"]);
    assert_eq!(stop.writes[0]["request"]["message_uuid"], first.as_str());
    let gone = lifecycle(&mut adapter, &first, "cancelled");
    assert_eq!(listed(&gone), Some(vec!["first", "second"]));
    assert!(removals(&gone).is_empty(), "nobody took it back");
    assert!(gone.writes.is_empty());
    let ended = end_turn(&mut adapter);
    assert!(ended.writes.is_empty(), "nothing starts by itself");
    assert!(!adapter.queued_turn_pending());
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
    let started = queue(&mut adapter, "first", PromptMode::Steer, true);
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
    queue(&mut adapter, "steer", PromptMode::Steer, true);
    let run = crate::model::RunId::new();
    assert_eq!(written(&adapter.interrupt_run(run).unwrap()), ["interrupt"]);
    assert!(!adapter.capabilities().queue_holds);
}

/// `cagents agent interrupt` stops the conversation as the window does.
#[test]
fn a_stop_from_the_command_line_takes_the_queue_from_claude() {
    for run in [None, Some(crate::model::RunId::new())] {
        let mut adapter = working();
        queue(&mut adapter, "first", PromptMode::Steer, true);
        queue(&mut adapter, "later", PromptMode::Queue, true);
        let stop = adapter.interrupt_by_owner(run, false).unwrap();
        assert_eq!(written(&stop), ["cancel_async_message", "interrupt"]);
        assert!(
            stop.writes[0]["request"].get("_cagents_hold").is_none(),
            "Claude Code is told nothing it doesn't know"
        );
        assert!(adapter.capabilities().queue_holds);
    }
}

/// A Stop already on its way is not repeated, but what was queued since it
/// is not to start either.
#[test]
fn another_stop_takes_what_was_queued_since_the_first() {
    let mut adapter = working();
    adapter.interrupt_by_reader().unwrap();
    adapter.interrupt_by_reader().unwrap();
    let id = queue(&mut adapter, "since", PromptMode::Steer, true);
    let again = adapter.interrupt_by_reader().unwrap();
    assert_eq!(written(&again), ["cancel_async_message"]);
    lifecycle(&mut adapter, &id, "cancelled");
    assert_eq!(adapter.held.len(), 1);
    assert!(adapter.capabilities().queue_holds);
}

/// Claude Code says a message was not there to cancel either by refusing
/// or in its answer.
#[test]
fn a_message_the_stop_could_not_withdraw_can_still_be_taken_back() {
    let mut adapter = working();
    let id = queue(&mut adapter, "first", PromptMode::Steer, true);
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
    let id = queue(&mut adapter, "first", PromptMode::Steer, true);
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
    let (mut adapter, _) = stopped();
    let sent = send(&mut adapter, "third");
    assert_eq!(written(&sent), ["third"]);
    assert_eq!(sent.writes[0]["priority"], "next");
    assert_eq!(listed(&sent), Some(vec!["first", "second"]));
    assert_eq!(adapter.held.len(), 2);
    assert!(!adapter.capabilities().queue_holds);
    // Once "third" finishes, the released buffered messages auto-advance in order.
    end_turn(&mut adapter);
    assert!(adapter.queued_turn_pending());
    let next = adapter.prepare_queued_turn().unwrap();
    assert_eq!(written(&next), ["first"]);
    assert_eq!(listed(&next), Some(vec!["second"]));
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
    assert!(adapter.capabilities().queue_holds);
}

/// Written while the stopped turn is still ending, or during a turn nobody
/// asked for, a message releases what is held and what Claude Code has yet to
/// cancel back into the auto-advancing queue.
#[test]
fn a_message_queued_since_the_stop_takes_the_rest_along() {
    let mut adapter = working();
    queue(&mut adapter, "first", PromptMode::Queue, true);
    let second = queue(&mut adapter, "second", PromptMode::Steer, true);
    adapter.interrupt_by_reader().unwrap();
    let sent = adapter
        .command(Command::Prompt {
            text: "third".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    assert!(sent.writes.is_empty(), "stays buffered locally");
    assert!(!adapter.capabilities().queue_holds);
    assert_eq!(
        listed(&sent),
        Some(vec!["second", "first", "third"]),
        "listed as they go"
    );
    let late = lifecycle(&mut adapter, &second, "cancelled");
    assert!(late.writes.is_empty(), "stays buffered locally");
    assert_eq!(listed(&late), Some(vec!["second", "first", "third"]));
    assert!(!adapter.capabilities().queue_holds);
}

/// A conversation whose own turn Claude Code has started.
fn at_work() -> Claude {
    let mut adapter = ready_idle();
    let sent = send(&mut adapter, "work");
    let id = string(&sent.writes[0], "uuid").to_owned();
    lifecycle(&mut adapter, &id, "started");
    adapter
}

/// Claude Code's answer to the interrupt `stop` wrote last.
fn accept(adapter: &mut Claude, stop: &Step) -> Step {
    let request = stop.writes.last().unwrap();
    assert_eq!(request["request"]["subtype"], "interrupt");
    adapter
        .receive(
            json!({"type":"control_response","response":{"subtype":"success",
            "request_id":request["request_id"],"response":{"still_queued":[]}}}),
        )
        .unwrap()
}

/// Ends the turn as Claude Code ends one it was told to stop, which it
/// records first where it was at work on an answer.
fn end_stopped_turn(adapter: &mut Claude, recorded: bool) -> Step {
    if recorded {
        adapter
            .receive(json!({"type":"user","uuid":"stop-record",
                "message":{"role":"user","content":[
                    {"type":"text","text":"[Request interrupted by user]"}]}}))
            .unwrap();
    }
    adapter
        .receive(
            json!({"type":"result","uuid":"stopped","subtype":"error_during_execution",
            "is_error":true,"terminal_reason":"aborted_streaming"}),
        )
        .unwrap()
}

/// The composer says "Send once it has stopped" then, so the message goes,
/// with what it released, whether Claude Code records the stop in the
/// conversation or answers it only after the turn.
#[test]
fn a_message_written_while_a_turn_stops_goes_once_it_has() {
    for (recorded, answered_first) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut adapter = at_work();
        queue(&mut adapter, "before", PromptMode::Queue, true);
        let stop = adapter.interrupt_by_reader().unwrap();
        if answered_first {
            accept(&mut adapter, &stop);
        }
        adapter
            .command(Command::Prompt {
                text: "since".into(),
                attachments: Vec::new(),
                mode: PromptMode::Queue,
            })
            .unwrap();
        end_stopped_turn(&mut adapter, recorded);
        if !answered_first {
            accept(&mut adapter, &stop);
        }
        let case = format!("recorded: {recorded}, answered first: {answered_first}");
        assert!(adapter.queued_turn_pending(), "{case}");
        assert!(!adapter.capabilities().queue_holds, "{case}");
        let next = adapter.prepare_queued_turn().unwrap();
        assert_eq!(written(&next), ["before"], "{case}");
        assert_eq!(listed(&next), Some(vec!["since"]), "{case}");
    }
}

/// Only what was written since the latest Stop goes: with nothing written, or
/// another Stop after it, the queue waits for the reader.
#[test]
fn a_recorded_stop_leaves_what_came_before_it_waiting() {
    for stopped_again in [false, true] {
        let mut adapter = at_work();
        queue(&mut adapter, "before", PromptMode::Queue, true);
        let stop = adapter.interrupt_by_reader().unwrap();
        accept(&mut adapter, &stop);
        if stopped_again {
            adapter
                .command(Command::Prompt {
                    text: "since".into(),
                    attachments: Vec::new(),
                    mode: PromptMode::Queue,
                })
                .unwrap();
            adapter.interrupt_by_reader().unwrap();
        }
        end_stopped_turn(&mut adapter, true);
        assert!(!adapter.queued_turn_pending(), "{stopped_again}");
        assert!(!adapter.activity.is_busy(), "{stopped_again}");
        assert!(adapter.capabilities().queue_holds, "{stopped_again}");
    }
}

/// Taking back what was written since the Stop, as to rewrite it, takes back
/// the word it gave for what waited before it.
#[test]
fn a_message_written_since_a_stop_and_taken_back_leaves_the_rest_waiting() {
    for recorded in [true, false] {
        let mut adapter = at_work();
        queue(&mut adapter, "before", PromptMode::Queue, true);
        let stop = adapter.interrupt_by_reader().unwrap();
        accept(&mut adapter, &stop);
        let mut since = Vec::new();
        for text in ["since", "and since"] {
            adapter
                .command(Command::Prompt {
                    text: text.into(),
                    attachments: Vec::new(),
                    mode: PromptMode::Queue,
                })
                .unwrap();
            since.push(adapter.held.last().unwrap().input.preview.id.clone());
        }
        for (id, holds) in since.into_iter().zip([false, true]) {
            adapter.command(Command::RemoveQueued { id }).unwrap();
            assert_eq!(adapter.capabilities().queue_holds, holds, "{recorded}");
        }
        end_stopped_turn(&mut adapter, recorded);
        assert!(!adapter.queued_turn_pending(), "{recorded}");
        assert!(adapter.capabilities().queue_holds, "{recorded}");
        assert_eq!(recovery_texts(&adapter), ["before"], "{recorded}");
    }
}

/// A background agent's question outlasts the turn a Stop ended, and a
/// message written meanwhile waits for its answer, not for good.
#[test]
fn a_message_written_beside_a_question_a_stop_left_goes_once_it_is_answered() {
    let mut adapter = at_work();
    adapter
        .receive(
            json!({"type":"control_request","request_id":"background-1","request":{
            "subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"tool-1",
            "input":{"command":"true"}}}),
        )
        .unwrap();
    let stop = adapter.interrupt_by_reader().unwrap();
    accept(&mut adapter, &stop);
    end_stopped_turn(&mut adapter, true);
    assert!(adapter.activity.is_busy(), "the question is still open");
    adapter
        .command(Command::Prompt {
            text: "since".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    assert!(!adapter.queued_turn_pending());
    adapter
        .command(Command::Answer {
            request_id: "background-1".into(),
            action: chat::DENY.into(),
            answers: Vec::new(),
        })
        .unwrap();
    assert!(adapter.queued_turn_pending());
    assert_eq!(written(&adapter.prepare_queued_turn().unwrap()), ["since"]);
}

/// Where Claude Code goes idle after a Stop without emitting a `result`,
/// what was written since that Stop still goes, and what came before without
/// anything written since still waits for the reader.
#[test]
fn a_message_written_while_a_turn_stops_goes_when_claude_goes_idle_without_a_result() {
    for (recorded, wrote_since) in [(true, true), (false, true), (true, false), (false, false)] {
        let mut adapter = at_work();
        queue(&mut adapter, "before", PromptMode::Queue, true);
        let stop = adapter.interrupt_by_reader().unwrap();
        accept(&mut adapter, &stop);
        if wrote_since {
            adapter
                .command(Command::Prompt {
                    text: "since".into(),
                    attachments: Vec::new(),
                    mode: PromptMode::Queue,
                })
                .unwrap();
        }
        if recorded {
            adapter
                .receive(json!({"type":"user","uuid":"stop-record",
                    "message":{"role":"user","content":[
                        {"type":"text","text":"[Request interrupted by user]"}]}}))
                .unwrap();
        }
        adapter
            .receive(json!({"type":"system","subtype":"session_state_changed","state":"idle"}))
            .unwrap();
        adapter.expire_idle_prompt().unwrap();
        let case = format!("recorded: {recorded}, wrote_since: {wrote_since}");
        if wrote_since {
            assert!(adapter.queued_turn_pending(), "{case}");
            assert!(!adapter.capabilities().queue_holds, "{case}");
            let next = adapter.prepare_queued_turn().unwrap();
            assert_eq!(written(&next), ["before"], "{case}");
            assert_eq!(listed(&next), Some(vec!["since"]), "{case}");
        } else {
            assert!(!adapter.queued_turn_pending(), "{case}");
            assert!(!adapter.activity.is_busy(), "{case}");
            assert!(adapter.capabilities().queue_holds, "{case}");
            assert_eq!(recovery_texts(&adapter), ["before"], "{case}");
        }
    }
}

/// When Claude Code answers a Stop after the turn's result without recording
/// the Stop, taking back what was written since Stop—or leaving a background
/// question open—still honors whether anything written since Stop remains.
#[test]
fn a_deferred_stop_answer_honors_written_since_stop_across_removal_and_questions() {
    // Written since Stop, result arrives first, then written-since message is
    // removed before Stop's control_response arrives -> earlier message stays held.
    let mut adapter = at_work();
    queue(&mut adapter, "before", PromptMode::Queue, true);
    let stop = adapter.interrupt_by_reader().unwrap();
    adapter
        .command(Command::Prompt {
            text: "since".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    let since_id = adapter.held.last().unwrap().input.preview.id.clone();
    end_stopped_turn(&mut adapter, false);
    adapter
        .command(Command::RemoveQueued { id: since_id })
        .unwrap();
    accept(&mut adapter, &stop);
    assert!(!adapter.queued_turn_pending());
    assert!(adapter.capabilities().queue_holds);
    assert_eq!(recovery_texts(&adapter), ["before"]);

    // Same late Stop answer with a pending background question.
    for wrote_since in [true, false] {
        let mut adapter = at_work();
        queue(&mut adapter, "before", PromptMode::Queue, true);
        adapter
            .receive(
                json!({"type":"control_request","request_id":"background-1","request":{
                "subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"tool-1",
                "input":{"command":"true"}}}),
            )
            .unwrap();
        let stop = adapter.interrupt_by_reader().unwrap();
        if wrote_since {
            adapter
                .command(Command::Prompt {
                    text: "since".into(),
                    attachments: Vec::new(),
                    mode: PromptMode::Queue,
                })
                .unwrap();
        }
        end_stopped_turn(&mut adapter, false);
        accept(&mut adapter, &stop);
        assert!(!adapter.queued_turn_pending(), "{wrote_since}");
        assert!(adapter.activity.is_busy(), "{wrote_since}");
        adapter
            .command(Command::Answer {
                request_id: "background-1".into(),
                action: chat::DENY.into(),
                answers: Vec::new(),
            })
            .unwrap();
        if wrote_since {
            assert!(adapter.queued_turn_pending());
            let next = adapter.prepare_queued_turn().unwrap();
            assert_eq!(written(&next), ["before"]);
            assert_eq!(listed(&next), Some(vec!["since"]));
        } else {
            assert!(!adapter.queued_turn_pending());
            assert!(adapter.capabilities().queue_holds);
            assert_eq!(recovery_texts(&adapter), ["before"]);
        }
    }
}

/// The reader stops again after writing: that holds everything once more.
#[test]
fn a_second_stop_holds_what_the_message_between_them_let_go() {
    let mut adapter = working();
    let first = queue(&mut adapter, "first", PromptMode::Steer, true);
    adapter.interrupt_by_reader().unwrap();
    queue(&mut adapter, "between", PromptMode::Queue, true);
    adapter.interrupt_by_reader().unwrap();
    assert!(
        lifecycle(&mut adapter, &first, "cancelled")
            .writes
            .is_empty()
    );
    assert_eq!(adapter.held.len(), 2);
    assert!(adapter.capabilities().queue_holds);
}

/// A reset leaves nothing of the queue to say what order it was in.
#[test]
fn messages_a_stop_is_still_withdrawing_keep_their_order_over_a_reset() {
    let mut adapter = working();
    let texts: Vec<String> = (0..8).map(|number| format!("message {number}")).collect();
    for text in &texts {
        queue(&mut adapter, text, PromptMode::Steer, true);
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

/// Locally buffered Queue messages survive `/clear` and start in the new
/// conversation once `/clear`'s turn finishes, and can be removed locally.
#[test]
fn messages_queued_behind_a_clear_wait_for_the_next_conversation() {
    let mut adapter = working();
    queue(&mut adapter, "first", PromptMode::Queue, true);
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

    end_turn(&mut adapter);
    assert!(adapter.queued_turn_pending());
    let started = adapter.prepare_queued_turn().unwrap();
    assert_eq!(written(&started), ["first"]);
    assert_eq!(listed(&started), Some(vec!["second"]));
    assert!(started.events.iter().any(|event| matches!(
        event,
        Event::Item(item) if matches!(&item.content, ItemContent::Text { text, .. } if text == "first")
    )));

    let taken = adapter
        .command(Command::RemoveQueued { id: second.clone() })
        .unwrap();
    assert!(taken.writes.is_empty());
    assert_eq!(removals(&taken), [(second.as_str(), true)]);
    assert_eq!(listed(&taken), Some(vec![]));
    assert!(adapter.held.is_empty());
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
    assert!(adapter.capabilities().queue_holds);
}

#[test]
fn send_now_starts_a_turn_with_the_first_message_a_stop_left() {
    let (mut adapter, _) = stopped();
    let sent = adapter.command(Command::SendQueuedNow).unwrap();
    assert_eq!(written(&sent), ["first"]);
    assert_eq!(sent.writes[0]["priority"], "next");
    assert_eq!(listed(&sent), Some(vec!["second"]));
    assert!(adapter.activity.is_busy());
    assert!(!adapter.capabilities().queue_holds);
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
    let id = queue(&mut adapter, "first", PromptMode::Steer, true);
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

fn provider_error_items(step: &Step) -> Vec<(&str, &str)> {
    step.events
        .iter()
        .filter_map(|event| match event {
            Event::Item(item) => chat::failure::provider_error_text(Provider::Claude, item)
                .map(|body| (item.id.as_str(), body)),
            _ => None,
        })
        .collect()
}

fn step_errors(step: &Step) -> Vec<&str> {
    step.events
        .iter()
        .filter_map(|event| match event {
            Event::Error { message, .. } => Some(message.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn sign_in_failure_holds_buffered_queue_and_withdraws_steer_without_double_send() {
    const LIMIT: &str = "Failed to authenticate: this login reached its time limit and cannot be renewed. Run `claude auth login` to sign in again";
    let auth_assistant = |uuid: &str| json!({"type":"assistant","uuid":uuid,"error":"authentication_failed","message":{"id":uuid,"role":"assistant","model":"<synthetic>","content":[{"type":"text","text":LIMIT}]}});

    // Assistant + result authentication failure holds buffered Queue locally
    // and cancels an unconsumed Steer, moving it to held only on confirmation.
    let mut adapter = working();
    let steer = queue(&mut adapter, "mid-turn steer", PromptMode::Steer, true);
    queue(&mut adapter, "next turn task", PromptMode::Queue, true);
    let said = adapter.receive(auth_assistant("a-auth")).unwrap();
    assert_eq!(written(&said), ["cancel_async_message"]);
    assert_eq!(said.writes[0]["request"]["message_uuid"], steer.as_str());
    assert!(said.writes[0]["request"].get("_cagents_hold").is_none());
    assert!(adapter.capabilities().queue_holds);

    let ended = adapter
        .receive(json!({"type":"result","uuid":"auth-r1","subtype":"success","is_error":true,"result":LIMIT}))
        .unwrap();
    assert!(ended.writes.is_empty(), "no duplicate cancel or Turn 2");
    assert!(!adapter.queued_turn_pending());
    assert!(!adapter.activity.is_busy());
    assert!(adapter.capabilities().queue_holds);
    assert!(
        provider_error_items(&ended).is_empty(),
        "assistant error item must not be duplicated on result"
    );

    let gone = lifecycle(&mut adapter, &steer, "cancelled");
    assert_eq!(
        listed(&gone),
        Some(vec!["mid-turn steer", "next turn task"])
    );
    assert!(removals(&gone).is_empty());
    let recovered: Vec<_> = adapter
        .recovery_queue()
        .unwrap()
        .into_iter()
        .map(|message| message.text)
        .collect();
    assert_eq!(recovered, ["mid-turn steer", "next turn task"]);

    // If an in-flight Steer already started before cancel_async_message landed,
    // it must never be moved to held or sent twice.
    let mut adapter = working();
    let steer = queue(&mut adapter, "already started", PromptMode::Steer, true);
    queue(&mut adapter, "waiting behind", PromptMode::Queue, true);
    let said = adapter.receive(auth_assistant("a-auth-2")).unwrap();
    let cancel_id = string(&said.writes[0], "request_id").to_owned();
    lifecycle(&mut adapter, &steer, "started");
    let kept = adapter
        .receive(json!({"type":"control_response","response":{"subtype":"success","request_id":cancel_id,"response":{"cancelled":false,"message_uuid":steer}}}))
        .unwrap();
    assert!(removals(&kept).is_empty());
    assert_eq!(
        adapter
            .held
            .iter()
            .map(|held| held.input.preview.text.as_str())
            .collect::<Vec<_>>(),
        ["waiting behind"]
    );
    assert!(adapter.capabilities().queue_holds);

    // Result-only sign-in failure holds buffered Queue and emits a persistent
    // mark_provider_error item.
    let mut adapter = working();
    queue(&mut adapter, "after sign-in", PromptMode::Queue, true);
    let ended = adapter
        .receive(json!({"type":"result","uuid":"auth-only","subtype":"error_during_execution","is_error":true,"result":"Not logged in · Please run /login"}))
        .unwrap();
    assert!(ended.writes.is_empty());
    assert!(!adapter.queued_turn_pending());
    assert!(!adapter.activity.is_busy());
    assert!(adapter.capabilities().queue_holds);
    assert_eq!(
        provider_error_items(&ended),
        [(
            "claude-result-error:auth-only:0",
            "Not logged in · Please run /login"
        )]
    );
    let error_item = ended
        .events
        .iter()
        .find_map(|event| match event {
            Event::Item(item) if item.id == "claude-result-error:auth-only:0" => Some(item),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        chat::failure::provider_error_carrier(Provider::Claude, error_item),
        Some("claude-result-error:auth-only")
    );
}

#[test]
fn usage_limit_holds_buffered_queue_for_explicit_and_neutral_prose() {
    for (uuid, text) in [
        ("rl-explicit", "You've hit your limit · resets 5pm (UTC)"),
        ("rl-neutral", "Please try again later"),
    ] {
        let mut adapter = working();
        queue(&mut adapter, "after limit", PromptMode::Queue, true);
        let said = adapter
            .receive(json!({"type":"assistant","uuid":uuid,"error":"rate_limit","message":{"id":uuid,"role":"assistant","model":"<synthetic>","content":[{"type":"text","text":text}]}}))
            .unwrap();
        assert!(said.writes.is_empty());
        assert!(adapter.capabilities().queue_holds);

        let ended = adapter
            .receive(json!({"type":"result","uuid":format!("{uuid}-res"),"subtype":"success","is_error":true,"result":text}))
            .unwrap();
        assert!(ended.writes.is_empty());
        assert!(!adapter.queued_turn_pending());
        assert!(!adapter.activity.is_busy());
        assert!(adapter.capabilities().queue_holds);
        assert_eq!(
            step_errors(&ended),
            [chat::failure::claude_error_report("rate_limit", text).as_str()]
        );
        assert!(
            provider_error_items(&ended).is_empty(),
            "assistant error item must not be duplicated on result"
        );
    }
}

#[test]
fn login_recovered_keeps_queue_held_and_reader_controls_work_without_double_send() {
    const LIMIT: &str = "Failed to authenticate: this login reached its time limit and cannot be renewed. Run `claude auth login` to sign in again";
    let report = chat::failure::claude_error_report("authentication_failed", LIMIT);
    let mut adapter = working();
    let first = queue(&mut adapter, "first", PromptMode::Queue, true);
    let second = queue(&mut adapter, "second", PromptMode::Queue, true);
    adapter
        .receive(json!({"type":"assistant","uuid":"a-auth","error":"authentication_failed","message":{"id":"a-auth","role":"assistant","model":"<synthetic>","content":[{"type":"text","text":LIMIT}]}}))
        .unwrap();
    adapter
        .receive(json!({"type":"result","uuid":"r-auth","subtype":"success","is_error":true,"result":LIMIT}))
        .unwrap();
    assert!(!adapter.activity.is_busy());
    assert!(adapter.capabilities().queue_holds);

    let asked = adapter
        .command(Command::ResumeAfterLogin {
            failure: report.clone(),
            expected: None,
        })
        .unwrap();
    let request_id = string(&asked.writes[0], "request_id").to_owned();
    let checked = adapter
        .receive(json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":{"rate_limits_available":false}}}))
        .unwrap();
    assert_eq!(checked.events, [Event::LoginRecovered { failure: report }]);
    assert!(
        checked.writes.is_empty(),
        "nothing is auto-sent on login recovery"
    );
    assert!(adapter.capabilities().queue_holds);
    assert_eq!(adapter.held.len(), 2);

    let taken = adapter
        .command(Command::RemoveQueued { id: second.clone() })
        .unwrap();
    assert!(taken.writes.is_empty());
    assert_eq!(removals(&taken), [(second.as_str(), true)]);
    assert_eq!(listed(&taken), Some(vec!["first"]));
    assert!(adapter.capabilities().queue_holds);

    let sent = adapter.command(Command::SendQueuedNow).unwrap();
    assert_eq!(written(&sent), ["first"]);
    assert_eq!(sent.writes[0]["uuid"], first.as_str());
    assert_eq!(listed(&sent), Some(vec![]));
    assert!(adapter.activity.is_busy());
    assert!(!adapter.capabilities().queue_holds);
    assert!(adapter.held.is_empty());
}

#[test]
fn ordinary_failure_auto_advances_buffered_queue_and_emits_persistent_result_error_item() {
    // Result-only ordinary failure emits a persistent error item and reserves
    // the next buffered Queue turn.
    let mut adapter = working();
    let next_id = queue(&mut adapter, "try again", PromptMode::Queue, true);
    let ended = adapter
        .receive(json!({"type":"result","uuid":"ord-1","subtype":"error_during_execution","is_error":true,"errors":["API Error: 529 overloaded"]}))
        .unwrap();
    assert!(!adapter.capabilities().queue_holds);
    assert!(adapter.queued_turn_pending());
    assert!(adapter.activity.is_busy());
    assert_eq!(
        provider_error_items(&ended),
        [("claude-result-error:ord-1:0", "API Error: 529 overloaded")]
    );
    assert_eq!(step_errors(&ended), ["API Error: 529 overloaded"]);

    let started = adapter.prepare_queued_turn().unwrap();
    assert!(!adapter.queued_turn_pending());
    assert_eq!(written(&started), ["try again"]);
    assert_eq!(started.writes[0]["uuid"], next_id.as_str());
    assert_eq!(listed(&started), Some(vec![]));
    assert!(started.events.contains(&Event::TurnStarted));
    assert!(adapter.held.is_empty());

    // Deferring on actor shutdown releases busy reservation while retaining
    // the buffered queue for recovery.
    let mut adapter = working();
    queue(&mut adapter, "recover on close", PromptMode::Queue, true);
    adapter
        .receive(json!({"type":"result","uuid":"ord-close","subtype":"error_during_execution","is_error":true,"errors":["API Error: 529 overloaded"]}))
        .unwrap();
    assert!(adapter.queued_turn_pending());
    adapter.defer_queued_turn();
    assert!(!adapter.queued_turn_pending());
    assert!(!adapter.activity.is_busy());
    let recovered: Vec<_> = adapter
        .recovery_queue()
        .unwrap()
        .into_iter()
        .map(|message| message.text)
        .collect();
    assert_eq!(recovered, ["recover on close"]);

    // Assistant error frame + matching result failure does not duplicate the
    // transcript error item and still auto-advances on ordinary failure.
    let mut adapter = working();
    queue(&mut adapter, "continue", PromptMode::Queue, true);
    let said = adapter
        .receive(json!({"type":"assistant","uuid":"a-500","error":"server_error","message":{"id":"a-500","role":"assistant","model":"<synthetic>","content":[{"type":"text","text":"API Error: 500 Internal server error"}]}}))
        .unwrap();
    assert_eq!(
        provider_error_items(&said),
        [("a-500:0", "API Error: 500 Internal server error")]
    );
    assert!(!adapter.capabilities().queue_holds);
    let ended = adapter
        .receive(json!({"type":"result","uuid":"ord-2","subtype":"success","is_error":true,"result":"API Error: 500 Internal server error"}))
        .unwrap();
    assert!(provider_error_items(&ended).is_empty());
    assert!(adapter.queued_turn_pending());

    // If prepare_queued_turn fails to send (e.g. a deleted attachment), it
    // holds the message for the reader with an error and idle status.
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("missing.txt");
    std::fs::write(&path, "hello").unwrap();
    let mut adapter = working();
    adapter
        .send_prompt(
            "use file".into(),
            vec![Attachment::file(path.clone())],
            PromptMode::Queue,
        )
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    end_turn(&mut adapter);
    assert!(adapter.queued_turn_pending());
    let failed = adapter.prepare_queued_turn().unwrap();
    assert!(failed.writes.is_empty());
    assert!(!adapter.activity.is_busy());
    assert!(adapter.capabilities().queue_holds);
    assert_eq!(adapter.held.len(), 1);
    assert!(!step_errors(&failed).is_empty());
    assert!(
        failed
            .events
            .iter()
            .any(|event| matches!(event, Event::Status { busy: false, .. }))
    );
}

fn ready_idle() -> Claude {
    let mut adapter = Claude {
        ready: true,
        ..Default::default()
    };
    adapter
        .receive(json!({
            "type": "system",
            "subtype": "init",
            "claude_code_version": "2.1.325",
            "capabilities": ["interrupt_send_now_v1"],
            "commands": [{"name": "compact", "description": "Compact conversation"}],
        }))
        .unwrap();
    adapter
}

fn fail_auth(adapter: &mut Claude, prefix: &str) {
    const LIMIT: &str = "Failed to authenticate: this login reached its time limit and cannot be renewed. Run `claude auth login` to sign in again";
    adapter
        .receive(json!({
            "type": "assistant",
            "uuid": format!("{prefix}-a"),
            "error": "authentication_failed",
            "message": {
                "id": format!("{prefix}-a"),
                "role": "assistant",
                "model": "<synthetic>",
                "content": [{"type": "text", "text": LIMIT}]
            }
        }))
        .unwrap();
    adapter
        .receive(json!({
            "type": "result",
            "uuid": format!("{prefix}-r"),
            "subtype": "success",
            "is_error": true,
            "result": LIMIT,
        }))
        .unwrap();
}

fn task_notification_user(uuid: &str, task: &str, summary: &str) -> Value {
    json!({
        "type": "user",
        "uuid": uuid,
        "origin": {"kind": "task-notification"},
        "message": {
            "role": "user",
            "content": format!("<task-notification><task-id>{task}</task-id><status>completed</status><summary>{summary}</summary></task-notification>")
        }
    })
}

fn recovery_texts(adapter: &Claude) -> Vec<String> {
    adapter
        .recovery_queue()
        .unwrap()
        .into_iter()
        .map(|message| message.text)
        .collect()
}

#[test]
fn for_sign_in_vs_for_reader_precedence() {
    const AUTH: &str = "Not logged in · Please run /login";

    // Sign-in failure uses ForSignIn; a reader Stop upgrades both buffered
    // messages and in-flight steers to ForReader.
    let mut adapter = working();
    let steer = queue(&mut adapter, "steer", PromptMode::Steer, true);
    queue(&mut adapter, "p1", PromptMode::Queue, true);
    queue(&mut adapter, "p2", PromptMode::Queue, true);
    adapter
        .receive(json!({
            "type": "assistant",
            "uuid": "auth-1",
            "error": "authentication_failed",
            "message": {"id": "auth-1", "role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": AUTH}]}
        }))
        .unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);
    assert_eq!(adapter.submissions[&steer].hold, Some(Hold::ForSignIn));
    assert!(adapter.capabilities().queue_holds);

    adapter.interrupt_by_reader().unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForReader);
    assert_eq!(adapter.submissions[&steer].hold, Some(Hold::ForReader));
    assert!(adapter.capabilities().queue_holds);

    // A subsequent sign-in failure must never downgrade ForReader to ForSignIn.
    adapter
        .receive(json!({
            "type": "result",
            "uuid": "auth-r1",
            "subtype": "success",
            "is_error": true,
            "result": AUTH,
        }))
        .unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForReader);
    assert_eq!(adapter.submissions[&steer].hold, Some(Hold::ForReader));

    // A usage limit upgrades ForSignIn to ForUsageLimit.
    let mut adapter = working();
    queue(&mut adapter, "p1", PromptMode::Queue, true);
    adapter
        .receive(json!({
            "type": "assistant",
            "uuid": "auth-2",
            "error": "authentication_failed",
            "message": {"id": "auth-2", "role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": AUTH}]}
        }))
        .unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);
    assert!(!adapter.limit_held_queue());
    adapter
        .receive(json!({
            "type": "result",
            "uuid": "rl-1",
            "subtype": "success",
            "is_error": true,
            "result": "You've hit your limit · resets 5pm (UTC)",
        }))
        .unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForUsageLimit);
    assert!(adapter.capabilities().queue_holds);
    assert!(adapter.limit_held_queue());

    // A native stop upgrades ForSignIn to ForReader too.
    let mut adapter = working();
    queue(&mut adapter, "p1", PromptMode::Queue, true);
    adapter
        .receive(json!({
            "type": "assistant",
            "uuid": "auth-3",
            "error": "authentication_failed",
            "message": {"id": "auth-3", "role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": AUTH}]}
        }))
        .unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);
    adapter
        .receive(json!({
            "type": "user",
            "uuid": "stop-rec",
            "message": {"role": "user", "content": "[Request interrupted by user]"},
        }))
        .unwrap();
    end_turn(&mut adapter);
    assert_eq!(adapter.held_state, BufferedState::ForReader);
    assert!(adapter.capabilities().queue_holds);
}

#[test]
fn replayed_user_turn_releases_for_sign_in_and_runs_queue_once_each() {
    let mut adapter = ready_idle();
    send(&mut adapter, "Turn 1");
    assert!(adapter.turn_is_user_prompt);
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    queue(&mut adapter, "P2", PromptMode::Queue, true);
    fail_auth(&mut adapter, "t1");
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);
    assert!(adapter.capabilities().queue_holds);
    assert!(!adapter.queued_turn_pending());

    // Submitting a replay must NOT eagerly release ForSignIn before it finishes.
    let replay = send(&mut adapter, "Turn 1 replay");
    assert_eq!(written(&replay), ["Turn 1 replay"]);
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);
    assert!(adapter.capabilities().queue_holds);

    // Once the replayed user turn succeeds, ForSignIn releases and P1 then P2
    // auto-advance once each in order.
    let ended = end_turn(&mut adapter);
    assert_eq!(adapter.held_state, BufferedState::NextTurn);
    assert!(!adapter.capabilities().queue_holds);
    assert!(adapter.queued_turn_pending());
    assert!(ended.events.iter().any(|event| matches!(
        event,
        Event::Capabilities(capabilities) if !capabilities.queue_holds
    )));

    let p1 = adapter.prepare_queued_turn().unwrap();
    assert_eq!(written(&p1), ["P1"]);
    assert_eq!(listed(&p1), Some(vec!["P2"]));
    let Some(crate::chat::protocol::HeldPrompt::Turn(seq1)) = p1.held_prompt else {
        panic!("expected HeldPrompt::Turn for P1");
    };
    adapter.queued_turn_written(seq1);
    end_turn(&mut adapter);
    assert!(adapter.queued_turn_pending());

    let p2 = adapter.prepare_queued_turn().unwrap();
    assert_eq!(written(&p2), ["P2"]);
    assert_eq!(listed(&p2), Some(vec![]));
    let Some(crate::chat::protocol::HeldPrompt::Turn(seq2)) = p2.held_prompt else {
        panic!("expected HeldPrompt::Turn for P2");
    };
    adapter.queued_turn_written(seq2);
    end_turn(&mut adapter);
    assert!(!adapter.queued_turn_pending());
    assert!(!adapter.activity.is_busy());
    assert!(adapter.held.is_empty());
}

#[test]
fn rejected_failed_or_idle_expired_replay_keeps_for_sign_in_held() {
    // Rejected replay (`command_lifecycle: refused`) keeps ForSignIn held.
    let mut adapter = ready_idle();
    send(&mut adapter, "Turn 1");
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    queue(&mut adapter, "P2", PromptMode::Queue, true);
    fail_auth(&mut adapter, "rej");

    let replay = send(&mut adapter, "Turn 1 replay");
    let replay_id = string(&replay.writes[0], "uuid").to_owned();
    let refused = lifecycle(&mut adapter, &replay_id, "refused");
    assert!(refused.writes.is_empty());
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);
    assert!(!adapter.queued_turn_pending());
    assert!(!adapter.activity.is_busy());
    assert_eq!(recovery_texts(&adapter), ["P1", "P2"]);

    // Second sign-in failure keeps ForSignIn held.
    send(&mut adapter, "Turn 1 replay 2");
    fail_auth(&mut adapter, "again");
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);
    assert!(!adapter.queued_turn_pending());
    assert!(!adapter.activity.is_busy());
    assert_eq!(recovery_texts(&adapter), ["P1", "P2"]);

    // Idle expiry keeps ForSignIn held instead of firing P1.
    let replay3 = send(&mut adapter, "Turn 1 replay 3");
    let replay3_id = string(&replay3.writes[0], "uuid").to_owned();
    lifecycle(&mut adapter, &replay3_id, "queued");
    adapter
        .receive(json!({"type":"system","subtype":"session_state_changed","state":"idle"}))
        .unwrap();
    let expired = adapter.expire_idle_prompt().unwrap();
    assert!(expired.writes.is_empty());
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);
    assert!(!adapter.queued_turn_pending());
    assert!(!adapter.activity.is_busy());
    assert_eq!(recovery_texts(&adapter), ["P1", "P2"]);
}

#[test]
fn non_user_turns_do_not_release_for_sign_in_or_for_reader() {
    let mut adapter = ready_idle();
    send(&mut adapter, "Turn 1");
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    queue(&mut adapter, "P2", PromptMode::Queue, true);
    fail_auth(&mut adapter, "t1");
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);

    // `/compact` finishing does not release ForSignIn.
    adapter.command(Command::Compact).unwrap();
    assert!(!adapter.turn_is_user_prompt);
    end_turn(&mut adapter);
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);
    assert!(!adapter.queued_turn_pending());
    assert!(adapter.capabilities().queue_holds);

    // Correlated `command_for_run` finishing does not release ForSignIn.
    adapter
        .command_for_run(
            crate::model::RunId::new(),
            Command::Prompt {
                text: "automated check".into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    assert!(!adapter.turn_is_user_prompt);
    end_turn(&mut adapter);
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);
    assert!(!adapter.queued_turn_pending());

    // Autonomous `<task-notification>` turn finishing does not release ForSignIn.
    adapter
        .receive(task_notification_user("tn-1", "task-1", "Background done"))
        .unwrap();
    adapter
        .receive(json!({"type":"system","subtype":"session_state_changed","state":"running"}))
        .unwrap();
    end_turn(&mut adapter);
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);
    assert!(!adapter.queued_turn_pending());
    assert_eq!(recovery_texts(&adapter), ["P1", "P2"]);

    // Autonomous turn while ForReader also keeps [P1, P2] held.
    let (mut stopped_adapter, _) = stopped();
    stopped_adapter
        .receive(task_notification_user("tn-2", "task-2", "Background done"))
        .unwrap();
    stopped_adapter
        .receive(json!({"type":"system","subtype":"session_state_changed","state":"running"}))
        .unwrap();
    end_turn(&mut stopped_adapter);
    assert_eq!(stopped_adapter.held_state, BufferedState::ForReader);
    assert!(!stopped_adapter.queued_turn_pending());
    assert_eq!(recovery_texts(&stopped_adapter), ["first", "second"]);
}

/// Signing in while the chat is idle sends what waits, in order, whatever the
/// turn that failed was. That turn's own prompt is not sent again.
#[test]
fn login_recovered_releases_the_queue_whichever_turn_failed() {
    for own_prompt in [false, true] {
        let mut adapter = ready_idle();
        if own_prompt {
            send(&mut adapter, "User prompt");
        } else {
            adapter.command(Command::Compact).unwrap();
        }
        queue(&mut adapter, "P1", PromptMode::Queue, true);
        queue(&mut adapter, "P2", PromptMode::Queue, true);
        fail_auth(&mut adapter, "failed");
        assert_eq!(adapter.held_state, BufferedState::ForSignIn);

        adapter.login_recovered();
        assert_eq!(adapter.held_state, BufferedState::NextTurn);
        assert!(adapter.queued_turn_pending());
        assert!(adapter.activity.is_busy());
        // Hearing of it again starts nothing more.
        adapter.login_recovered();
        let prepared = adapter.prepare_queued_turn().unwrap();
        assert!(!adapter.queued_turn_pending());
        assert!(matches!(
            prepared.events.first(),
            Some(Event::QueueChanged(messages)) if messages.len() == 1 && messages[0].text == "P2"
        ));
        assert!(prepared.events.iter().any(|event| matches!(
            event,
            Event::Capabilities(capabilities) if !capabilities.queue_holds
        )));
        assert_eq!(written(&prepared), ["P1"]);
        let Some(crate::chat::protocol::HeldPrompt::Turn(first)) = prepared.held_prompt else {
            panic!("expected HeldPrompt::Turn for P1");
        };
        adapter.queued_turn_written(first);
        end_turn(&mut adapter);
        assert_eq!(written(&adapter.prepare_queued_turn().unwrap()), ["P2"]);
    }
}

#[test]
fn held_prompt_turn_custody_pre_and_post_stdin_write_and_idle_close() {
    let mut adapter = ready_idle();
    send(&mut adapter, "Turn 1");
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    queue(&mut adapter, "P2", PromptMode::Queue, true);
    end_turn(&mut adapter);
    assert!(adapter.queued_turn_pending());

    let staged = adapter.prepare_queued_turn().unwrap();
    let Some(crate::chat::protocol::HeldPrompt::Turn(seq)) = staged.held_prompt else {
        panic!("expected HeldPrompt::Turn receipt");
    };
    assert_eq!(staged.writes[0]["type"], "user");
    assert!(matches!(
        staged.events.first(),
        Some(Event::QueueChanged(messages)) if messages.len() == 1 && messages[0].text == "P2"
    ));

    // Before stdin flush completes, recovery_queue retains both [P1, P2].
    assert_eq!(recovery_texts(&adapter), ["P1", "P2"]);

    // Once stdin accepts the final byte, P1 is never recovered again; only P2 remains.
    adapter.queued_turn_written(seq);
    assert_eq!(recovery_texts(&adapter), ["P2"]);

    // Idle close while held for reader or sign-in recovers [P1, P2] without sending.
    let (stopped_adapter, _) = stopped();
    assert_eq!(recovery_texts(&stopped_adapter), ["first", "second"]);
    let mut sign_in_adapter = ready_idle();
    send(&mut sign_in_adapter, "Turn 1");
    queue(&mut sign_in_adapter, "P1", PromptMode::Queue, true);
    queue(&mut sign_in_adapter, "P2", PromptMode::Queue, true);
    fail_auth(&mut sign_in_adapter, "idle-close");
    assert_eq!(recovery_texts(&sign_in_adapter), ["P1", "P2"]);
}

#[test]
fn autonomous_turn_while_reserved_defers_p1_and_runs_p1_then_p2() {
    // Autonomous session_state_changed: running clears queued_turn_reserved.
    let mut adapter = ready_idle();
    send(&mut adapter, "Turn 1");
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    queue(&mut adapter, "P2", PromptMode::Queue, true);
    end_turn(&mut adapter);
    assert!(adapter.queued_turn_pending());

    adapter
        .receive(json!({"type":"system","subtype":"session_state_changed","state":"running"}))
        .unwrap();
    assert!(!adapter.queued_turn_pending());
    assert!(adapter.activity.is_busy());
    assert_eq!(recovery_texts(&adapter), ["P1", "P2"]);

    // Even if prepare_queued_turn were invoked while a turn is started, it is a safe no-op.
    adapter.queued_turn_reserved = true;
    let noop = adapter.prepare_queued_turn().unwrap();
    assert!(noop.writes.is_empty());
    assert!(noop.events.is_empty());
    assert_eq!(recovery_texts(&adapter), ["P1", "P2"]);

    // When the autonomous turn ends, P1 then P2 run once each in order.
    end_turn(&mut adapter);
    assert!(adapter.queued_turn_pending());
    let p1 = adapter.prepare_queued_turn().unwrap();
    assert_eq!(written(&p1), ["P1"]);
    end_turn(&mut adapter);
    let p2 = adapter.prepare_queued_turn().unwrap();
    assert_eq!(written(&p2), ["P2"]);
    end_turn(&mut adapter);
    assert!(!adapter.queued_turn_pending());
    assert!(adapter.held.is_empty());

    // Autonomous `<task-notification>` arriving while queued_turn_reserved also defers P1.
    let mut adapter = ready_idle();
    send(&mut adapter, "Turn 1");
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    queue(&mut adapter, "P2", PromptMode::Queue, true);
    end_turn(&mut adapter);
    assert!(adapter.queued_turn_pending());

    adapter
        .receive(task_notification_user(
            "tn-auto",
            "task-a",
            "Background finished",
        ))
        .unwrap();
    assert!(!adapter.queued_turn_pending());
    assert!(adapter.activity.is_busy());
    end_turn(&mut adapter);
    assert!(adapter.queued_turn_pending());
    let p1 = adapter.prepare_queued_turn().unwrap();
    assert_eq!(written(&p1), ["P1"]);
}

#[test]
fn untagged_autonomous_result_preserves_unreceived_p1_and_waits_for_p1_before_p2() {
    for p1_queued_during_autonomous in [false, true] {
        let mut adapter = ready_idle();
        send(&mut adapter, "Turn 1");
        let p1_id = queue(&mut adapter, "P1", PromptMode::Queue, true);
        queue(&mut adapter, "P2", PromptMode::Queue, true);
        end_turn(&mut adapter);

        let p1 = adapter.prepare_queued_turn().unwrap();
        let Some(crate::chat::protocol::HeldPrompt::Turn(seq)) = p1.held_prompt else {
            panic!("expected HeldPrompt::Turn");
        };
        adapter.queued_turn_written(seq);
        assert_eq!(adapter.turn_prompt.as_deref(), Some(p1_id.as_str()));
        assert!(!adapter.turn_prompt_received);

        // Claude starts an autonomous background-task turn before running P1.
        adapter
            .receive(task_notification_user("tn-race", "bg-1", "Done"))
            .unwrap();
        if p1_queued_during_autonomous {
            lifecycle(&mut adapter, &p1_id, "queued");
            assert!(
                adapter.queued.is_empty(),
                "PromptMode::Send must never enter self.queued"
            );
            assert!(adapter.turn_prompt_queued);
        }
        adapter
            .receive(json!({
                "type": "assistant",
                "uuid": "auto-a",
                "message": {"id": "auto-a", "role": "assistant", "content": [{"type": "text", "text": "Autonomous update"}]}
            }))
            .unwrap();

        // Untagged result for the autonomous turn must NOT retire P1 or reserve P2.
        let auto_end = adapter
            .receive(json!({"type":"result","uuid":"auto-r","subtype":"success","is_error":false}))
            .unwrap();
        assert!(auto_end.writes.is_empty());
        assert_eq!(adapter.turn_prompt.as_deref(), Some(p1_id.as_str()));
        assert!(!adapter.retired_prompts.iter().any(|id| id == &p1_id));
        assert!(!adapter.queued_turn_pending());
        assert!(adapter.activity.is_busy());
        assert_eq!(recovery_texts(&adapter), ["P2"]);

        // Now P1 runs; its frames must NOT be dropped, and P2 starts only after P1's result.
        lifecycle(&mut adapter, &p1_id, "started");
        assert!(!adapter.turn_prompt_queued);
        let p1_reply = adapter
            .receive(json!({
                "type": "assistant",
                "uuid": "p1-a",
                "command_uuid": p1_id,
                "message": {"id": "p1-a", "role": "assistant", "content": [{"type": "text", "text": "Handled P1"}]}
            }))
            .unwrap();
        assert!(p1_reply.events.iter().any(|event| matches!(
            event,
            Event::Item(item) if matches!(&item.content, ItemContent::Text { text, .. } if text == "Handled P1")
        )));
        adapter
            .receive(json!({
                "type": "result",
                "uuid": "p1-r",
                "command_uuid": p1_id,
                "subtype": "success",
                "is_error": false,
            }))
            .unwrap();
        assert!(adapter.queued_turn_pending());
        let p2 = adapter.prepare_queued_turn().unwrap();
        assert_eq!(written(&p2), ["P2"]);
    }

    // Autonomous turn ending with a blocking failure while P1 is queued must
    // hold P2 without cancelling or dropping P1.
    let mut adapter = ready_idle();
    send(&mut adapter, "Turn 1");
    let p1_id = queue(&mut adapter, "P1", PromptMode::Queue, true);
    queue(&mut adapter, "P2", PromptMode::Queue, true);
    end_turn(&mut adapter);
    let p1 = adapter.prepare_queued_turn().unwrap();
    let Some(crate::chat::protocol::HeldPrompt::Turn(seq)) = p1.held_prompt else {
        panic!("expected HeldPrompt::Turn");
    };
    adapter.queued_turn_written(seq);
    adapter
        .receive(task_notification_user("tn-fail", "bg-2", "Done"))
        .unwrap();
    lifecycle(&mut adapter, &p1_id, "queued");
    assert!(adapter.queued.is_empty());
    let auto_failed = adapter
        .receive(json!({
            "type": "result",
            "uuid": "auto-auth-r",
            "subtype": "error_during_execution",
            "is_error": true,
            "result": "Not logged in · Please run /login",
        }))
        .unwrap();
    assert!(
        auto_failed.writes.is_empty(),
        "P1 is PromptMode::Send and must not be cancelled"
    );
    assert_eq!(adapter.turn_prompt.as_deref(), Some(p1_id.as_str()));
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);
    assert_eq!(recovery_texts(&adapter), ["P2"]);

    // Control 1: replayed `<task-notification>` (`isReplay: true`) must not
    // mark an ordinary turn as autonomous or wedge turn_prompt.
    let mut replay_adapter = ready_idle();
    let step = send(&mut replay_adapter, "Turn 1");
    let id = string(&step.writes[0], "uuid").to_owned();
    queue(&mut replay_adapter, "P2", PromptMode::Queue, true);
    let mut replayed_notice = task_notification_user("tn-replay", "bg-3", "Done");
    replayed_notice["isReplay"] = json!(true);
    replay_adapter.receive(replayed_notice).unwrap();
    assert!(!replay_adapter.autonomous_turn);
    replay_adapter
        .receive(json!({"type":"result","uuid":"rep-r","subtype":"success","is_error":false}))
        .unwrap();
    assert!(replay_adapter.turn_prompt.is_none());
    assert!(
        replay_adapter
            .retired_prompts
            .iter()
            .any(|known| known == &id)
    );
    assert!(replay_adapter.queued_turn_pending());

    // Control 2: on older CLIs without `async_input`, a mid-turn
    // `<task-notification>` must not wedge `turn_prompt` busy.
    let mut legacy = Claude {
        ready: true,
        ..Default::default()
    };
    let legacy_step = send(&mut legacy, "Legacy Turn 1");
    let legacy_id = string(&legacy_step.writes[0], "uuid").to_owned();
    legacy
        .receive(task_notification_user("tn-legacy", "bg-4", "Done"))
        .unwrap();
    assert!(!legacy.autonomous_turn);
    legacy
        .receive(json!({"type":"result","uuid":"leg-r","subtype":"success","is_error":false}))
        .unwrap();
    assert!(legacy.turn_prompt.is_none());
    assert!(
        legacy
            .retired_prompts
            .iter()
            .any(|known| known == &legacy_id)
    );
    assert!(!legacy.activity.is_busy());
}

#[test]
fn handed_over_user_prompt_failing_sign_in_holds_the_rest_until_sign_in() {
    let mut adapter = ready_idle();
    send(&mut adapter, "Turn 1");
    let p1 = queue(&mut adapter, "P1", PromptMode::Queue, true);
    let p2 = queue(&mut adapter, "P2", PromptMode::Queue, true);

    // SendQueuedNow while busy flushes [P1, P2] to wire and interrupts Turn 1.
    let sent_now = adapter.command(Command::SendQueuedNow).unwrap();
    assert_eq!(written(&sent_now), ["P1", "P2"]);
    lifecycle(&mut adapter, &p1, "queued");
    lifecycle(&mut adapter, &p2, "queued");
    // Turn 1 makes way and hands over to [P1, P2].
    adapter
        .receive(json!({
            "type": "result",
            "uuid": "t1-handover",
            "subtype": "success",
            "is_error": false,
            "terminal_reason": "aborted_tools",
        }))
        .unwrap();
    assert!(adapter.hand_over.is_some());
    assert!(adapter.turn_prompt.is_none());

    // P1 starts as the handed-over turn -> turn_is_user_prompt must be true.
    lifecycle(&mut adapter, &p1, "started");
    assert_eq!(adapter.turn_prompt.as_deref(), Some(p1.as_str()));
    assert!(adapter.turn_is_user_prompt);

    // P1 fails with a sign-in error -> P2 is withdrawn and held in ForSignIn.
    fail_auth(&mut adapter, "handover");
    lifecycle(&mut adapter, &p2, "cancelled");
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);

    assert!(!adapter.queued_turn_pending());
    assert!(!adapter.activity.is_busy());
    assert_eq!(recovery_texts(&adapter), ["P2"]);

    // Signing in sends P2, and not P1 again.
    adapter.login_recovered();
    assert!(adapter.queued_turn_pending());
    assert_eq!(written(&adapter.prepare_queued_turn().unwrap()), ["P2"]);
}

#[test]
fn idle_expiry_after_assistant_auth_error_and_native_stop_on_steer_preserve_invariants() {
    const AUTH: &str = "Not logged in · Please run /login";

    // Assistant auth error on a user prompt followed by idle expiry without a
    // result keeps what waits until the sign-in works again.
    let mut adapter = ready_idle();
    let step = send(&mut adapter, "User prompt");
    let id = string(&step.writes[0], "uuid").to_owned();
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    lifecycle(&mut adapter, &id, "queued");
    adapter
        .receive(json!({
            "type": "assistant",
            "uuid": "a-idle-auth",
            "error": "authentication_failed",
            "message": {"id": "a-idle-auth", "role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": AUTH}]}
        }))
        .unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);
    adapter
        .receive(json!({"type":"system","subtype":"session_state_changed","state":"idle"}))
        .unwrap();
    adapter.expire_idle_prompt().unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);
    assert!(!adapter.queued_turn_pending());
    adapter.login_recovered();
    assert!(adapter.queued_turn_pending());
    assert_eq!(written(&adapter.prepare_queued_turn().unwrap()), ["P1"]);

    // Native stop upgrades an in-flight steer's Hold::ForSignIn to Hold::ForReader
    // even when self.held is empty.
    let mut adapter = working();
    let steer = queue(&mut adapter, "steer", PromptMode::Steer, true);
    adapter
        .receive(json!({
            "type": "assistant",
            "uuid": "a-steer-auth",
            "error": "authentication_failed",
            "message": {"id": "a-steer-auth", "role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": AUTH}]}
        }))
        .unwrap();
    assert_eq!(adapter.submissions[&steer].hold, Some(Hold::ForSignIn));
    assert!(adapter.held.is_empty());
    adapter
        .receive(json!({
            "type": "user",
            "uuid": "native-stop-rec",
            "message": {"role": "user", "content": "[Request interrupted by user]"},
        }))
        .unwrap();
    end_turn(&mut adapter);
    assert_eq!(adapter.submissions[&steer].hold, Some(Hold::ForReader));
}

#[test]
fn queued_before_notification_and_consecutive_autonomous_turns_preserve_p1() {
    let mut adapter = ready_idle();
    send(&mut adapter, "Turn 1");
    let p1_id = queue(&mut adapter, "P1", PromptMode::Queue, true);
    queue(&mut adapter, "P2", PromptMode::Queue, true);
    end_turn(&mut adapter);

    let p1 = adapter.prepare_queued_turn().unwrap();
    let Some(crate::chat::protocol::HeldPrompt::Turn(seq)) = p1.held_prompt else {
        panic!("expected HeldPrompt::Turn");
    };
    adapter.queued_turn_written(seq);

    // `command_lifecycle: queued` arrives BEFORE `<task-notification>`.
    lifecycle(&mut adapter, &p1_id, "queued");
    assert!(adapter.turn_prompt_queued);
    assert!(adapter.queued.is_empty());
    adapter
        .receive(task_notification_user("tn-after-q", "bg-q1", "First done"))
        .unwrap();
    assert!(adapter.autonomous_turn);

    // First untagged autonomous result preserves P1 and keeps turn_prompt_queued.
    adapter
        .receive(json!({"type":"result","uuid":"auto-r1","subtype":"success","is_error":false}))
        .unwrap();
    assert_eq!(adapter.turn_prompt.as_deref(), Some(p1_id.as_str()));
    assert!(adapter.turn_prompt_queued);
    assert!(!adapter.queued_turn_pending());

    // Second consecutive untagged autonomous turn (even without another delivery
    // frame) still preserves P1 while P1 remains queued.
    adapter
        .receive(json!({"type":"result","uuid":"auto-r2","subtype":"success","is_error":false}))
        .unwrap();
    assert_eq!(adapter.turn_prompt.as_deref(), Some(p1_id.as_str()));
    assert!(adapter.turn_prompt_queued);
    assert!(!adapter.queued_turn_pending());
    assert!(!adapter.retired_prompts.iter().any(|id| id == &p1_id));

    // P1 finally starts and completes -> P2 reserves and runs once.
    lifecycle(&mut adapter, &p1_id, "started");
    assert!(!adapter.turn_prompt_queued);
    adapter
        .receive(json!({
            "type": "result",
            "uuid": "p1-done",
            "command_uuid": p1_id,
            "subtype": "success",
            "is_error": false,
        }))
        .unwrap();
    assert!(adapter.queued_turn_pending());
    let p2 = adapter.prepare_queued_turn().unwrap();
    assert_eq!(written(&p2), ["P2"]);
}

#[test]
fn assistant_auth_error_is_not_undone_by_non_error_or_generic_closing_result() {
    const AUTH: &str = "Not logged in · Please run /login";
    for closing in [
        json!({"type":"result","uuid":"r-ok","subtype":"success","is_error":false}),
        json!({"type":"result","uuid":"r-gen","subtype":"error_during_execution","is_error":true,"errors":["Request failed"]}),
    ] {
        let mut adapter = ready_idle();
        send(&mut adapter, "Turn 1");
        queue(&mut adapter, "P1", PromptMode::Queue, true);
        queue(&mut adapter, "P2", PromptMode::Queue, true);
        adapter
            .receive(json!({
                "type": "assistant",
                "uuid": "a-auth",
                "error": "authentication_failed",
                "message": {"id": "a-auth", "role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": AUTH}]}
            }))
            .unwrap();
        assert_eq!(adapter.held_state, BufferedState::ForSignIn);
        assert!(adapter.turn_sign_in_failed);

        let ended = adapter.receive(closing).unwrap();
        assert!(ended.writes.is_empty());
        assert_eq!(adapter.held_state, BufferedState::ForSignIn);
        assert!(adapter.capabilities().queue_holds);
        assert!(!adapter.queued_turn_pending());
        assert!(!adapter.activity.is_busy());
        assert_eq!(recovery_texts(&adapter), ["P1", "P2"]);
    }
}

#[test]
fn auth_failure_upgrades_for_restart_and_native_stop_upgrades_released_and_for_restart() {
    const AUTH: &str = "Not logged in · Please run /login";

    // Auth failure upgrades ForRestart -> ForSignIn so cancelling the restart
    // cannot auto-send queued prompts before sign-in recovery.
    let mut adapter = working();
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    adapter.held_state = BufferedState::ForRestart;
    let steer = queue(&mut adapter, "steer", PromptMode::Steer, true);
    adapter.submissions.get_mut(&steer).unwrap().hold = Some(Hold::ForRestart);
    adapter
        .receive(json!({
            "type": "assistant",
            "uuid": "a-auth-restart",
            "error": "authentication_failed",
            "message": {"id": "a-auth-restart", "role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": AUTH}]}
        }))
        .unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForSignIn);
    assert_eq!(adapter.submissions[&steer].hold, Some(Hold::ForSignIn));
    assert!(adapter.capabilities().queue_holds);

    // Native stop upgrades both Hold::Released and BufferedState::ForRestart to ForReader.
    let mut adapter = working();
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    adapter.held_state = BufferedState::ForRestart;
    let steer = queue(&mut adapter, "steer", PromptMode::Steer, true);
    adapter.submissions.get_mut(&steer).unwrap().hold = Some(Hold::Released);
    adapter
        .receive(json!({
            "type": "user",
            "uuid": "stop-rec-2",
            "message": {"role": "user", "content": "[Request interrupted by user]"},
        }))
        .unwrap();
    end_turn(&mut adapter);
    assert_eq!(adapter.held_state, BufferedState::ForReader);
    assert_eq!(adapter.submissions[&steer].hold, Some(Hold::ForReader));
}

#[test]
fn trailing_idle_while_queued_turn_reserved_keeps_busy_and_login_recovered_syncs_capabilities() {
    // Trailing `session_state_changed: idle` right after `result` must not
    // drop `activity.busy` while `queued_turn_reserved` is true.
    let mut adapter = ready_idle();
    send(&mut adapter, "Turn 1");
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    end_turn(&mut adapter);
    assert!(adapter.queued_turn_pending());
    assert!(adapter.activity.is_busy());

    let idle = adapter
        .receive(json!({"type":"system","subtype":"session_state_changed","state":"idle"}))
        .unwrap();
    assert!(idle.events.is_empty());
    assert!(adapter.queued_turn_pending());
    assert!(adapter.activity.is_busy());

    // If `login_recovered()` flips `ForSignIn -> NextTurn` and an autonomous
    // turn arrives before `prepare_queued_turn()`, `receive()` publishes
    // `Capabilities { queue_holds: false }`.
    let mut adapter = ready_idle();
    adapter.command(Command::Compact).unwrap();
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    fail_auth(&mut adapter, "cap-sync");
    assert!(adapter.capabilities().queue_holds);

    adapter.login_recovered();
    assert!(adapter.queued_turn_pending());
    assert!(!adapter.capabilities().queue_holds);
    assert!(adapter.capabilities_dirty);

    let auto = adapter
        .receive(task_notification_user("tn-cap", "bg-cap", "Done"))
        .unwrap();
    assert!(!adapter.queued_turn_pending());
    assert!(!adapter.capabilities_dirty);
    assert!(auto.events.iter().any(|event| matches!(
        event,
        Event::Capabilities(capabilities) if !capabilities.queue_holds
    )));
}

#[test]
fn replayed_auth_error_and_queued_prompt_start_signals_do_not_poison_turns() {
    // Replayed assistant auth error on resume must not set turn_sign_in_failed
    // or hold queued prompts on the next turn's result.
    let mut adapter = ready_idle();
    adapter
        .receive(json!({
            "type": "assistant",
            "uuid": "replayed-auth",
            "isReplay": true,
            "error": "authentication_failed",
            "message": {
                "id": "replayed-auth",
                "role": "assistant",
                "model": "<synthetic>",
                "content": [{"type": "text", "text": "Not logged in · Please run /login"}]
            }
        }))
        .unwrap();
    assert!(!adapter.turn_sign_in_failed);
    send(&mut adapter, "Fresh turn");
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    end_turn(&mut adapter);
    assert_eq!(adapter.held_state, BufferedState::NextTurn);
    assert!(adapter.queued_turn_pending());

    // `user` echo clears `turn_prompt_queued` so an untagged `result` finishes cleanly.
    let mut adapter = ready_idle();
    let step = send(&mut adapter, "Echoed turn");
    let id = string(&step.writes[0], "uuid").to_owned();
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    lifecycle(&mut adapter, &id, "queued");
    assert!(adapter.turn_prompt_queued);
    adapter
        .receive(json!({
            "type": "user",
            "uuid": id,
            "message": {"role": "user", "content": "Echoed turn"},
        }))
        .unwrap();
    assert!(!adapter.turn_prompt_queued);
    end_turn(&mut adapter);
    assert!(adapter.turn_prompt.is_none());
    assert!(adapter.queued_turn_pending());

    // `session_state_changed: running` with matching `command_uuid` also clears
    // `turn_prompt_queued` so the turn's own untagged `result` finishes cleanly.
    let mut adapter = ready_idle();
    let step = send(&mut adapter, "Running turn");
    let id = string(&step.writes[0], "uuid").to_owned();
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    lifecycle(&mut adapter, &id, "queued");
    assert!(adapter.turn_prompt_queued);
    adapter
        .receive(json!({
            "type": "system",
            "subtype": "session_state_changed",
            "command_uuid": id,
            "state": "running",
        }))
        .unwrap();
    assert!(!adapter.turn_prompt_queued);
    end_turn(&mut adapter);
    assert!(adapter.turn_prompt.is_none());
    assert!(adapter.queued_turn_pending());
}

#[test]
fn usage_limit_sets_for_usage_limit_outranked_by_stop_and_reports_limit_held_queue() {
    const AUTH: &str = "Not logged in · Please run /login";
    const LIMIT: &str = "You've hit your weekly limit · resets Nov 8, 8am (UTC)";

    // Usage limit on a running turn sets ForUsageLimit and reports
    // limit_held_queue() == true once idle with no wire-queued steers.
    let mut adapter = working();
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    queue(&mut adapter, "P2", PromptMode::Queue, true);
    assert!(!adapter.limit_held_queue());
    adapter
        .receive(json!({
            "type": "result",
            "uuid": "limit-r1",
            "subtype": "success",
            "is_error": true,
            "result": LIMIT,
        }))
        .unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForUsageLimit);
    assert!(adapter.capabilities().queue_holds);
    assert!(adapter.limit_held_queue());
    assert!(!adapter.queued_turn_pending());

    // A subsequent sign-in failure must never downgrade ForUsageLimit.
    adapter
        .receive(json!({
            "type": "assistant",
            "uuid": "auth-after-limit",
            "error": "authentication_failed",
            "message": {"id": "auth-after-limit", "role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": AUTH}]}
        }))
        .unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForUsageLimit);
    assert!(adapter.limit_held_queue());

    // Reader Stop strictly outranks ForUsageLimit and clears limit_held_queue().
    adapter.interrupt_by_reader().unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForReader);
    assert!(adapter.capabilities().queue_holds);
    assert!(!adapter.limit_held_queue());

    // A later usage limit must never downgrade ForReader back to ForUsageLimit.
    adapter
        .receive(json!({
            "type": "result",
            "uuid": "limit-after-stop",
            "subtype": "success",
            "is_error": true,
            "result": LIMIT,
        }))
        .unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForReader);
    assert!(!adapter.limit_held_queue());

    // In-flight steer held with ForUsageLimit keeps limit_held_queue() false
    // while still on the wire, then true once cancelled into held.
    let mut adapter = working();
    let steer = queue(&mut adapter, "S1", PromptMode::Steer, true);
    adapter
        .receive(json!({
            "type": "assistant",
            "uuid": "limit-a1",
            "error": "rate_limit",
            "message": {"id": "limit-a1", "role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": LIMIT}]}
        }))
        .unwrap();
    assert_eq!(adapter.submissions[&steer].hold, Some(Hold::ForUsageLimit));
    assert!(!adapter.limit_held_queue());
    lifecycle(&mut adapter, &steer, "cancelled");
    assert_eq!(adapter.held_state, BufferedState::ForUsageLimit);
    assert!(adapter.queued.is_empty());
    assert!(adapter.limit_held_queue());

    // Reader Stop upgrades an in-flight steer's Hold::ForUsageLimit to
    // Hold::ForReader so cancellation lands in ForReader (not ForUsageLimit).
    let mut adapter = working();
    let steer = queue(&mut adapter, "S2", PromptMode::Steer, true);
    adapter
        .receive(json!({
            "type": "assistant",
            "uuid": "limit-a1-stop",
            "error": "rate_limit",
            "message": {"id": "limit-a1-stop", "role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": LIMIT}]}
        }))
        .unwrap();
    assert_eq!(adapter.submissions[&steer].hold, Some(Hold::ForUsageLimit));
    adapter.interrupt_by_reader().unwrap();
    assert_eq!(adapter.submissions[&steer].hold, Some(Hold::ForReader));
    lifecycle(&mut adapter, &steer, "cancelled");
    assert_eq!(adapter.held_state, BufferedState::ForReader);
    assert!(!adapter.limit_held_queue());

    // Native stop upgrades ForUsageLimit -> ForReader and clears limit_held_queue().
    let mut adapter = working();
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    adapter
        .receive(json!({
            "type": "assistant",
            "uuid": "limit-a2",
            "error": "rate_limit",
            "message": {"id": "limit-a2", "role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": LIMIT}]}
        }))
        .unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForUsageLimit);
    adapter
        .receive(json!({
            "type": "user",
            "uuid": "native-stop-over-limit",
            "message": {"role": "user", "content": "[Request interrupted by user]"},
        }))
        .unwrap();
    end_turn(&mut adapter);
    assert_eq!(adapter.held_state, BufferedState::ForReader);
    assert!(!adapter.limit_held_queue());

    // Idle expiry after native stop also upgrades ForUsageLimit -> ForReader.
    let mut adapter = ready_idle();
    send(&mut adapter, "Turn 1");
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    adapter
        .receive(json!({
            "type": "assistant",
            "uuid": "limit-a3",
            "error": "rate_limit",
            "message": {"id": "limit-a3", "role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": LIMIT}]}
        }))
        .unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForUsageLimit);
    assert!(adapter.limit_held_queue());
    adapter
        .receive(json!({
            "type": "user",
            "uuid": "native-stop-idle-expiry",
            "message": {"role": "user", "content": "[Request interrupted by user]"},
        }))
        .unwrap();
    adapter
        .receive(json!({"type":"system","subtype":"session_state_changed","state":"idle"}))
        .unwrap();
    adapter.expire_idle_prompt().unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForReader);
    assert!(adapter.capabilities().queue_holds);
    assert!(!adapter.limit_held_queue());

    // Non-slash prompt while idle releases ForUsageLimit (not ForSignIn).
    let mut adapter = working();
    queue(&mut adapter, "P1", PromptMode::Queue, true);
    adapter
        .receive(json!({
            "type": "result",
            "uuid": "limit-r2",
            "subtype": "success",
            "is_error": true,
            "result": LIMIT,
        }))
        .unwrap();
    assert_eq!(adapter.held_state, BufferedState::ForUsageLimit);
    assert!(adapter.limit_held_queue());
    let step = adapter
        .command(Command::Prompt {
            text: "New prompt".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap();
    assert_eq!(written(&step), ["New prompt"]);
    assert_eq!(adapter.held_state, BufferedState::NextTurn);
    assert!(!adapter.limit_held_queue());
}
