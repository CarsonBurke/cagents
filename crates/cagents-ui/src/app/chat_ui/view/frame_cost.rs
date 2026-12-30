//! A chat pane on a headless renderer, driven one frame at a time, and the
//! regression tests that depend on what such a frame builds.
//!
//! The pane runs the stages the runtime runs in sequence: taking the
//! snapshot, building the view, diffing and laying it out, and drawing it.
//! Nothing here reaches a GPU or a compositor: `draw` is the widgets
//! recording what to draw into a headless renderer.
//!
//! The timing workloads built on it are in [`measurements`], compiled only
//! with the `measurements` feature.

use super::super::*;
use super::Place;
use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
use cosmic::iced::{Size, mouse};
use std::time::{Duration, Instant};

#[cfg(feature = "measurements")]
pub(super) mod measurements;
/// Without the feature, a filter for these workloads selects this instead of
/// nothing, so a run that forgot the feature fails rather than passes empty.
#[cfg(not(feature = "measurements"))]
mod measurements {
    #[test]
    #[ignore = "the timing workloads need the cagents-ui `measurements` feature"]
    fn need_the_measurements_feature() {
        panic!("build with `--features measurements` to run these timing workloads");
    }
}

const WINDOW: Size = Size::new(960.0, 1_200.0);

fn answer(turn: usize) -> String {
    let mut text = format!(
        "## Summary of change {turn}\n\nThe parser now keeps its **cursor** across \
         refreshes, so a streamed body costs its new bytes rather than its whole \
         length. See `src/parser.rs` and [the design note](https://example.com/{turn}).\n\n\
         - The cache is keyed by item id.\n- A rewrite is detected by a tail digest.\n\
         - Nothing is copied out of the snapshot.\n\n"
    );
    for block in 0..2 {
        text.push_str("```rust\n");
        for line in 0..24 {
            text.push_str(&format!(
                "    let value_{block}_{line} = cache.get(&key).map(|entry| entry.len() + {line});\n"
            ));
        }
        text.push_str("```\n\n");
    }
    text.push_str(
        "That leaves the view as the remaining per-frame cost, which the next change \
         addresses by retaining finished exchanges.\n",
    );
    text
}

fn item(id: String, role: chat::Role, content: ItemContent) -> chat::Item {
    chat::Item {
        id,
        role,
        content,
        started_at: None,
        at: Some(1_700_000_000_000),
    }
}

fn prose(text: String, thinking: bool, phase: chat::Phase) -> ItemContent {
    ItemContent::Text {
        text,
        thinking,
        phase,
    }
}

/// Sixteen exchanges of eight items: a prompt, reasoning, four commands with
/// output, narration, and an answer with two fenced blocks.
pub(super) fn transcript(turns: usize) -> Vec<chat::Item> {
    let mut items = Vec::new();
    for turn in 0..turns {
        items.push(item(
            format!("{turn}-prompt"),
            chat::Role::User,
            prose(
                format!("Please make change {turn} and run the tests."),
                false,
                chat::Phase::Final,
            ),
        ));
        items.push(item(
            format!("{turn}-thinking"),
            chat::Role::Assistant,
            prose(
                "I should read the parser first, then the cache, and check how the \
                 digest is computed before I change anything. "
                    .repeat(6),
                true,
                chat::Phase::Final,
            ),
        ));
        for step in 0..4 {
            items.push(item(
                format!("{turn}-step-{step}"),
                chat::Role::Assistant,
                ItemContent::Command {
                    label: String::new(),
                    command: format!("cargo test --lib parser::case_{step}"),
                    working_directory: "/project".into(),
                    action: chat::CommandAction::Run,
                    status: chat::ToolStatus::Succeeded,
                    exit_code: Some(0),
                    duration_ms: Some(1_250),
                    output: "test parser::case ... ok\n".repeat(80),
                },
            ));
        }
        items.push(item(
            format!("{turn}-commentary"),
            chat::Role::Assistant,
            prose(
                "The tests pass; writing up the change.".into(),
                false,
                chat::Phase::Commentary,
            ),
        ));
        items.push(item(
            format!("{turn}-answer"),
            chat::Role::Assistant,
            prose(answer(turn), false, chat::Phase::Final),
        ));
    }
    items
}

/// A message joining a working exchange builds a view of that message alone,
/// and of a message whose prepared body changed with it, such as the one it
/// follows when that one is settled. The messages the exchange already shows
/// keep their kept rows, so a long-running turn does not pay for all of them
/// on every message.
#[test]
fn a_turn_gaining_a_message_builds_only_that_message() {
    let working = |message: usize| {
        item(
            format!("working-{message}"),
            chat::Role::Assistant,
            prose(
                format!("Step {message}: checked the **cursor** handling."),
                false,
                chat::Phase::Commentary,
            ),
        )
    };
    let mut items = transcript(2);
    items.push(item(
        "working-prompt".into(),
        chat::Role::User,
        prose("Keep going.".into(), false, chat::Phase::Final),
    ));
    items.extend((0..12).map(working));
    let mut pane = Pane::new(items);
    pane.metadata.busy = true;
    pane.publish();
    pane.prepare_publication();
    pane.frame();
    pane.frame();
    let built = || super::TEXT_VIEWS.with(std::cell::Cell::get);
    let revisions = |pane: &Pane| {
        (0..12 + 8)
            .map(|message| {
                let cached = pane.runtime.cache.get(&format!("working-{message}"));
                cached.map(|cached| cached.revision)
            })
            .collect::<Vec<_>>()
    };
    for message in 12..20 {
        let before = (built(), revisions(&pane));
        pane.items.push(working(message));
        pane.publish();
        pane.prepare_publication();
        pane.frame();
        let prepared = revisions(&pane)
            .iter()
            .zip(&before.1)
            .filter(|(now, then)| now != then)
            .count();
        assert!(prepared <= 2, "message {message} prepared {prepared}");
        assert_eq!(
            built() - before.0,
            prepared,
            "only message {message} and a message prepared again are built"
        );
    }
}

