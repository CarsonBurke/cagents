//! A finished exchange's fold (#6937): once a later message follows, the
//! work between a prompt and its answer goes under one "Worked for" line,
//! and the answer stays in view.

use super::figure_tests::texts;
use super::*;
use crate::app::chat_ui::worked::{worked, worked_for};

fn stamped(id: &str, role: chat::Role, content: ItemContent, at: u64) -> chat::Item {
    chat::Item {
        id: id.into(),
        role,
        content,
        started_at: Some(at),
        at: Some(at + 500),
    }
}

fn command(id: &str, status: chat::ToolStatus, at: u64) -> chat::Item {
    stamped(
        id,
        chat::Role::Assistant,
        ItemContent::Command {
            label: String::new(),
            command: format!("cargo test {id}"),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status,
            exit_code: match status {
                chat::ToolStatus::Running => None,
                chat::ToolStatus::Failed => Some(1),
                _ => Some(0),
            },
            duration_ms: None,
            output: String::new(),
        },
        at,
    )
}

fn text(id: &str, role: chat::Role, words: &str, at: u64) -> chat::Item {
    stamped(
        id,
        role,
        ItemContent::Text {
            text: words.into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        at,
    )
}

/// What the agent says of its work as it goes, rather than to the reader.
fn narrates(id: &str, words: &str, at: u64) -> chat::Item {
    stamped(
        id,
        chat::Role::Assistant,
        ItemContent::Text {
            text: words.into(),
            thinking: false,
            phase: chat::Phase::Commentary,
        },
        at,
    )
}

fn thinks(id: &str, words: &str, at: u64) -> chat::Item {
    stamped(
        id,
        chat::Role::Assistant,
        ItemContent::Text {
            text: words.into(),
            thinking: true,
            phase: chat::Phase::Final,
        },
        at,
    )
}

fn asked(id: &str, words: &str, at: u64) -> chat::Item {
    text(id, chat::Role::User, words, at)
}

/// A message the reader sent into work already under way.
fn steers(id: &str, words: &str, at: u64) -> chat::Item {
    stamped(
        id,
        chat::Role::User,
        ItemContent::Text {
            text: words.into(),
            thinking: false,
            phase: chat::Phase::Steer,
        },
        at,
    )
}

fn says(id: &str, words: &str, at: u64) -> chat::Item {
    text(id, chat::Role::Assistant, words, at)
}

/// An exchange of narration and two groups of work before its answer,
/// 65 seconds after it was asked.
fn exchange() -> Vec<chat::Item> {
    vec![
        asked("p1", "Fix the flaky test", 0),
        says("n1", "Looking at how the test schedules its timers.", 1_000),
        command("c1", chat::ToolStatus::Succeeded, 2_000),
        command("c2", chat::ToolStatus::Succeeded, 3_000),
        says(
            "n2",
            "The timer races the reader; retrying with a barrier.",
            10_000,
        ),
        command("c3", chat::ToolStatus::Succeeded, 20_000),
        says("a1", "Fixed: the reader now waits on a barrier.", 65_000),
    ]
}

/// The exchange, followed by the reader's next message and its answer.
fn followed() -> Vec<chat::Item> {
    let mut items = exchange();
    items.push(asked("p2", "Thanks, now update the changelog", 70_000));
    items.push(says("a2", "Updated.", 75_000));
    items
}

/// What a fold's line says, as one line of plain text: "Worked for 14m 2s
/// · Edited 2 files, ran 9 commands · 1 failed".
fn worked_line(line: &turn::FoldLine) -> String {
    [
        Some(worked(line)),
        Some(line.summary.clone()).filter(|summary| !summary.is_empty()),
        line.state(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}

fn shows(drawn: &[String], words: &str) -> bool {
    drawn.iter().any(|text| text.contains(words))
}

/// The rows the transcript draws, in order, each by the item it draws, its
/// strip by its steps', and a fold's line as "worked".
fn rows(runtime: &Runtime) -> Vec<String> {
    let items = &runtime.snapshot.items;
    let mut rows = Vec::new();
    for turn in runtime.turns.iter() {
        runtime.for_each_turn_part(turn, |placement| {
            let Placement::Row(part, _) = placement else {
                return;
            };
            match part {
                TurnPart::Worked => rows.push("worked".to_owned()),
                TurnPart::Prompt(index) => rows.push(items[index].id.clone()),
                TurnPart::Prose(at) | TurnPart::Card(at) => {
                    rows.push(items[turn.prose[at].index].id.clone());
                }
                TurnPart::Steps => rows.push(
                    turn.steps
                        .iter()
                        .map(|placed| items[placed.index].id.as_str())
                        .collect::<Vec<_>>()
                        .join("+"),
                ),
                _ => {}
            }
        });
    }
    rows
}

fn fold_key(runtime: &Runtime) -> String {
    runtime.turns[0].fold.as_ref().unwrap().key.clone()
}

#[test]
fn an_exchange_folds_under_its_line_once_a_later_message_follows() {
    let (runtime, _handle) = prepared_runtime_for_test(&followed());
    let first = runtime
        .turns
        .iter()
        .take_while(|turn| turn.fold.is_some())
        .count();
    assert!(first >= 2, "the exchange's groups fold together");
    let line = runtime.turns[0]
        .fold
        .as_ref()
        .unwrap()
        .line
        .as_ref()
        .unwrap();
    assert_eq!(worked_line(line), "Worked for 1m 5s · Ran 3 commands");
    // Only the first group carries the line, and only the last the answer.
    assert!(
        runtime.turns[1..first]
            .iter()
            .all(|turn| { turn.fold.as_ref().is_some_and(|fold| fold.line.is_none()) })
    );

    // The prompt, the line, the answer; then the next exchange, whole.
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "p2", "a2"]);
    let drawn = texts(&runtime, &mut None);
    assert!(
        shows(&drawn, "Worked for 1m 5s · Ran 3 commands"),
        "{drawn:?}"
    );
    assert!(!shows(&drawn, "Ran 2 commands"), "{drawn:?}");
    // The exchange just answered never folds.
    assert!(
        runtime.turns[first..]
            .iter()
            .all(|turn| turn.fold.is_none())
    );
}

#[test]
fn the_exchange_just_answered_stays_open() {
    let (runtime, _handle) = prepared_runtime_for_test(&exchange());
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
    assert_eq!(rows(&runtime), ["p1", "n1", "c1+c2", "n2", "c3", "a1"]);
}

#[test]
fn one_group_before_its_answer_is_not_folded_again() {
    // The group's own line already says what the fold's would.
    let items = vec![
        asked("p1", "Run the tests", 0),
        command("c1", chat::ToolStatus::Succeeded, 1_000),
        command("c2", chat::ToolStatus::Succeeded, 2_000),
        says("a1", "All pass.", 3_000),
        asked("p2", "Thanks", 4_000),
    ];
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
}

#[test]
fn work_still_under_way_does_not_fold() {
    // The reader steered while a command was still running.
    let mut items = exchange();
    items.truncate(6);
    items[5] = command("c3", chat::ToolStatus::Running, 20_000);
    items.push(asked("p2", "Also check the other suite", 21_000));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
}

#[test]
fn the_line_keeps_a_failure_in_view() {
    let mut items = followed();
    items[3] = command("c2", chat::ToolStatus::Failed, 3_000);
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    let line = runtime.turns[0]
        .fold
        .as_ref()
        .unwrap()
        .line
        .as_ref()
        .unwrap();
    assert!(
        worked_line(line).ends_with("Ran 3 commands · 1 failed"),
        "{}",
        worked_line(line)
    );
    assert_eq!(line.glyph(), Some(disclosure::Status::PartlyFailed));
    let drawn = texts(&runtime, &mut None);
    // Drawn at the end of the row, where a long summary cannot run it out.
    assert!(drawn.iter().any(|text| text == "1 failed"), "{drawn:?}");
}

#[test]
fn unanswered_work_keeps_the_agents_last_words_and_what_followed_them() {
    // The reader asked again before the agent answered: what it last said,
    // and the work after that, stay in view beneath the line.
    let mut items = exchange();
    items.pop();
    items.push(asked("p2", "Stop, try another way", 30_000));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    let fold = runtime.turns[0].fold.as_ref().unwrap();
    assert_eq!(
        worked_line(fold.line.as_ref().unwrap()),
        "Worked for 10s · Ran 2 commands",
        "to its last words"
    );
    assert_eq!(rows(&runtime), ["p1", "worked", "n2", "c3", "p2"]);
}

#[test]
fn an_answer_followed_by_one_more_command_stays_in_view() {
    let mut items = exchange();
    items.push(command("c4", chat::ToolStatus::Succeeded, 66_000));
    items.push(asked("p2", "Thanks", 70_000));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "c4", "p2"]);
    let line = runtime.turns[0]
        .fold
        .as_ref()
        .unwrap()
        .line
        .as_ref()
        .unwrap();
    assert_eq!(
        worked_line(line),
        "Worked for 1m 5s · Ran 3 commands",
        "to the answer, counting the work before it"
    );
}

