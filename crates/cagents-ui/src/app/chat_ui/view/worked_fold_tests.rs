//! A finished exchange's fold (#6937): once a later message follows, the
//! work between a prompt and its answer goes under one "Worked for" line,
//! and the answer stays in view.

use super::figure_tests::texts;
use super::*;
use crate::app::chat_ui::worked::worked;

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
    assert_eq!(
        runtime.opened.get(&key),
        None,
        "the answer holds it too, in view"
    );
    drop(find_navigation::step_for_test(&mut app, target, false));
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

/// Background work reports back after the agent answered, and it goes on:
/// 60 seconds of work, a wait of 100, then 20 more.
fn resumed() -> Vec<chat::Item> {
    vec![
        asked("p1", "Fix the flaky test", 0),
        command("c1", chat::ToolStatus::Succeeded, 2_000),
        command("c2", chat::ToolStatus::Succeeded, 3_000),
        says("a1", "Fixed; the full run is still going.", 59_500),
        report("report", "All pass.", 160_000),
        command("c3", chat::ToolStatus::Succeeded, 165_000),
        says("a2", "The full run passes too.", 180_000),
        asked("p2", "Thanks", 300_000),
    ]
}

fn first_line(items: &[chat::Item]) -> String {
    let (runtime, _handle) = prepared_runtime_for_test(items);
    worked_line(
        runtime.turns[0]
            .fold
            .as_ref()
            .unwrap()
            .line
            .as_ref()
            .unwrap(),
    )
}

#[test]
fn the_line_counts_the_time_worked_and_not_the_wait_between() {
    let mut items = resumed();
    assert_eq!(first_line(&items), "Worked for 1m 20s · Ran 3 commands");
    // A command left running is stamped when it ends, during the wait.
    items[2].at = Some(159_000);
    assert_eq!(first_line(&items), "Worked for 1m 20s · Ran 3 commands");
    // One queued before the agent's last words were done waited on them.
    items[4].started_at = Some(50_000);
    assert_eq!(first_line(&items), "Worked for 3m 0s · Ran 3 commands");
}

#[test]
fn work_the_background_may_take_up_again_gives_no_time_yet() {
    let mut items = resumed();
    items[2] = command("c2", chat::ToolStatus::Waiting, 3_000);
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
}

