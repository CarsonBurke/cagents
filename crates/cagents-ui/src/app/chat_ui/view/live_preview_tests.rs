//! The live group's preview of its newest rows (#6937): a reader following
//! the agent sees the step running now, and what led to it, beneath the
//! group's line without opening it.

use super::figure_tests::texts;
use super::*;
use crate::app::chat_ui::step::{LIVE_PREVIEW_ROWS, StripBody, StripRow};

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
            exit_code: (status != chat::ToolStatus::Running).then_some(0),
            duration_ms: None,
            output: String::new(),
        },
        at,
    )
}

fn said(id: &str, role: chat::Role, text: &str, thinking: bool, at: u64) -> chat::Item {
    stamped(
        id,
        role,
        ItemContent::Text {
            text: text.into(),
            thinking,
            phase: if thinking {
                chat::Phase::Commentary
            } else {
                chat::Phase::Final
            },
        },
        at,
    )
}

fn prompt() -> chat::Item {
    said("prompt", chat::Role::User, "Run the tests", false, 0)
}

/// A prompt and `count` commands, the last still running while the agent
/// works when `running` is set.
fn work(count: usize, running: bool) -> Vec<chat::Item> {
    let mut items = vec![prompt()];
    for step in 1..=count {
        let status = if running && step == count {
            chat::ToolStatus::Running
        } else {
            chat::ToolStatus::Succeeded
        };
        items.push(command(&format!("c{step}"), status, step as u64 * 1_000));
    }
    items
}

/// A runtime showing `items` while the agent is at work on them.
fn working(items: &[chat::Item]) -> (Runtime, Arc<ClientHandle>) {
    let (mut runtime, handle) = prepared_runtime_for_test(items);
    Arc::make_mut(&mut runtime.snapshot).busy = true;
    runtime.regroup();
    (runtime, handle)
}

fn shows(said: &[String], words: &str) -> bool {
    said.iter().any(|text| text.contains(words))
}

#[test]
fn the_live_group_shows_its_newest_rows_beneath_its_line() {
    let (runtime, _handle) = working(&work(7, true));
    let turn = &runtime.turns[0];
    assert!(turn.live);
    let earlier = 7 - LIVE_PREVIEW_ROWS;
    assert_eq!(runtime.strip_body(turn), StripBody::Preview { earlier });
    assert!(runtime.steps_shown(turn));
    assert!(!runtime.group_open(turn), "the reader has not opened it");

    let said = texts(&runtime, &mut None);
    assert!(shows(&said, "Ran 6 commands, running 1"), "{said:?}");
    assert!(
        shows(&said, &format!("{earlier} earlier steps")),
        "{said:?}"
    );
    for shown in ["c5", "c6", "c7"] {
        assert!(shows(&said, &format!("cargo test {shown}")), "{said:?}");
    }
    for hidden in ["c1", "c2", "c3", "c4"] {
        assert!(!shows(&said, &format!("cargo test {hidden}")), "{said:?}");
    }
    // Its line, the line counting what it leaves out, and its newest rows.
    assert_eq!(
        runtime.steps_row_estimate(turn),
        TIMELINE_ROW + (LIVE_PREVIEW_ROWS + 1) as f32 * (TIMELINE_ROW + step::GAP_XS)
    );
    // Selecting across the transcript takes the rows it draws, and only them.
    let selected: Vec<usize> = runtime
        .turn_part_items(turn, TurnPart::Steps, true)
        .into_iter()
        .map(|(index, _)| index)
        .collect();
    assert_eq!(selected, vec![5, 6, 7]);
}

#[test]
fn a_short_live_group_shows_every_row_rather_than_count_one() {
    let (runtime, _handle) = working(&work(LIVE_PREVIEW_ROWS + 1, true));
    let turn = &runtime.turns[0];
    assert_eq!(runtime.strip_body(turn), StripBody::Preview { earlier: 0 });
    let said = texts(&runtime, &mut None);
    assert!(!shows(&said, "earlier step"), "{said:?}");
    for step in 1..=LIVE_PREVIEW_ROWS + 1 {
        assert!(shows(&said, &format!("cargo test c{step}")), "{said:?}");
    }
}

#[test]
fn the_preview_holds_between_one_step_and_the_next() {
    // Every step has finished, and the agent has not yet started the next
    // or said anything: the rows stay rather than flicker shut.
    let (runtime, _handle) = working(&work(5, false));
    let turn = &runtime.turns[0];
    assert!(!turn.running);
    assert!(turn.live);
    assert!(matches!(
        runtime.strip_body(turn),
        StripBody::Preview { .. }
    ));
}

#[test]
fn a_thought_among_the_newest_rows_is_read_where_it_fell() {
    let mut items = work(5, false);
    items.push(said(
        "t",
        chat::Role::Assistant,
        "Checking why beta is slow",
        true,
        9_000,
    ));
    let (runtime, _handle) = working(&items);
    let turn = &runtime.turns[0];
    let rows = runtime.strip_rows(turn);
    assert_eq!(rows.last(), Some(&StripRow::Step(5)), "the thought is last");
    let said = texts(&runtime, &mut None);
    assert!(shows(&said, "Checking why beta is slow"), "{said:?}");
}