#[test]
fn work_without_a_word_folds_whole() {
    let items = vec![
        asked("p1", "Fix the flaky test", 0),
        narrates("n1", "Checking the timers.", 1_000),
        command("c1", chat::ToolStatus::Succeeded, 2_000),
        command("c2", chat::ToolStatus::Succeeded, 3_000),
        asked("p2", "Never mind", 30_000),
    ];
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    let fold = runtime.turns[0].fold.as_ref().unwrap();
    assert_eq!(
        worked_line(fold.line.as_ref().unwrap()),
        "Worked for 3s · Ran 2 commands",
        "to the end of its work"
    );
    assert_eq!(rows(&runtime), ["p1", "worked", "p2"]);
}

#[test]
fn the_line_opens_the_fold_in_place_and_closes_it_again() {
    let (mut runtime, _handle) = prepared_runtime_for_test(&followed());
    let key = fold_key(&runtime);
    runtime.toggle_fold(&key);
    assert!(runtime.fold_open(runtime.turns[0].fold.as_ref().unwrap()));
    // The work comes back where it was, beneath the line that stays.
    assert_eq!(
        rows(&runtime),
        ["p1", "worked", "n1", "c1+c2", "n2", "c3", "a1", "p2", "a2"]
    );
    let drawn = texts(&runtime, &mut None);
    assert!(shows(&drawn, "Worked for 1m 5s"), "{drawn:?}");
    assert!(shows(&drawn, "Ran 2 commands"), "{drawn:?}");

    runtime.toggle_fold(&key);
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "p2", "a2"]);
}