#[test]
fn work_read_back_from_history_says_how_long_it_took() {
    // A saved record has the one time, when it was written.
    let mut items = resumed();
    for item in &mut items {
        item.at = item.started_at.take();
    }
    items[3].at = Some(60_000);
    assert_eq!(first_line(&items), "Worked for 1m 20s · Ran 3 commands");
    // Without the time the agent stopped, its wait can't be told from its
    // work, so the line gives none.
    items[3].at = None;
    assert_eq!(first_line(&items), "Worked · Ran 3 commands");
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

/// An exchange the reader steered twice, once with a picture alone, answered
/// a minute after it was asked.
fn steered() -> Vec<chat::Item> {
    let mut items = exchange();
    items.truncate(6);
    items.extend([
        steers("s1", "Use a barrier rather than a retry", 21_000),
        command("c4", chat::ToolStatus::Succeeded, 22_000),
        says("n3", "I'll add a sleep first, to see the race.", 23_000),
        stamped(
            "s2",
            chat::Role::User,
            ItemContent::Image {
                path: "/tmp/screenshot.png".into(),
                description: String::new(),
                reference: None,
                steered: true,
            },
            24_000,
        ),
        command("c5", chat::ToolStatus::Succeeded, 25_000),
        command("c6", chat::ToolStatus::Succeeded, 26_000),
        says("a1", "Fixed: the reader now waits on a barrier.", 65_000),
    ]);
    items
}

#[test]
fn a_steered_turn_folds_as_the_one_exchange_it_was() {
    let mut items = steered();
    // Neither a steer nor the answer folds anything of the turn.
    let (runtime, _handle) = working(&items[..12]);
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
    // Once the reader moves on, the turn's work goes under one line, what
    // they steered it with staying between that and the answer. What the
    // agent said before a steer is work, not an answer.
    items.push(asked("p2", "Thanks", 70_000));
    let (mut runtime, _handle) = prepared_runtime_for_test(&items);
    assert_eq!(rows(&runtime), ["p1", "worked", "s1", "s2", "a1", "p2"]);
    let line = runtime.turns[0].fold.as_ref().unwrap().line.as_ref();
    assert_eq!(
        worked_line(line.unwrap()),
        "Worked for 1m 5s · Ran 6 commands"
    );
    let key = fold_key(&runtime);
    runtime.toggle_fold(&key);
    let open = rows(&runtime);
    assert_eq!(open.iter().filter(|row| *row == "worked").count(), 1);
    assert!(open.contains(&"n3".to_owned()), "{open:?}");
}

#[test]
fn a_steered_turn_stopped_before_it_answered_keeps_only_what_the_reader_said() {
    let mut items = steered();
    items.pop();
    items.push(asked("p2", "Try another way", 70_000));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert_eq!(rows(&runtime), ["p1", "worked", "s1", "s2", "p2"]);
}

#[test]
fn a_turn_whose_beginning_is_not_loaded_folds_from_the_first_steer_loaded() {
    let mut items = steered();
    items.drain(..6);
    items.push(asked("p2", "Thanks", 70_000));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert_eq!(rows(&runtime), ["s1", "worked", "s2", "a1", "p2"]);
}

/// A message into a turn a helper's report began opens an exchange of its own,
/// as the daemon placed it, and what steered it after is part of that.
#[test]
fn a_message_into_a_turn_a_report_began_leaves_the_answer_before_it_in_view() {
    let mut items = exchange();
    items.extend([
        report("report", "Surveyed the suite.", 70_000),
        command("c4", chat::ToolStatus::Succeeded, 71_000),
        command("c5", chat::ToolStatus::Succeeded, 72_000),
        asked("p2", "Only fix the ones that fail", 73_000),
        command("c6", chat::ToolStatus::Succeeded, 74_000),
        steers("s1", "Leave the slow ones", 75_000),
        command("c7", chat::ToolStatus::Succeeded, 76_000),
        says("a2", "Fixed the two that fail.", 80_000),
    ]);
    let opened = ["p1", "worked", "a1", "report", "c4+c5", "p2"];
    let (runtime, _handle) = working(&items);
    assert_eq!(rows(&runtime)[..6], opened);
    items.push(asked("p3", "Thanks", 90_000));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    let shown = rows(&runtime);
    assert_eq!(shown[..6], opened);
    assert_eq!(shown[6..], ["worked", "s1", "a2", "p3"]);
}

/// Nothing says whether what the agent says of a report replaces what it
/// answered before, or only adds that nothing changed, so both stay.
#[test]
fn an_answer_stays_in_view_when_a_report_has_the_agent_speak_again() {
    let mut items = exchange();
    items.extend([
        report("report", "Surveyed the suite.", 70_000),
        command("c4", chat::ToolStatus::Succeeded, 71_000),
        says("a2", "The survey found two more, now fixed.", 80_000),
        asked("p2", "Thanks", 90_000),
    ]);
    let (mut runtime, _handle) = prepared_runtime_for_test(&items);
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "a2", "p2"]);
    // Opened, the line shows the report and its work where they happened.
    let key = fold_key(&runtime);
    runtime.toggle_fold(&key);
    let open = rows(&runtime);
    assert_eq!(open[open.len() - 5..], ["a1", "report", "c4", "a2", "p2"]);
}

/// The harness telling the agent that a background command ended.
fn command_ended(id: &str, at: u64) -> chat::Item {
    stamped(
        id,
        chat::Role::User,
        ItemContent::Delivery {
            kind: chat::DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: "Run the suite · finished".into(),
            body: "cargo test suite".into(),
        },
        at,
    )
}

/// Each background command that ends has the agent say something, if only
/// that it still waits: the answer to the reader's own message stays beside
/// the last of that, and what was said between folds.
#[test]
fn an_answer_stays_in_view_through_the_turns_background_work_began() {
    let mut items = exchange();
    items.extend([
        command_ended("d1", 70_000),
        says("w1", "One suite is still running.", 71_000),
        command_ended("d2", 80_000),
        command("c4", chat::ToolStatus::Succeeded, 81_000),
        says("w2", "Nothing new.", 82_000),
    ]);
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert!(
        runtime.turns.iter().all(|turn| turn.fold.is_none()),
        "the exchange just answered stays open"
    );
    items.push(asked("p2", "Thanks", 90_000));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "w2", "p2"]);
}

/// What the agent said before a steer, or on its way to more work, answered
/// nothing, and a notice that lands among its work ended no turn.
#[test]
fn only_words_that_ended_the_readers_turn_stay_as_its_first_answer() {
    let mut items = steered();
    items.extend([
        command_ended("d1", 70_000),
        says("w1", "Still fixed.", 71_000),
        asked("p2", "Thanks", 90_000),
    ]);
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert_eq!(
        rows(&runtime),
        ["p1", "worked", "s1", "s2", "a1", "w1", "p2"]
    );
    let mut items = exchange();
    items.insert(6, command_ended("d1", 30_000));
    items.push(asked("p2", "Thanks", 90_000));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "p2"]);
}

