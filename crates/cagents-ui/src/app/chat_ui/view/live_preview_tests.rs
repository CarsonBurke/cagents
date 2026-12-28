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

    let drawn = texts(&runtime, &mut None);
    assert!(shows(&drawn, "Ran 6 commands, running 1"), "{drawn:?}");
    assert!(
        shows(&drawn, &format!("{earlier} earlier steps")),
        "{drawn:?}"
    );
    for shown in ["c5", "c6", "c7"] {
        assert!(shows(&drawn, &format!("cargo test {shown}")), "{drawn:?}");
    }
    for hidden in ["c1", "c2", "c3", "c4"] {
        assert!(!shows(&drawn, &format!("cargo test {hidden}")), "{drawn:?}");
    }
    // Its line, the line counting what it leaves out, and its newest rows.
    assert_eq!(
        runtime.steps_row_estimate(turn),
        timeline_row() + (LIVE_PREVIEW_ROWS + 1) as f32 * (timeline_row() + step::GAP_XS)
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
    let drawn = texts(&runtime, &mut None);
    assert!(!shows(&drawn, "earlier step"), "{drawn:?}");
    for step in 1..=LIVE_PREVIEW_ROWS + 1 {
        assert!(shows(&drawn, &format!("cargo test c{step}")), "{drawn:?}");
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
    let drawn = texts(&runtime, &mut None);
    assert!(shows(&drawn, "Checking why beta is slow"), "{drawn:?}");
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
    let drawn = texts(&runtime, &mut None);
    assert!(!shows(&drawn, "cargo test c5"), "{drawn:?}");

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
fn the_earlier_steps_line_opens_the_group_and_its_line_closes_the_preview() {
    let (runtime, _handle) = working(&work(7, true));
    let target = runtime.target;
    let key = runtime.turns[0].key.clone();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    // The line counting what the preview leaves out opens every row.
    drop(app.handle_chat_ui(Action::OpenTurn(target, key.clone())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Open);
    let drawn = texts(runtime, &mut None);
    assert!(shows(&drawn, "cargo test c1"), "{drawn:?}");
    assert!(!shows(&drawn, "earlier step"), "{drawn:?}");
    // The group's line closes it, a choice the preview keeps.
    drop(app.handle_chat_ui(Action::ToggleTurn(target, key.clone())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Closed);

    // From the preview, which reads as open, the line closes it at once.
    let (runtime, _handle) = working(&work(7, true));
    let target = runtime.target;
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    drop(app.handle_chat_ui(Action::ToggleTurn(target, key)));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Closed);
    let drawn = texts(runtime, &mut None);
    assert!(!shows(&drawn, "cargo test c7"), "{drawn:?}");
}

#[test]
fn the_earlier_line_counts_the_steps_it_leaves_out() {
    // Thoughts between the commands are rows of the preview, but the line
    // counts the steps, as the group's own line does.
    let mut items = vec![prompt()];
    for step in 1..=4u64 {
        items.push(said(
            &format!("t{step}"),
            chat::Role::Assistant,
            &format!("Thinking about step {step}"),
            true,
            step * 2_000,
        ));
        items.push(command(
            &format!("c{step}"),
            chat::ToolStatus::Succeeded,
            step * 2_000 + 1_000,
        ));
    }
    let (runtime, _handle) = working(&items);
    // Eight rows, five left out: three thoughts and two commands.
    assert_eq!(
        runtime.strip_body(&runtime.turns[0]),
        StripBody::Preview { earlier: 5 }
    );
    let drawn = texts(&runtime, &mut None);
    assert!(shows(&drawn, "2 earlier steps"), "{drawn:?}");

    // Where it leaves out only thinking, it says so.
    let mut items = vec![prompt()];
    for step in 1..=3u64 {
        items.push(said(
            &format!("t{step}"),
            chat::Role::Assistant,
            &format!("Thinking about step {step}"),
            true,
            step * 1_000,
        ));
    }
    for step in 4..=6u64 {
        items.push(command(
            &format!("c{step}"),
            chat::ToolStatus::Succeeded,
            step * 1_000,
        ));
    }
    let (runtime, _handle) = working(&items);
    assert_eq!(
        runtime.strip_body(&runtime.turns[0]),
        StripBody::Preview { earlier: 3 }
    );
    let drawn = texts(&runtime, &mut None);
    assert!(shows(&drawn, "Earlier thinking"), "{drawn:?}");
}

#[test]
fn a_picture_the_agent_shows_does_not_end_the_preview() {
    let mut items = work(5, false);
    items.push(stamped(
        "shot",
        chat::Role::Assistant,
        ItemContent::Image {
            path: "/project/shot.png".into(),
            description: "Screenshot".into(),
            reference: None,
            steered: false,
        },
        8_000,
    ));
    items.push(command("c6", chat::ToolStatus::Running, 9_000));
    let (runtime, _handle) = working(&items);
    let [turn] = &runtime.turns[..] else {
        panic!("work after a picture joins its group: {:?}", runtime.turns);
    };
    assert!(turn.live);
    assert!(matches!(
        runtime.strip_body(turn),
        StripBody::Preview { .. }
    ));
}

#[test]
fn a_row_the_reader_opened_stays_in_the_preview_as_newer_rows_arrive() {
    // The reader opened c3 while the preview showed c3 to c5, and four more
    // steps have arrived beneath it since.
    let (mut runtime, _handle) = working(&work(9, true));
    assert_eq!(
        runtime.strip_body(&runtime.turns[0]),
        StripBody::Preview { earlier: 6 }
    );
    runtime.expanded.edit().insert("c3".into());
    assert_eq!(
        runtime.strip_body(&runtime.turns[0]),
        StripBody::Preview { earlier: 2 },
        "c3 stays, with everything after it"
    );
    let drawn = texts(&runtime, &mut None);
    for shown in 3..=9 {
        assert!(shows(&drawn, &format!("cargo test c{shown}")), "{drawn:?}");
    }
    assert!(!shows(&drawn, "cargo test c2"), "{drawn:?}");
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

/// An app showing seven commands, the last still running, while the agent
/// works on them, as the provider publishes them.
fn working_app() -> (crate::app::Cagents, Arc<ClientHandle>, Target) {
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
    (app, handle, target)
}

/// What the group's strip shows: its body, the items it draws and the
/// height it is given before it is measured.
fn strip_shown(runtime: &Runtime) -> (StripBody, Vec<(usize, turn::Slot)>, f32) {
    let turn = &runtime.turns[0];
    (
        runtime.strip_body(turn),
        runtime.turn_part_items(turn, TurnPart::Steps, true),
        runtime.steps_row_estimate(turn),
    )
}

#[test]
fn a_row_the_reader_opened_in_the_preview_stays_in_view_when_the_work_ends() {
    let (mut app, handle, target) = working_app();
    // The reader opens the newest row but one to read its output.
    drop(app.handle_chat_ui(Action::Toggle(target, "c6".into())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    let previewed = strip_shown(runtime);
    assert_eq!(previewed.0, StripBody::Preview { earlier: 4 });
    answer(&handle, &mut app, target);
    let runtime = app.chat_runtime_mut(target).unwrap();
    let turn = &runtime.turns[0];
    assert!(!turn.live);
    // The group keeps the rows its preview showed, beneath the line that
    // counts the rest, rather than opening every earlier step above the
    // row being read and pushing it down the page (#8723).
    assert_eq!(strip_shown(runtime), previewed);
    assert!(runtime.item_expanded("c6"));
    assert!(runtime.steps_shown(turn));
    assert!(
        !runtime.opened.contains_key(&turn.key),
        "no choice is made for the reader"
    );
    let drawn = texts(runtime, &mut None);
    assert!(shows(&drawn, "4 earlier steps"), "{drawn:?}");
    for shown in ["c5", "c6", "c7"] {
        assert!(shows(&drawn, &format!("cargo test {shown}")), "{drawn:?}");
    }
    for hidden in ["c1", "c2", "c3", "c4"] {
        assert!(!shows(&drawn, &format!("cargo test {hidden}")), "{drawn:?}");
    }
    // Closing the row read leaves the rows where they are.
    drop(app.handle_chat_ui(Action::Toggle(target, "c6".into())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(!runtime.item_expanded("c6"));
    assert_eq!(
        runtime.strip_body(&runtime.turns[0]),
        StripBody::Preview { earlier: 4 }
    );
}

/// The agent finishes its newest step and starts `id`, as the provider
/// publishes it.
fn next_step(handle: &ClientHandle, app: &mut crate::app::Cagents, target: Target, id: &str) {
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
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
    let at = snapshot.items.len() as u64 * 1_000;
    snapshot
        .items
        .push(Arc::new(command(id, chat::ToolStatus::Running, at)));
    handle.publish_delta_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
}

#[test]
fn rows_above_a_row_the_reader_opened_stay_as_newer_rows_arrive() {
    let (mut app, handle, target) = working_app();
    drop(app.handle_chat_ui(Action::Toggle(target, "c6".into())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(
        runtime.strip_body(&runtime.turns[0]),
        StripBody::Preview { earlier: 4 }
    );
    // A newer step would have taken c5 out of the preview, above the row
    // being read, and moved that row up the page.
    next_step(&handle, &mut app, target, "c8");
    let runtime = app.chat_runtime_mut(target).unwrap();
    let turn = &runtime.turns[0];
    assert!(turn.live);
    assert_eq!(runtime.strip_body(turn), StripBody::Preview { earlier: 4 });
    let drawn = texts(runtime, &mut None);
    for shown in ["c5", "c6", "c7", "c8"] {
        assert!(shows(&drawn, &format!("cargo test {shown}")), "{drawn:?}");
    }
    // And the work ending leaves them all where they are.
    let before = strip_shown(runtime);
    answer(&handle, &mut app, target);
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(!runtime.turns[0].live);
    assert_eq!(strip_shown(runtime), before);
}

#[test]
fn the_preview_follows_the_newest_rows_again_once_the_reader_closes_theirs() {
    let (mut app, handle, target) = working_app();
    drop(app.handle_chat_ui(Action::Toggle(target, "c6".into())));
    next_step(&handle, &mut app, target, "c8");
    // The reader closes the row they read and follows the agent again.
    drop(app.handle_chat_ui(Action::Toggle(target, "c6".into())));
    next_step(&handle, &mut app, target, "c9");
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(runtime.kept_previews.is_empty());
    assert_eq!(
        runtime.strip_body(&runtime.turns[0]),
        StripBody::Preview {
            earlier: 9 - LIVE_PREVIEW_ROWS
        }
    );
    // So nothing is kept for them once the work ends.
    answer(&handle, &mut app, target);
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Closed);
}

#[test]
fn the_setting_that_opens_every_group_lets_go_of_a_kept_preview() {
    let (mut app, handle, target) = working_app();
    drop(app.handle_chat_ui(Action::Toggle(target, "c6".into())));
    answer(&handle, &mut app, target);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.set_tool_groups_expanded(true);
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Open);
    // Closing every group by the setting closes this one too, rather than
    // leaving it the one partly open.
    runtime.set_tool_groups_expanded(false);
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Closed);
}

#[test]
fn a_kept_preview_starts_at_its_row_whatever_leaves_the_strip_above_it() {
    let (mut app, handle, target) = working_app();
    drop(app.handle_chat_ui(Action::Toggle(target, "c6".into())));
    answer(&handle, &mut app, target);
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(
        runtime
            .kept_previews
            .get(&runtime.turns[0].key)
            .map(String::as_str),
        Some("c5"),
        "kept by the first row it shows"
    );
    // A page takes the prompt and the first two steps.
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.items.drain(..3);
    handle.publish_delta_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
    let turn = &runtime.turns[0];
    assert_eq!(turn.key, "c3");
    assert_eq!(runtime.strip_body(turn), StripBody::Preview { earlier: 2 });
    let drawn = texts(runtime, &mut None);
    for shown in ["c5", "c6", "c7"] {
        assert!(shows(&drawn, &format!("cargo test {shown}")), "{drawn:?}");
    }
    assert!(!shows(&drawn, "cargo test c4"), "{drawn:?}");
}

#[test]
fn a_preview_is_kept_as_the_main_transcript_shows_it_while_an_agent_is_open() {
    let (mut app, handle, target) = working_app();
    // An agent the work started, with a transcript of its own.
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.subagents = vec![crate::app::chat_ui::tests::subagent(
        "child",
        chat::ToolStatus::Running,
        vec![Arc::new(said(
            "child-said",
            chat::Role::Assistant,
            "Looking",
            false,
            1_500,
        ))],
    )];
    handle.publish_delta_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
    drop(app.handle_chat_ui(Action::Toggle(target, "c6".into())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(runtime.kept_previews.is_empty());
    // The reader looks into the agent while the work goes on.
    runtime.selected_subagent = Some("child".into());
    next_step(&handle, &mut app, target, "c8");
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(
        runtime
            .kept_previews
            .get(&runtime.turns[0].key)
            .map(String::as_str),
        Some("c5")
    );
    runtime.selected_subagent = None;
    assert_eq!(
        runtime.strip_body(&runtime.turns[0]),
        StripBody::Preview { earlier: 4 }
    );
}

#[test]
fn the_reader_chooses_what_a_kept_preview_becomes() {
    // The line counting the earlier steps opens every row.
    let (mut app, handle, target) = working_app();
    drop(app.handle_chat_ui(Action::Toggle(target, "c6".into())));
    answer(&handle, &mut app, target);
    let key = app.chat_runtime_mut(target).unwrap().turns[0].key.clone();
    drop(app.handle_chat_ui(Action::OpenTurn(target, key.clone())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Open);
    assert!(
        runtime.kept_previews.is_empty(),
        "the reader's choice ends it"
    );
    // Closing the group from there closes it, rather than going back to
    // the preview.
    drop(app.handle_chat_ui(Action::ToggleTurn(target, key.clone())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Closed);

    // The group's line, which reads as open over the kept rows, closes it.
    let (mut app, handle, target) = working_app();
    drop(app.handle_chat_ui(Action::Toggle(target, "c6".into())));
    answer(&handle, &mut app, target);
    drop(app.handle_chat_ui(Action::ToggleTurn(target, key)));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Closed);
    let drawn = texts(runtime, &mut None);
    assert!(!shows(&drawn, "cargo test c6"), "{drawn:?}");
}

#[test]
fn a_kept_preview_stays_with_its_group_when_a_page_takes_its_prompt() {
    let (mut app, handle, target) = working_app();
    drop(app.handle_chat_ui(Action::Toggle(target, "c6".into())));
    answer(&handle, &mut app, target);
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.items.remove(0);
    handle.publish_delta_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
    let turn = &runtime.turns[0];
    assert_eq!(turn.key, "c1", "the group is named by its first step now");
    assert_eq!(runtime.strip_body(turn), StripBody::Preview { earlier: 4 });
    assert!(!runtime.opened.contains_key(&turn.key));
}

#[test]
fn a_preview_nobody_opened_folds_to_its_line_when_the_work_ends() {
    let (mut app, handle, target) = working_app();
    assert!(app.chat_runtime_mut(target).unwrap().turns[0].live);
    answer(&handle, &mut app, target);
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Closed);
    assert!(
        !runtime.opened.contains_key(&runtime.turns[0].key),
        "no choice is made for the reader"
    );
}

/// The actual pane, built as the runtime builds it each frame, kept across
/// frames so focus lives on in it as it does in the window.
mod focus {
    use super::*;
    use crate::app::chat_ui::step::{earlier_line_id, group_line_id, row_line_id};
    use iced::advanced::{
        clipboard,
        widget::{Operation, operation},
    };
    use iced::runtime::{UserInterface, user_interface::Cache};

    type Ui<'a> = UserInterface<'a, Message, cosmic::Theme, cosmic::Renderer>;

    const SIZE: iced::Size = iced::Size::new(620.0, 720.0);

    pub(super) struct Pane {
        pub(super) app: crate::app::Cagents,
        pub(super) target: Target,
        pub(super) key: String,
        renderer: cosmic::Renderer,
        cache: Option<Cache>,
    }

    impl Pane {
        /// A pane on `runtime`, which shows one group.
        pub(super) fn new(runtime: Runtime) -> Self {
            let target = runtime.target;
            let key = runtime.turns[0].key.clone();
            let mut app = crate::app::tests::context_inspector_test_app(false);
            app.cards
                .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
            Self {
                app,
                target,
                key,
                renderer: crate::app::tests::headless_renderer(),
                cache: Some(Cache::new()),
            }
        }

        pub(super) fn group_line(&self) -> iced::widget::Id {
            group_line_id(self.target, &self.key)
        }

        pub(super) fn earlier_line(&self) -> iced::widget::Id {
            earlier_line_id(self.target, &self.key)
        }

        /// The line of the row that draws item `id`.
        pub(super) fn row_line(&self, id: &str) -> iced::widget::Id {
            let runtime = self.app.chat_runtime(self.target).unwrap();
            let item = runtime.snapshot.items.iter().find(|item| item.id == id);
            row_line_id(self.target, &runtime.row_target(item.unwrap())).unwrap()
        }

        /// One frame: the pane as it now stands, drawn, then `events`
        /// delivered to it and `operations` run on it, with what it
        /// published handled as the window handles it. Returns what the
        /// events published.
        pub(super) fn frame(
            &mut self,
            events: &[iced::Event],
            cursor: iced::mouse::Cursor,
            operations: Vec<Box<dyn Operation>>,
        ) -> Vec<Message> {
            let mut ui: Ui<'_> = UserInterface::build(
                super::super::tests::card_view(&self.app, self.target, SIZE.width),
                SIZE,
                self.cache.take().unwrap_or_default(),
                &mut self.renderer,
            );
            let redraw = iced::Event::Window(iced::window::Event::RedrawRequested(
                std::time::Instant::now(),
            ));
            let mut drawn = Vec::new();
            ui.update(
                &[redraw],
                cursor,
                &mut self.renderer,
                &mut clipboard::Null,
                &mut drawn,
            );
            let mut messages = Vec::new();
            for event in events {
                ui.update(
                    std::slice::from_ref(event),
                    cursor,
                    &mut self.renderer,
                    &mut clipboard::Null,
                    &mut messages,
                );
            }
            for mut operation in operations {
                loop {
                    ui.operate(&self.renderer, operation.as_mut());
                    match operation.finish() {
                        operation::Outcome::Chain(next) => operation = next,
                        _ => break,
                    }
                }
            }
            self.cache = Some(ui.into_cache());
            for message in drawn.iter().chain(&messages) {
                if let Message::ChatUi(action) = message {
                    drop(self.app.handle_chat_ui(action.clone()));
                }
            }
            messages
        }

        /// The control the keyboard is on, in the pane as it now stands.
        pub(super) fn focused(&mut self) -> Option<iced::widget::Id> {
            let mut ui: Ui<'_> = UserInterface::build(
                super::super::tests::card_view(&self.app, self.target, SIZE.width),
                SIZE,
                self.cache.take().unwrap_or_default(),
                &mut self.renderer,
            );
            let mut find = operation::focusable::find_focused();
            ui.operate(&self.renderer, &mut operation::black_box(&mut find));
            self.cache = Some(ui.into_cache());
            match find.finish() {
                operation::Outcome::Some(id) => Some(id),
                _ => None,
            }
        }

        /// Where the control `id` is drawn.
        pub(super) fn bounds(&mut self, id: iced::widget::Id) -> iced::Rectangle {
            struct Find(iced::widget::Id, Option<iced::Rectangle>);
            impl Operation for Find {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                    visit(self);
                }
                fn focusable(
                    &mut self,
                    id: Option<&iced::widget::Id>,
                    bounds: iced::Rectangle,
                    _: &mut dyn operation::Focusable,
                ) {
                    if id == Some(&self.0) {
                        self.1 = Some(bounds);
                    }
                }
            }
            let mut ui: Ui<'_> = UserInterface::build(
                super::super::tests::card_view(&self.app, self.target, SIZE.width),
                SIZE,
                self.cache.take().unwrap_or_default(),
                &mut self.renderer,
            );
            let mut find = Find(id, None);
            ui.operate(&self.renderer, &mut find);
            self.cache = Some(ui.into_cache());
            find.1.expect("the control is drawn")
        }
    }

    pub(super) fn focus(id: iced::widget::Id) -> Box<dyn Operation> {
        Box::new(operation::focusable::focus::<()>(id))
    }

    pub(super) fn tab() -> Box<dyn Operation> {
        Box::new(operation::focusable::focus_next::<()>())
    }

    /// Enter going down, or one of the repeats of an Enter held down.
    pub(super) fn enter(repeat: bool) -> iced::Event {
        let key = iced::keyboard::Key::Named(iced::keyboard::key::Named::Enter);
        iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: iced::keyboard::key::Physical::Code(iced::keyboard::key::Code::Enter),
            location: iced::keyboard::Location::Standard,
            modifiers: iced::keyboard::Modifiers::empty(),
            text: None,
            repeat,
        })
    }

    /// A pane on a live group whose earlier line the keyboard opened it
    /// from, Tab having reached that line from the group's own line.
    pub(super) fn opened_from_the_earlier_line() -> Pane {
        let (runtime, _handle) = working(&work(7, true));
        let mut pane = Pane::new(runtime);
        let none = iced::mouse::Cursor::Unavailable;
        drop(pane.frame(&[], none, vec![focus(pane.group_line()), tab()]));
        assert_eq!(pane.focused(), Some(pane.earlier_line()));
        let opened = pane.frame(&[enter(false)], none, Vec::new());
        assert!(
            matches!(&opened[..], [Message::ChatUi(Action::OpenTurn(target, key))]
                if *target == pane.target && *key == pane.key),
            "{opened:?}"
        );
        let runtime = pane.app.chat_runtime_mut(pane.target).unwrap();
        assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Open);
        pane
    }
}

/// A keyboard reader who opens the group from the line counting what its
/// preview leaves out keeps their place: that line goes, and the keyboard
/// moves to the group's line, which now reads as open and closes it
/// (#8721).
#[test]
fn opening_the_group_from_the_earlier_line_hands_the_keyboard_to_its_line() {
    let mut pane = focus::opened_from_the_earlier_line();
    let none = iced::mouse::Cursor::Unavailable;
    // The next frame draws the open group, without the line that opened
    // it. Drawing it is all that hands the keyboard on, as in the window:
    // nothing else operates on the pane before the next key arrives.
    drop(pane.frame(&[], none, Vec::new()));
    let closed = pane.frame(&[focus::enter(false)], none, Vec::new());
    assert!(
        matches!(&closed[..], [Message::ChatUi(Action::ToggleTurn(target, key))]
            if *target == pane.target && *key == pane.key),
        "Enter reaches the group's line, which closes the group: {closed:?}"
    );
    let runtime = pane.app.chat_runtime_mut(pane.target).unwrap();
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Closed);
    assert_eq!(pane.focused(), Some(pane.group_line()));
}

/// The Enter that opened the group, held down, goes on repeating at the
/// group's line once the keyboard is there; its repeats leave the group
/// open rather than closing it again.
#[test]
fn a_held_enter_does_not_close_the_group_it_opened() {
    let mut pane = focus::opened_from_the_earlier_line();
    let none = iced::mouse::Cursor::Unavailable;
    drop(pane.frame(&[], none, Vec::new()));
    let repeated = pane.frame(&[focus::enter(true), focus::enter(true)], none, Vec::new());
    assert!(
        !repeated.iter().any(|message| matches!(
            message,
            Message::ChatUi(Action::OpenTurn(..) | Action::ToggleTurn(..))
        )),
        "{repeated:?}"
    );
    let runtime = pane.app.chat_runtime_mut(pane.target).unwrap();
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Open);
    assert_eq!(pane.focused(), Some(pane.group_line()));
}