#[test]
fn the_readers_choice_holds_as_the_conversation_goes_on() {
    let (mut runtime, handle) = prepared_runtime_for_test(&followed());
    let key = fold_key(&runtime);
    runtime.toggle_fold(&key);
    let mut items = followed();
    items.push(asked("p3", "And the docs", 80_000));
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.items = items.into_iter().map(Arc::new).collect();
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    preparation::drain_fixture(&mut runtime);
    assert_eq!(fold_key(&runtime), key);
    assert!(runtime.fold_open(runtime.turns[0].fold.as_ref().unwrap()));
}

#[test]
fn opening_every_group_by_the_setting_opens_folds_too() {
    let (mut runtime, _handle) = prepared_runtime_for_test(&followed());
    runtime.tool_groups_expanded = true;
    assert_eq!(
        rows(&runtime),
        ["p1", "worked", "n1", "c1+c2", "n2", "c3", "a1", "p2", "a2"]
    );
}

#[test]
fn reaching_a_folded_item_opens_its_fold() {
    let (mut runtime, _handle) = prepared_runtime_for_test(&followed());
    runtime.open_fold_holding("a1");
    assert!(
        !runtime.fold_open(runtime.turns[0].fold.as_ref().unwrap()),
        "the answer is in view already"
    );
    runtime.open_fold_holding("n2");
    assert!(runtime.fold_open(runtime.turns[0].fold.as_ref().unwrap()));
}

#[test]
fn find_opens_a_fold_on_a_match_beneath_it_for_that_query() {
    let (runtime, _handle) = prepared_runtime_for_test(&followed());
    let target = runtime.target;
    let key = fold_key(&runtime);
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "barrier".into(),
    ));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.opened.get(&key), Some(&true), "find opened it");
    assert_eq!(
        runtime.find_disclosure.reader_turn(&key, &runtime.opened),
        None,
        "for the search, not as the reader's choice"
    );
    // A new query gives back what the last one opened.
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "changelog".into(),
    ));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(!runtime.fold_open(runtime.turns[0].fold.as_ref().unwrap()));
}