/// Where the reader's own turn ended on something other than words, what the
/// agent says as later work ends is not shown as the answer to them.
#[test]
fn a_later_turns_words_never_stand_in_for_the_readers_answer() {
    let mut items = exchange();
    items.extend([
        command("late", chat::ToolStatus::Succeeded, 65_000),
        command_ended("d1", 70_000),
        says("w1", "Still waiting on one suite.", 71_000),
        command_ended("d2", 80_000),
        says("w2", "Nothing new.", 82_000),
        asked("p2", "Thanks", 90_000),
    ]);
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert_eq!(rows(&runtime), ["p1", "worked", "w2", "p2"]);
}

/// Thinking after the words says the turn went on, though it draws nothing.
#[test]
fn words_the_agent_went_on_from_are_not_its_first_answer() {
    let mut items = exchange();
    items.extend([
        thinks("thought", "", 65_000),
        command_ended("d1", 70_000),
        says("w1", "All of it passes.", 71_000),
        asked("p2", "Thanks", 90_000),
    ]);
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert_eq!(rows(&runtime), ["p1", "worked", "w1", "p2"]);
}

#[test]
fn earlier_work_loaded_above_a_fold_in_view_leaves_it_as_the_reader_had_it() {
    let mut items = steered();
    items.push(asked("p2", "Thanks", 70_000));
    // Loaded from the first steer on, the turn is opened there.
    let (mut runtime, handle) = prepared_runtime_for_test(&items[6..]);
    let key = fold_key(&runtime);
    runtime.toggle_fold(&key);
    let opened = rows(&runtime);
    assert!(opened.contains(&"n3".to_owned()), "{opened:?}");
    // Its beginning loads above, folded, as the reader scrolls back.
    runtime.scroll_memory.save_window(None, &["s1", "c4"]);
    publishes(&mut runtime, &handle, &items, false);
    let shown = rows(&runtime);
    assert_eq!(shown[..2], ["p1", "worked"]);
    assert_eq!(shown[2..], opened);
    // Out of view, the turn is the one exchange it was.
    runtime.scroll_memory.save_window(None, &["p2"]);
    runtime.regroup();
    assert_eq!(rows(&runtime), ["p1", "worked", "s1", "s2", "a1", "p2"]);
}

#[test]
fn a_fold_in_view_stays_closed_as_a_plan_step_among_its_work_comes_and_goes() {
    let plans = |runtime: &mut Runtime, handle: &ClientHandle, pinned: bool| {
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.plan = vec![chat::PlanStep {
            text: "Find the race".into(),
            status: chat::PlanState::Done,
        }];
        snapshot.turn_generation = 2;
        snapshot.plan_turn = Some(if pinned { 2 } else { 1 });
        handle.publish_snapshot_for_test(snapshot);
        // The helper going back to work would open the exchange.
        helper_stands(runtime, handle, chat::ToolStatus::Running, false);
    };
    let mut items = helped();
    items.splice(
        2..2,
        [
            stamped(
                "todo",
                chat::Role::Assistant,
                ItemContent::Tool {
                    name: "TodoWrite".into(),
                    input: r#"{"todos":[{"content":"Find the race","status":"completed"}]}"#.into(),
                    output: String::new(),
                    status: chat::ToolStatus::Succeeded,
                },
                1_200,
            ),
            says("n1.1", "The race is in the timer.", 1_300),
        ],
    );
    let (mut runtime, handle) = prepared_runtime_for_test(&items);
    let folded = ["p1", "worked", "a1", "p2", "a2"];
    assert_eq!(rows(&runtime), folded);
    runtime.scroll_memory.save_window(None, &folded);
    let first = |runtime: &Runtime| runtime.turns[0].prose.len();
    let apart = first(&runtime);
    plans(&mut runtime, &handle, true);
    assert!(first(&runtime) > apart, "the words around the step join");
    assert_eq!(rows(&runtime), folded);
    plans(&mut runtime, &handle, false);
    assert_eq!(first(&runtime), apart);
    assert_eq!(rows(&runtime), folded);
}

/// Work the agent had not answered when the reader's next message came, which
/// nothing marks as a steer, and the agent's answer to it.
fn followed_unanswered() -> Vec<chat::Item> {
    let mut items = exchange();
    items.truncate(6);
    items[1] = narrates("n1", "Looking at how the test schedules its timers.", 1_000);
    items[4] = narrates("n2", "The timer races the reader.", 10_000);
    items.push(asked("p2", "Use a barrier rather than a retry", 21_000));
    items.push(command("c4", chat::ToolStatus::Succeeded, 22_000));
    items
}