/// Switching between a subagent and its parent with nothing selected
/// catalogs neither transcript, and both restore their rows on a return.
#[test]
fn switching_between_a_subagent_and_its_parent_catalogs_neither() {
    let mut pane = Pane::new(transcript(4));
    pane.metadata.subagents.push(chat::Subagent {
        model: None,
        waiting: false,
        detail: String::new(),
        id: "scout".into(),
        kind: "Explore".into(),
        description: "Scout".into(),
        status: chat::ToolStatus::Succeeded,
        background: true,
        items: transcript(1).into_iter().map(Arc::new).collect(),
    });
    pane.publish();
    pane.settle_geometry();
    pane.frame();
    let built = |pane: &Pane| {
        let document = pane.runtime.selection_document.borrow();
        document
            .built
            .as_ref()
            .is_some_and(|(key, _)| document.presented.as_ref() == Some(key))
    };
    let text_views = || super::TEXT_VIEWS.with(std::cell::Cell::get);
    for (round, selected) in [Some("scout"), None, Some("scout"), None]
        .into_iter()
        .enumerate()
    {
        let views = text_views();
        pane.select(selected.map(str::to_owned));
        let shown = selected.unwrap_or("the parent");
        if round == 0 {
            pane.settle_geometry();
        } else if selected.is_some() {
            assert!(
                pane.runtime
                    .child_cache
                    .values()
                    .all(|cached| !cached.placeholder)
            );
            for item in pane.runtime.active_items().unwrap() {
                assert!(
                    !pane.runtime.preparation.contains(&item.id),
                    "returning to {shown} schedules no preparation for {}",
                    item.id
                );
            }
        }
        pane.frame();
        pane.frame();
        assert!(!built(&pane), "showing {shown} catalogs nothing");
        if round >= 2 {
            assert_eq!(
                text_views(),
                views,
                "showing {shown} again builds no text views"
            );
        }
    }
    let (catalog, _) = pane.runtime.selection_document();
    assert!(
        catalog
            .search_blocks()
            .last()
            .is_some_and(|(_, text)| text.contains("addresses by retaining finished exchanges")),
        "reading it afterwards catalogs the parent's transcript"
    );
}

/// About 0.9 MiB of rich Markdown, as the #7496 native workload answers:
/// sections of a heading, a paragraph, a list, a fenced block and a table.
fn rich_report(sections: usize) -> String {
    let mut body = String::new();
    for n in 1..=sections {
        body.push_str(&format!(
            "## Step {n}: scoring the submission\n\n\
             The scorer reads each **submission** in turn and compares it with `expected/{n}.json`. \
             When a run exceeds its *time limit*, the harness records a timeout and \
             [the log](https://example.com/logs/{n}) keeps the partial output.\n\n\
             - Load the archive and verify its checksum.\n\
             - Run the model with `--budget {n}` and collect its answers.\n\
             - Compare against the reference and record the score.\n\n\
             ```python\ndef score(answers, expected):\n    \
             return sum(a == e for a, e in zip(answers, expected)) / len(expected)\n```\n\n\
             | run | score | seconds |\n| --- | ----- | ------- |\n| {n} | 0.{n} | {n}.5 |\n\n"
        ));
    }
    body
}

fn switching_pane(report: String) -> Pane {
    let items = vec![
        item(
            "prompt".into(),
            chat::Role::User,
            prose(
                "Why did the submission time out?".into(),
                false,
                chat::Phase::Final,
            ),
        ),
        item(
            "answer".into(),
            chat::Role::Assistant,
            prose(report, false, chat::Phase::Final),
        ),
    ];
    let mut pane = Pane::new(items);
    pane.metadata.subagents.push(chat::Subagent {
        model: None,
        waiting: false,
        detail: String::new(),
        id: "scout".into(),
        kind: "Explore".into(),
        description: "Scout".into(),
        status: chat::ToolStatus::Succeeded,
        background: true,
        items: vec![
            item(
                "scout-prompt".into(),
                chat::Role::User,
                prose("Look around.".into(), false, chat::Phase::Final),
            )
            .into(),
            item(
                "scout-answer".into(),
                chat::Role::Assistant,
                prose(answer(1), false, chat::Phase::Final),
            )
            .into(),
        ],
    });
    pane.publish();
    pane.settle_geometry();
    pane.frame();
    pane
}

/// The cold press is the actual widget event after restoring the parent.
/// Count materializations on this thread instead of imposing a wall clock
/// deadline that would depend on the renderer and other build-host work.
#[test]
fn first_press_after_returning_to_a_long_answer_only_reads_mounted_text() {
    let mut pane = switching_pane(rich_report(1_499));
    pane.select(Some("scout".into()));
    pane.frame();
    pane.select(None);
    pane.frame();
    assert!(pane.runtime.ready_selection_catalog().is_none());

    let before = markdown::materialized_bytes();
    let (_, messages) = pane.press_transcript();
    assert!(messages.iter().any(|message| matches!(
        message,
        Message::ChatUi(Action::SelectionRequested(_, None))
    )));
    let bookmark = *pane.runtime.selection_bookmark().borrow();
    let anchor = bookmark
        .anchor
        .expect("text hit immediately on the cold press");
    assert!(
        markdown::materialized_bytes() - before < 4096,
        "press must not materialize offscreen paragraphs"
    );
    assert!(pane.runtime.ready_selection_catalog().is_none());

    let ready = await_selection_catalog(pane.runtime.start_selection_catalog());
    assert!(
        markdown::materialized_bytes() - before < 4096,
        "worker materialization was off this thread"
    );
    drop(pane.runtime.accept_selection_catalog(ready));
    let catalog = pane
        .runtime
        .ready_selection_catalog()
        .expect("current catalog installed");
    assert!(
        catalog.fingerprint(anchor).is_some(),
        "mounted hit kept its logical identity and UTF-8 offset"
    );
    let (first, last) = catalog.endpoints().unwrap();
    let copied = catalog.copy(first, last).unwrap();
    assert!(copied.contains("Step 1: scoring the submission"));
    assert!(copied.contains("Step 1499: scoring the submission"));
    assert_eq!(copied.matches("scoring the submission").count(), 1_499);
}

fn await_selection_catalog(task: Task<Message>) -> selection::Prepared {
    use iced::futures::StreamExt;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    executor.block_on(async {
        let mut stream = iced::runtime::task::into_stream(task).unwrap();
        while let Some(effect) = stream.next().await {
            if let iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(
                Action::SelectionPrepared(_, ready),
            ))) = effect
            {
                return ready;
            }
        }
        panic!("catalog worker did not produce its result");
    })
}