#[test]
fn the_time_reads_as_a_person_would_say_it() {
    assert_eq!(worked_for(400), None);
    assert_eq!(worked_for(42_000).as_deref(), Some("42s"));
    assert_eq!(worked_for(842_000).as_deref(), Some("14m 2s"));
    assert_eq!(worked_for(4_530_000).as_deref(), Some("1h 15m"));
}

#[test]
fn what_another_agent_sends_folds_with_the_work_rather_than_ending_it() {
    // A helper's report is no message from the reader: the agent goes on
    // with the work it is part of, which is still one exchange.
    let mut items = exchange();
    items.insert(6, report("report", "Surveyed.", 30_000));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert!(
        runtime.turns.iter().all(|turn| turn.fold.is_none()),
        "no message of the reader's follows it yet"
    );
    items.push(asked("p2", "Thanks", 70_000));
    let (mut runtime, _handle) = prepared_runtime_for_test(&items);
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "p2"]);
    let key = fold_key(&runtime);
    runtime.toggle_fold(&key);
    assert!(rows(&runtime).contains(&"report".to_owned()));
}

fn report(id: &str, body: &str, at: u64) -> chat::Item {
    stamped(
        id,
        chat::Role::User,
        ItemContent::Delivery {
            kind: chat::DeliveryKind::Report,
            from: String::new(),
            sender: String::new(),
            summary: "Agent \"Survey\" finished".into(),
            body: body.into(),
        },
        at,
    )
}

/// A runtime showing `items` while the agent is at work on them.
fn working(items: &[chat::Item]) -> (Runtime, Arc<ClientHandle>) {
    let (mut runtime, handle) = prepared_runtime_for_test(items);
    Arc::make_mut(&mut runtime.snapshot).busy = true;
    runtime.regroup();
    (runtime, handle)
}

/// Work the reader stopped before the agent said a word to them.
fn stopped(failed: bool) -> Vec<chat::Item> {
    vec![
        asked("p1", "Fix the flaky test", 0),
        narrates("n1", "Checking the timers.", 1_000),
        command("c1", chat::ToolStatus::Succeeded, 2_000),
        command(
            "c2",
            if failed {
                chat::ToolStatus::Failed
            } else {
                chat::ToolStatus::Succeeded
            },
            3_000,
        ),
        command("c3", chat::ToolStatus::Stopped, 20_000),
        chat::stopped_notice("stop".into()),
        asked("p2", "Try another way", 30_000),
        says("a2", "Trying it.", 35_000),
    ]
}

#[test]
fn a_stopped_exchange_keeps_its_notice_and_says_so() {
    let (runtime, _handle) = prepared_runtime_for_test(&stopped(false));
    assert_eq!(rows(&runtime), ["p1", "worked", "stop", "p2", "a2"]);
    let line = runtime.turns[0]
        .fold
        .as_ref()
        .unwrap()
        .line
        .as_ref()
        .unwrap();
    assert_eq!(line.glyph(), Some(chat::ToolStatus::Stopped.into()));
    assert_eq!(worked_line(line), "Worked for 20s · Ran 3 commands");
}

#[test]
fn a_failure_outranks_a_stop_on_the_line_and_the_notice_says_the_stop() {
    let (runtime, _handle) = prepared_runtime_for_test(&stopped(true));
    let line = runtime.turns[0]
        .fold
        .as_ref()
        .unwrap()
        .line
        .as_ref()
        .unwrap();
    assert_eq!(line.glyph(), Some(disclosure::Status::PartlyFailed));
    assert_eq!(
        worked_line(line),
        "Worked for 20s · Ran 3 commands · 1 failed"
    );
    assert_eq!(rows(&runtime), ["p1", "worked", "stop", "p2", "a2"]);
}

#[test]
fn work_waiting_on_the_background_does_not_fold() {
    let mut items = followed();
    items[5] = command("c3", chat::ToolStatus::Waiting, 20_000);
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
}

#[test]
fn what_follows_an_answer_stays_in_view_with_it() {
    // The agent answered, then a helper's report came in and it went on.
    let mut items = exchange();
    items.push(report("report", "Surveyed the suite.", 66_000));
    items.push(command("c4", chat::ToolStatus::Succeeded, 67_000));
    items.push(asked("p2", "Thanks", 70_000));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "report", "c4", "p2"]);
}