#[test]
fn an_unanswered_exchange_stays_folded_while_the_agent_works_on_a_delivery() {
    // The agent finished what the reader asked for since, then a helper's
    // report set it to work again.
    let mut items = followed_unanswered();
    items.push(says("a2", "Done, with a barrier.", 23_000));
    let (mut runtime, handle) = working(&items);
    assert!(runtime.turns[0].fold.is_none(), "the work was still going");
    publishes(&mut runtime, &handle, &items, false);
    assert!(runtime.turns[0].fold.is_some());
    items.push(report("d1", "No other suite has it.", 60_000));
    items.push(command("c5", chat::ToolStatus::Running, 61_000));
    begins_a_turn(&handle);
    publishes(&mut runtime, &handle, &items, true);
    assert!(runtime.turns[0].fold.is_some());
}

#[test]
fn an_unanswered_exchange_stays_folded_when_the_delivery_came_while_hidden() {
    let mut items = followed_unanswered();
    items.push(says("a2", "Done, with a barrier.", 23_000));
    let (mut runtime, handle) = prepared_runtime_for_test(&items);
    assert!(runtime.turns[0].fold.is_some());
    runtime.set_visible(false).unwrap();
    runtime.cool();
    assert!(!runtime.presents());
    // The turn begins, and is first heard of, while nothing is presented.
    items.push(report("d1", "No other suite has it.", 60_000));
    items.push(command("c5", chat::ToolStatus::Running, 61_000));
    begins_a_turn(&handle);
    publishes(&mut runtime, &handle, &items, true);
    runtime.show(true);
    // The daemon sends what the shown conversation holds.
    publishes(&mut runtime, &handle, &items, true);
    assert!(!runtime.turns.is_empty());
    assert!(runtime.turns[0].fold.is_some());
}

#[test]
fn an_unanswered_exchange_opens_again_when_its_turn_is_found_still_running() {
    // The daemon restarted: the conversation shows at rest until the
    // provider says its turn never ended.
    let items = followed_unanswered();
    let (mut runtime, handle) = prepared_runtime_for_test(&items);
    assert!(runtime.turns[0].fold.is_some());
    publishes(&mut runtime, &handle, &items, true);
    assert!(runtime.turns[0].fold.is_none());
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
fn a_message_of_images_alone_is_placed_as_its_words_would_be() {
    let folds = |steered: bool| {
        let mut items = exchange();
        items.truncate(6);
        items.push(stamped(
            "p2",
            chat::Role::User,
            ItemContent::Image {
                path: "/tmp/screenshot.png".into(),
                description: String::new(),
                reference: None,
                steered,
            },
            21_000,
        ));
        items.push(command("c4", chat::ToolStatus::Running, 22_000));
        let (runtime, _handle) = working(&items);
        runtime.turns[0].fold.is_some()
    };
    assert!(folds(false), "it began a turn");
    assert!(!folds(true), "it steered the work before it");
}

#[test]
fn an_image_no_daemon_placed_steers_with_its_words() {
    let mut items = exchange();
    items.truncate(6);
    items.push(steers("p2", "Like this", 21_000));
    items.push(stamped(
        "p2:1",
        chat::Role::User,
        ItemContent::Image {
            path: "/tmp/screenshot.png".into(),
            description: String::new(),
            reference: None,
            steered: false,
        },
        21_000,
    ));
    items.push(command("c4", chat::ToolStatus::Running, 22_000));
    let (runtime, _handle) = working(&items);
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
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
fn work_steered_twice_stays_open_until_the_reader_moves_on() {
    // A turn that has since ended folds with its steer; one under way stays
    // open since it began, not only from the message that last steered it.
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
    // Once the agent is done, the turn is one the reader has yet to leave.
    items.pop();
    items.push(command("c7", chat::ToolStatus::Succeeded, 89_000));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert!(folded(&runtime, "p1"));
    assert!(!folded(&runtime, "p2"));
    items.push(asked("p3", "Thanks", 90_000));
    let (runtime, _handle) = prepared_runtime_for_test(&items);
    assert!(folded(&runtime, "p2") && folded(&runtime, "s2") && folded(&runtime, "s3"));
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
    // The reader landed on one match, and goes on to the other.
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
    drop(find_navigation::step_for_test(&mut app, target, false));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.opened.get(&one), Some(&true), "find opened it");
    assert_ne!(
        runtime.opened.get(&two),
        Some(&true),
        "the match the reader left folds again"
    );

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
    assert!(open(&one), "the match the reader is on stays in view");
    assert_eq!(
        runtime.find_disclosure.reader_turn(&one, &runtime.opened),
        Some(true),
        "now as the reader's own choice, which the line closes again"
    );
    assert!(!open(&two), "what the search opened on its way closes");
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
    lists(runtime, handle, helper("helper", status, waiting));
}

/// The helper listed as `id`, standing at `status`.
fn helper(id: &str, status: chat::ToolStatus, waiting: bool) -> chat::Subagent {
    chat::Subagent {
        description: "Survey the suite".into(),
        background: true,
        waiting,
        ..crate::app::chat_ui::tests::subagent(id, status, Vec::new())
    }
}

/// Has the conversation's next snapshot say a turn began.
fn begins_a_turn(handle: &ClientHandle) {
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.turn_generation += 1;
    handle.publish_snapshot_for_test(snapshot);
}

/// Publishes `items` as the conversation's, the agent at work on them or not.
fn publishes(runtime: &mut Runtime, handle: &ClientHandle, items: &[chat::Item], busy: bool) {
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.items = items.iter().cloned().map(Arc::new).collect();
    snapshot.busy = busy;
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    preparation::drain_fixture(runtime);
}

/// Publishes `helper` as the conversation's one helper.
fn lists(runtime: &mut Runtime, handle: &ClientHandle, helper: chat::Subagent) {
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.subagents = vec![helper];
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

#[test]
fn a_helper_sent_back_to_work_reopens_its_exchange() {
    let (mut runtime, handle) = prepared_runtime_for_test(&helped());
    helper_stands(&mut runtime, &handle, chat::ToolStatus::Succeeded, false);
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "p2", "a2"]);
    // A message to it from the later exchange puts it to work again: its
    // row, beneath the prompt that started it, shows that again.
    helper_stands(&mut runtime, &handle, chat::ToolStatus::Running, false);
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
    assert!(rows(&runtime).contains(&"helper".to_owned()));
    // Done again, the exchange folds again.
    helper_stands(&mut runtime, &handle, chat::ToolStatus::Succeeded, false);
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "p2", "a2"]);
}