#[test]
fn selection_catalog_replies_cannot_install_for_a_rewrite_or_a_retarget() {
    let mut pane = Pane::new(transcript(1));
    pane.frame();
    let original = await_selection_catalog(pane.runtime.start_selection_catalog());
    pane.tail().push_str("\n\nA new version of the answer.");
    pane.publish();
    pane.prepare_publication();
    pane.frame();
    drop(pane.runtime.accept_selection_catalog(original));
    assert!(pane.runtime.ready_selection_catalog().is_none());

    let rewritten = await_selection_catalog(pane.runtime.start_selection_catalog());
    pane.runtime.retarget(Target {
        card: CardId::new(),
        generation: 0,
    });
    let current = await_selection_catalog(pane.runtime.start_selection_catalog());
    assert!(pane.runtime.accept_selection_catalog(rewritten).is_none());
    drop(pane.runtime.accept_selection_catalog(current));
    let catalog = pane.runtime.ready_selection_catalog().unwrap();
    assert!(
        catalog
            .search_blocks()
            .last()
            .unwrap()
            .1
            .contains("A new version of the answer.")
    );
}

/// Runs `task` as the shell does, and gives what it puts on the clipboard.
fn copied_selection(pane: &Pane, task: Task<Message>) -> Option<String> {
    use iced::futures::StreamExt;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    executor.block_on(async {
        let mut tasks = vec![task];
        while let Some(task) = tasks.pop() {
            let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                continue;
            };
            while let Some(effect) = stream.next().await {
                match effect {
                    iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(
                        Action::SelectionPrepared(_, ready),
                    ))) => tasks.extend(pane.runtime.accept_selection_catalog(ready)),
                    effect => {
                        if let Some(text) = super::super::tests::clipboard_text(effect) {
                            return Some(text);
                        }
                    }
                }
            }
        }
        None
    })
}

/// The answer's one paragraph is selected, and Ctrl+C is overtaken by what
/// arrives in the same pass of the event loop.
#[test]
fn a_copy_overtaken_by_a_chunk_copies_only_the_text_it_was_made_for() {
    let _context = text_copy::isolated_context();
    let selected = || {
        let pane = switching_pane("The words that were selected.".into());
        let (catalog, bookmark) = pane.runtime.selection_document();
        let (anchor, end) = catalog.endpoints().unwrap();
        *bookmark.borrow_mut() = selection::Bookmark {
            anchor: Some(anchor),
            end: Some(end),
            anchor_prefix: catalog.fingerprint(anchor),
            end_prefix: catalog.fingerprint(end),
            document: Some(pane.runtime.find_navigation.document_epoch()),
            pending: None,
        };
        let expected = catalog.copy(anchor, end).unwrap();
        assert!(expected.ends_with("The words that were selected."));
        (pane, expected)
    };
    let request = |pane: &Pane| {
        selection::CopyRequest::of(
            *pane.runtime.selection_bookmark().borrow(),
            None,
            pane.runtime.find_navigation.document_epoch(),
            selection::Purpose::Copy,
        )
        .expect("something is selected")
    };

    let (mut pane, expected) = selected();
    let copy = request(&pane);
    pane.tail().push_str("\n\nAnd more of the answer.");
    pane.publish();
    pane.prepare_publication();
    let task = pane.runtime.request_selection_copy(copy);
    assert_eq!(copied_selection(&pane, task), Some(expected));

    let (mut pane, _) = selected();
    let copy = request(&pane);
    *pane.tail() = "Other words, which stand there instead.".into();
    pane.publish();
    pane.prepare_publication();
    let task = pane.runtime.request_selection_copy(copy);
    assert_eq!(copied_selection(&pane, task), None);

    // Another transcript is shown by then: neither what was selected here nor
    // all of that one, or what was last selected in it, is meant.
    for pending in [None, Some(selection::PendingSelection::All)] {
        let (mut pane, _) = selected();
        pane.runtime.selection_bookmark().borrow_mut().pending = pending;
        let copy = request(&pane);
        pane.select(Some("scout".into()));
        pane.settle_geometry();
        let (catalog, bookmark) = pane.runtime.selection_document();
        let (anchor, end) = catalog.endpoints().unwrap();
        *bookmark.borrow_mut() = selection::Bookmark {
            anchor: Some(anchor),
            end: Some(end),
            ..selection::Bookmark::default()
        };
        let task = pane.runtime.request_selection_copy(copy);
        assert_eq!(copied_selection(&pane, task), None);
    }
}

/// Messages shaped as agents write them: prose under a heading, code, a list
/// and a table.
fn streamed_reply(index: usize) -> String {
    let words = |count: usize| {
        [
            "daemon", "window", "frame", "report", "chart", "budget", "reader",
        ]
        .iter()
        .cycle()
        .skip(index)
        .take(count)
        .copied()
        .collect::<Vec<_>>()
        .join(" ")
    };
    let rows = |row: &dyn Fn(usize) -> String| (0..10).map(row).collect::<Vec<_>>().join("\n");
    match index % 4 {
        0 => format!("## Step {index}\n\n{0}\n\n{0}\n\n{0}", words(60)),
        1 => format!(
            "{}\n\n```rust\nfn step() {{\n{1}\n{1}\n}}\n```\n",
            words(25),
            rows(&|line| format!("    let part_{line} = value.checked_add({line})?;"))
        ),
        2 => format!(
            "{}\n\n{}",
            words(20),
            rows(&|_| format!("- **{}** `{}`: {}", words(1), words(1), words(14)))
        ),
        _ => format!(
            "{}\n\n| Name | State | Note |\n| --- | --- | --- |\n{}",
            words(20),
            rows(&|line| format!("| {} | {line} | {} |", words(1), words(6)))
        ),
    }
}

/// A chat beside another, under its pane's header, as wide as a third of a
/// window: its code and tables scroll sideways.
fn side_by_side(items: Vec<chat::Item>) -> Pane {
    let mut pane = Pane::new(items);
    pane.origin = iced::Vector::new(530.0, 90.0);
    pane.window = Size::new(530.0 + 440.0, 90.0 + 860.0);
    pane.metadata.busy = true;
    pane
}

fn commentary(id: String, text: String) -> chat::Item {
    item(
        id,
        chat::Role::Assistant,
        prose(text, false, chat::Phase::Commentary),
    )
}