#[test]
fn a_message_sent_while_the_agent_works_does_not_fold_its_work() {
    // The reader steered the work in progress before the agent said a
    // word to them, only narrating as it went.
    let mut items = exchange();
    items.truncate(6);
    items[1] = narrates("n1", "Looking at how the test schedules its timers.", 1_000);
    items[4] = narrates("n2", "The timer races the reader.", 10_000);
    items.push(steers("p2", "Use a barrier rather than a retry", 21_000));
    items.push(command("c4", chat::ToolStatus::Succeeded, 22_000));
    let (runtime, _handle) = working(&items);
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
    // Once the agent is done, it was a turn of its own like any other.
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert!(runtime.turns[0].fold.is_some());
}

#[test]
fn a_message_sent_after_narration_does_not_fold_the_work_still_going() {
    // Claude's narration reads as words to the reader; work went on after
    // the last of them when the reader steered.
    let mut items = exchange();
    items.truncate(6);
    items.push(steers("p2", "Use a barrier rather than a retry", 21_000));
    items.push(command("c4", chat::ToolStatus::Succeeded, 22_000));
    let (runtime, _handle) = working(&items);
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert_eq!(rows(&runtime), ["p1", "worked", "n2", "c3", "p2", "c4"]);
}

#[test]
fn a_message_that_began_a_turn_beside_a_steer_folds_the_work_before_them() {
    // The reader steered, then, once the work had ended, asked for more:
    // together they open a group, and the agent works on the request.
    let mut items = exchange();
    items.truncate(6);
    items.push(steers("p2", "Use a barrier rather than a retry", 21_000));
    items.push(asked("p3", "Then update the changelog", 22_000));
    items.push(command("c4", chat::ToolStatus::Running, 23_000));
    let (runtime, _handle) = working(&items);
    assert!(runtime.turns[0].fold.is_some());
}

#[test]
fn unanswered_work_stays_open_while_the_agent_works_on_the_message_after_it() {
    // Nothing marks the message as a steer, as when a daemon restarted
    // since, yet the agent had not answered: it may still be at that work.
    let mut items = exchange();
    items.truncate(4);
    items[1] = narrates("n1", "Looking at how the test schedules its timers.", 1_000);
    items.push(asked("p2", "Use a barrier rather than a retry", 21_000));
    items.push(command("c4", chat::ToolStatus::Running, 22_000));
    let (runtime, _handle) = working(&items);
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert!(runtime.turns[0].fold.is_some());
}

#[test]
fn stopped_work_folds_while_the_agent_works_on_the_message_after_it() {
    let mut items = stopped(false);
    items.truncate(7);
    items.push(command("c4", chat::ToolStatus::Running, 31_000));
    let (runtime, _handle) = working(&items);
    assert!(runtime.turns[0].fold.is_some());
}

#[test]
fn a_message_of_images_alone_begins_a_turn() {
    // Only a message's words carry its place, so images read as a request.
    let mut items = exchange();
    items.truncate(6);
    items.push(stamped(
        "p2",
        chat::Role::User,
        ItemContent::Image {
            path: "/tmp/screenshot.png".into(),
            description: String::new(),
            reference: None,
        },
        21_000,
    ));
    items.push(command("c4", chat::ToolStatus::Running, 22_000));
    let (runtime, _handle) = working(&items);
    assert!(runtime.turns[0].fold.is_some());
}

#[test]
fn a_stop_after_a_failure_in_another_group_is_still_said() {
    let items = vec![
        asked("p1", "Fix the flaky test", 0),
        narrates("n1", "Checking the timers.", 1_000),
        command("c1", chat::ToolStatus::Succeeded, 2_000),
        command("c2", chat::ToolStatus::Failed, 3_000),
        thinks("t1", "The retry is the problem.", 4_000),
        narrates("n2", "Trying a barrier.", 5_000),
        command("c3", chat::ToolStatus::Stopped, 20_000),
        asked("p2", "Try another way", 30_000),
    ];
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    let group_of = |id: &str| {
        runtime
            .turns
            .iter()
            .position(|turn| {
                turn.steps
                    .iter()
                    .any(|step| runtime.snapshot.items[step.index].id == id)
            })
            .unwrap()
    };
    assert_ne!(
        group_of("c2"),
        group_of("c3"),
        "the failure and the stop are in groups of their own"
    );
    assert!(runtime.turns[group_of("c3")].fold.is_some());
    let line = runtime.turns[0]
        .fold
        .as_ref()
        .unwrap()
        .line
        .as_ref()
        .unwrap();
    assert_eq!(line.glyph(), Some(disclosure::Status::PartlyFailed));
    assert!(
        worked_line(line).ends_with("· 1 failed · stopped"),
        "{}",
        worked_line(line)
    );
}