#[test]
fn once_the_agent_speaks_the_group_is_its_line_again() {
    let mut items = work(5, false);
    items.push(said(
        "answer",
        chat::Role::Assistant,
        "All green.",
        false,
        9_000,
    ));
    let (runtime, _handle) = working(&items);
    let turn = &runtime.turns[0];
    assert!(!turn.live, "the agent has moved on from that work");
    assert_eq!(runtime.strip_body(turn), StripBody::Closed);
    let said = texts(&runtime, &mut None);
    assert!(!shows(&said, "cargo test c5"), "{said:?}");

    // Nor is a group live once the agent stops working.
    let (mut runtime, _handle) = prepared_runtime_for_test(&work(5, false));
    runtime.regroup();
    assert!(!runtime.turns[0].live);
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Closed);
}

#[test]
fn only_the_newest_group_previews() {
    // An earlier group still waiting on a background command runs on,
    // but the agent has moved past it.
    let mut items = work(3, true);
    items.push(said(
        "narration",
        chat::Role::Assistant,
        "Meanwhile, the docs.",
        false,
        5_000,
    ));
    for step in 4..=8 {
        items.push(command(
            &format!("c{step}"),
            chat::ToolStatus::Succeeded,
            step * 1_000 + 2_000,
        ));
    }
    let (runtime, _handle) = working(&items);
    let [first, second] = &runtime.turns[..] else {
        panic!("two groups: {:?}", runtime.turns);
    };
    assert!(first.running && !first.live);
    assert_eq!(runtime.strip_body(first), StripBody::Closed);
    assert!(second.live);
    assert!(matches!(
        runtime.strip_body(second),
        StripBody::Preview { .. }
    ));
}

#[test]
fn the_readers_choice_outranks_the_preview() {
    let (mut runtime, _handle) = working(&work(7, true));
    let key = runtime.turns[0].key.clone();
    runtime.opened.edit().insert(key.clone(), false);
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Closed);
    assert!(!runtime.steps_shown(&runtime.turns[0]));
    runtime.opened.edit().insert(key, true);
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Open);

    // So does the setting that opens every group.
    let (mut runtime, _handle) = working(&work(7, true));
    runtime.tool_groups_expanded = true;
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Open);
}

#[test]
fn the_earlier_steps_line_and_the_groups_line_open_the_whole_group() {
    let (runtime, _handle) = working(&work(7, true));
    let target = runtime.target;
    let key = runtime.turns[0].key.clone();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    // Both send the group's toggle, which opens it from its preview.
    drop(app.handle_chat_ui(Action::ToggleTurn(target, key.clone())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Open);
    let said = texts(runtime, &mut None);
    assert!(shows(&said, "cargo test c1"), "{said:?}");
    assert!(!shows(&said, "earlier step"), "{said:?}");
    // Closing it again is the reader's choice, which the preview keeps.
    drop(app.handle_chat_ui(Action::ToggleTurn(target, key)));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Closed);
}

/// The work ends with an answer, as the provider publishes it.
fn answer(handle: &ClientHandle, app: &mut crate::app::Cagents, target: Target) {
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.busy = false;
    if let Some(ItemContent::Command {
        status, exit_code, ..
    }) = snapshot
        .items
        .last_mut()
        .map(|item| &mut Arc::make_mut(item).content)
    {
        *status = chat::ToolStatus::Succeeded;
        *exit_code = Some(0);
    }
    snapshot.items.push(Arc::new(said(
        "answer",
        chat::Role::Assistant,
        "All green.",
        false,
        20_000,
    )));
    handle.publish_delta_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
}

#[test]
fn a_row_the_reader_opened_in_the_preview_stays_in_view_when_the_work_ends() {
    let items = work(7, true);
    let (runtime, handle) = prepared_runtime_for_test(&items);
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.busy = true;
    handle.publish_delta_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
    assert!(matches!(
        runtime.strip_body(&runtime.turns[0]),
        StripBody::Preview { .. }
    ));
    // The reader opens the newest row to read its output.
    drop(app.handle_chat_ui(Action::Toggle(target, "c6".into())));
    answer(&handle, &mut app, target);
    let runtime = app.chat_runtime_mut(target).unwrap();
    let turn = &runtime.turns[0];
    assert!(!turn.live);
    assert_eq!(runtime.strip_body(turn), StripBody::Open);
    assert!(runtime.item_expanded("c6"));
}

#[test]
fn a_preview_nobody_opened_folds_to_its_line_when_the_work_ends() {
    let (runtime, handle) = prepared_runtime_for_test(&work(7, true));
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.busy = true;
    handle.publish_delta_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
    assert!(runtime.turns[0].live);
    answer(&handle, &mut app, target);
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Closed);
    assert!(
        !runtime.opened.contains_key(&runtime.turns[0].key),
        "no choice is made for the reader"
    );
}