/// The layout that comes with a frame's view is the frame's only one: nothing
/// in a chat asks for another when the shell then hands it the redraw event.
/// A window laid out twice a frame costs every pane in it twice (#8946).
#[test]
fn a_streaming_chat_lays_each_frame_out_once() {
    let mut relayouts = Vec::new();
    for reading_back in [0.0, 700.0, 1_900.0] {
        let mut items = vec![item(
            "prompt".into(),
            chat::Role::User,
            prose("Work through it.".into(), false, chat::Phase::Final),
        )];
        items.extend(
            (0..30).map(|index| commentary(format!("history-{index}"), streamed_reply(index))),
        );
        let mut pane = side_by_side(items);
        pane.publish();
        pane.settle_geometry();
        pane.frame();
        if reading_back > 0.0 {
            pane.wheel(reading_back);
        }
        let mut present = |pane: &mut Pane, what: &str| {
            for source in pane.presented_publication() {
                relayouts.push(format!("{reading_back} px back, {what}: {source}"));
            }
        };
        for index in 0..8 {
            pane.items
                .push(commentary(format!("streamed-{index}"), String::new()));
            let reply: Vec<char> = streamed_reply(index).chars().collect();
            for (chunk, text) in reply.chunks(40).enumerate() {
                pane.tail().extend(text);
                present(&mut pane, &format!("reply {index} chunk {chunk}"));
            }
            let output = "a line of the output\n".repeat([3, 30, 400][index % 3]);
            for (step, status, output) in [
                ("started", chat::ToolStatus::Running, ""),
                ("printing", chat::ToolStatus::Running, output.as_str()),
                ("finished", chat::ToolStatus::Succeeded, output.as_str()),
            ] {
                if step != "started" {
                    pane.items.pop();
                }
                let finished = status == chat::ToolStatus::Succeeded;
                pane.items.push(item(
                    format!("command-{index}"),
                    chat::Role::Assistant,
                    ItemContent::Command {
                        label: String::new(),
                        command: "rg -n frame src".into(),
                        working_directory: "/project".into(),
                        action: chat::CommandAction::Run,
                        status,
                        exit_code: finished.then_some(0),
                        duration_ms: finished.then_some(1_250),
                        output: output.to_owned(),
                    },
                ));
                present(&mut pane, &format!("command {index} {step}"));
            }
        }
    }
    assert!(
        relayouts.is_empty(),
        "{} frames were laid out again:\n{}",
        relayouts.len(),
        relayouts.join("\n")
    );
}

/// A streamed chunk changes the selection document, so Find's document epoch
/// moves with the frame that shows it, but nothing catalogs the transcript
/// until something reads the catalog: a selection, a press, Copy or Find.
#[test]
fn a_streamed_chunk_catalogs_the_transcript_only_when_read() {
    let mut pane = Pane::new(transcript(4));
    pane.metadata.busy = true;
    pane.publish();
    pane.prepare_publication();
    pane.frame();
    let built = |pane: &Pane| {
        let document = pane.runtime.selection_document.borrow();
        document
            .built
            .as_ref()
            .is_some_and(|(key, _)| document.presented.as_ref() == Some(key))
    };
    assert!(!built(&pane), "showing a transcript catalogs nothing");
    let (first, _) = pane.runtime.selection_document();
    assert!(built(&pane));
    pane.frame();
    assert!(
        Arc::ptr_eq(&first, &pane.runtime.selection_document().0),
        "an unchanged frame keeps the catalog"
    );
    for chunk in 0..3 {
        let epoch = pane.runtime.find_navigation.document_epoch();
        pane.tail().push_str(&format!(" streamed chunk {chunk}"));
        pane.publish();
        pane.prepare_publication();
        pane.frame();
        assert!(
            pane.runtime.find_navigation.document_epoch() != epoch,
            "the frame showing chunk {chunk} changes the document"
        );
        assert!(!built(&pane), "chunk {chunk} is not catalogued unread");
        let epoch = pane.runtime.find_navigation.document_epoch();
        pane.frame();
        assert!(
            pane.runtime.find_navigation.document_epoch() == epoch,
            "a frame that shows nothing new leaves the document alone"
        );
    }
    let (catalog, _) = pane.runtime.selection_document();
    assert!(built(&pane));
    assert!(
        catalog
            .search_blocks()
            .last()
            .is_some_and(|(_, text)| text.ends_with("streamed chunk 2")),
        "reading it catalogs the newest text"
    );
}

/// The worker that prepares a streamed answer binds its text's logical
/// ranges as the answer's renderer reads them. Binding walks every block of
/// the answer, which the first frame of each publication otherwise did on
/// the interface thread (#7231).
#[test]
fn a_prepared_answer_is_bound_before_the_frame_that_shows_it() {
    let mut pane = Pane::new(transcript(1));
    pane.metadata.busy = true;
    for chunk in 0..3 {
        pane.tail()
            .push_str(&format!("\n\n- streamed point {chunk}\n- and another\n"));
        pane.publish();
        pane.runtime.refresh();
        preparation::drain_fixture(&mut pane.runtime);
        let id = pane.items.last().unwrap().id.clone();
        let bindings = |pane: &Pane| {
            let cached = pane.runtime.presentation_cache().get(&id).unwrap();
            assert!(
                matches!(cached.item.as_deref(), Some(item) if item.content == pane.items.last().unwrap().content),
                "chunk {chunk} is installed"
            );
            cached.document.as_ref().unwrap().bindings()
        };
        assert_eq!(bindings(&pane), 1, "the worker bound chunk {chunk}");
        pane.frame();
        assert_eq!(
            bindings(&pane),
            1,
            "showing chunk {chunk} bound nothing more"
        );
    }
}