#[test]
fn an_answered_exchange_folds_as_soon_as_the_reader_moves_on() {
    // The reader, at the end of the answer, sent the next message; the
    // agent's work on it does not hold the answered exchange open.
    let mut items = followed();
    items.pop();
    items.push(command("c4", chat::ToolStatus::Running, 71_000));
    let (runtime, _handle) = working(&items);
    assert!(runtime.turns[0].fold.is_some());
}

#[test]
fn a_message_sent_while_the_agent_thinks_on_after_its_answer_does_not_fold_it() {
    let mut items = exchange();
    items.push(thinks("t1", "The changelog should mention it too.", 66_000));
    items.push(steers("p2", "Also bump the version", 70_000));
    let (runtime, _handle) = working(&items);
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
}

#[test]
fn a_message_that_began_a_turn_folds_the_work_before_it_while_the_agent_works() {
    // The last turn ended with a command after the agent's last words and
    // the reader moved on; the agent working on the new message does not
    // make the finished exchange's work its own.
    let mut items = exchange();
    items.push(command("c4", chat::ToolStatus::Succeeded, 66_000));
    items.push(asked("p2", "Thanks, now update the changelog", 70_000));
    items.push(command("c5", chat::ToolStatus::Running, 71_000));
    let (runtime, _handle) = working(&items);
    assert!(runtime.turns[0].fold.is_some());
}

#[test]
fn work_steered_twice_stays_open_until_the_agent_is_done() {
    // A steer into a turn that has since ended leaves the work before it
    // free to fold; steers into the turn under way keep everything since
    // that turn began open, not only the work the newest one followed.
    let mut items = exchange();
    items.extend([
        steers("s1", "Mention the flaky test in the changelog", 66_000),
        says("a2", "Mentioned.", 67_000),
        asked("p2", "Now cut the release", 80_000),
        narrates("n3", "Checking the version first.", 81_000),
        command("c4", chat::ToolStatus::Succeeded, 82_000),
        command("c5", chat::ToolStatus::Succeeded, 83_000),
        narrates("n4", "Tagging the release.", 84_000),
        steers("s2", "Sign the tag", 85_000),
        command("c6", chat::ToolStatus::Succeeded, 86_000),
        narrates("n5", "Signing it.", 87_000),
        steers("s3", "And push it", 88_000),
        command("c7", chat::ToolStatus::Running, 89_000),
    ]);
    let folded = |runtime: &Runtime, id: &str| {
        let at = runtime
            .snapshot
            .items
            .iter()
            .position(|item| item.id == id)
            .unwrap();
        runtime
            .turns
            .iter()
            .find(|turn| turn.prompt.contains(&at))
            .unwrap()
            .fold
            .is_some()
    };
    let (runtime, _handle) = working(&items);
    assert!(folded(&runtime, "p1"), "its turn ended before p2 began one");
    assert!(!folded(&runtime, "p2"), "p2 began the turn under way");
    assert!(!folded(&runtime, "s2"), "s2 steered the turn under way");
    // Once the agent is done, each exchange folds as any other.
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert!(folded(&runtime, "p1"));
    assert!(folded(&runtime, "p2"));
}

#[test]
fn a_selection_takes_the_answer_but_not_the_work_folded_above_it() {
    let selected = |runtime: &Runtime| {
        runtime
            .selection_source()
            .build(None)
            .search_blocks()
            .into_iter()
            .map(|(_, text)| text.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let (mut runtime, _handle) = prepared_runtime_for_test(&followed());
    let text = selected(&runtime);
    assert!(text.contains("the reader now waits on a barrier"), "{text}");
    assert!(!text.contains("retrying with a barrier"), "{text}");
    let key = fold_key(&runtime);
    runtime.toggle_fold(&key);
    assert!(selected(&runtime).contains("retrying with a barrier"));
}

#[test]
fn find_opens_a_fold_on_a_match_in_another_agents_message_beneath_it() {
    let mut items = exchange();
    items.insert(6, report("report", "Surveyed the flaky suite.", 30_000));
    items.push(asked("p2", "Thanks", 70_000));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    let target = runtime.target;
    let key = fold_key(&runtime);
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "Surveyed".into(),
    ));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.opened.get(&key), Some(&true), "find opened it");
}