#[test]
fn a_helper_its_listing_last_saw_running_keeps_its_exchange_open() {
    // Known only from its provider's listing, it may still be at work; its
    // row says it was last seen running, which a fold would hide.
    let (mut runtime, handle) = prepared_runtime_for_test(&helped());
    let mut unloaded = helper("helper", chat::ToolStatus::Running, false);
    unloaded.detail = chat::UNLOADED_CHILD_RUNNING.into();
    assert_eq!(unloaded.phase(), chat::SubagentPhase::Earlier);
    lists(&mut runtime, &handle, unloaded);
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
    assert!(rows(&runtime).contains(&"helper".to_owned()));
    // Once the listing says it is over, the exchange folds.
    let mut over = helper("helper", chat::ToolStatus::Succeeded, false);
    over.detail = chat::UNLOADED_CHILD.into();
    lists(&mut runtime, &handle, over);
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "p2", "a2"]);
}

#[test]
fn a_codex_helper_still_at_it_keeps_its_exchange_open_until_it_is_done() {
    // Codex lists the agent it started under its thread, which its launch
    // names as the key of what it said of the agent.
    let mut items = followed();
    items.insert(
        2,
        stamped(
            "spawn",
            chat::Role::Assistant,
            ItemContent::Tool {
                name: "spawnAgent".into(),
                input: String::new(),
                output: serde_json::json!({"thread-survey": {
                    "agentPath": "/root/survey_suites",
                    "model": "gpt-6-luna",
                    "reasoningEffort": "low",
                }})
                .to_string(),
                status: chat::ToolStatus::Succeeded,
            },
            1_500,
        ),
    );
    let (mut runtime, handle) = super::frame_cost::live_runtime_of(Provider::Codex, &items);
    assert!(runtime.turns[0].fold.is_some(), "folds while unlisted");
    let survey = |status| chat::Subagent {
        description: "Survey suites".into(),
        ..helper("thread-survey", status, false)
    };
    lists(&mut runtime, &handle, survey(chat::ToolStatus::Running));
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
    assert!(rows(&runtime).contains(&"spawn".to_owned()));
    lists(&mut runtime, &handle, survey(chat::ToolStatus::Failed));
    let line = runtime.turns[0]
        .fold
        .as_ref()
        .unwrap()
        .line
        .as_ref()
        .unwrap();
    assert_eq!(line.state().as_deref(), Some("1 failed"));
}

#[test]
fn a_fold_waits_while_the_reader_is_reading_the_work_it_would_close() {
    let (mut runtime, handle) = prepared_runtime_for_test(&helped());
    helper_stands(&mut runtime, &handle, chat::ToolStatus::Running, false);
    // The reader is on the helper's row, watching how it stands, when it
    // finishes: what they are reading stays where it is.
    runtime.scroll_memory.save_window(None, &["n1", "helper"]);
    helper_stands(&mut runtime, &handle, chat::ToolStatus::Succeeded, false);
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
    assert!(rows(&runtime).contains(&"helper".to_owned()));
    // Still there at the next grouping, it still waits.
    runtime.regroup();
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
    // Once the reader has moved on to the later exchange, it folds where
    // they are not looking.
    runtime.scroll_memory.save_window(None, &["p2", "a2"]);
    runtime.regroup();
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "p2", "a2"]);
    assert!(!runtime.fold_open(runtime.turns[0].fold.as_ref().unwrap()));
}