#[test]
fn conversation_status_is_reused_across_frames_and_text_only_publications() {
    let mut pane = Pane::new(transcript(16));
    pane.metadata.busy = true;
    pane.metadata.subagents = (0..32)
        .map(|index| {
            let mut child = super::tests::native_child_fixture();
            child.id = format!("delegated-{index}");
            child
        })
        .collect();
    pane.publish();
    pane.prepare_publication();
    pane.frame();
    let runtime = &pane.runtime;
    assert_eq!(
        runtime.conversation_status(false).1,
        "Responding · 32 subagents working"
    );
    assert_eq!(runtime.own_conversation_status().1, "Responding");
    assert_eq!(
        runtime.parent_tab_state(),
        Some((Icon::AgentWorking, "Responding".to_owned()))
    );
    let builds = runtime.status.borrow().builds;
    assert!(builds > 0);
    for chunk in 0..3 {
        pane.frame();
        pane.tail().push_str(&format!(" streamed chunk {chunk}"));
        pane.publish();
        pane.prepare_publication();
        pane.frame();
        assert_eq!(pane.runtime.own_conversation_status().1, "Responding");
        assert_eq!(pane.runtime.status.borrow().builds, builds);
    }

    // Release the producer's ownership to exercise a unique Arc::make_mut.
    pane.runtime.snapshot = Arc::new((*pane.runtime.snapshot).clone());
    assert_eq!(pane.runtime.status.borrow().builds, builds);
    assert_eq!(
        pane.runtime.conversation_status(false).1,
        "Responding · 32 subagents working"
    );
    assert_eq!(Arc::strong_count(&pane.runtime.snapshot), 1);
    Arc::make_mut(&mut pane.runtime.snapshot).subagents[0].waiting = true;
    assert_eq!(
        pane.runtime.conversation_status(false).1,
        "Responding · 31 subagents working · 1 waiting"
    );
    assert_eq!(pane.runtime.status.borrow().builds, builds + 1);
    assert_eq!(pane.runtime.conversation_status(true).1, "Switching chat");
    assert_eq!(pane.runtime.own_conversation_status().1, "Responding");

    pane.runtime.error = Some(format!(
        "{} systemd-oomd ended it.",
        chat::failure::PROVIDER_OUT_OF_MEMORY
    ));
    assert_eq!(
        pane.runtime.own_conversation_status().1,
        "Stopped: out of memory"
    );
    let prefix = chat::failure::PROVIDER_OUT_OF_MEMORY;
    pane.runtime.error = Some(format!("{prefix} {}", "ë".repeat(40_000)));
    assert_eq!(
        pane.runtime.own_conversation_status().1,
        "Stopped: out of memory"
    );
    let builds = pane.runtime.status.borrow().builds;
    // Changing the body beyond the part that classifies the failure cannot
    // invalidate a status or require keeping the whole diagnostic.
    pane.runtime.error.as_mut().unwrap().push('x');
    assert_eq!(
        pane.runtime.own_conversation_status().1,
        "Stopped: out of memory"
    );
    assert_eq!(pane.runtime.status.borrow().builds, builds);
    pane.runtime.disconnected = true;
    assert_eq!(pane.runtime.own_conversation_status().1, "Disconnected");
}

#[test]
fn publication_prunes_question_anchors_after_their_items_leave_the_window() {
    let mut pane = Pane::new(transcript(2));
    let evicted = pane.items[0].id.clone();
    let retained = pane.items[8].id.clone();
    pane.runtime.asked_after.extend([evicted, retained.clone()]);

    pane.items.drain(..8);
    pane.publish();
    pane.prepare_publication();

    assert_eq!(pane.runtime.asked_after, HashSet::from([retained]));
}

/// A live runtime showing `items`, and the handle that publishes to it.
pub(super) fn live_runtime(items: &[chat::Item]) -> (Runtime, Arc<ClientHandle>) {
    live_runtime_of(Provider::Claude, items)
}

/// As [`live_runtime`], for a conversation with `provider`.
pub(super) fn live_runtime_of(
    provider: Provider,
    items: &[chat::Item],
) -> (Runtime, Arc<ClientHandle>) {
    let (mut runtime, handle) = cold_runtime_of(provider, items);
    // This helper supplies ready rendered content to focused widget tests.
    // Native/cold preparation timing must drive the actual async subscription.
    preparation::drain_fixture(&mut runtime);
    (runtime, handle)
}

/// A live runtime that has just opened `items`, nothing prepared yet.
#[cfg(feature = "measurements")]
fn cold_runtime(items: &[chat::Item]) -> (Runtime, Arc<ClientHandle>) {
    cold_runtime_of(Provider::Claude, items)
}

/// A live runtime with `provider` that has just opened `items`, nothing
/// prepared yet.
fn cold_runtime_of(provider: Provider, items: &[chat::Item]) -> (Runtime, Arc<ClientHandle>) {
    let account = Account::system(provider);
    let session = fresh_chat_session(
        provider,
        TerminalId::new(),
        "/project".into(),
        &account,
        false,
    )
    .expect("a session");
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    runtime_on(target, session, items, false, true)
}

/// A live runtime for `session` that has just opened `items`, nothing prepared
/// yet.
pub(super) fn runtime_on(
    target: Target,
    session: chat::Session,
    items: &[chat::Item],
    busy: bool,
    visible: bool,
) -> (Runtime, Arc<ClientHandle>) {
    let base = Snapshot {
        ready: true,
        busy,
        items: items.iter().cloned().map(Arc::new).collect(),
        ..Snapshot::default()
    };
    let handle = Arc::new(ClientHandle::fixture(session.clone(), base));
    let runtime = Runtime::new(
        target,
        session,
        Connection::Live(handle.clone()),
        visible,
        crate::settings::SyntaxTheme::default(),
    );
    (runtime, handle)
}

/// The pane's view of `runtime`, at `origin` in its window.
fn shown<'a>(
    runtime: &'a Runtime,
    shortcuts: &'a crate::settings::KeyboardShortcuts,
    origin: iced::Vector,
) -> Element<'a, Message> {
    let pane = runtime.view(
        None,
        false,
        true,
        shortcuts,
        720.0,
        0.0,
        Place::default(),
        true,
        None,
        Vec::new(),
        true,
    );
    widget::container(pane)
        .padding(iced::Padding::ZERO.left(origin.x).top(origin.y))
        .into()
}

/// Finishes the text layouts the shown rows asked a worker for, and returns
/// the items they belong to.
fn completed_flows(runtime: &Runtime) -> Vec<String> {
    let mut changed = Vec::new();
    for (id, cached) in runtime.presentation_cache() {
        let mut completed = cached.flow_cache.complete_fixture();
        for tool in cached
            .tool_input
            .iter()
            .chain(cached.tool_output.iter())
            .chain(cached.patches.iter())
        {
            completed |= tool.flow_cache.complete_fixture();
        }
        if completed {
            changed.push(id.clone());
        }
    }
    changed
}