/// A pointer press opens the group as Enter does, but hands no keyboard
/// focus on: a ring on the group's line would mark a place the pointer
/// never chose.
#[test]
fn opening_the_group_with_the_pointer_leaves_the_keyboard_where_it_was() {
    let (runtime, _handle) = working(&work(7, true));
    let mut pane = focus::Pane::new(runtime);
    drop(pane.frame(&[], iced::mouse::Cursor::Unavailable, Vec::new()));
    let at = iced::mouse::Cursor::Available(pane.bounds(pane.earlier_line()).center());
    let button = iced::mouse::Button::Left;
    let opened = pane.frame(
        &[
            iced::Event::Mouse(iced::mouse::Event::ButtonPressed(button)),
            iced::Event::Mouse(iced::mouse::Event::ButtonReleased(button)),
        ],
        at,
        Vec::new(),
    );
    assert!(
        opened
            .iter()
            .any(|message| matches!(message, Message::ChatUi(Action::OpenTurn(..)))),
        "{opened:?}"
    );
    drop(pane.frame(&[], at, Vec::new()));
    assert_eq!(pane.focused(), None);
}

/// The line also goes when the agent answers and its preview folds; a
/// keyboard reader on it is left on the group's line then too.
#[test]
fn a_preview_folding_under_the_keyboard_leaves_it_on_the_groups_line() {
    let (runtime, handle) = prepared_runtime_for_test(&work(7, true));
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.busy = true;
    handle.publish_delta_snapshot_for_test(snapshot);
    let mut pane = focus::Pane::new(runtime);
    let runtime = pane.app.chat_runtime_mut(pane.target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
    let none = iced::mouse::Cursor::Unavailable;
    drop(pane.frame(&[], none, vec![focus::focus(pane.earlier_line())]));
    assert_eq!(pane.focused(), Some(pane.earlier_line()));

    let target = pane.target;
    answer(&handle, &mut pane.app, target);
    let runtime = pane.app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.strip_body(&runtime.turns[0]), StripBody::Closed);
    drop(pane.frame(&[], none, Vec::new()));
    assert_eq!(pane.focused(), Some(pane.group_line()));
}