/// `exchange`, its items' IDs and words marked `mark`, `at` milliseconds on.
fn marked(mark: &str, at: u64) -> Vec<chat::Item> {
    exchange()
        .into_iter()
        .map(|mut item| {
            item.id = format!("{mark}-{}", item.id);
            item.started_at = item.started_at.map(|start| start + at);
            item.at = item.at.map(|end| end + at);
            match &mut item.content {
                ItemContent::Text { text, .. } => *text = format!("{text} ({mark})"),
                ItemContent::Command { command, .. } => {
                    *command = format!("cargo test {}", item.id)
                }
                _ => {}
            }
            item
        })
        .collect()
}

/// Two exchanges, each folded once the next message follows it.
fn two_folded() -> Vec<chat::Item> {
    let mut items = marked("one", 0);
    items.extend(marked("two", 100_000));
    items.push(asked("p3", "Thanks", 200_000));
    items
}

/// The chat showing `items`, in an app Find can search.
fn findable(items: &[chat::Item]) -> (crate::app::Cagents, Target) {
    let (runtime, _handle) = prepared_runtime_for_test(items);
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    (app, target)
}

/// The key of the fold the group holding the item `id` belongs to.
fn fold_of(runtime: &Runtime, id: &str) -> String {
    let items = &runtime.snapshot.items;
    runtime
        .turns
        .iter()
        .find(|turn| {
            turn.prompt
                .iter()
                .copied()
                .chain(
                    turn.steps
                        .iter()
                        .chain(&turn.prose)
                        .map(|placed| placed.index),
                )
                .any(|index| items[index].id == id)
        })
        .and_then(|turn| turn.fold.as_ref())
        .map(|fold| fold.key.clone())
        .unwrap()
}

#[test]
fn closing_find_keeps_open_the_fold_the_reader_landed_in_and_closes_the_rest() {
    let (mut app, target) = findable(&two_folded());
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "timers".into(),
    ));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.find_matches.len(), 2);
    // The reader landed on one match, and the search passed the other.
    let landed = runtime
        .find_matches
        .get_index(runtime.find_index)
        .cloned()
        .unwrap();
    let passed = runtime
        .find_matches
        .get_index(1 - runtime.find_index)
        .cloned()
        .unwrap();
    let fold_of_group = |runtime: &Runtime, key: &str| {
        let turn = runtime.turns.iter().find(|turn| turn.key == key).unwrap();
        turn.fold.as_ref().unwrap().key.clone()
    };
    let (two, one) = (
        fold_of_group(runtime, &landed),
        fold_of_group(runtime, &passed),
    );
    assert_ne!(one, two);
    assert_eq!(runtime.opened.get(&two), Some(&true), "find opened it");
    runtime.apply_find_plan(&passed);
    assert_eq!(runtime.opened.get(&one), Some(&true));

    drop(app.handle_chat_ui(Action::CloseFind(target)));
    let runtime = app.chat_runtime_mut(target).unwrap();
    let open = |key: &str| {
        runtime.fold_open(
            runtime
                .turns
                .iter()
                .find_map(|turn| turn.fold.as_ref().filter(|fold| fold.key == key))
                .unwrap(),
        )
    };
    assert!(open(&two), "the match the reader is on stays in view");
    assert_eq!(
        runtime.find_disclosure.reader_turn(&two, &runtime.opened),
        Some(true),
        "now as the reader's own choice, which the line closes again"
    );
    assert!(!open(&one), "what the search opened on its way closes");
}