/// Marks what owns a completed text layout, as `FlowReady` does.
fn mark_flows_ready(runtime: &mut Runtime, items: Vec<String>) {
    for id in items {
        let cached = runtime.presentation_cache_mut().get_mut(&id).unwrap();
        cached.revision = CachedItem::next_revision();
        cached.flow_revision = cached.revision;
    }
}

/// A chat pane on a headless renderer, driven one frame at a time.
pub(super) struct Pane {
    pub(super) runtime: Runtime,
    handle: Arc<ClientHandle>,
    pub(super) items: Vec<chat::Item>,
    /// Everything a published snapshot carries besides its items.
    pub(super) metadata: Snapshot,
    generation: u64,
    renderer: cosmic::Renderer,
    cache: Cache,
    theme: cosmic::Theme,
    shortcuts: crate::settings::KeyboardShortcuts,
    /// Where the pane is in its window, and the window's size.
    origin: iced::Vector,
    window: Size,
    /// Input the next frame hands its interface after laying it out.
    pending_events: Vec<cosmic::iced::Event>,
}

impl Pane {
    pub(super) fn new(items: Vec<chat::Item>) -> Self {
        let (runtime, handle) = live_runtime(&items);
        Self::showing(runtime, handle, items)
    }

    fn showing(runtime: Runtime, handle: Arc<ClientHandle>, items: Vec<chat::Item>) -> Self {
        Self {
            runtime,
            handle,
            items,
            metadata: Snapshot {
                ready: true,
                ..Snapshot::default()
            },
            generation: 0,
            renderer: crate::app::tests::headless_renderer(),
            cache: Cache::new(),
            theme: cosmic::Theme::dark(),
            shortcuts: crate::settings::KeyboardShortcuts::default(),
            origin: iced::Vector::ZERO,
            window: WINDOW,
            pending_events: Vec::new(),
        }
    }

    /// Explicitly prepare geometry outside the steady-frame timing. A
    /// Loading placeholder is never accepted as the giant-body workload.
    pub(super) fn settle_geometry(&mut self) -> usize {
        use iced::advanced::widget::Operation;
        #[derive(Default)]
        struct Probe {
            pending: usize,
            ready_bytes: usize,
            plain_bytes: usize,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn custom(
                &mut self,
                _: Option<&widget::Id>,
                _: iced::Rectangle,
                state: &mut dyn std::any::Any,
            ) {
                if let Some(state) = state.downcast_ref::<selectable_prose::State>() {
                    self.plain_bytes += state.plain.len();
                    match state.flow_readiness() {
                        Some(false) => self.pending += 1,
                        Some(true) => self.ready_bytes += state.plain.len(),
                        None => {}
                    }
                }
            }
        }
        self.runtime.refresh();
        preparation::drain_fixture(&mut self.runtime);
        for _ in 0..16 {
            let element = shown(&self.runtime, &self.shortcuts, self.origin);
            let mut ui = UserInterface::build(
                element,
                self.window,
                std::mem::replace(&mut self.cache, Cache::new()),
                &mut self.renderer,
            );
            let changed = completed_flows(&self.runtime);
            let mut probe = Probe::default();
            ui.operate(&self.renderer, &mut probe);
            self.cache = ui.into_cache();
            if changed.is_empty() {
                assert_eq!(
                    probe.pending, 0,
                    "steady benchmark must not measure Loading placeholders"
                );
                assert!(
                    probe.plain_bytes > 0,
                    "steady benchmark must expose actual transcript text"
                );
                return probe.ready_bytes;
            }
            mark_flows_ready(&mut self.runtime, changed);
        }
        panic!("visible geometry preparation did not quiesce");
    }

    /// Chooses a subagent's tab, or the conversation's own with `None`.
    fn select(&mut self, selected: Option<String>) {
        self.runtime.select_subagent(selected);
    }

    /// The text of the newest item, which is the one a workload streams into.
    fn tail(&mut self) -> &mut String {
        match &mut self.items.last_mut().expect("an item").content {
            ItemContent::Text { text, .. } => text,
            _ => unreachable!("the streamed item is prose"),
        }
    }

    /// Publishes the items as a provider frame would, without taking it.
    pub(super) fn publish(&mut self) {
        self.generation += 1;
        let mut snapshot = Snapshot {
            generation: self.generation,
            items: self.items.iter().cloned().map(Arc::new).collect(),
            ..self.metadata.clone()
        };
        if let Some(child) = snapshot
            .subagents
            .iter_mut()
            .find(|child| child.id == "streaming-child")
        {
            child.items = vec![snapshot.items.pop().expect("streamed child item")];
        }
        use chat::presentation::{ChildUpdate, ItemChange, Presentation};
        let previous = self.handle.snapshot();
        let changes = |old: &[Arc<chat::Item>], next: &[Arc<chat::Item>]| {
            let previous: HashMap<_, _> = old
                .iter()
                .map(|item| (item.id.as_str(), item.as_ref()))
                .collect();
            next.iter()
                .filter_map(|item| {
                    let old = previous.get(item.id.as_str()).copied();
                    (old != Some(item.as_ref())).then(|| ItemChange::between(old, item))
                })
                .collect()
        };
        let order = snapshot.items.iter().map(|item| item.id.clone()).collect();
        let parent_changes = changes(&previous.items, &snapshot.items);
        snapshot.items.clear();
        let children = snapshot
            .subagents
            .iter_mut()
            .map(|child| {
                let old = previous
                    .subagents
                    .iter()
                    .find(|old| old.id == child.id)
                    .map_or(&[][..], |old| old.items.as_slice());
                let update = ChildUpdate {
                    id: child.id.clone(),
                    order: child.items.iter().map(|item| item.id.clone()).collect(),
                    changes: changes(old, &child.items),
                };
                child.items.clear();
                update
            })
            .collect();
        self.handle.publish_presentation_for_test(Presentation {
            base_generation: previous.generation,
            file_changes_unchanged: false,
            metadata: snapshot,
            order,
            changes: parent_changes,
            children,
        });
    }

    /// One frame: the refresh, the view, its diff and layout, and its draw.
    pub(super) fn frame(&mut self) -> [Duration; 4] {
        self.frame_with_pointer(false).0
    }

