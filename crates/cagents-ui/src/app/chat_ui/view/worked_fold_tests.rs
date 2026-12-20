//! A finished exchange's fold (#6937): once a later message follows, the
//! work between a prompt and its answer goes under one "Worked for" line,
//! and the answer stays in view.

use super::figure_tests::texts;
use super::*;
use crate::app::chat_ui::worked::{worked_for, worked_line};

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

fn asked(id: &str, words: &str, at: u64) -> chat::Item {
    text(id, chat::Role::User, words, at)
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
    assert!(shows(&drawn, "· 1 failed"), "{drawn:?}");
}

#[test]
fn an_exchange_without_an_answer_folds_all_its_work() {
    // The reader stopped the agent and asked again before it answered.
    let mut items = exchange();
    items.pop();
    items.push(asked("p2", "Stop, try another way", 30_000));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    let fold = runtime.turns[0].fold.as_ref().unwrap();
    assert_eq!(
        worked_line(fold.line.as_ref().unwrap()),
        "Worked for 20s · Ran 3 commands",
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
fn find_opens_a_fold_on_a_match_beneath_it_until_the_search_ends() {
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
    drop(app.handle_chat_ui(Action::CloseFind(target)));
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
    let report = stamped(
        "report",
        chat::Role::User,
        ItemContent::Delivery {
            kind: chat::DeliveryKind::Report,
            from: String::new(),
            sender: String::new(),
            summary: "Agent \"Survey\" finished".into(),
            body: "Surveyed.".into(),
        },
        30_000,
    );
    let mut items = exchange();
    items.insert(6, report);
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