/// A pane whose live group previews its three newest rows, the keyboard on
/// the row `after` stops past the line counting the earlier ones.
fn pane_on_a_preview_row(after: usize) -> (focus::Pane, Arc<ClientHandle>) {
    let (runtime, handle) = prepared_runtime_for_test(&work(7, true));
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.busy = true;
    handle.publish_delta_snapshot_for_test(snapshot);
    let mut pane = focus::Pane::new(runtime);
    let runtime = pane.app.chat_runtime_mut(pane.target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
    let mut reach = vec![focus::focus(pane.earlier_line())];
    reach.extend((0..after).map(|_| focus::tab()));
    drop(pane.frame(&[], iced::mouse::Cursor::Unavailable, reach));
    let on = pane.focused();
    assert!(on.is_some(), "the row has the keyboard");
    assert_ne!(on, Some(pane.earlier_line()));
    (pane, handle)
}

/// The preview's oldest row leaves as a newer one arrives. A keyboard
/// reader on it is left on the line it left into, which opens the group on
/// it, rather than nowhere (#8722).
#[test]
fn a_row_leaving_the_preview_under_the_keyboard_leaves_it_on_the_earlier_line() {
    let (mut pane, handle) = pane_on_a_preview_row(1);
    let target = pane.target;
    next_step(&handle, &mut pane.app, target, "c8");
    let none = iced::mouse::Cursor::Unavailable;
    drop(pane.frame(&[], none, Vec::new()));
    assert_eq!(pane.focused(), Some(pane.earlier_line()));
    let opened = pane.frame(&[focus::enter(false)], none, Vec::new());
    assert!(
        matches!(&opened[..], [Message::ChatUi(Action::OpenTurn(..))]),
        "{opened:?}"
    );
}

/// Focus the reader sends elsewhere as the row leaves goes where they sent it.
#[test]
fn focus_moved_as_a_preview_row_leaves_stays_where_it_was_moved() {
    let (mut pane, handle) = pane_on_a_preview_row(1);
    let target = pane.target;
    next_step(&handle, &mut pane.app, target, "c8");
    let none = iced::mouse::Cursor::Unavailable;
    drop(pane.frame(&[], none, vec![focus::focus(pane.group_line())]));
    assert_eq!(pane.focused(), Some(pane.group_line()));
    drop(pane.frame(&[], none, Vec::new()));
    assert_eq!(pane.focused(), Some(pane.group_line()));
}

/// A row that stays in the preview keeps the keyboard as others come and go.
#[test]
fn a_row_staying_in_the_preview_keeps_the_keyboard() {
    let (mut pane, handle) = pane_on_a_preview_row(2);
    let on = pane.focused();
    let target = pane.target;
    next_step(&handle, &mut pane.app, target, "c8");
    drop(pane.frame(&[], iced::mouse::Cursor::Unavailable, Vec::new()));
    assert_eq!(pane.focused(), on);
}

/// The rows all go as the group folds when the agent answers, which leaves
/// a keyboard reader on one of them on the group's line.
#[test]
fn a_preview_folding_under_the_keyboard_on_a_row_leaves_it_on_the_groups_line() {
    let (mut pane, handle) = pane_on_a_preview_row(2);
    let target = pane.target;
    answer(&handle, &mut pane.app, target);
    drop(pane.frame(&[], iced::mouse::Cursor::Unavailable, Vec::new()));
    assert_eq!(pane.focused(), Some(pane.group_line()));
}

/// A pane at work on `items`, whose last is a command, with the keyboard on
/// the row of the command `on`.
fn pane_on_a_step(items: &[chat::Item], on: &str, open: bool) -> (focus::Pane, Arc<ClientHandle>) {
    let (runtime, handle) = prepared_runtime_for_test(items);
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.busy = true;
    handle.publish_delta_snapshot_for_test(snapshot);
    let mut pane = focus::Pane::new(runtime);
    let runtime = pane.app.chat_runtime_mut(pane.target).unwrap();
    runtime.refresh();
    if open {
        runtime.opened.edit().insert(pane.key.clone(), true);
    }
    preparation::drain_fixture(runtime);
    let row = pane.row_line(on);
    drop(pane.frame(
        &[],
        iced::mouse::Cursor::Unavailable,
        vec![focus::focus(row.clone())],
    ));
    assert_eq!(pane.focused(), Some(row), "the row has the keyboard");
    (pane, handle)
}

/// A group's first step is drawn as a plain row until a second one joins it
/// in a strip, open or previewing them. The keyboard stays on the step, whose
/// row the strip draws too (#8794).
#[test]
fn the_first_step_keeps_the_keyboard_as_a_second_makes_a_group_of_it() {
    for open in [false, true] {
        let (mut pane, handle) = pane_on_a_step(&work(1, true), "c1", open);
        let target = pane.target;
        let runtime = pane.app.chat_runtime_mut(target).unwrap();
        assert!(runtime.flat_steps(&runtime.turns[0]));
        next_step(&handle, &mut pane.app, target, "c2");
        let runtime = pane.app.chat_runtime_mut(target).unwrap();
        assert!(!runtime.flat_steps(&runtime.turns[0]));
        drop(pane.frame(&[], iced::mouse::Cursor::Unavailable, Vec::new()));
        assert_eq!(pane.focused(), Some(pane.row_line("c1")), "open: {open}");
    }
}

/// A step's row is another item's once the step finishes, and is the same
/// row to the reader whose keyboard is on it.
#[test]
fn a_step_finishing_under_the_keyboard_keeps_it() {
    for (steps, open) in [(1, false), (7, false), (7, true)] {
        let last = format!("c{steps}");
        let (mut pane, handle) = pane_on_a_step(&work(steps, true), &last, open);
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.generation += 1;
        *snapshot.items.last_mut().unwrap() = Arc::new(command(
            &last,
            chat::ToolStatus::Succeeded,
            steps as u64 * 1_000,
        ));
        handle.publish_delta_snapshot_for_test(snapshot);
        let runtime = pane.app.chat_runtime_mut(pane.target).unwrap();
        runtime.refresh();
        preparation::drain_fixture(runtime);
        drop(pane.frame(&[], iced::mouse::Cursor::Unavailable, Vec::new()));
        assert_eq!(
            pane.focused(),
            Some(pane.row_line(&last)),
            "{steps} steps, open: {open}"
        );
    }
}

/// While the agent thinks after its only step, one line stands for the step
/// in its row's place, and gives that place back once the thinking ends.
/// The keyboard goes with whichever is there.
#[test]
fn the_keyboard_follows_a_lone_step_through_the_thinking_after_it() {
    let (mut pane, handle) = pane_on_a_step(&work(1, false), "c1", false);
    let none = iced::mouse::Cursor::Unavailable;
    let target = pane.target;
    let publish = |app: &mut crate::app::Cagents, item: chat::Item| {
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.generation += 1;
        snapshot.items.push(Arc::new(item));
        handle.publish_delta_snapshot_for_test(snapshot);
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.refresh();
        preparation::drain_fixture(runtime);
    };
    publish(
        &mut pane.app,
        said("hidden", chat::Role::Assistant, "", true, 2_000),
    );
    let runtime = pane.app.chat_runtime_mut(target).unwrap();
    assert!(runtime.strip_stands_for_step(&runtime.turns[0]));
    drop(pane.frame(&[], none, Vec::new()));
    assert_eq!(pane.focused(), Some(pane.group_line()));

    publish(
        &mut pane.app,
        said("answer", chat::Role::Assistant, "All green.", false, 9_000),
    );
    let runtime = pane.app.chat_runtime_mut(target).unwrap();
    assert!(runtime.flat_steps(&runtime.turns[0]));
    drop(pane.frame(&[], none, Vec::new()));
    assert_eq!(pane.focused(), Some(pane.row_line("c1")));
}