    /// One frame as the shell presents it: laid out with its view, then handed
    /// the redraw event, again for as long as that lays it out once more, up to
    /// the shell's three times. Returns what laid it out again.
    fn presented_frame(&mut self) -> Vec<String> {
        self.runtime.refresh();
        let mut ui = UserInterface::build(
            shown(&self.runtime, &self.shortcuts, self.origin),
            self.window,
            std::mem::replace(&mut self.cache, Cache::new()),
            &mut self.renderer,
        );
        let mut relayouts = Vec::new();
        for _ in 0..3 {
            let (state, _) = ui.update(
                &[iced::Event::Window(iced::window::Event::RedrawRequested(
                    Instant::now(),
                ))],
                mouse::Cursor::Unavailable,
                &mut self.renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Vec::new(),
            );
            match state.layout_invalidation() {
                Some(source) => relayouts.push(source.to_string()),
                None => break,
            }
        }
        ui.draw(
            &mut self.renderer,
            &self.theme,
            &cosmic::iced::advanced::renderer::Style::default(),
            mouse::Cursor::Unavailable,
        );
        self.cache = ui.into_cache();
        relayouts
    }

    /// Presents a publication's frames in the order a window shows them: with
    /// the text its workers have not prepared yet, once they have, and with
    /// each text layout they finish. Returns what laid any out again.
    fn presented_publication(&mut self) -> Vec<String> {
        self.publish();
        let mut relayouts = self.presented_frame();
        preparation::drain_fixture(&mut self.runtime);
        relayouts.extend(self.presented_frame());
        for _ in 0..16 {
            let ready = completed_flows(&self.runtime);
            if ready.is_empty() {
                return relayouts;
            }
            mark_flows_ready(&mut self.runtime, ready);
            relayouts.extend(self.presented_frame());
        }
        panic!("the text layouts did not settle");
    }

    /// Turns the wheel over the transcript, toward its start when `pixels`
    /// is positive, and shows where that leaves the reader.
    pub(super) fn wheel(&mut self, pixels: f32) {
        self.pending_events
            .push(iced::Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Pixels { x: 0.0, y: pixels },
            }));
        self.frame_with_pointer(true);
        self.settle_geometry();
        self.frame();
    }

    fn press_transcript(&mut self) -> (Duration, Vec<Message>) {
        self.pending_events
            .push(iced::Event::Mouse(mouse::Event::ButtonPressed(
                mouse::Button::Left,
            )));
        let mut messages = Vec::new();
        let (_, phases) = self.frame_with_events(false, Some(&mut messages));
        (phases[0], messages)
    }

    /// One frame, after a pointer move when `pointer_event`, and the pointer,
    /// paint and disposal phases of the event the last of its stages times.
    fn frame_with_pointer(&mut self, pointer_event: bool) -> ([Duration; 4], [Duration; 3]) {
        self.frame_with_events(pointer_event, None)
    }

    fn frame_with_events(
        &mut self,
        pointer_event: bool,
        press_messages: Option<&mut Vec<Message>>,
    ) -> ([Duration; 4], [Duration; 3]) {
        let clock = Instant::now();
        self.runtime.refresh();
        let refreshed = clock.elapsed();
        let clock = Instant::now();
        let element = shown(&self.runtime, &self.shortcuts, self.origin);
        let viewed = clock.elapsed();
        let clock = Instant::now();
        let mut ui = UserInterface::build(
            element,
            self.window,
            std::mem::replace(&mut self.cache, Cache::new()),
            &mut self.renderer,
        );
        let laid_out = clock.elapsed();
        let point = press_messages
            .as_ref()
            .map_or(iced::Point::new(400.0, 400.0), |_| {
                selection::mounted_text_point(&mut ui, &self.renderer)
                    .expect("a visible answer paragraph")
            });
        let clock = Instant::now();
        let mut events = std::mem::take(&mut self.pending_events);
        if pointer_event {
            events.insert(
                0,
                cosmic::iced::Event::Mouse(mouse::Event::CursorMoved {
                    position: cosmic::iced::Point::new(400.0, 400.0),
                }),
            );
        }
        if !events.is_empty() {
            let mut ignored = Vec::new();
            ui.update(
                &events,
                mouse::Cursor::Available(point),
                &mut self.renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                press_messages.unwrap_or(&mut ignored),
            );
        }
        let pointer = clock.elapsed();
        let paint_clock = Instant::now();
        ui.draw(
            &mut self.renderer,
            &self.theme,
            &cosmic::iced::advanced::renderer::Style::default(),
            mouse::Cursor::Unavailable,
        );
        let painted = paint_clock.elapsed();
        let disposal_clock = Instant::now();
        self.cache = ui.into_cache();
        let event_phases = [pointer, painted, disposal_clock.elapsed()];
        // The rebuilt view and retired payload owners are part of the event.
        let drawn = clock.elapsed();
        ([refreshed, viewed, laid_out, drawn], event_phases)
    }

    /// Complete the same owned preparation engine before a sampled new body.
    /// This synchronous fixture wall phase includes install and geometry settling;
    /// it is reported separately and is not native worker scheduling latency.
    fn prepare_publication(&mut self) -> Duration {
        let start = Instant::now();
        self.settle_geometry();
        let expected = self.items.last().expect("streamed item");
        let cached = self
            .runtime
            .presentation_cache()
            .get(&expected.id)
            .expect("active streamed cache");
        // `preparing` also keeps a running source's canonical parser alive;
        // it remains true after installing the exact current growing version.
        assert!(
            !cached.placeholder,
            "new publication must have rendered content"
        );
        assert_eq!(
            cached.item.as_deref(),
            Some(expected),
            "cannot time a stale rendered prefix as the new body"
        );
        start.elapsed()
    }
}

