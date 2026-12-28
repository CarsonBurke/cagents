//! Send now: handing what is queued to a running Claude turn without stopping
//! its subagents, as `interrupt_send_now_v1` offers.

use super::tests::{busy_activity, confirm_courier_turn};
use super::*;

/// A ready adapter for a CLI that advertises Send now, with a turn running.
pub(super) fn working() -> Claude {
    let mut adapter = Claude {
        ready: true,
        ..Default::default()
    };
    adapter
        .receive(
            json!({"type":"system","subtype":"init","claude_code_version":"2.1.325",
            "capabilities":["interrupt_send_now_v1"]}),
        )
        .unwrap();
    adapter.activity.set_reserved(true);
    adapter
}

/// Queues `text` as `mode` and returns its ID. `PromptMode::Queue` buffers
/// locally in the adapter; `PromptMode::Steer` writes to stdin immediately and
/// is admitted by the CLI when `admitted` says so.
pub(super) fn queue(adapter: &mut Claude, text: &str, mode: PromptMode, admitted: bool) -> String {
    let step = adapter.send_prompt(text.into(), vec![], mode).unwrap();
    if mode == PromptMode::Queue {
        assert!(step.writes.is_empty(), "Queue prompts buffer locally");
        return adapter.held.last().unwrap().input.preview.id.clone();
    }
    let id = string(&step.writes[0], "uuid").to_owned();
    if admitted {
        adapter
            .receive(json!({"type":"command_lifecycle","command_uuid":id,"state":"queued"}))
            .unwrap();
    }
    id
}

fn states(step: &Step) -> Vec<Option<chat::SendNow>> {
    step.events
        .iter()
        .filter_map(|event| match event {
            Event::SendNow(state) => Some(*state),
            _ => None,
        })
        .collect()
}

fn requests(step: &Step) -> Vec<&Value> {
    step.writes
        .iter()
        .filter(|write| write["request"]["send_now"] == true)
        .collect()
}

fn errors(step: &Step) -> Vec<&str> {
    step.events
        .iter()
        .filter_map(|event| match event {
            Event::Error { message, .. } => Some(message.as_str()),
            _ => None,
        })
        .collect()
}

/// Answers the request `step` wrote with `response`.
fn answer(adapter: &mut Claude, step: &Step, response: Value) -> Step {
    let id = string(requests(step)[0], "request_id").to_owned();
    adapter
        .receive(
            json!({"type":"control_response","response":{"subtype":"success",
            "request_id":id,"response":response}}),
        )
        .unwrap()
}

#[test]
fn only_a_cli_whose_init_advertises_it_offers_send_now() {
    let offered = |init: Value| {
        let mut adapter = Claude {
            ready: true,
            ..Default::default()
        };
        let step = adapter.receive(init).unwrap();
        let capabilities = step
            .events
            .iter()
            .rev()
            .find_map(|event| match event {
                Event::Capabilities(capabilities) => Some(capabilities.send_queued_now),
                _ => None,
            })
            .unwrap();
        assert_eq!(capabilities, adapter.capabilities().send_queued_now);
        capabilities
    };
    assert!(offered(
        json!({"type":"system","subtype":"init","claude_code_version":"2.1.325",
            "capabilities":["interrupt_send_now_v1"]})
    ));
    assert!(!offered(
        json!({"type":"system","subtype":"init","claude_code_version":"2.1.325"})
    ));
    assert!(!offered(
        json!({"type":"system","subtype":"init","claude_code_version":"2.1.325",
            "capabilities":["something_else"]})
    ));
    // Without the verified async input there is no queue to send.
    assert!(!offered(
        json!({"type":"system","subtype":"init","claude_code_version":"2.1.285",
            "capabilities":["interrupt_send_now_v1"]})
    ));

    let mut adapter = Claude {
        ready: true,
        activity: busy_activity(),
        async_input: true,
        ..Default::default()
    };
    queue(&mut adapter, "now", PromptMode::Steer, true);
    // Any other CLI would read the request as a plain interrupt, which stops
    // background agents with the turn.
    assert!(adapter.command(Command::SendQueuedNow).is_err());
}

#[test]
fn the_request_names_the_first_queued_message_once_every_one_is_admitted() {
    let mut adapter = working();
    let later = queue(&mut adapter, "after the turn", PromptMode::Queue, true);
    let next = queue(&mut adapter, "at the next step", PromptMode::Steer, false);
    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    // Buffered Queue input flushes to stdin first; a message Claude Code is
    // still admitting would not be found waiting by interrupt { send_now }.
    assert_eq!(states(&asked), [Some(chat::SendNow::Requested)]);
    assert!(requests(&asked).is_empty());
    assert_eq!(asked.writes.len(), 1);
    assert_eq!(asked.writes[0]["uuid"], later.as_str());
    // Asking again while it is held changes nothing.
    let again = adapter.command(Command::SendQueuedNow).unwrap();
    assert!(again.writes.is_empty() && again.events.is_empty());

    let partial = adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":next,"state":"queued"}))
        .unwrap();
    assert!(requests(&partial).is_empty(), "later is not admitted yet");
    let admitted = adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":later,"state":"queued"}))
        .unwrap();
    let written = requests(&admitted);
    assert_eq!(written.len(), 1);
    assert_eq!(
        written[0]["request"],
        json!({"subtype":"interrupt","send_now":true,"message_uuid":next})
    );
    assert_eq!(
        adapter.send_now_request.as_ref().unwrap().messages,
        [next, later]
    );
    let repeated = adapter.command(Command::SendQueuedNow).unwrap();
    assert!(repeated.writes.is_empty());
}

#[test]
fn delivering_lasts_until_the_messages_it_was_for_have_left_the_queue() {
    let mut adapter = working();
    let first = queue(&mut adapter, "first", PromptMode::Steer, true);
    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    let answered = answer(
        &mut adapter,
        &asked,
        json!({"still_queued":[first],"send_now":"delivering"}),
    );
    assert_eq!(states(&answered), [Some(chat::SendNow::Delivering)]);
    assert!(errors(&answered).is_empty());
    // A message queued after the request waits its own turn, and does not
    // keep the request going.
    queue(&mut adapter, "second", PromptMode::Steer, true);
    let started = adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":first,"state":"started"}))
        .unwrap();
    assert_eq!(states(&started), [None]);
    assert_eq!(adapter.queued.len(), 1);
    assert!(adapter.send_now_request.is_none());
    // It can then be sent now in its own right.
    let again = adapter.command(Command::SendQueuedNow).unwrap();
    assert_eq!(requests(&again).len(), 1);
}

#[test]
fn nothing_waiting_is_said_until_the_queue_changes() {
    let mut adapter = working();
    let first = queue(&mut adapter, "first", PromptMode::Queue, true);
    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    assert_eq!(asked.writes.len(), 1);
    let admitted = adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":first,"state":"queued"}))
        .unwrap();
    let declined = answer(
        &mut adapter,
        &admitted,
        json!({"still_queued":[],"send_now":"nothing_waiting"}),
    );
    assert_eq!(states(&declined), [Some(chat::SendNow::Declined)]);
    assert!(errors(&declined).is_empty());
    // The person may ask again; it is a new request.
    let again = adapter.command(Command::SendQueuedNow).unwrap();
    assert_eq!(states(&again), [Some(chat::SendNow::Requested)]);
    answer(
        &mut adapter,
        &again,
        json!({"still_queued":[],"send_now":"nothing_waiting"}),
    );
    // What it answered for no longer waits as it did.
    queue(&mut adapter, "second", PromptMode::Queue, false);
    assert_eq!(adapter.send_now, Some(chat::SendNow::Declined));
    let changed = adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":first,"state":"cancelled"}))
        .unwrap();
    assert_eq!(states(&changed), [None]);
}

#[test]
fn an_answer_that_says_nothing_of_send_now_or_fails_shows_nothing() {
    let mut adapter = working();
    let first = queue(&mut adapter, "first", PromptMode::Steer, true);
    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    let unknown = answer(&mut adapter, &asked, json!({"still_queued":[first]}));
    assert_eq!(states(&unknown), [None]);
    assert!(adapter.send_now_request.is_none());

    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    let id = string(requests(&asked)[0], "request_id").to_owned();
    let failed = adapter
        .receive(
            json!({"type":"control_response","response":{"subtype":"error",
            "request_id":id,"error":"not now"}}),
        )
        .unwrap();
    assert_eq!(states(&failed), [None]);
    assert_eq!(errors(&failed), ["Claude send now: not now"]);
}