#[test]
fn a_fold_closes_at_once_where_the_reader_reads_only_what_stays() {
    let (mut runtime, handle) = prepared_runtime_for_test(&helped());
    helper_stands(&mut runtime, &handle, chat::ToolStatus::Running, false);
    // The answer and what follows stay in view through the fold.
    runtime.scroll_memory.save_window(None, &["a1", "p2", "a2"]);
    helper_stands(&mut runtime, &handle, chat::ToolStatus::Succeeded, false);
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "p2", "a2"]);
}

#[test]
fn a_message_leaves_open_the_work_the_reader_has_in_view() {
    // The reader sent it, or one they queued was taken up, or it came from
    // another client.
    let (mut runtime, handle) = prepared_runtime_for_test(&exchange());
    runtime.scroll_memory.save_window(None, &["c3", "a1"]);
    publishes(&mut runtime, &handle, &followed(), false);
    assert!(runtime.turns.iter().all(|turn| turn.fold.is_none()));
    // It folds once what followed has carried it out of view.
    runtime.scroll_memory.save_window(None, &["p2", "a2"]);
    runtime.regroup();
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "p2", "a2"]);
}

#[test]
fn an_exchange_in_view_stays_folded_when_its_helper_is_sent_back_to_work() {
    let (mut runtime, handle) = prepared_runtime_for_test(&helped());
    helper_stands(&mut runtime, &handle, chat::ToolStatus::Succeeded, false);
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "p2", "a2"]);
    // Opening beneath the prompt they see would push the answer away.
    runtime
        .scroll_memory
        .save_window(None, &["p1", "a1", "p2", "a2"]);
    helper_stands(&mut runtime, &handle, chat::ToolStatus::Running, false);
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "p2", "a2"]);
    // Out of view, it opens, and shows how the helper stands on the way back.
    runtime.scroll_memory.save_window(None, &["p2", "a2"]);
    runtime.regroup();
    assert!(rows(&runtime).contains(&"helper".to_owned()));
}

#[test]
fn work_first_loaded_as_the_reader_scrolls_back_loads_folded() {
    let (mut runtime, handle) = prepared_runtime_for_test(&[]);
    runtime.scroll_memory.save_window(None, &["n1", "c1"]);
    publishes(&mut runtime, &handle, &followed(), false);
    assert_eq!(rows(&runtime), ["p1", "worked", "a1", "p2", "a2"]);
}

/// The exchanges of [`long`], each taller than a page once open.
const EXCHANGES: usize = 12;

/// A long conversation whose every exchange has narration, a helper, two
/// groups of work and an answer of several paragraphs. The IDs of the
/// exchange `n` end in `-n`.
fn long() -> Vec<chat::Item> {
    (0..EXCHANGES).flat_map(long_exchange).collect()
}

fn long_exchange(n: usize) -> Vec<chat::Item> {
    let start = n as u64 * 100_000;
    let mut items = vec![
        asked(
            &format!("p-{n}"),
            &format!("Please make change {n}."),
            start,
        ),
        narrates(
            &format!("n1-{n}"),
            "Looking at how the test schedules its timers.",
            start + 1_000,
        ),
        launch(
            &format!("helper-{n}"),
            chat::ToolStatus::Succeeded,
            start + 2_000,
        ),
    ];
    // Each group stays short of what a strip hides behind "earlier steps".
    for step in 0..6 {
        items.push(narrates(
            &format!("n2.{step}-{n}"),
            "The timer races the reader; retrying with a barrier between them.",
            start + 10_000 + step * 2_000,
        ));
        items.push(command(
            &format!("c{step}-{n}"),
            chat::ToolStatus::Succeeded,
            start + 11_000 + step * 2_000,
        ));
    }
    items.push(says(
        &format!("a-{n}"),
        &(0..26)
            .map(|at| format!("Paragraph {at} of what change {n} did, and why it holds."))
            .collect::<Vec<_>>()
            .join("\n\n"),
        start + 60_000,
    ));
    items
}

/// A reader's place in [`long`], as laid out and drawn.
struct Reader {
    pane: super::frame_cost::Pane,
}

type Places = Vec<(String, f32, f32)>;

impl Reader {
    fn at_the_end() -> Self {
        let mut reader = Self {
            pane: super::frame_cost::Pane::new(long()),
        };
        reader.lists(chat::ToolStatus::Succeeded);
        reader
    }