/// Sparse child metadata must refresh a kept launch card even when neither
/// its tool content nor the child's running status changed.
#[test]
fn retained_coordination_cards_refresh_child_model_and_waiting_metadata() {
    use iced::advanced::{
        Layout, layout,
        widget::{Operation, Tree},
    };
    #[derive(Default)]
    struct ReadLabels(Vec<String>);
    impl Operation for ReadLabels {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(
            &mut self,
            _: Option<&iced::advanced::widget::Id>,
            bounds: iced::Rectangle,
            text: &str,
        ) {
            if bounds.width > 0.0 && bounds.height > 0.0 {
                self.0.push(text.to_owned());
            }
        }
    }
    let items = vec![
        item(
            "first-prompt".into(),
            chat::Role::User,
            prose("Inspect parser".into(), false, chat::Phase::Final),
        ),
        item(
            "native-child".into(),
            chat::Role::Assistant,
            ItemContent::Tool {
                name: "Agent".into(),
                input: serde_json::json!({"prompt":"Inspect parser", "run_in_background":true})
                    .to_string(),
                output: String::new(),
                status: chat::ToolStatus::Running,
            },
        ),
        item(
            "first-answer".into(),
            chat::Role::Assistant,
            prose("The agent is checking.".into(), false, chat::Phase::Final),
        ),
        item(
            "second-prompt".into(),
            chat::Role::User,
            prose("Another question".into(), false, chat::Phase::Final),
        ),
        item(
            "second-answer".into(),
            chat::Role::Assistant,
            prose("Another answer".into(), false, chat::Phase::Final),
        ),
        // The last answer is drawn by whether the agent may still go on from
        // it, so what is compared below is not the last.
        item(
            "third-prompt".into(),
            chat::Role::User,
            prose("One more".into(), false, chat::Phase::Final),
        ),
    ];
    let (mut runtime, _handle) = live_runtime(&items);
    Arc::make_mut(&mut runtime.snapshot)
        .subagents
        .push(chat::Subagent {
            id: "native-child".into(),
            kind: "Scout".into(),
            description: "Inspect parser".into(),
            status: chat::ToolStatus::Running,
            model: None,
            waiting: false,
            detail: String::new(),
            background: true,
            items: Vec::new(),
        });
    assert_eq!(runtime.turns.len(), 3);
    let dark = cosmic::theme::is_dark();
    let settings =
        crate::design::markdown_settings(&cosmic::theme::active(), crate::design::TEXT_TRANSCRIPT);
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(
        runtime
            .turn_view(&runtime.turns[0], settings, dark)
            .as_widget(),
    );
    let labels = |runtime: &Runtime, tree: &mut Tree| {
        let mut element = runtime.turn_view(&runtime.turns[0], settings, dark);
        tree.diff(element.as_widget_mut());
        let node = element.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(640.0, 2400.0)),
        );
        let mut labels = ReadLabels::default();
        element
            .as_widget_mut()
            .operate(tree, Layout::new(&node), &renderer, &mut labels);
        labels.0
    };
    let initial = labels(&runtime, &mut tree);
    // One row: what is being done by whom, and how it stands. Its tool call and
    // the agent's transcript are reached from the row, not a footer.
    assert!(
        initial
            .iter()
            .any(|label| label.starts_with("Running Scout")),
        "{initial:?}"
    );
    assert!(
        !initial
            .iter()
            .any(|label| label == "Transcript" || label.ends_with("tool call")),
        "{initial:?}"
    );
    // An unreported model is not printed at all.
    assert!(
        !initial.iter().any(|label| label.contains("not reported")),
        "{initial:?}"
    );
    // How it stands is marked beside its time, not said in words.
    assert!(
        !initial
            .iter()
            .any(|label| label == "Working" || label == "Starting"),
        "{initial:?}"
    );
    let unrelated = runtime.turn_fingerprint(&runtime.turns[1], dark);
    // A model reported later reaches the row's tooltip, so the retained
    // exchange is drawn again.
    let before = runtime.turn_fingerprint(&runtime.turns[0], dark);
    Arc::make_mut(&mut runtime.snapshot).subagents[0].model = Some("gpt-child-reported".into());
    assert_ne!(runtime.turn_fingerprint(&runtime.turns[0], dark), before);
    assert_eq!(runtime.turn_fingerprint(&runtime.turns[1], dark), unrelated);
    // Each change of state changes the row's mark, so the retained
    // exchange is drawn again, and the other is not.
    let working = runtime.turn_fingerprint(&runtime.turns[0], dark);
    Arc::make_mut(&mut runtime.snapshot).subagents[0].waiting = true;
    let waiting = runtime.turn_fingerprint(&runtime.turns[0], dark);
    assert_ne!(waiting, working);
    assert_eq!(runtime.turn_fingerprint(&runtime.turns[1], dark), unrelated);
    Arc::make_mut(&mut runtime.snapshot).subagents[0].status = chat::ToolStatus::Stopped;
    assert_ne!(runtime.turn_fingerprint(&runtime.turns[0], dark), waiting);
    let stopped = labels(&runtime, &mut tree);
    // Once the agent is done, the row says what the step did.
    assert!(
        stopped
            .iter()
            .any(|label| label.starts_with("Started Scout")),
        "{stopped:?}"
    );
    assert!(
        !stopped
            .iter()
            .any(|label| ["Starting", "Working", "Waiting", "Stopped"].contains(&label.as_str())),
        "{stopped:?}"
    );
    // Why it failed reaches the row's tooltip, also when it comes later.
    Arc::make_mut(&mut runtime.snapshot).subagents[0].status = chat::ToolStatus::Failed;
    let failed = runtime.turn_fingerprint(&runtime.turns[0], dark);
    Arc::make_mut(&mut runtime.snapshot).subagents[0].detail = "The parser is gone.".into();
    assert_ne!(runtime.turn_fingerprint(&runtime.turns[0], dark), failed);
    assert_eq!(runtime.turn_fingerprint(&runtime.turns[1], dark), unrelated);
}

#[test]
fn streaming_fixture_applies_validated_deltas_and_prepares_each_visible_revision() {
    let mut pane = Pane::new(vec![item(
        "answer".into(),
        chat::Role::Assistant,
        prose(
            "Answer **bold** ordinary tail".into(),
            false,
            chat::Phase::Final,
        ),
    )]);
    pane.metadata.busy = true;
    for suffix in [" more words", " and still more"] {
        let previous = pane.handle.snapshot().items[0].clone();
        pane.tail().push_str(suffix);
        pane.publish();
        let current = pane.handle.snapshot().items[0].clone();
        assert!(
            pane.handle.known_append(&previous, &current),
            "fixture must exercise accepted append lineage"
        );
        pane.prepare_publication();
        assert!(
            pane.runtime.snapshot.busy,
            "streaming fixture must be a running parent"
        );
        assert!(Arc::ptr_eq(
            pane.runtime.cache["answer"].item.as_ref().unwrap(),
            &current
        ));
    }
}