/// A Send now Claude Code never answers can be asked for again. It names the
/// same message, which Claude Code can deliver only once.
#[test]
fn an_unanswered_request_can_be_made_again_after_a_while() {
    let mut adapter = working();
    let first = queue(&mut adapter, "first", PromptMode::Steer, true);
    assert_eq!(adapter.outcome_deadline(), None);
    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    let deadline = adapter.outcome_deadline().expect("a limit");
    let early = deadline - Duration::from_millis(1);
    assert!(adapter.expire_outcome(early).is_none());
    let given_up = adapter.expire_outcome(deadline).unwrap();
    assert_eq!(states(&given_up), [None]);
    assert!(given_up.writes.is_empty() && errors(&given_up).is_empty());
    assert_eq!(adapter.queued.len(), 1, "the message still waits");
    // Nothing is left to wake for.
    assert_eq!(adapter.outcome_deadline(), None);
    assert!(adapter.expire_outcome(deadline).is_none());

    let again = adapter.command(Command::SendQueuedNow).unwrap();
    assert_eq!(states(&again), [Some(chat::SendNow::Requested)]);
    assert_eq!(again.writes.len(), 1);
    assert_eq!(
        requests(&again)[0]["request"]["message_uuid"],
        first.as_str()
    );
    // The first answer is no longer the one waited for.
    let old = answer(
        &mut adapter,
        &asked,
        json!({"still_queued":[first],"send_now":"nothing_waiting"}),
    );
    assert!(states(&old).is_empty());
    answer(
        &mut adapter,
        &again,
        json!({"still_queued":[first],"send_now":"delivering"}),
    );
    assert_eq!(adapter.send_now, Some(chat::SendNow::Delivering));
    // Once answered, the wait for the next step has no limit.
    assert_eq!(adapter.outcome_deadline(), None);
}

/// An answer that comes after all says what became of the messages, as does
/// the turn it cut short.
#[test]
fn a_late_answer_still_counts() {
    let late = |response: Option<Value>| {
        let mut adapter = working();
        confirm_courier_turn(&mut adapter);
        queue(&mut adapter, "first", PromptMode::Steer, true);
        assert!(adapter.courier_steers());
        let asked = adapter.command(Command::SendQueuedNow).unwrap();
        let deadline = adapter.outcome_deadline().unwrap();
        adapter.expire_outcome(deadline).unwrap();
        assert!(!adapter.courier_steers(), "the request may still act");
        if let Some(response) = response {
            answer(&mut adapter, &asked, response);
        }
        adapter
    };
    let adapter = late(Some(json!({"send_now":"delivering"})));
    assert_eq!(adapter.send_now, Some(chat::SendNow::Delivering));

    let mut adapter = late(None);
    let ended = adapter
        .receive(json!({"type":"result","subtype":"success","is_error":false,
            "terminal_reason":"aborted_streaming","stop_reason":"tool_use"}))
        .unwrap();
    assert_eq!(states(&ended), [Some(chat::SendNow::Stopped)]);
    assert!(adapter.activity.is_busy(), "the messages start next");
}

/// A compaction holds the request up for longer, and the queue says so.
#[test]
fn a_request_outlasts_a_compaction() {
    let mut adapter = working();
    queue(&mut adapter, "first", PromptMode::Steer, true);
    adapter.command(Command::SendQueuedNow).unwrap();
    adapter.receive(compacting(0)).unwrap();
    let deadline = adapter.outcome_deadline().unwrap();
    assert!(adapter.expire_outcome(deadline).is_none());
    assert_eq!(adapter.send_now, Some(chat::SendNow::Requested));
    let next = adapter.outcome_deadline().unwrap();
    assert!(next > deadline);
    adapter.receive(compacted("success")).unwrap();
    assert_eq!(states(&adapter.expire_outcome(next).unwrap()), [None]);
}

#[test]
fn a_turn_cut_short_to_deliver_is_not_a_failure_or_a_stop() {
    let mut adapter = working();
    adapter.execution.start(crate::model::RunId::new(), ());
    let first = queue(&mut adapter, "first", PromptMode::Steer, true);
    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    answer(
        &mut adapter,
        &asked,
        json!({"still_queued":[first],"send_now":"stopped"}),
    );
    assert_eq!(adapter.send_now, Some(chat::SendNow::Stopped));
    let ended = adapter
        .receive(
            json!({"type":"result","subtype":"error_during_execution","is_error":true,
            "terminal_reason":"aborted_streaming","stop_reason":null,
            "errors":["[ede_diagnostic] result_type=user last_content_type=n/a stop_reason=null"]}),
        )
        .unwrap();
    assert!(errors(&ended).is_empty(), "{:?}", errors(&ended));
    assert!(states(&ended).is_empty());
    assert_eq!(adapter.send_now, Some(chat::SendNow::Stopped));
    // The turn it made way for carries the run on and reports for it.
    assert!(!ended.events.iter().any(|event| matches!(
        event,
        Event::TurnFinished { .. }
            | Event::Execution {
                event: crate::agent_execution::ProviderEvent::Settled
                    | crate::agent_execution::ProviderEvent::Finished { .. },
                ..
            }
    )));
    assert!(adapter.execution.is_active());
    assert!(!adapter.ended_interrupted);
    assert!(ended.events.iter().all(
        |event| !matches!(event, Event::Status { detail, .. } if detail == chat::TURN_INTERRUPTED)
    ));
}

/// What the markers of stopped turns say, as each last stood.
fn stop_words(events: &[Event]) -> Vec<String> {
    let mut words: Vec<(&str, &str)> = Vec::new();
    for event in events {
        if let Event::Item(item) = event
            && chat::is_stopped_notice(&item.content)
            && let ItemContent::Delivery { summary, .. } = &item.content
        {
            match words.iter_mut().find(|(id, _)| *id == item.id) {
                Some((_, said)) => *said = summary,
                None => words.push((&item.id, summary)),
            }
        }
    }
    words.into_iter().map(|(_, said)| said.to_owned()).collect()
}

/// Claude Code records the same stop for a reply that made way for a Send now
/// and for the person's own Stop. The one says it was cut short for their
/// message, here and once reopened; the other keeps its words, though it was
/// pressed after the record was drawn.
#[test]
fn a_reply_that_made_way_says_so_unless_the_person_pressed_stop() {
    const SESSION: &str = "4a6def45-da52-4c57-a1bc-1932312dab8e";
    for (case, expected) in [
        ("nothing else", chat::CUT_SHORT_NOTICE),
        // The messages left the queue, or the turn failed, before its result.
        ("messages gone", chat::CUT_SHORT_NOTICE),
        ("turn failed", chat::CUT_SHORT_NOTICE),
        ("Stop before", chat::STOPPED_UNATTRIBUTED_NOTICE),
        ("Stop after", chat::STOPPED_UNATTRIBUTED_NOTICE),
    ] {
        let saved = tempfile::tempdir().unwrap();
        let root = saved.path().join("stop-markers");
        let mut adapter = working();
        adapter.session_id = Some(SESSION.into());
        adapter.saved_root = Some(root.clone());
        let first = queue(&mut adapter, "first", PromptMode::Steer, true);
        let asked = adapter.command(Command::SendQueuedNow).unwrap();
        answer(
            &mut adapter,
            &asked,
            json!({"still_queued":[first],"send_now":"stopped"}),
        );
        if case == "Stop before" {
            adapter.command(Command::Interrupt).unwrap();
        }
        let mut events = adapter
            .receive(
                json!({"type":"user","uuid":"stop-record","parent_tool_use_id":null,
                "message":{"role":"user","content":[
                    {"type":"text","text":"[Request interrupted by user]"}]}}),
            )
            .unwrap()
            .events;
        if case == "Stop after" {
            adapter.command(Command::Interrupt).unwrap();
        }
        if case == "messages gone" {
            adapter.queued.clear();
            adapter.settle_send_now(&mut Step::default());
            assert!(adapter.send_now_request.is_none());
        }
        let error = if case == "turn failed" {
            "API Error: 529 overloaded"
        } else {
            "[ede_diagnostic] result_type=user"
        };
        events.extend(
            adapter
                .receive(
                    json!({"type":"result","subtype":"error_during_execution","is_error":true,
                    "terminal_reason":"aborted_streaming","stop_reason":null,
                    "errors":[error]}),
                )
                .unwrap()
                .events,
        );
        assert_eq!(stop_words(&events), [expected], "{case}");
        // The transcript keeps only the record, so what it was is noted.
        let noted: Vec<_> = stop_markers::load(&root, SESSION)
            .unwrap_or_default()
            .into_iter()
            .map(|receipt| (receipt.id, receipt.made_way))
            .collect();
        if expected == chat::CUT_SHORT_NOTICE {
            assert_eq!(noted, [("stop-record".to_owned(), true)], "{case}");
        } else {
            assert!(noted.is_empty(), "{case}: {noted:?}");
        }
    }
}