    /// Scrolls back from the end until the row of `id` starts in the upper
    /// half of the view.
    fn scrolled_to(id: &str) -> Self {
        let mut reader = Self::at_the_end();
        let end = reader.places();
        for _ in 0..400 {
            // Turned at least once, as a reader still at the end follows it.
            reader.pane.wheel(60.0);
            let places = reader.places();
            if places
                .iter()
                .any(|(row, y, _)| row == id && (0.0..600.0).contains(y))
            {
                assert_ne!(places, end, "the reader left the end");
                return reader;
            }
        }
        panic!("{id} never came into view: {:?}", reader.places());
    }

    /// Has the newest finished exchange's helper stand at `status`.
    fn lists(&mut self, status: chat::ToolStatus) {
        self.pane.metadata.subagents =
            vec![helper(&format!("helper-{}", EXCHANGES - 1), status, false)];
        self.publishes();
    }

    fn publishes(&mut self) {
        self.pane.publish();
        self.pane.settle_geometry();
        for _ in 0..3 {
            self.pane.frame();
        }
    }

    fn places(&self) -> Places {
        self.pane.runtime.scroll_memory.places(None)
    }

    fn folded(&self, n: usize) -> bool {
        let id = format!("p-{n}");
        let turns = &self.pane.runtime.turns;
        turns
            .iter()
            .find(|turn| turn.key == id)
            .unwrap_or_else(|| panic!("{id} is loaded"))
            .fold
            .is_some()
    }

    /// Has the agent's helper finish and go back to work, and a message the
    /// reader did not send just now start a turn that works, narrates,
    /// answers and ends. Calls `check` with what was in view before each and
    /// what is after.
    fn lives_on(&mut self, mut check: impl FnMut(&str, &Places, &Places)) {
        let mut step = |reader: &mut Self, what: &str, change: &mut dyn FnMut(&mut Self)| {
            let before = reader.places();
            change(reader);
            check(what, &before, &reader.places());
        };
        let next = long_exchange(EXCHANGES);
        step(self, "its helper goes back to work", &mut |reader| {
            reader.lists(chat::ToolStatus::Running);
        });
        step(self, "a message begins a turn", &mut |reader| {
            reader.pane.items.push(next[0].clone());
            reader.pane.metadata.busy = true;
            reader.pane.metadata.turn_generation += 1;
            reader.publishes();
        });
        for item in &next[1..] {
            step(self, &format!("{} arrives", item.id), &mut |reader| {
                reader.pane.items.push(item.clone());
                reader.publishes();
            });
        }
        step(self, "the helper finishes", &mut |reader| {
            reader.lists(chat::ToolStatus::Succeeded);
        });
        step(self, "the turn ends", &mut |reader| {
            reader.pane.metadata.busy = false;
            reader.publishes();
        });
        step(self, "a second message begins a turn", &mut |reader| {
            reader
                .pane
                .items
                .extend(long_exchange(EXCHANGES + 1).drain(..2));
            reader.pane.metadata.busy = true;
            reader.pane.metadata.turn_generation += 1;
            reader.publishes();
        });
    }
}

#[test]
fn nothing_a_reader_scrolled_back_to_moves_as_the_conversation_goes_on() {
    let newest = EXCHANGES - 1;
    let earlier = newest - 3;
    for place in [
        // Work of the newest exchange, still open, which the message folds.
        format!("c2-{newest}"),
        // Its answer, below that work.
        format!("a-{newest}"),
        // An earlier exchange, folded.
        format!("p-{earlier}"),
        format!("a-{earlier}"),
    ] {
        let mut reader = Reader::scrolled_to(&place);
        assert!(reader.folded(earlier));
        assert!(!reader.folded(newest));
        reader.lives_on(|what, before, after| {
            assert!(before.len() > 1, "{place}: something is in view");
            for (id, y, _) in before {
                let now = after.iter().find(|(row, ..)| row == id);
                assert!(
                    now.is_some_and(|(_, now, _)| (now - y).abs() <= 1.0),
                    "at {place}, when {what}, {id} was at {y} and is now {now:?}"
                );
            }
        });
    }
}

/// The newest exchange's helper finishes and reports what it found, in the
/// same update as `reader`'s conversation takes it.
fn helper_reports(reader: &mut Reader) {
    let id = format!("helper-{}", EXCHANGES - 1);
    let mut item = report("report", "Two suites share it.", 9_000_000);
    let ItemContent::Delivery { sender, .. } = &mut item.content else {
        unreachable!("a report is a delivery");
    };
    sender.clone_from(&id);
    reader.pane.items.push(item);
    reader.lists(chat::ToolStatus::Succeeded);
    assert!(reader.pane.runtime.reports.contains_key(&id));
}

/// How tall the row of the newest exchange's helper is, while in view.
fn helper_height(reader: &Reader) -> Option<f32> {
    let id = format!("helper-{}", EXCHANGES - 1);
    let places = reader.places();
    places
        .iter()
        .find(|(row, ..)| *row == id)
        .map(|(.., height)| *height)
}