#[test]
fn closing_find_keeps_open_the_strip_holding_the_match_inside_its_fold() {
    let (mut app, target) = findable(&two_folded());
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "cargo test two-c1".into(),
    ));
    let runtime = app.chat_runtime_mut(target).unwrap();
    let fold = fold_of(runtime, "two-c1");
    let strip = runtime
        .find_matches
        .get_index(runtime.find_index)
        .cloned()
        .unwrap();
    assert_eq!(runtime.opened.get(&strip), Some(&true), "find opened it");
    drop(app.handle_chat_ui(Action::CloseFind(target)));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.opened.get(&fold), Some(&true));
    assert_eq!(runtime.opened.get(&strip), Some(&true));
    assert!(rows(runtime).iter().any(|row| row.contains("two-c1")));
}

/// Starting a helper that works on in the background, whose listed agent
/// has the launch's ID, as Claude Code's does.
fn launch(id: &str, status: chat::ToolStatus, at: u64) -> chat::Item {
    stamped(
        id,
        chat::Role::Assistant,
        ItemContent::Tool {
            name: "Agent".into(),
            input: serde_json::json!({
                "description": "Survey the suite",
                "prompt": "Find which tests share the timer.",
                "subagent_type": "Explore",
                "run_in_background": true,
            })
            .to_string(),
            output: "Async agent launched successfully.".into(),
            status,
        },
        at,
    )
}

/// The followed exchange, with a helper started among its work.
fn helped() -> Vec<chat::Item> {
    let mut items = followed();
    items.insert(2, launch("helper", chat::ToolStatus::Succeeded, 1_500));
    items
}

/// Publishes the conversation's one helper, `helper`, standing at `status`.
fn helper_stands(
    runtime: &mut Runtime,
    handle: &ClientHandle,
    status: chat::ToolStatus,
    waiting: bool,
) {
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.subagents = vec![chat::Subagent {
        description: "Survey the suite".into(),
        background: true,
        waiting,
        ..crate::app::chat_ui::tests::subagent("helper", status, Vec::new())
    }];
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    preparation::drain_fixture(runtime);
}

#[test]
fn a_helper_still_at_it_keeps_its_exchange_open_until_it_is_done() {
    // Working, waiting on its own background work, or asking the reader:
    // its row, which says so, stays in view.
    for (status, waiting) in [
        (chat::ToolStatus::Running, false),
        (chat::ToolStatus::Waiting, false),
        (chat::ToolStatus::Running, true),
    ] {
        let (mut runtime, handle) = prepared_runtime_for_test(&helped());
        assert!(runtime.turns[0].fold.is_some(), "folds while unlisted");
        helper_stands(&mut runtime, &handle, status, waiting);
        assert!(
            runtime.turns.iter().all(|turn| turn.fold.is_none()),
            "{status:?} {waiting}"
        );
        assert!(rows(&runtime).contains(&"helper".to_owned()));
        assert!(runtime.helpers_shown());
    }
    // Once it is done, the exchange folds as any other, without a new item.
    let (mut runtime, handle) = prepared_runtime_for_test(&helped());
    helper_stands(&mut runtime, &handle, chat::ToolStatus::Running, false);
    assert!(runtime.turns[0].fold.is_none());
    helper_stands(&mut runtime, &handle, chat::ToolStatus::Succeeded, false);
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "p2", "a2"]);
    let line = runtime.turns[0]
        .fold
        .as_ref()
        .unwrap()
        .line
        .as_ref()
        .unwrap();
    assert_eq!(line.glyph(), Some(chat::ToolStatus::Succeeded.into()));
}

#[test]
fn a_helper_that_failed_is_not_hidden_behind_success() {
    let (mut runtime, handle) = prepared_runtime_for_test(&helped());
    helper_stands(&mut runtime, &handle, chat::ToolStatus::Failed, false);
    let line = runtime.turns[0]
        .fold
        .as_ref()
        .unwrap()
        .line
        .as_ref()
        .unwrap();
    assert_eq!(line.glyph(), Some(disclosure::Status::PartlyFailed));
    assert_eq!(line.state().as_deref(), Some("1 failed"));
}

#[test]
fn a_card_whose_own_call_failed_is_not_hidden_behind_success() {
    let mut items = followed();
    items.insert(2, launch("helper", chat::ToolStatus::Failed, 1_500));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    let line = runtime.turns[0]
        .fold
        .as_ref()
        .unwrap()
        .line
        .as_ref()
        .unwrap();
    assert_eq!(line.glyph(), Some(disclosure::Status::PartlyFailed));
    assert_eq!(line.state().as_deref(), Some("1 failed"));
}