/// Claude Code can record the stop and go idle without ever giving the turn's
/// result. The record means the same then: making way hands the run on to the
/// messages, which go once, and a Stop the person pressed ends it as theirs.
#[test]
fn a_reply_that_made_way_without_a_result_is_not_the_persons_stop() {
    use crate::{agent_execution::ProviderEvent, model::RunId, notifications::Kind};

    const SESSION: &str = "4a6def45-da52-4c57-a1bc-1932312dab8e";
    for stop_pressed in [false, true] {
        let saved = tempfile::tempdir().unwrap();
        let root = saved.path().join("stop-markers");
        let mut adapter = Claude {
            ready: true,
            async_input: true,
            send_now_advertised: true,
            session_id: Some(SESSION.into()),
            saved_root: Some(root.clone()),
            ..Default::default()
        };
        let run = RunId::new();
        let lifecycle =
            |id: &str, state| json!({"type":"command_lifecycle","command_uuid":id,"state":state});
        let sent = adapter
            .command_for_run(
                run,
                Command::Prompt {
                    text: "Check the report".into(),
                    attachments: Vec::new(),
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let prompt = string(&sent.writes[0], "uuid").to_owned();
        adapter.receive(lifecycle(&prompt, "started")).unwrap();
        let first = queue(&mut adapter, "first", PromptMode::Queue, true);
        let _asked = adapter.command(Command::SendQueuedNow).unwrap();
        let admitted = adapter.receive(lifecycle(&first, "queued")).unwrap();
        answer(
            &mut adapter,
            &admitted,
            json!({"still_queued":[first],"send_now":"stopped"}),
        );
        let mut events = adapter
            .receive(
                json!({"type":"user","uuid":"stop-record","parent_tool_use_id":null,
                "message":{"role":"user","content":[
                    {"type":"text","text":"[Request interrupted by user]"}]}}),
            )
            .unwrap()
            .events;
        assert_eq!(stop_words(&events), [chat::CUT_SHORT_NOTICE]);
        if stop_pressed {
            adapter.command(Command::Interrupt).unwrap();
        }
        adapter
            .receive(json!({"type":"system","subtype":"session_state_changed","state":"idle"}))
            .unwrap();
        let ended = adapter
            .expire_outcome(adapter.outcome_deadline().unwrap())
            .unwrap();
        assert!(ended.writes.is_empty(), "nothing is sent again");
        events.extend(ended.events.iter().cloned());
        let run_ended = |step: &Step, outcome| {
            step.events.contains(&Event::Execution {
                run,
                event: ProviderEvent::Finished { outcome },
            })
        };
        let noted: Vec<_> = stop_markers::load(&root, SESSION)
            .unwrap_or_default()
            .into_iter()
            .map(|receipt| (receipt.id, receipt.made_way))
            .collect();
        if stop_pressed {
            assert_eq!(stop_words(&events), [chat::STOPPED_UNATTRIBUTED_NOTICE]);
            assert!(noted.is_empty(), "{noted:?}");
            assert!(run_ended(&ended, Kind::Cancelled));
            assert!(adapter.ended_interrupted && adapter.hand_over.is_none());
            continue;
        }
        assert_eq!(stop_words(&events), [chat::CUT_SHORT_NOTICE]);
        assert_eq!(noted, [("stop-record".to_owned(), true)]);
        assert!(!adapter.ended_interrupted);
        assert!(adapter.activity.is_busy() && adapter.hand_over.is_some());
        assert_eq!(adapter.execution.run_id(), Some(run), "the run is not over");
        assert!(states(&ended).is_empty(), "the messages still go now");
        assert_eq!(adapter.queued.len(), 1);

        let started = adapter.receive(lifecycle(&first, "started")).unwrap();
        assert!(started.writes.is_empty(), "nothing is sent again");
        assert_eq!(states(&started), [None]);
        assert!(adapter.queued.is_empty());
        let done = adapter
            .receive(
                json!({"type":"result","uuid":"done","command_uuid":first,"subtype":"success",
                "is_error":false,"terminal_reason":"completed","stop_reason":"end_turn"}),
            )
            .unwrap();
        assert!(run_ended(&done, Kind::Succeeded));
        assert!(!adapter.activity.is_busy());
    }
}

/// A run whose turn was cut short for the queued "first", which Claude Code
/// has yet to start, and the message's ID. The turn ended with its result or,
/// without `result`, by Claude Code going idle.
fn handed_over(result: bool) -> (Claude, crate::model::RunId, String) {
    let mut adapter = Claude {
        ready: true,
        async_input: true,
        send_now_advertised: true,
        ..Default::default()
    };
    let run = crate::model::RunId::new();
    let sent = adapter
        .command_for_run(
            run,
            Command::Prompt {
                text: "Check the report".into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    let prompt = string(&sent.writes[0], "uuid").to_owned();
    lifecycle(&mut adapter, &prompt, "started");
    let first = queue(&mut adapter, "first", PromptMode::Queue, true);
    // Written only now, and asked for once Claude Code has it.
    adapter.command(Command::SendQueuedNow).unwrap();
    let asked = lifecycle(&mut adapter, &first, "queued");
    answer(
        &mut adapter,
        &asked,
        json!({"still_queued":[first],"send_now":"stopped"}),
    );
    if result {
        adapter.receive(late_result()).unwrap();
    } else {
        adapter
            .receive(
                json!({"type":"user","uuid":"stop-record","parent_tool_use_id":null,
                "message":{"role":"user","content":[
                    {"type":"text","text":"[Request interrupted by user]"}]}}),
            )
            .unwrap();
        idle(&mut adapter);
        expire(&mut adapter);
    }
    assert!(adapter.hand_over.is_some() && adapter.activity.is_busy());
    (adapter, run, first)
}

/// The result of a turn cut short, which names no message.
fn late_result() -> Value {
    json!({"type":"result","subtype":"error_during_execution","is_error":true,
        "terminal_reason":"aborted_streaming","stop_reason":null,
        "errors":["[ede_diagnostic] result_type=user"]})
}

fn lifecycle(adapter: &mut Claude, id: &str, state: &str) -> Step {
    adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":id,"state":state}))
        .unwrap()
}

fn idle(adapter: &mut Claude) {
    adapter
        .receive(json!({"type":"system","subtype":"session_state_changed","state":"idle"}))
        .unwrap();
}

/// Lets the grace Claude Code has to go on run out.
fn expire(adapter: &mut Claude) -> Step {
    let deadline = adapter.outcome_deadline().expect("a grace is running");
    adapter.expire_outcome(deadline).unwrap()
}

/// How `step` says that `run` ended, if it does.
fn run_outcome(step: &Step, run: crate::model::RunId) -> Option<crate::notifications::Kind> {
    step.events.iter().find_map(|event| match event {
        Event::Execution {
            run: ended,
            event: crate::agent_execution::ProviderEvent::Finished { outcome },
        } if *ended == run => Some(*outcome),
        _ => None,
    })
}

/// The messages `step` writes, which Claude Code would run.
fn sent_messages(step: &Step) -> usize {
    step.writes
        .iter()
        .filter(|write| write["type"] == "user")
        .count()
}

/// Whether `step` puts `wanted` in the conversation.
fn shows(step: &Step, wanted: &str) -> bool {
    step.events.iter().any(|event| match event {
        Event::Item(item) => match &item.content {
            ItemContent::Text { text, .. } => text == wanted,
            ItemContent::Delivery { summary, .. } => summary == wanted,
            _ => false,
        },
        _ => false,
    })
}

/// What the chat gives back to the person, should it end now.
fn given_back(adapter: &Claude) -> Vec<String> {
    adapter
        .recovery_queue()
        .unwrap()
        .into_iter()
        .map(|message| message.text)
        .collect()
}

/// Answers the `subtype` request `step` wrote: with `response`, or with an
/// error where there is none.
fn reply(adapter: &mut Claude, step: &Step, subtype: &str, response: Option<Value>) -> Step {
    let request = step
        .writes
        .iter()
        .find(|write| write["request"]["subtype"] == subtype)
        .expect("the request was written");
    let id = &request["request_id"];
    let response = match response {
        Some(response) => json!({"subtype":"success","request_id":id,"response":response}),
        None => json!({"subtype":"error","request_id":id,"error":"Message not found in queue"}),
    };
    adapter
        .receive(json!({"type":"control_response","response":response}))
        .unwrap()
}

/// Claude Code goes idle without starting the message the turn made way for.
/// It is asked for the message back, which proves that it never ran: that
/// then waits for the person, and the conversation is free.
#[test]
fn a_message_claude_never_starts_comes_back_and_frees_the_conversation() {
    for result in [true, false] {
        let (mut adapter, run, first) = handed_over(result);
        if result {
            assert_eq!(adapter.outcome_deadline(), None, "nothing says so yet");
            idle(&mut adapter);
        }
        let asked = expire(&mut adapter);
        assert_eq!(asked.writes.len(), 1);
        assert_eq!(
            asked.writes[0]["request"],
            json!({"subtype":"cancel_async_message","message_uuid":first})
        );
        // The time alone ends nothing.
        assert_eq!(run_outcome(&asked, run), None);
        assert!(adapter.activity.is_busy());
        assert_eq!(adapter.outcome_deadline(), None);

        let back = lifecycle(&mut adapter, &first, "cancelled");
        assert!(back.writes.is_empty(), "nothing is sent by itself");
        assert_eq!(
            run_outcome(&back, run),
            Some(crate::notifications::Kind::Interrupted)
        );
        assert!(!adapter.activity.is_busy() && adapter.hand_over.is_none());
        assert_eq!(adapter.send_now, None);
        assert_eq!(adapter.held.len(), 1);
        assert!(adapter.capabilities().queue_holds);

        let again = adapter.command(Command::SendQueuedNow).unwrap();
        assert_eq!(sent_messages(&again), 1);
        assert!(adapter.held.is_empty());
    }
}

/// Claude Code no longer has the message and never says that it started. It
/// may have run, so it is shown as one that may not have gone, is neither
/// sent again nor handed back, and the conversation is free. Pressing Stop
/// gets the same answer as the daemon's own question.
#[test]
fn a_message_claude_lost_is_shown_and_never_sent_again() {
    for stop_pressed in [false, true] {
        let (mut adapter, run, first) = handed_over(true);
        let asked = if stop_pressed {
            adapter.interrupt_by_reader().unwrap()
        } else {
            idle(&mut adapter);
            expire(&mut adapter)
        };
        assert_eq!(
            asked.writes[0]["request"]["subtype"],
            "cancel_async_message"
        );
        let lost = adapter
            .receive(
                json!({"type":"control_response","response":{"subtype":"error",
                "request_id":asked.writes[0]["request_id"],
                "error":"Message not found in queue"}}),
            )
            .unwrap();
        // Its start can still be on the way.
        assert_eq!(run_outcome(&lost, run), None);
        assert!(adapter.activity.is_busy());
        assert_eq!(given_back(&adapter), ["first"], "should the chat end now");
        if stop_pressed {
            adapter
                .receive(
                    json!({"type":"control_response","response":{"subtype":"success",
                    "request_id":asked.writes[1]["request_id"],
                    "response":{"still_queued":[]}}}),
                )
                .unwrap();
        }

        let ended = expire(&mut adapter);
        assert!(ended.writes.is_empty(), "nothing is sent again");
        assert_eq!(
            run_outcome(&ended, run),
            Some(crate::notifications::Kind::Interrupted)
        );
        assert!(!adapter.activity.is_busy() && adapter.hand_over.is_none());
        assert_eq!(adapter.send_now, None);
        assert!(adapter.queued.is_empty() && adapter.held.is_empty());
        assert_eq!(given_back(&adapter), ["first"], "End chat returns it");
        assert!(shows(&ended, "first"), "it can be read and copied");
        assert!(shows(&ended, MAY_NOT_HAVE_GONE));

        // Should it start after all, the notice is wrong and goes.
        let started = lifecycle(&mut adapter, &first, "started");
        assert!(started.events.contains(&Event::ItemsRemoved {
            ids: vec![chat::may_not_have_gone_id(&first)],
        }));
        assert!(given_back(&adapter).is_empty());
        assert!(started.writes.is_empty());
        assert!(adapter.activity.is_busy());
    }
}

/// Asks for a new chat from before one of the reader's messages: whether that
/// is begun, or why not.
fn edits(adapter: &mut Claude) -> Result<(), String> {
    adapter.transcripts = Some(("/config".into(), "/project".into()));
    adapter.session_id = Some("11111111-1111-4111-8111-111111111111".into());
    adapter.branch_message("aaaaaaaa-0000-4000-8000-000000000003:0", "Edited")?;
    assert!(adapter.branch.take().is_some());
    Ok(())
}

/// A message Claude Code lost is kept in case it starts after all. Until then
/// earlier messages can still be edited, but not while it can be on its way.
#[test]
fn a_lost_message_does_not_keep_others_from_being_edited() {
    let (mut adapter, _, _) = handed_over(true);
    idle(&mut adapter);
    let asked = expire(&mut adapter);
    reply(&mut adapter, &asked, "cancel_async_message", None);
    assert!(edits(&mut adapter).unwrap_err().starts_with("Wait for"));
    expire(&mut adapter);
    assert_eq!(given_back(&adapter), ["first"]);
    assert_eq!(edits(&mut adapter), Ok(()));
}

/// Waiting sends none of these, so what does is said instead.
#[test]
fn an_edit_says_what_to_do_with_messages_that_wait_for_the_reader() {
    let mut adapter = working();
    queue(&mut adapter, "later", PromptMode::Queue, true);
    assert!(edits(&mut adapter).unwrap_err().starts_with("Wait for"));
    adapter.activity.set_reserved(false);
    for (state, remedy) in [
        (BufferedState::ForReader, "Send or remove them"),
        (BufferedState::ForUsageLimit, "Send or remove them"),
        (BufferedState::ForSignIn, "Sign in or remove them"),
        (BufferedState::NextTurn, "Wait for"),
    ] {
        adapter.held_state = state;
        let refused = edits(&mut adapter).unwrap_err();
        assert!(refused.contains(remedy), "{state:?}: {refused}");
    }
}

/// The turn a message is for can compact before it says that the message
/// started. Claude Code is at work then, so its not having the message ends
/// nothing: that turn's own result does, and shows the message.
#[test]
fn a_message_lost_while_the_next_turn_compacts_waits_for_that_turn() {
    use crate::notifications::Kind;

    for stop_pressed in [true, false] {
        let (mut adapter, run, first) = handed_over(true);
        adapter.receive(compacting(0)).unwrap();
        let asked = if stop_pressed {
            adapter.interrupt_by_reader().unwrap()
        } else {
            adapter
                .command(Command::RemoveQueued { id: first.clone() })
                .unwrap()
        };
        let lost = reply(&mut adapter, &asked, "cancel_async_message", None);
        assert_eq!(adapter.outcome_deadline(), None, "a turn is running");
        assert_eq!(run_outcome(&lost, run), None);
        assert!(adapter.activity.is_busy());
        assert_eq!(given_back(&adapter), ["first"], "should the chat end now");

        let result = if stop_pressed {
            let still = json!({"still_queued":[]});
            reply(&mut adapter, &asked, "interrupt", Some(still));
            json!({"type":"result","uuid":"next","subtype":"error_during_execution",
                "is_error":true,"terminal_reason":"aborted_streaming"})
        } else {
            json!({"type":"result","uuid":"next","subtype":"success","is_error":false,
                "terminal_reason":"completed","stop_reason":"end_turn"})
        };
        let ended = adapter.receive(result).unwrap();
        assert!(ended.writes.is_empty(), "nothing is sent again");
        assert!(shows(&ended, "first") && shows(&ended, MAY_NOT_HAVE_GONE));
        let outcome = if stop_pressed {
            Kind::Cancelled
        } else {
            Kind::Succeeded
        };
        assert_eq!(run_outcome(&ended, run), Some(outcome));
        assert!(!adapter.activity.is_busy() && adapter.hand_over.is_none());
        assert!(adapter.queued.is_empty() && adapter.held.is_empty());
        assert_eq!(adapter.send_now, None);
        assert_eq!(given_back(&adapter), ["first"], "End chat returns it");
    }
}

/// Taken back while the next turn compacts, the message leaves that turn
/// running: it ends the run with its own result.
#[test]
fn a_message_taken_back_while_the_next_turn_compacts_ends_nothing() {
    let (mut adapter, run, first) = handed_over(true);
    adapter.receive(compacting(0)).unwrap();
    adapter
        .command(Command::RemoveQueued { id: first.clone() })
        .unwrap();
    let gone = lifecycle(&mut adapter, &first, "cancelled");
    assert_eq!(run_outcome(&gone, run), None);
    assert!(adapter.activity.is_busy() && adapter.compacting());
    let ended = adapter
        .receive(
            json!({"type":"result","uuid":"next","subtype":"success","is_error":false,
            "terminal_reason":"completed","stop_reason":"end_turn"}),
        )
        .unwrap();
    assert_eq!(
        run_outcome(&ended, run),
        Some(crate::notifications::Kind::Succeeded)
    );
    assert!(!adapter.activity.is_busy() && adapter.hand_over.is_none());
}

/// The turn that compacts can go idle without a result or the message's
/// start. That ends it, so the conversation is free, and a Stop that ended
/// it is said to have.
#[test]
fn a_turn_that_compacts_and_goes_idle_without_a_result_frees_the_conversation() {
    use crate::notifications::Kind;

    for stop_pressed in [false, true] {
        let (mut adapter, run, first) = handed_over(true);
        adapter.receive(compacting(0)).unwrap();
        idle(&mut adapter);
        assert_eq!(adapter.outcome_deadline(), None, "it is still compacting");
        if stop_pressed {
            let asked = adapter.interrupt_by_reader().unwrap();
            lifecycle(&mut adapter, &first, "cancelled");
            let still = json!({"still_queued":[]});
            reply(&mut adapter, &asked, "interrupt", Some(still));
            adapter.receive(compacted("failed")).unwrap();
        } else {
            adapter.receive(compacted("success")).unwrap();
        }
        idle(&mut adapter);
        let expired = expire(&mut adapter);
        let (ended, outcome) = if stop_pressed {
            assert!(shows(&expired, chat::STOPPED_UNATTRIBUTED_NOTICE));
            (expired, Kind::Cancelled)
        } else {
            assert_eq!(
                expired.writes[0]["request"],
                json!({"subtype":"cancel_async_message","message_uuid":first})
            );
            assert_eq!(run_outcome(&expired, run), None);
            assert!(adapter.activity.is_busy());
            let back = lifecycle(&mut adapter, &first, "cancelled");
            (back, Kind::Interrupted)
        };
        assert_eq!(run_outcome(&ended, run), Some(outcome));
        assert!(!adapter.activity.is_busy() && adapter.hand_over.is_none());
        assert_eq!(adapter.held.len(), 1, "it waits for the person");
        assert!(!adapter.turn_start.is_started());
    }
}

/// Sent again by the person, a lost message has a new one standing for it,
/// and the chat's end doesn't give it back to be sent a third time.
#[test]
fn a_lost_message_the_person_sends_again_is_not_given_back() {
    let (mut adapter, _, _) = handed_over(true);
    idle(&mut adapter);
    let asked = expire(&mut adapter);
    reply(&mut adapter, &asked, "cancel_async_message", None);
    expire(&mut adapter);
    assert_eq!(given_back(&adapter), ["first"]);
    let other = queue(&mut adapter, "second", PromptMode::Send, true);
    assert!(given_back(&adapter).contains(&"first".to_owned()));
    lifecycle(&mut adapter, &other, "started");
    queue(&mut adapter, "first", PromptMode::Queue, false);
    assert_eq!(given_back(&adapter), ["first"], "only the new one is left");
}

/// With the message before it lost, one queued here waits for the person
/// rather than starting on its own out of order.
#[test]
fn what_waits_behind_a_lost_message_waits_for_the_person() {
    let (mut adapter, _, _) = handed_over(true);
    idle(&mut adapter);
    adapter
        .send_prompt("second".into(), vec![], PromptMode::Queue)
        .unwrap();
    let asked = expire(&mut adapter);
    reply(&mut adapter, &asked, "cancel_async_message", None);
    expire(&mut adapter);
    assert!(adapter.held_state.is_held_for_reader());
    assert!(!adapter.queued_turn_reserved);
    assert_eq!(given_back(&adapter), ["first", "second"]);
}

/// A lost message still in the queue as the conversation is reset is shown
/// in the new one, as nothing can start it any more.
#[test]
fn a_reset_shows_a_message_claude_lost() {
    let (mut adapter, _, first) = handed_over(true);
    let asked = adapter
        .command(Command::RemoveQueued { id: first })
        .unwrap();
    reply(&mut adapter, &asked, "cancel_async_message", None);
    let reset = adapter
        .receive(json!({"type":"conversation_reset"}))
        .unwrap();
    assert!(shows(&reset, "first") && shows(&reset, MAY_NOT_HAVE_GONE));
    assert!(adapter.queued.is_empty());
    assert_eq!(given_back(&adapter), ["first"]);
}

/// The message can start while Claude Code is being asked for it.
#[test]
fn a_message_that_starts_as_it_is_asked_back_carries_the_run_on() {
    let (mut adapter, run, first) = handed_over(true);
    idle(&mut adapter);
    let asked = expire(&mut adapter);
    lifecycle(&mut adapter, &first, "started");
    adapter
        .receive(
            json!({"type":"control_response","response":{"subtype":"success",
            "request_id":asked.writes[0]["request_id"],"response":{"cancelled":false}}}),
        )
        .unwrap();
    assert_eq!(adapter.outcome_deadline(), None);
    let done = adapter
        .receive(json!({"type":"result","subtype":"success","is_error":false,
            "terminal_reason":"completed","stop_reason":"end_turn"}))
        .unwrap();
    assert_eq!(
        run_outcome(&done, run),
        Some(crate::notifications::Kind::Succeeded)
    );
    assert!(!adapter.activity.is_busy() && adapter.held.is_empty());
}

/// Settled as one Claude Code left without a result, the turn that made way
/// can still get one. It ends neither the run nor the wait for the message.
#[test]
fn a_late_result_of_the_turn_that_made_way_ends_nothing() {
    let (mut adapter, run, first) = handed_over(false);
    let late = adapter.receive(late_result()).unwrap();
    assert!(late.events.is_empty());
    assert!(adapter.hand_over.is_some() && adapter.activity.is_busy());
    assert!(adapter.outcome_deadline().is_some());
    lifecycle(&mut adapter, &first, "started");
    assert_eq!(
        adapter.execution.run_id(),
        Some(run),
        "its turn carries the run on"
    );
}

/// The person can take the message back while Claude Code sits idle on it.
#[test]
fn a_message_taken_back_after_an_idle_hand_over_frees_the_conversation() {
    let (mut adapter, run, first) = handed_over(false);
    let asked = adapter
        .command(Command::RemoveQueued { id: first.clone() })
        .unwrap();
    assert_eq!(asked.writes.len(), 1);
    let gone = lifecycle(&mut adapter, &first, "cancelled");
    assert!(
        gone.events
            .contains(&Event::QueueRemoval(chat::QueueRemoval {
                id: first,
                removed: true,
            }))
    );
    assert_eq!(
        run_outcome(&gone, run),
        Some(crate::notifications::Kind::Succeeded)
    );
    assert!(!adapter.activity.is_busy() && adapter.held.is_empty());
    assert_eq!(adapter.send_now, None);
}

fn finished(step: &Step) -> bool {
    step.events.iter().any(|event| {
        matches!(
            event,
            Event::TurnFinished {
                outcome: crate::notifications::Kind::Succeeded,
                ..
            }
        )
    })
}

/// A turn cut short for its queue stays at work until the messages start,
/// so the conversation never reads idle in between, and the turn they start
/// takes the run on.
#[test]
fn the_conversation_stays_at_work_until_what_it_made_way_for_starts() {
    let mut adapter = working();
    adapter.execution.start(crate::model::RunId::new(), ());
    let first = queue(&mut adapter, "first", PromptMode::Steer, true);
    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    answer(
        &mut adapter,
        &asked,
        json!({"still_queued":[first],"send_now":"delivering"}),
    );
    let ended = adapter
        .receive(json!({"type":"result","subtype":"success","is_error":false,
            "terminal_reason":"aborted_streaming","stop_reason":"tool_use"}))
        .unwrap();
    assert!(adapter.activity.is_busy());
    assert!(
        !ended
            .events
            .iter()
            .any(|event| matches!(event, Event::Waiting(false)))
    );
    let started = adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":first,"state":"started"}))
        .unwrap();
    assert!(
        started
            .events
            .iter()
            .any(|event| matches!(event, Event::TurnStarted))
    );
    assert!(!finished(&started));
    assert_eq!(states(&started), [None]);
    assert!(adapter.hand_over.is_none());
    assert!(
        adapter.execution.is_active(),
        "the new turn carries the run"
    );
}

/// Should what it made way for be taken back before it starts, the turn
/// that made way settles itself and its run, as a turn that finished.
#[test]
fn a_turn_whose_queue_is_taken_back_before_it_starts_settles_then() {
    let mut adapter = working();
    adapter.execution.start(crate::model::RunId::new(), ());
    let first = queue(&mut adapter, "first", PromptMode::Steer, true);
    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    answer(
        &mut adapter,
        &asked,
        json!({"still_queued":[first],"send_now":"delivering"}),
    );
    let ended = adapter
        .receive(json!({"type":"result","subtype":"success","is_error":false,
            "terminal_reason":"aborted_streaming","stop_reason":"tool_use"}))
        .unwrap();
    assert!(!finished(&ended));
    let gone = adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":first,"state":"cancelled"}))
        .unwrap();
    assert!(finished(&gone));
    assert!(gone.events.iter().any(|event| matches!(
        event,
        Event::Execution {
            event: crate::agent_execution::ProviderEvent::Finished { .. },
            ..
        }
    )));
    assert!(!adapter.activity.is_busy());
    assert!(adapter.execution.is_empty());
}

/// A courier message Claude Code holds starts the next turn even when the
/// person takes back what the turn made way for, so the conversation stays
/// at work until it does.
#[test]
fn a_held_courier_message_keeps_a_turn_that_made_way_at_work() {
    let mut adapter = working();
    confirm_courier_turn(&mut adapter);
    let courier = adapter
        .courier_steer(Command::Prompt {
            text: "[Message from Release notes]".into(),
            attachments: Vec::new(),
            mode: PromptMode::Steer,
        })
        .unwrap();
    let courier = string(&courier.writes[0], "uuid").to_owned();
    adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":courier,"state":"queued"}))
        .unwrap();
    let first = queue(&mut adapter, "first", PromptMode::Steer, true);
    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    answer(
        &mut adapter,
        &asked,
        json!({"still_queued":[courier, first],"send_now":"delivering"}),
    );
    adapter
        .receive(json!({"type":"result","subtype":"success","is_error":false,
            "terminal_reason":"aborted_streaming","stop_reason":"tool_use"}))
        .unwrap();
    let gone = adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":first,"state":"cancelled"}))
        .unwrap();
    assert!(finished(&gone));
    assert!(adapter.activity.is_busy());
    let started = adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":courier,"state":"started"}))
        .unwrap();
    assert!(started.events.contains(&Event::TurnStarted));
    assert!(started.events.contains(&Event::TurnStartConfirmed));
    assert!(
        started
            .events
            .iter()
            .any(|event| matches!(event, Event::Item(_)))
    );
    assert!(adapter.activity.is_busy());
    adapter
        .receive(json!({"type":"result","subtype":"success","is_error":false}))
        .unwrap();
    assert!(!adapter.activity.is_busy());
}

/// A message on its way back to the composer is neither named nor waited
/// for: the request names the next.
#[test]
fn a_message_being_taken_back_is_not_sent_now() {
    let mut adapter = working();
    let first = queue(&mut adapter, "first", PromptMode::Steer, true);
    let second = queue(&mut adapter, "second", PromptMode::Steer, true);
    adapter
        .command(Command::RemoveQueued { id: first.clone() })
        .unwrap();
    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    assert_eq!(
        requests(&asked)[0]["request"]["message_uuid"],
        second.as_str()
    );
    assert_eq!(
        adapter.send_now_request.as_ref().unwrap().messages,
        std::slice::from_ref(&second)
    );
    // Its leaving does not end the request for the one still waiting.
    let gone = adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":first,"state":"cancelled"}))
        .unwrap();
    assert!(states(&gone).is_empty());
    assert_eq!(adapter.send_now, Some(chat::SendNow::Requested));
}

/// A take-back Claude refuses is answered as kept, for the composer to say
/// where the reader asked; it is not the conversation's error.
#[test]
fn a_refused_take_back_is_answered_as_kept_and_not_as_an_error() {
    let mut adapter = working();
    let id = queue(&mut adapter, "started already", PromptMode::Steer, true);
    let asked = adapter
        .command(Command::RemoveQueued { id: id.clone() })
        .unwrap();
    let request_id = string(&asked.writes[0], "request_id").to_owned();
    let refused = adapter
        .receive(
            json!({"type":"control_response","response":{"subtype":"error",
            "request_id":request_id,"error":"Message not found in queue"}}),
        )
        .unwrap();
    assert!(
        refused.events.iter().any(|event| matches!(
            event,
            Event::QueueRemoval(removal) if removal.id == id && !removal.removed
        )),
        "{:?}",
        refused.events
    );
    assert!(errors(&refused).is_empty(), "{:?}", refused.events);
    assert!(!adapter.taking_back(&id));
}

/// Claude Code's accounts of a turn it cut short, and of turns that ended on
/// their own, which must not be taken for making way.
#[test]
fn only_a_result_that_names_an_abort_or_stops_for_a_call_is_cut_short() {
    for frame in [
        json!({"subtype":"success","stop_reason":"tool_use","terminal_reason":"aborted_streaming"}),
        json!({"subtype":"success","stop_reason":null,"terminal_reason":"aborted_streaming"}),
        json!({"subtype":"success","stop_reason":"tool_use"}),
        json!({"subtype":"error_during_execution","is_error":true,"terminal_reason":"aborted_tools",
            "errors":["[ede_diagnostic] result_type=user last_content_type=n/a stop_reason=tool_use"]}),
    ] {
        assert!(cut_short(&frame), "{frame}");
    }
    for frame in [
        json!({"subtype":"success","stop_reason":"end_turn","terminal_reason":"completed"}),
        json!({"subtype":"success","stop_reason":"end_turn"}),
        json!({"subtype":"error_during_execution","is_error":true,"terminal_reason":"aborted_streaming",
            "errors":["API Error: 529 overloaded"]}),
        json!({"subtype":"error_max_turns","is_error":true}),
        json!({"subtype":"error_during_execution","is_error":true}),
        json!({"subtype":"error_during_execution","is_error":true,"errors":[]}),
    ] {
        assert!(!cut_short(&frame), "{frame}");
    }
}

#[test]
fn a_stop_pressed_meanwhile_is_still_the_persons_stop() {
    let mut adapter = working();
    let first = queue(&mut adapter, "first", PromptMode::Steer, true);
    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    answer(
        &mut adapter,
        &asked,
        json!({"still_queued":[first],"send_now":"delivering"}),
    );
    let stop = adapter.command(Command::Interrupt).unwrap();
    let id = string(&stop.writes[0], "request_id").to_owned();
    adapter
        .receive(
            json!({"type":"control_response","response":{"subtype":"success",
            "request_id":id,"response":{"still_queued":[first]}}}),
        )
        .unwrap();
    let ended = adapter
        .receive(
            json!({"type":"result","subtype":"error_during_execution","is_error":true,
            "terminal_reason":"aborted_tools","stop_reason":"tool_use",
            "errors":["[ede_diagnostic] result_type=user"]}),
        )
        .unwrap();
    assert_eq!(states(&ended), [None]);
    assert!(adapter.ended_interrupted);
}

#[test]
fn a_real_failure_during_send_now_is_still_reported() {
    let mut adapter = working();
    let first = queue(&mut adapter, "first", PromptMode::Steer, true);
    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    answer(
        &mut adapter,
        &asked,
        json!({"still_queued":[first],"send_now":"delivering"}),
    );
    let ended = adapter
        .receive(
            json!({"type":"result","subtype":"error_during_execution","is_error":true,
            "errors":["API Error: 529 overloaded"]}),
        )
        .unwrap();
    assert_eq!(errors(&ended), ["API Error: 529 overloaded"]);
    assert!(ended.events.iter().any(|event| matches!(
        event,
        Event::TurnFinished {
            outcome: crate::notifications::Kind::Failed,
            ..
        }
    )));
}

#[test]
fn a_reset_forgets_the_request() {
    let mut adapter = working();
    queue(&mut adapter, "first", PromptMode::Steer, true);
    adapter.command(Command::SendQueuedNow).unwrap();
    adapter
        .receive(json!({"type":"conversation_reset"}))
        .unwrap();
    assert!(adapter.send_now.is_none() && adapter.send_now_request.is_none());
}

/// Replays of what Claude Code 2.1.296 did, recorded by the #2061 harness:
/// the frames the CLI wrote, and the requests the recorder made, which are
/// made again through the adapter here. IDs the adapter chooses afresh are
/// translated in the CLI's later frames.
mod recorded {
    use super::*;

    struct Replay {
        adapter: Claude,
        events: Vec<Event>,
        writes: Vec<Value>,
        names: HashMap<String, String>,
    }

    fn translate(value: &mut Value, names: &HashMap<String, String>) {
        match value {
            Value::String(text) => {
                if let Some(name) = names.get(text.as_str()) {
                    *text = name.clone();
                }
            }
            Value::Array(values) => values.iter_mut().for_each(|v| translate(v, names)),
            Value::Object(values) => values.values_mut().for_each(|v| translate(v, names)),
            _ => {}
        }
    }

    impl Replay {
        fn take(&mut self, step: Step) -> Vec<Value> {
            self.events.extend(step.events);
            self.writes.extend(step.writes.iter().cloned());
            step.writes
        }

        fn asked(&mut self, frame: &Value) {
            let (recorded, step) = if frame["type"] == "user" {
                let mode = match frame["priority"].as_str() {
                    Some("next") => PromptMode::Steer,
                    Some("later") => PromptMode::Queue,
                    _ => PromptMode::Send,
                };
                let text = frame["message"]["content"][0]["text"].as_str().unwrap();
                let step = self.adapter.send_prompt(text.into(), vec![], mode).unwrap();
                let recorded = string(frame, "uuid").to_owned();
                if mode == PromptMode::Queue {
                    let chosen = self.adapter.held.last().unwrap().input.preview.id.clone();
                    self.names.insert(recorded.clone(), chosen);
                }
                (recorded, step)
            } else {
                let command = if frame["request"]["send_now"] == true {
                    Command::SendQueuedNow
                } else {
                    Command::Interrupt
                };
                let step = self.adapter.command(command).unwrap();
                (string(frame, "request_id").to_owned(), step)
            };
            let writes = self.take(step);
            if let Some(chosen) = writes
                .iter()
                .find_map(|write| write["request_id"].as_str())
                .or_else(|| {
                    (frame["type"] == "user")
                        .then(|| writes.iter().find_map(|write| write["uuid"].as_str()))
                        .flatten()
                })
            {
                self.names.insert(recorded, chosen.to_owned());
            } else if frame["request"]["send_now"] == true {
                // Locally buffered Queue messages flush on SendQueuedNow and
                // wait for `queued` admission before writing the interrupt.
                let flushed: Vec<String> = writes
                    .iter()
                    .filter(|write| write["type"] == "user")
                    .filter_map(|write| write["uuid"].as_str().map(str::to_owned))
                    .collect();
                for uuid in flushed {
                    let admitted = self
                        .adapter
                        .receive(
                            json!({"type":"command_lifecycle","command_uuid":uuid,"state":"queued"}),
                        )
                        .unwrap();
                    let sent = self.take(admitted);
                    if let Some(chosen) = sent.iter().find_map(|write| write["request_id"].as_str())
                    {
                        self.names.insert(recorded.clone(), chosen.to_owned());
                    }
                }
            }
        }

        fn play(name: &str, body: &str) -> Self {
            let mut replay = Self {
                adapter: Claude {
                    ready: true,
                    ..Default::default()
                },
                events: Vec::new(),
                writes: Vec::new(),
                names: HashMap::new(),
            };
            // The recorder allowed every permission request as soon as it was
            // asked, and kept no record of answering. Only a request Claude
            // itself withdrew went unanswered.
            let withdrawn: HashSet<String> = body
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|record| record["frame"]["type"] == "control_cancel_request")
                .map(|record| string(&record["frame"], "request_id").to_owned())
                .collect();
            for line in body.lines() {
                let record: Value = serde_json::from_str(line).unwrap();
                let mut frame = record["frame"].clone();
                match record["dir"].as_str() {
                    Some("in") => replay.asked(&frame),
                    // The recordings keep no tool input fragments, so a tool
                    // block streamed from them would close empty over the
                    // call its assistant frame delivers whole.
                    Some("out") if frame["event"]["content_block"]["type"] == "tool_use" => {}
                    Some("out") => {
                        translate(&mut frame, &replay.names);
                        let asked = (frame["type"] == "control_request"
                            && frame["request"]["subtype"] == "can_use_tool")
                            .then(|| string(&frame, "request_id").to_owned())
                            .filter(|id| !withdrawn.contains(id));
                        let step = replay
                            .adapter
                            .receive(frame)
                            .unwrap_or_else(|error| panic!("{name}: {error}\n{line}"));
                        replay.take(step);
                        if let Some(request_id) = asked {
                            let step = replay
                                .adapter
                                .command(Command::Answer {
                                    request_id,
                                    action: "allow".into(),
                                    answers: vec![],
                                })
                                .unwrap_or_else(|error| panic!("{name}: {error}\n{line}"));
                            replay.take(step);
                        }
                    }
                    _ => {}
                }
            }
            replay
        }

        fn errors(&self) -> Vec<&str> {
            self.events
                .iter()
                .filter_map(|event| match event {
                    Event::Error { message, .. } => Some(message.as_str()),
                    _ => None,
                })
                .collect()
        }

        fn outcomes(&self) -> Vec<crate::notifications::Kind> {
            self.events
                .iter()
                .filter_map(|event| match event {
                    Event::TurnFinished { outcome, .. } => Some(*outcome),
                    _ => None,
                })
                .collect()
        }

        fn states(&self) -> Vec<Option<chat::SendNow>> {
            self.events
                .iter()
                .filter_map(|event| match event {
                    Event::SendNow(state) => Some(*state),
                    _ => None,
                })
                .collect()
        }

        fn shown_text(&self) -> Vec<String> {
            self.events
                .iter()
                .filter_map(|event| match event {
                    Event::Item(Item {
                        content: ItemContent::Text { text, .. },
                        ..
                    }) => Some(text.clone()),
                    _ => None,
                })
                .collect()
        }
    }

    macro_rules! trace {
        ($name:literal) => {
            Replay::play(
                $name,
                include_str!(concat!(
                    "../../../../../../tests/fixtures/claude-send-now/",
                    $name,
                    ".jsonl"
                )),
            )
        };
    }

    #[test]
    fn a_blocked_command_moves_aside_and_the_turn_takes_the_message() {
        let replay = trace!("sn_fg_bash_next");
        assert_eq!(
            replay.states(),
            [
                Some(chat::SendNow::Requested),
                Some(chat::SendNow::Delivering),
                None
            ]
        );
        let request = replay
            .writes
            .iter()
            .find(|write| write["request"]["send_now"] == true)
            .unwrap();
        assert!(request["request"].get("_cagents_turn").is_none());
        assert!(replay.errors().is_empty(), "{:?}", replay.errors());
        assert!(replay.adapter.queued.is_empty());
        assert!(
            replay
                .shown_text()
                .iter()
                .any(|text| text.starts_with("BANANA"))
        );
        assert!(
            !replay
                .outcomes()
                .contains(&crate::notifications::Kind::Cancelled)
        );
    }

    #[test]
    fn a_reply_stopped_to_deliver_is_neither_a_failure_nor_a_stop() {
        let replay = trace!("k_text_next");
        assert_eq!(
            replay.states(),
            [
                Some(chat::SendNow::Requested),
                Some(chat::SendNow::Stopped),
                None
            ]
        );
        assert!(replay.errors().is_empty(), "{:?}", replay.errors());
        // Only the turn it made way for reports, and it succeeded.
        assert_eq!(replay.outcomes(), [crate::notifications::Kind::Succeeded]);
        assert_eq!(stop_words(&replay.events), [chat::CUT_SHORT_NOTICE]);
        assert!(
            replay
                .shown_text()
                .iter()
                .any(|text| text.starts_with("BANANA"))
        );
    }

    #[test]
    fn a_turn_cut_short_to_deliver_a_message_for_its_end_reports_once() {
        let replay = trace!("sn_fg_bash_later");
        assert!(replay.states().contains(&Some(chat::SendNow::Delivering)));
        assert!(replay.errors().is_empty(), "{:?}", replay.errors());
        assert_eq!(replay.outcomes(), [crate::notifications::Kind::Succeeded]);
        assert!(replay.adapter.queued.is_empty());
    }

    #[test]
    fn a_stop_after_send_now_stops_the_turn_as_the_person_asked() {
        let replay = trace!("sn_interrupt_before");
        assert!(replay.errors().is_empty(), "{:?}", replay.errors());
        assert_eq!(
            replay.outcomes(),
            [
                crate::notifications::Kind::Cancelled,
                crate::notifications::Kind::Succeeded
            ]
        );
    }
}

/// The status the step left, busy or not.
fn shown(step: &Step) -> Option<(bool, &str)> {
    step.events.iter().rev().find_map(|event| match event {
        Event::Status { busy, detail } => Some((*busy, detail.as_str())),
        _ => None,
    })
}

fn compacting(chars: u64) -> Value {
    json!({"type":"system","subtype":"status","status":"compacting",
        "compact_output_chars":chars})
}

fn compacted(result: &str) -> Value {
    json!({"type":"system","subtype":"status","status":null,"compact_result":result})
}

/// Claude Code 2.1.325 answers `delivering` over a turn compacting the
/// conversation by itself, and moves the messages only once that ends. All
/// that while, the status says it is compacting, whatever else the turn
/// reports, and the request stays answered as delivering.
#[test]
fn delivering_during_an_automatic_compaction_holds_until_it_ends() {
    let mut adapter = working();
    let requesting = adapter
        .receive(json!({"type":"system","subtype":"status","status":"requesting"}))
        .unwrap();
    assert_eq!(shown(&requesting), Some((true, WORKING)));
    let id = queue(
        &mut adapter,
        "check the retry path",
        PromptMode::Queue,
        true,
    );
    let started = adapter.receive(compacting(0)).unwrap();
    // The snapshot carries it as a fact beside the status's words.
    assert!(Adapter::compacting(&adapter));
    assert_eq!(shown(&started), Some((true, COMPACTING)));

    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    assert_eq!(states(&asked), [Some(chat::SendNow::Requested)]);
    let admitted = adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":id,"state":"queued"}))
        .unwrap();
    let answered = answer(
        &mut adapter,
        &admitted,
        json!({"still_queued":[id],"send_now":"delivering"}),
    );
    assert_eq!(states(&answered), [Some(chat::SendNow::Delivering)]);

    // Claude Code repeats the status while it writes the summary, and the
    // turn reports other progress meanwhile: neither replaces it.
    assert!(adapter.receive(compacting(1200)).unwrap().events.is_empty());
    let more = queue(&mut adapter, "and the timeout", PromptMode::Steer, false);
    let admitted = adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":more,"state":"queued"}))
        .unwrap();
    assert_eq!(shown(&admitted), Some((true, COMPACTING)));
    assert_eq!(adapter.send_now, Some(chat::SendNow::Delivering));

    // It ends with the status cleared; the turn goes back to its work, and
    // the request holds until the messages start.
    let ended = adapter.receive(compacted("success")).unwrap();
    assert!(!Adapter::compacting(&adapter));
    assert_eq!(shown(&ended), Some((true, WORKING)));
    assert!(states(&ended).is_empty());
    assert!(
        requests(&ended).is_empty(),
        "ending compaction must not resend"
    );
    assert_eq!(
        adapter
            .queued
            .iter()
            .map(|message| &message.id)
            .collect::<Vec<_>>(),
        [&more, &id]
    );
    for message in [&id, &more] {
        adapter
            .receive(json!({"type":"command_lifecycle","command_uuid":message,"state":"started"}))
            .unwrap();
    }
    assert_eq!(adapter.send_now, None);
    let request = adapter
        .receive(json!({"type":"system","subtype":"status","status":"requesting"}))
        .unwrap();
    assert_eq!(shown(&request), Some((true, WORKING)));
}

/// Send now pressed just before Claude Code starts compacting: the request
/// is answered once the compaction is under way, and the status says what
/// holds it.
#[test]
fn send_now_asked_before_a_compaction_starts_is_answered_during_it() {
    let mut adapter = working();
    let id = queue(
        &mut adapter,
        "check the retry path",
        PromptMode::Queue,
        true,
    );
    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    assert_eq!(states(&asked), [Some(chat::SendNow::Requested)]);
    let admitted = adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":id,"state":"queued"}))
        .unwrap();
    let started = adapter.receive(compacting(0)).unwrap();
    assert_eq!(shown(&started), Some((true, COMPACTING)));
    assert!(states(&started).is_empty());
    let answered = answer(
        &mut adapter,
        &admitted,
        json!({"still_queued":[id],"send_now":"delivering"}),
    );
    assert_eq!(states(&answered), [Some(chat::SendNow::Delivering)]);
    assert_eq!(adapter.send_now, Some(chat::SendNow::Delivering));
}

#[test]
fn manual_compaction_needs_parent_status_and_ends_at_the_boundary() {
    let mut adapter = working();
    adapter.activity.set_reserved(false);
    adapter.commands.push(chat::SlashCommand {
        name: "compact".into(),
        description: "Compact the conversation".into(),
    });
    adapter.command(Command::Compact).unwrap();
    assert!(!adapter.compacting());

    let mut child_status = compacting(0);
    child_status["parent_tool_use_id"] = json!("child");
    adapter.receive(child_status).unwrap();
    assert!(!adapter.compacting());

    adapter.receive(compacting(0)).unwrap();
    assert!(adapter.compacting());
    adapter
        .receive(
            json!({"type":"system","subtype":"compact_boundary","uuid":"manual",
            "compact_metadata":{"trigger":"manual"}}),
        )
        .unwrap();
    assert!(!adapter.compacting());
}

/// A compaction that fails says so until the turn goes on; one the turn
/// ends with, by a Stop, leaves no status behind it.
#[test]
fn a_compaction_that_fails_or_is_stopped_ends_its_status() {
    let mut adapter = working();
    adapter.receive(compacting(0)).unwrap();
    let failed = adapter.receive(compacted("failed")).unwrap();
    assert!(!adapter.compacting());
    assert_eq!(shown(&failed), Some((true, COMPACTION_FAILED)));
    let request = adapter
        .receive(json!({"type":"system","subtype":"status","status":"requesting"}))
        .unwrap();
    assert_eq!(shown(&request), Some((true, WORKING)));

    let mut adapter = working();
    adapter.turn_start.begin();
    adapter.receive(compacting(0)).unwrap();
    let stopping = adapter.command(Command::Interrupt).unwrap();
    assert_eq!(shown(&stopping), Some((true, chat::TURN_STOPPING)));
    // Claude Code's status while the stop lands still reads as stopping.
    let repeat = adapter.receive(compacting(40)).unwrap();
    assert!(repeat.events.is_empty());
    let settled = adapter
        .receive(
            json!({"type":"result","uuid":"stopped","subtype":"error_during_execution",
            "is_error":true,"terminal_reason":"aborted_streaming"}),
        )
        .unwrap();
    assert!(!settled.events.iter().any(|event| matches!(
        event,
        Event::Status { detail, .. } if detail == COMPACTING
    )));
    assert!(!adapter.activity.is_compacting());
    // A status cleared after the turn has ended changes nothing.
    assert!(
        adapter
            .receive(compacted("failed"))
            .unwrap()
            .events
            .is_empty()
    );
}

/// With no network Claude Code tries again for minutes, which is no more than
/// "working" to a person who isn't told.
#[test]
fn a_request_claude_code_makes_again_says_why_until_it_is_answered() {
    let retry = |attempt: u64, status: Option<u64>| {
        json!({"type":"system","subtype":"api_retry","attempt":attempt,"max_retries":10,
            "retry_delay_ms":2000,"error_status":status,"error":"unknown"})
    };
    let mut adapter = working();
    assert!(adapter.receive(retry(1, None)).unwrap().events.is_empty());
    // Unless the wait is long.
    let mut long = retry(1, Some(429));
    long["retry_delay_ms"] = json!(3_600_000);
    assert_eq!(
        shown(&adapter.receive(long).unwrap()),
        Some((true, "Claude is limiting requests. Trying again (1 of 10)"))
    );
    let lost = "Can't reach Claude. Trying again (3 of 10)";
    let step = adapter.receive(retry(3, None)).unwrap();
    assert_eq!(shown(&step), Some((true, lost)));
    assert!(chat::is_trying_again(lost));
    // Each attempt starts a request, which is no answer yet.
    let request = adapter
        .receive(json!({"type":"system","subtype":"status","status":"requesting"}))
        .unwrap();
    assert_eq!(shown(&request), Some((true, lost)));
    let busy = adapter.receive(retry(4, Some(529))).unwrap();
    assert_eq!(
        shown(&busy),
        Some((true, "Claude is overloaded. Trying again (4 of 10)"))
    );
    let answer = adapter
        .receive(
            json!({"type":"stream_event","event":{"type":"message_start",
            "message":{"id":"answer","role":"assistant","content":[]}}}),
        )
        .unwrap();
    assert_eq!(shown(&answer), Some((true, WORKING)));

    // A compaction makes requests too.
    adapter.receive(compacting(10)).unwrap();
    let held = adapter.receive(retry(3, None)).unwrap();
    assert_eq!(shown(&held), Some((true, lost)));
    // It says that it runs whether or not it is answered.
    assert!(adapter.receive(compacting(10)).unwrap().events.is_empty());
    let more = adapter.receive(compacting(20)).unwrap();
    assert_eq!(shown(&more), Some((true, COMPACTING)));
    adapter.receive(retry(3, None)).unwrap();
    let over = adapter.receive(compacted("success")).unwrap();
    assert_eq!(shown(&over), Some((true, WORKING)));

    // One that gives up ends the turn.
    adapter.receive(retry(2, None)).unwrap();
    adapter
        .receive(json!({"type":"result","uuid":"gave-up","subtype":"success",
            "is_error":true,"result":"API Error: Unable to connect to API"}))
        .unwrap();
    assert!(adapter.trying_again.is_none());
    assert!(adapter.receive(retry(3, None)).unwrap().events.is_empty());
}

/// As in the reported case: a Send now answered `stopped` hands the queue to
/// a turn that compacts before anything else. That compaction is the new
/// turn at work, so a Stop pressed during it stops that turn and says so.
#[test]
fn a_stop_during_the_compaction_a_send_now_waits_on_reads_as_stopping() {
    let mut adapter = working();
    let id = queue(
        &mut adapter,
        "check the retry path",
        PromptMode::Queue,
        true,
    );
    let asked = adapter.command(Command::SendQueuedNow).unwrap();
    assert_eq!(states(&asked), [Some(chat::SendNow::Requested)]);
    let admitted = adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":id,"state":"queued"}))
        .unwrap();
    let answered = answer(
        &mut adapter,
        &admitted,
        json!({"still_queued":[id],"send_now":"stopped"}),
    );
    assert_eq!(states(&answered), [Some(chat::SendNow::Stopped)]);
    adapter
        .receive(
            json!({"type":"result","subtype":"error_during_execution","is_error":true,
            "terminal_reason":"aborted_streaming"}),
        )
        .unwrap();
    assert!(adapter.activity.is_busy() && adapter.hand_over.is_some());

    let started = adapter.receive(compacting(0)).unwrap();
    assert!(started.events.contains(&Event::TurnStartConfirmed));
    assert_eq!(shown(&started), Some((true, COMPACTING)));
    assert_eq!(adapter.send_now, Some(chat::SendNow::Stopped));
    assert!(
        requests(&adapter.command(Command::SendQueuedNow).unwrap()).is_empty(),
        "the first request is still delivering the queue"
    );
    let stop = adapter.command(Command::Interrupt).unwrap();
    assert_eq!(shown(&stop), Some((true, chat::TURN_STOPPING)));
    assert!(adapter.receive(compacting(300)).unwrap().events.is_empty());
    let settled = adapter
        .receive(
            json!({"type":"result","uuid":"successor","subtype":"error_during_execution",
            "is_error":true,"errors":["API Error: 529 overloaded"]}),
        )
        .unwrap();
    assert_eq!(states(&settled), [None]);
    assert!(!adapter.compacting());
    assert!(adapter.hand_over.is_none());
}