#[test]
fn a_helpers_result_waits_until_its_row_is_out_of_the_readers_view() {
    let helper = format!("helper-{}", EXCHANGES - 1);
    let mut reader = Reader::scrolled_to(&helper);
    reader.lists(chat::ToolStatus::Running);
    let before = reader.places();
    let height = helper_height(&reader).expect("the helper's row is in view");
    helper_reports(&mut reader);
    let after = reader.places();
    for (id, y, _) in &before {
        let now = after.iter().find(|(row, ..)| row == id);
        assert!(
            now.is_some_and(|(_, now, _)| (now - y).abs() <= 1.0),
            "{id} was at {y} and is now {now:?}"
        );
    }
    // Still in view at the next update, it still waits.
    reader.publishes();
    assert_eq!(helper_height(&reader), Some(height));

    // Out of view it takes its line, for when the reader comes back, though
    // nothing new is published meanwhile.
    for _ in 0..400 {
        if helper_height(&reader).is_none() && reader.pane.runtime.held_results.is_empty() {
            break;
        }
        reader.pane.wheel(-60.0);
    }
    assert!(reader.pane.runtime.held_results.is_empty());
    for _ in 0..400 {
        if helper_height(&reader).is_some() {
            break;
        }
        reader.pane.wheel(60.0);
    }
    let shown = helper_height(&reader).expect("the reader came back to it");
    assert!(shown > height + 5.0, "{height} grew to {shown}");
}

#[test]
fn opening_a_helpers_row_no_longer_holds_its_result_back() {
    let helper = format!("helper-{}", EXCHANGES - 1);
    let mut reader = Reader::scrolled_to(&helper);
    reader.lists(chat::ToolStatus::Running);
    let height = helper_height(&reader).expect("the helper's row is in view");
    helper_reports(&mut reader);
    for _ in 0..2 {
        // As pressing the row does.
        let runtime = &mut reader.pane.runtime;
        let item = runtime.active_item(&helper).unwrap().clone();
        let expanded = runtime.expanded.edit();
        if !expanded.remove(&helper) {
            expanded.insert(helper.clone());
        }
        runtime.note_disclosure_item(&item);
        reader.pane.settle_geometry();
        for _ in 0..3 {
            reader.pane.frame();
        }
    }
    let shown = helper_height(&reader).expect("the row stays in view");
    assert!(shown > height + 5.0, "{height} grew to {shown}");
}

/// A result in the call itself has its row read again, in which time the
/// conversation can be grouped anew.
#[test]
fn a_result_still_waits_once_its_changed_call_is_read_again() {
    let helper = format!("helper-{}", EXCHANGES - 1);
    let mut reader = Reader::scrolled_to(&helper);
    reader.lists(chat::ToolStatus::Running);
    reader.publishes();
    let runtime = &mut reader.pane.runtime;
    assert!(runtime.held_results.contains_key(&helper));
    let held = runtime.held_results[&helper].clone();
    runtime.cache.edit().get_mut(&helper).unwrap().coordination = None;
    runtime.regroup();
    assert_eq!(runtime.held_results.get(&helper), Some(&held));
}

#[test]
fn work_a_reader_at_the_end_has_in_view_leaves_only_past_the_top() {
    let newest = EXCHANGES - 1;
    let mut reader = Reader::at_the_end();
    assert!(!reader.folded(newest));
    let finished = |places: &Places| -> Places {
        places
            .iter()
            .filter(|(id, ..)| id.ends_with(&format!("-{newest}")))
            .cloned()
            .collect()
    };
    let work = format!("c5-{newest}");
    let seen = reader.places();
    assert!(
        seen.iter().any(|(id, ..)| *id == work),
        "its last work is in view: {seen:?}"
    );
    reader.lives_on(|what, before, after| {
        let (before, after) = (finished(before), finished(after));
        // What follows carries the exchange up as one, and nothing in it
        // goes from the view but over its top.
        let shift = after.last().map(|(id, now, _)| {
            let (_, was, _) = before.iter().find(|(row, ..)| row == id).unwrap();
            now - was
        });
        for (id, y, height) in &before {
            let now = after.iter().find(|(row, ..)| row == id);
            match (now, shift) {
                (Some((_, now, _)), Some(shift)) => assert!(
                    (now - y - shift).abs() <= 1.0,
                    "when {what}, {id} went from {y} to {now}, and the rest by {shift}"
                ),
                (None, Some(shift)) => assert!(
                    y + height + shift <= 1.0,
                    "when {what}, {id} left the view from {y}, the rest moving by {shift}"
                ),
                _ => {}
            }
        }
    });
    // Carried out of view, it has folded.
    let left = finished(&reader.places());
    assert!(left.is_empty(), "{left:?}");
    assert!(reader.folded(newest));
}
