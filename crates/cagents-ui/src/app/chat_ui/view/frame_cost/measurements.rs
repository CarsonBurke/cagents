//! What one frame of a long transcript costs the interface.
//!
//! Opt-in and non-gating: these workloads compile only with the
//! `measurements` feature, and each is ignored even then. Run them against an
//! optimized crate, because an unoptimized one measures the compiler rather
//! than the surface.
//!
//! ```sh
//! scripts/cargo-gate test --locked -p cagents-ui --features measurements \
//!     --profile dev-runtime --config 'profile.dev-runtime.opt-level=2' \
//!     --config 'profile.dev-runtime.debug-assertions=false' --lib \
//!     chat_ui::view::frame_cost::measurements -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The base workload is the store's whole window, 128 items in sixteen
//! finished exchanges, with the newest answer streaming into it one provider
//! frame at a time. Each frame is split into the stages the runtime runs in
//! sequence: taking the snapshot, building the view, diffing and laying it
//! out, and drawing it. The other workloads vary one thing about it: a single
//! fenced block that grows to two thousand lines, a step or a reasoning block
//! the reader left open, an interaction that changes no item, and the
//! metadata a provider's snapshot carries beside its items.

use super::*;

const FRAMES: usize = 240;
/// Frames a recorded workload discards while caches and allocations settle.
const WARMUP: usize = 8;
/// How many frames a workload that is not a stream of prose records.
const SAMPLES: usize = 32;
/// What one 50 ms presentation frame of a streaming answer adds.
const CHUNK: &str = "streamed words arrive in small appended pieces, ";

#[derive(Default)]
struct Stage(Vec<Duration>);

impl Stage {
    fn median(&mut self) -> Duration {
        self.0.sort_unstable();
        self.0[(self.0.len() - 1) / 2]
    }

    fn report(&mut self, name: &str) -> Duration {
        self.0.sort_unstable();
        let at = |quantile: f64| self.0[((self.0.len() - 1) as f64 * quantile) as usize];
        let median = at(0.5);
        println!(
            "{name:>8}: median {:>8.3} ms  p95 {:>8.3} ms  max {:>8.3} ms",
            median.as_secs_f64() * 1e3,
            at(0.95).as_secs_f64() * 1e3,
            self.0.last().unwrap().as_secs_f64() * 1e3,
        );
        median
    }
}

/// The four stages of the frames a workload chose to record.
#[derive(Default)]
struct Stages {
    update: Stage,
    view: Stage,
    layout: Stage,
    draw: Stage,
    preparation: Stage,
}

impl Stages {
    fn record(&mut self, frame: [Duration; 4]) {
        let [update, view, layout, draw] = frame;
        self.update.0.push(update);
        self.view.0.push(view);
        self.layout.0.push(layout);
        self.draw.0.push(draw);
    }

    fn report(&mut self) {
        if !self.preparation.0.is_empty() {
            self.preparation
                .report("refresh + owned preparation + install + geometry settle (fixture wall)");
        }
        let total = self.update.report("update")
            + self.view.report("view")
            + self.layout.report("layout")
            + self.draw.report("draw");
        println!("   total: median sum {:>8.3} ms", total.as_secs_f64() * 1e3);
    }

    /// One line of medians, for a workload that reports several cases.
    fn row(&mut self, name: &str) {
        if !self.preparation.0.is_empty() {
            println!(
                "{name:>28}: fixture refresh+preparation+install+geometry median {:>8.3} ms (outside steady event stages)",
                self.preparation.median().as_secs_f64() * 1e3
            );
        }
        let stages = [
            self.update.median(),
            self.view.median(),
            self.layout.median(),
            self.draw.median(),
        ];
        let [update, view, layout, draw] = stages.map(|stage| stage.as_secs_f64() * 1e3);
        println!(
            "{name:>28}: update {update:>8.3}  view {view:>8.3}  layout {layout:>8.3}  \
             draw {draw:>8.3}  total {:>8.3} ms",
            update + view + layout + draw
        );
    }
}

#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn a_fence_heavy_document_beside_a_long_transcript() {
    use cosmic::iced::futures::StreamExt as _;
    use std::fmt::Write as _;

    let mut source = String::from("# Build notes\n\n");
    for block in 0..32 {
        let language = if block % 8 == 7 { "" } else { "rust" };
        let lines = if block % 8 >= 6 {
            2_048
        } else if block % 4 == 0 {
            768
        } else {
            24
        };
        writeln!(source, "## Example {block}\n\n```{language}").unwrap();
        for line in 0..lines {
            writeln!(
                source,
                "let example_{block}_{line} = env.get(\"CARGO_TARGET_DIR\");"
            )
            .unwrap();
        }
        source.push_str("```\n\n");
    }
    let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_BODY);
    let mut parse = Stage::default();
    let mut highlighted = Stage::default();
    let mut view = Stage::default();
    let mut updates = std::pin::pin!(crate::code_fence::updates());
    let worker = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("document worker runtime");
    for cycle in 0..4 {
        let clock = Instant::now();
        let items = crate::code_fence::parse(&source);
        let mut fences = crate::code_fence::Fences::default();
        fences.sync(crate::settings::EditorSyntaxTheme::Auto, [&items]);
        let elapsed = clock.elapsed();
        println!(
            "document cycle {cycle}: first parse {:.3} ms",
            elapsed.as_secs_f64() * 1e3
        );
        parse.0.push(elapsed);
        assert_eq!(
            worker.block_on(async {
                tokio::time::timeout(Duration::from_secs(30), updates.next())
                    .await
                    .expect("the document's worker publishes")
            }),
            Some(())
        );
        highlighted.0.push(clock.elapsed());
        println!(
            "document cycle {cycle}: {} of 24 eligible fences coloured",
            fences.highlighted_blocks()
        );
        for frame in 0..WARMUP + SAMPLES {
            let clock = Instant::now();
            let element = std::hint::black_box(crate::code_fence::view(&items, settings, &fences));
            let elapsed = clock.elapsed();
            drop(element);
            if frame >= WARMUP {
                view.0.push(elapsed);
            }
        }
    }
    println!("{} bytes, 32 document fences", source.len());
    parse.report("parse");
    highlighted.report("highlighted");
    view.report("view");

    let items = transcript(16);
    let mut parse = Stage::default();
    for _ in 0..4 {
        let (mut runtime, handle) = cold_runtime(&items);
        let clock = Instant::now();
        preparation::drain_fixture(&mut runtime);
        parse.0.push(clock.elapsed());
        let mut pane = Pane::showing(runtime, handle, items.clone());
        pane.settle_geometry();
        pane.sample(|_, _| {}).report();
    }
    println!("{} transcript items, 32 answer fences", items.len());
    parse.report("parse");
}

#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn a_streaming_frame_of_a_full_window() {
    // One exchange is the pane's fixed cost; sixteen are the store's whole
    // window. The difference is what the transcript's length costs a frame;
    // 64 and 128 stand for a window paged back through earlier history.
    for turns in [1, 16, 64, 128] {
        let mut pane = Pane::new(transcript(turns));
        let mut stages = pane.stream_prose();
        println!(
            "{} items, {} warm frames of a streaming answer:",
            pane.items.len(),
            FRAMES - WARMUP
        );
        stages.report();
    }
}

/// A working turn that gains one short message a frame, as an agent
/// narrating its work does, after sixteen finished exchanges. Each row is the
/// frame cost once the working turn holds that many messages. Only the newest
/// message is built and laid out again, but every message still describes
/// and places its row each frame, so the cost grows slowly with the turn.
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn a_frame_of_a_turn_gaining_messages() {
    const CHECKPOINTS: [usize; 4] = [8, 32, 64, 112];
    let mut items = transcript(16);
    items.push(item(
        "working-prompt".into(),
        chat::Role::User,
        prose("Keep going.".into(), false, chat::Phase::Final),
    ));
    let mut pane = Pane::new(items);
    pane.metadata.busy = true;
    println!("16 finished exchanges, then a turn gaining one message a frame:");
    let mut window: Vec<[Duration; 4]> = Vec::new();
    let mut checkpoints = CHECKPOINTS.iter().copied().peekable();
    for message in 1.. {
        let Some(checkpoint) = checkpoints.peek().copied() else {
            break;
        };
        pane.items.push(item(
            format!("working-{message}"),
            chat::Role::Assistant,
            prose(
                format!(
                    "Step {message}: read `src/parser.rs` and checked the **cursor** \
                     handling; nothing else needs to change here."
                ),
                false,
                chat::Phase::Commentary,
            ),
        ));
        pane.publish();
        pane.prepare_publication();
        if message + WARMUP + SAMPLES > checkpoint {
            window.push(pane.frame());
        }
        if message == checkpoint {
            let mut stages = Stages::default();
            for stage in &window[window.len().saturating_sub(SAMPLES)..] {
                stages.record(*stage);
            }
            stages.row(&format!("{checkpoint} messages in the turn"));
            window.clear();
            checkpoints.next();
        }
    }
}

/// Markdown like a long report an agent writes: sections of headings,
/// paragraphs, lists, fences and an occasional table, each section about a
/// kilobyte, with no two blocks alike.
fn long_report(bytes: usize) -> String {
    use std::fmt::Write as _;
    const WORDS: [&str; 12] = [
        "layout", "reader", "worker", "cache", "frame", "block", "parser", "anchor", "token",
        "bounds", "viewport", "section",
    ];
    let mut seed = 7231u64;
    let mut word = || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        WORDS[(seed >> 33) as usize % WORDS.len()]
    };
    let mut text = String::new();
    let mut section = 0;
    while text.len() < bytes {
        section += 1;
        let _ = write!(text, "## Section {section}: {} {}\n\n", word(), word());
        for _ in 0..2 {
            for sentence in 0..4 {
                let _ = write!(
                    text,
                    "{} {} {} {} {} {} {section}.{sentence}. ",
                    word(),
                    word(),
                    word(),
                    word(),
                    word(),
                    word()
                );
            }
            let _ = write!(
                text,
                "`inline_{section}()` and **bold** [link](https://example.com/{section}).\n\n"
            );
        }
        for bullet in 0..3 {
            let _ = writeln!(
                text,
                "- {} {} {} {section}.{bullet}",
                word(),
                word(),
                word()
            );
        }
        text.push('\n');
        if section % 2 == 1 {
            let _ = write!(
                text,
                "```rust\nfn example_{section}(x: u32) -> u32 {{\n    x * {section}\n}}\n```\n\n"
            );
        }
        if section % 5 == 0 {
            let _ = write!(
                text,
                "| Part | Before | After |\n| --- | --- | --- |\n| {} | {section} ms | 1 ms |\n\n",
                word()
            );
        }
    }
    text
}

/// A reply streaming into the end of an answer that is already long, as a
/// long report does, at each of several lengths. What a frame costs should
/// not grow with the part of the answer already written (#7231).
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn a_streaming_frame_of_a_long_answer() {
    let mut items = transcript(1);
    if let Some(answer) = items.last_mut() {
        answer.content = prose(String::new(), false, chat::Phase::Final);
    }
    let mut pane = Pane::new(items);
    pane.metadata.busy = true;
    for bytes in [25_000, 100_000, 200_000, 400_000] {
        *pane.tail() = long_report(bytes);
        pane.publish();
        pane.prepare_publication();
        // The first frame after a publication's parse is installed, which is
        // the one that rebuilds the answer, and the preparation with its
        // install (the worker's parse plus the interface thread's install).
        let mut installing = Stages::default();
        let mut parse = Stage::default();
        for frame in 0..WARMUP + SAMPLES {
            let text = pane.tail();
            text.push_str(CHUNK);
            if frame % 8 == 7 {
                text.push_str("\n\n");
            }
            pane.publish();
            pane.runtime.refresh();
            let clock = Instant::now();
            preparation::drain_fixture(&mut pane.runtime);
            let parsed = clock.elapsed();
            let stage = pane.frame();
            pane.prepare_publication();
            if frame >= WARMUP {
                parse.0.push(parsed);
                installing.record(stage);
            }
        }
        println!(
            "{:>28}: preparation + install median {:>8.3} ms",
            format!("{} KB answer", bytes / 1000),
            parse.median().as_secs_f64() * 1e3
        );
        installing.row(&format!("{} KB answer", bytes / 1000));
    }
}

/// The reply the native frame pass streams: the repository's own
/// documentation, with its headings, tables, lists and code fences, 24 bytes
/// a publication. Preparing a publication lays out the new text once, so it
/// counts the paragraphs that publication shapes; the frame after it shows
/// the same text again and should shape none. The counts cover prose shaped
/// on the interface thread; flow layouts shaped on a worker and monospace
/// text are not counted. The documentation changes over time, so compare
/// runs made on the same revision of it.
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn a_streaming_frame_of_documentation() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs");
    let source = ["performance.md", "fixtures.md"]
        .iter()
        .map(|name| std::fs::read_to_string(root.join(name)).expect("documentation"))
        .collect::<String>();
    let mut items = transcript(1);
    if let Some(answer) = items.last_mut() {
        answer.content = prose(String::new(), false, chat::Phase::Final);
    }
    let mut pane = Pane::new(items);
    pane.metadata.busy = true;
    let shaped = || selectable_prose::SHAPES.with(std::cell::Cell::get);
    let mut at = 0;
    for (label, publications) in [("first 4k", 160), ("to 16k", 500), ("to 30k", 600)] {
        let mut stages = Stages::default();
        let mut publication_shapes = Vec::new();
        let mut frame_shapes = Vec::new();
        for publication in 0..publications {
            let mut end = (at + 24).min(source.len());
            while !source.is_char_boundary(end) {
                end += 1;
            }
            pane.tail().push_str(&source[at..end]);
            at = end;
            pane.publish();
            let published = shaped();
            let prepared = pane.prepare_publication();
            let settled = shaped();
            let frame = pane.frame();
            if publication >= WARMUP {
                publication_shapes.push(settled - published);
                frame_shapes.push(shaped() - settled);
                stages.preparation.0.push(prepared);
                stages.record(frame);
            }
        }
        let quantiles = |shapes: &mut Vec<usize>| {
            shapes.sort_unstable();
            let at = |quantile: f64| shapes[((shapes.len() - 1) as f64 * quantile) as usize];
            format!("median {} p95 {} max {}", at(0.5), at(0.95), at(1.0))
        };
        println!("{label} ({at} bytes):");
        println!(
            "  paragraphs shaped by a publication: {}",
            quantiles(&mut publication_shapes)
        );
        println!(
            "  paragraphs shaped by the frame after it: {}",
            quantiles(&mut frame_shapes)
        );
        stages.report();
    }
}

impl Pane {
    /// A pane that has just opened `items`, before any is prepared.
    fn cold(items: Vec<chat::Item>) -> Self {
        let (runtime, handle) = cold_runtime(&items);
        Self::showing(runtime, handle, items)
    }

    /// Opens `id` the way pressing its header does.
    fn open(&mut self, id: &str) {
        let runtime = &mut self.runtime;
        runtime.expanded.edit().insert(id.to_owned());
        let (index, item) = runtime
            .snapshot
            .items
            .iter()
            .enumerate()
            .find(|(_, item)| item.id == id)
            .expect("an item to open");
        // A step is only drawn while the strip it belongs to is open.
        if let Some(turn) = runtime
            .turns
            .iter()
            .find(|turn| turn.steps.iter().any(|placed| placed.index == index))
        {
            runtime.opened.edit().insert(turn.key.clone(), true);
        }
        let previous = runtime.cache.remove(id);
        runtime.cache.insert(
            id.to_owned(),
            CachedItem::updated(
                &item.content,
                runtime.syntax_theme,
                previous,
                true,
                false,
                None,
            ),
        );
    }

    /// Streams prose into the newest item for `FRAMES` frames.
    fn stream_prose(&mut self) -> Stages {
        self.metadata.busy = true;
        let mut stages = Stages::default();
        for frame in 0..FRAMES {
            let text = self.tail();
            text.push_str(CHUNK);
            // A paragraph of about four hundred bytes, as answers are written.
            if frame % 8 == 7 {
                text.push_str("\n\n");
            }
            self.publish();
            let prepared = self.prepare_publication();
            let stage = self.frame();
            if frame >= WARMUP {
                stages.preparation.0.push(prepared);
                stages.record(stage);
            }
        }
        stages
    }

    /// `SAMPLES` frames that each follow `change`, after a few discarded ones.
    fn sample(&mut self, mut change: impl FnMut(&mut Self, usize)) -> Stages {
        let mut stages = Stages::default();
        for frame in 0..WARMUP + SAMPLES {
            change(self, frame);
            let stage = self.frame();
            if frame >= WARMUP {
                stages.record(stage);
            }
        }
        stages
    }
}

/// Lines of the fenced block the long-block workload streams, repeated.
const CODE: [&str; 10] = [
    "fn fold(input: &[u8]) -> u32 {\n",
    "    let mut total = 0u32;\n",
    "    for byte in input {\n",
    "        total += u32::from(*byte);\n",
    "    }\n",
    "    // Fold the carry back in.\n",
    "    total = (total >> 16) + (total & 0xffff);\n",
    "    total\n",
    "}\n",
    "\n",
];
/// The block's length at each point its frame is measured, in lines.
const CHECKPOINTS: [usize; 5] = [100, 250, 500, 1_000, 2_000];
/// What one 50 ms presentation frame adds to a streaming block.
const DELTA: usize = 48;

/// One fenced block streamed to two thousand lines, a provider frame at a
/// time, and what a frame costs at each length on the way.
///
/// Every frame is refreshed, as the runtime does. The view, layout and draw
/// are run for the frames of the last hundred or so lines before each
/// checkpoint, and the final thirty-two of those are the ones recorded. The
/// block stays under the size past which a fence is drawn without
/// highlighting, so every checkpoint measures a highlighted block.
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn a_frame_of_a_long_streaming_block() {
    long_streaming_block(false);
}

#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn a_frame_of_a_long_background_streaming_block() {
    long_streaming_block(true);
}

fn long_streaming_block(background: bool) {
    let source: String = CODE
        .iter()
        .cycle()
        .take(*CHECKPOINTS.last().unwrap())
        .copied()
        .collect();
    assert!(source.len() < CachedItem::HIGHLIGHT_LIMIT);
    let mut items = transcript(1);
    items.push(item(
        "block".into(),
        chat::Role::Assistant,
        prose(
            "The whole file:\n\n```rust\n".into(),
            false,
            chat::Phase::Final,
        ),
    ));
    let mut pane = Pane::new(items);
    pane.metadata.busy = !background;
    if background {
        pane.metadata.subagents.push(chat::Subagent {
            model: None,
            waiting: false,
            detail: String::new(),
            id: "streaming-child".into(),
            kind: "task".into(),
            description: "The child continues after its parent settled".into(),
            status: chat::ToolStatus::Running,
            background: true,
            items: Vec::new(),
        });
        pane.runtime.selected_subagent = Some("streaming-child".into());
    }
    println!(
        "background child: {background}, parent busy: {}",
        pane.metadata.busy
    );
    println!(
        "one fenced block streamed {DELTA} bytes a frame, {SAMPLES} frames ending at each length:"
    );
    let (mut lines, mut refreshing, mut preparing) = (0, Duration::ZERO, Duration::ZERO);
    let mut checkpoints = CHECKPOINTS.iter().copied().peekable();
    let mut window: Vec<[Duration; 4]> = Vec::new();
    for delta in source.as_bytes().chunks(DELTA) {
        let delta = std::str::from_utf8(delta).expect("the block is ASCII");
        pane.tail().push_str(delta);
        lines += delta.matches('\n').count();
        pane.publish();
        preparing += pane.prepare_publication();
        let Some(checkpoint) = checkpoints.peek().copied() else {
            break;
        };
        // About two lines arrive per frame, so this leaves room for the
        // discarded frames ahead of the recorded ones.
        if lines + 3 * (WARMUP + SAMPLES) >= checkpoint {
            let stage = pane.frame();
            refreshing += stage[0];
            window.push(stage);
        } else {
            let clock = Instant::now();
            pane.runtime.refresh();
            refreshing += clock.elapsed();
        }
        if lines >= checkpoint {
            let mut stages = Stages::default();
            for stage in &window[window.len().saturating_sub(SAMPLES)..] {
                stages.record(*stage);
            }
            stages.row(&format!("{checkpoint} lines"));
            window.clear();
            checkpoints.next();
        }
    }
    println!(
        "    all fixture refresh/preparation/install/geometry settling: {:>8.1} ms (not native scheduling)",
        preparing.as_secs_f64() * 1e3
    );
    println!(
        "    every refresh of the stream together: {:>8.1} ms",
        refreshing.as_secs_f64() * 1e3
    );
}

/// A streaming frame of the full window while the reader has left one thing
/// open in the oldest exchange: nothing, a command with its output, or its
/// reasoning.
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn a_streaming_frame_beside_an_open_item() {
    println!(
        "128 items, {} warm frames of a streaming answer, one item open:",
        FRAMES - WARMUP
    );
    for (name, open) in [
        ("nothing open", None),
        ("a command open", Some("0-step-0")),
        ("reasoning open", Some("0-thinking")),
    ] {
        let mut pane = Pane::new(transcript(16));
        if let Some(id) = open {
            pane.open(id);
        }
        pane.stream_prose().row(name);
    }
}

/// A frame of the full window after something that changes no item: nothing
/// at all, a message's copy control pressed and released, a keystroke in the
/// find field, and the turn ending.
///
/// The frame with no change is what a second update costs when a first one
/// only reported the transcript's new height.
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn a_frame_after_an_interaction_on_a_full_window() {
    println!("128 items, {SAMPLES} frames after each interaction:");
    let mut pane = Pane::new(transcript(16));
    pane.sample(|_, _| {}).row("no change");
    pane.sample(|pane, frame| {
        pane.runtime.copy_feedback = (frame % 2 == 0).then(|| text_copy::CopyFeedback {
            key: text_copy::CopyKey::Item("7-answer".into()),
            refusal: None,
            at: Instant::now(),
        });
    })
    .row("copy pressed or cleared");
    // Both spellings match the seventh exchange alone, and both spellings of
    // the other match every exchange.
    for (name, query) in [
        ("find, one exchange matching", "change 7 and"),
        ("find, every exchange matching", "parser"),
    ] {
        pane.sample(|pane, frame| {
            let typed = &query[..query.len() - frame % 2];
            pane.runtime.find = Some(typed.to_owned());
            pane.runtime.refresh_find();
        })
        .row(name);
    }
    pane.runtime.find = None;
    pane.runtime.refresh_find();
    pane.sample(|pane, frame| {
        pane.metadata.busy = frame % 2 == 0;
        pane.publish();
    })
    .row("busy started or stopped");
}

/// A transcript of short exchanges, five items each: a prompt, three
/// commands and a one-paragraph answer, so its length rather than any one
/// body decides what a frame costs.
fn short_transcript(turns: usize) -> Vec<chat::Item> {
    let mut items = Vec::with_capacity(turns * 5);
    for turn in 0..turns {
        items.push(item(
            format!("{turn}-prompt"),
            chat::Role::User,
            prose(
                format!("Please check case {turn}."),
                false,
                chat::Phase::Final,
            ),
        ));
        for step in 0..3 {
            items.push(item(
                format!("{turn}-step-{step}"),
                chat::Role::Assistant,
                ItemContent::Command {
                    label: String::new(),
                    command: format!("cargo test --lib case_{turn}_{step}"),
                    working_directory: "/project".into(),
                    action: chat::CommandAction::Run,
                    status: chat::ToolStatus::Succeeded,
                    exit_code: Some(0),
                    duration_ms: Some(1_250),
                    output: "test case ... ok\n".repeat(4),
                },
            ));
        }
        items.push(item(
            format!("{turn}-answer"),
            chat::Role::Assistant,
            prose(
                format!("Case {turn} passes; the **cursor** is kept across refreshes."),
                false,
                chat::Phase::Final,
            ),
        ));
    }
    items
}

/// What a frame of a transcript costs by how long it is, with nothing
/// changed, after a wheel notch, and while its newest answer streams. A pane
/// loads at most the store's window of 128 items (a subagent's transcript
/// keeps 64), so the longer lengths are beyond what it holds: they show the
/// slope, what each loaded row costs every frame.
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn a_frame_of_a_transcript_by_length() {
    // `CAGENTS_FRAME_COST_TURNS=200` measures (or profiles) one length.
    let lengths = std::env::var("CAGENTS_FRAME_COST_TURNS").map_or_else(
        |_| vec![26, 200, 2_000],
        |turns| {
            turns
                .split(',')
                .map(|turns| turns.trim().parse().expect("a number of turns"))
                .collect()
        },
    );
    for turns in lengths {
        let items = short_transcript(turns);
        let (mut runtime, handle) = cold_runtime(&items);
        preparation::drain_fixture_within(&mut runtime, 4 * items.len() + 64);
        let mut pane = Pane::showing(runtime, handle, items);
        for _ in 0..WARMUP {
            pane.frame();
        }
        let count = pane.items.len();
        pane.sample(|_, _| {})
            .row(&format!("{count} items, no change"));
        let mut wheel = Stages::default();
        let mut events = Stage::default();
        for frame in 0..WARMUP + SAMPLES {
            pane.pending_events = vec![cosmic::iced::Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines {
                    x: 0.0,
                    y: if frame % 16 < 8 { 3.0 } else { -3.0 },
                },
            })];
            let (stage, [pointer, ..]) = pane.frame_with_pointer(false);
            if frame >= WARMUP {
                wheel.record(stage);
                events.0.push(pointer);
            }
        }
        wheel.row(&format!("{count} items, wheel"));
        println!(
            "{:>28}: wheel event handling median {:>8.3} ms",
            format!("{count} items"),
            events.median().as_secs_f64() * 1e3
        );
        pane.metadata.busy = true;
        pane.sample(|pane, _| {
            pane.tail().push_str(CHUNK);
            pane.publish();
            pane.prepare_publication();
        })
        .row(&format!("{count} items, streaming"));
    }
}

/// The snapshot a provider with a long catalog publishes: its models,
/// commands, skills and plan, about as large as the store lets them be.
fn metadata() -> Snapshot {
    Snapshot {
        ready: true,
        busy: true,
        models: (0..48)
            .map(|index| chat::Model {
                id: format!("provider/model-{index}-20260101"),
                label: format!("Model {index}"),
                reasoning: ["low", "medium", "high", "max"].map(String::from).into(),
            })
            .collect(),
        selected_model: Some("provider/model-7-20260101".into()),
        commands: (0..64)
            .map(|index| chat::SlashCommand {
                name: format!("command-{index}"),
                description: "Runs the project's command of this name with its arguments.".into(),
            })
            .collect(),
        skills: (0..160)
            .map(|index| chat::Skill {
                name: format!("skill-{index}"),
                description: "Use when the task needs this skill; it explains when to load \
                              it, what it reads, and what it leaves for the caller to decide."
                    .into(),
                invocation: format!("/skill-{index}"),
            })
            .collect(),
        plan: (0..8)
            .map(|index| chat::PlanStep {
                text: format!("Step {index} of the plan the conversation is working to."),
                status: chat::PlanState::default(),
            })
            .collect(),
        title: Some("Keep the parser's cursor across refreshes".into()),
        session_id: Some("0f2c1d7e-5a53-4d51-9a6b-2d1c3f6f1b0a".into()),
        ..Snapshot::default()
    }
}

/// What a streamed update of the full window costs before any of it is
/// drawn, when the snapshot carries a provider's catalog as well.
///
/// `apply` is the reader thread installing a one-item patch while the surface
/// still holds the previous snapshot, `refresh` is the surface taking it, and
/// the last two are parts of that refresh timed on their own.
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn a_refresh_of_a_full_window_with_metadata() {
    let mut pane = Pane::new(transcript(16));
    pane.metadata = metadata();
    println!(
        "128 items and {} bytes of metadata, {} warm frames of a streaming answer:",
        postcard::to_stdvec(&pane.metadata)
            .expect("a snapshot")
            .len(),
        FRAMES - WARMUP
    );
    pane.stream_prose().update.report("refresh");

    let mut installed = pane.runtime.snapshot.clone();
    let mut apply = Stage::default();
    for frame in 0..FRAMES {
        // The surface holds the snapshot it last drew.
        let held = installed.clone();
        let previous = installed.items.last().expect("an item").clone();
        let mut next = (*previous).clone();
        if let ItemContent::Text { text, .. } = &mut next.content {
            text.push_str(CHUNK);
        }
        let update = chat::presentation::Presentation {
            base_generation: installed.generation,
            file_changes_unchanged: false,
            metadata: Snapshot {
                generation: installed.generation + 1,
                ..pane.metadata.clone()
            },
            order: installed.items.iter().map(|item| item.id.clone()).collect(),
            changes: vec![chat::presentation::ItemChange::between(
                Some(&previous),
                &next,
            )],
            children: Vec::new(),
        };
        drop(previous);
        let clock = Instant::now();
        installed = install(update, installed);
        let elapsed = clock.elapsed();
        if frame >= WARMUP {
            apply.0.push(elapsed);
        }
        drop(held);
    }
    apply.report("apply");

    let (mut group, mut history) = (Stage::default(), Stage::default());
    for _ in 0..FRAMES {
        let clock = Instant::now();
        let cache = &pane.runtime.cache;
        let turns = turn::group(
            &pane.runtime.snapshot.items,
            &pane.runtime.asked_after,
            Presentations(cache),
        );
        group.0.push(clock.elapsed());
        std::hint::black_box(turns);
        let clock = Instant::now();
        let prompts: Vec<String> = pane
            .runtime
            .snapshot
            .items
            .iter()
            .filter_map(|item| match (&item.role, &item.content) {
                (chat::Role::User, ItemContent::Text { text, .. }) => Some(text.clone()),
                _ => None,
            })
            .collect();
        history.0.push(clock.elapsed());
        std::hint::black_box(prompts);
    }
    group.report("group");
    history.report("history");
}

/// Installs `update` over `installed` as the reader thread does.
fn install(update: chat::presentation::Presentation, installed: Arc<Snapshot>) -> Arc<Snapshot> {
    Arc::new(update.apply(&installed).expect("a patch that applies"))
}

/// Run with the optimized dev-runtime command above. This includes the actual
/// pane/composer, one loaded huge source and300 tool rows, rather than only a
/// short collapsed tail. Pointer update/draw includes mouse-interaction work;
/// GPU submission and compositor presentation are deliberately outside it.
#[test]
#[ignore = "optimized viewport scaling measurement; records fixed budget and size ratio"]
fn viewport_cost_with_a_megabyte_answer_and_three_hundred_tools() {
    if cfg!(debug_assertions) {
        panic!("use optimized dev-runtime with opt-level2");
    }
    let medians = viewport_workloads(&[
        ("small", 16_usize * 1024, 10, 0),
        ("giant paragraph", 1024 * 1024, 300, 0),
        ("many paragraphs", 1024 * 1024, 300, 1),
        ("giant fence", 1024 * 1024, 300, 2),
    ]);
    let small = medians[0].1;
    for (name, median) in medians {
        println!(
            "{name}: event median {:.3}ms, ratio {:.3}",
            median.as_secs_f64() * 1000.0,
            median.as_secs_f64() / small.as_secs_f64()
        );
        assert!(
            median <= Duration::from_millis(2),
            "{name} exceeded2ms viewport budget: {median:?}"
        );
        assert!(
            median <= small * 2,
            "{name} exceeded2x fixed-viewport scaling budget"
        );
    }
}

/// Diagnostic factorial: separate the tool-count and body-size variables.
/// The required combined four-case acceptance above remains unchanged.
#[test]
#[ignore = "optimized attribution measurement; not a substitute for the combined viewport budget"]
fn viewport_cost_factorial_attribution() {
    if cfg!(debug_assertions) {
        panic!("use optimized dev-runtime with opt-level2");
    }
    viewport_workloads(&[
        ("small", 16 * 1024, 10, 0),
        ("many tools only", 16 * 1024, 300, 0),
        ("giant paragraph only", 1024 * 1024, 10, 0),
        ("many paragraphs only", 1024 * 1024, 10, 1),
    ]);
}

fn viewport_workloads(
    workloads: &[(&'static str, usize, usize, usize)],
) -> Vec<(&'static str, Duration)> {
    let mut medians = Vec::new();
    for &(name, bytes, tools, form) in workloads {
        let mut items = vec![item(
            "viewport-prompt".into(),
            chat::Role::User,
            prose("Inspect the transcript.".into(), false, chat::Phase::Final),
        )];
        for index in 0..tools {
            items.push(item(
                format!("viewport-tool-{index}"),
                chat::Role::Assistant,
                ItemContent::Command {
                    label: String::new(),
                    command: format!("read file-{index}.rs"),
                    working_directory: "/fixture".into(),
                    action: chat::CommandAction::Read,
                    status: chat::ToolStatus::Succeeded,
                    exit_code: Some(0),
                    duration_ms: Some(1),
                    output: "fixture output\n".repeat(8),
                },
            ));
        }
        let atom = if form == 1 {
            "Measured plain paragraph.\n\n"
        } else {
            "Measured plain paragraph. "
        };
        let mut body = atom.repeat(bytes.div_ceil(atom.len()));
        body.truncate(bytes);
        if form == 2 {
            body = format!("```text\n{body}\n```\n");
        }
        items.push(item(
            "viewport-answer".into(),
            chat::Role::Assistant,
            prose(body, false, chat::Phase::Final),
        ));
        let mut pane = Pane::new(items);
        pane.runtime.tool_groups_expanded = true;
        let prepared_bytes = pane.settle_geometry();
        if form != 1 {
            assert!(
                prepared_bytes >= bytes,
                "the full giant physical paragraph/code line must be prepared"
            );
        }
        println!(
            "settled geometry ready visible-flow bytes={prepared_bytes}; cold worker work excluded from this steady-frame measurement"
        );
        for _ in 0..WARMUP {
            pane.frame_with_pointer(true);
        }
        let mut totals = Stage::default();
        let mut stages = Stages::default();
        let mut phases = [Stage::default(), Stage::default(), Stage::default()];
        for _ in 0..SAMPLES {
            let (sample, event_phases) = pane.frame_with_pointer(true);
            totals.0.push(sample[1] + sample[2] + sample[3]);
            stages.record(sample);
            for (phase, elapsed) in phases.iter_mut().zip(event_phases) {
                phase.0.push(elapsed);
            }
        }
        println!("viewport workload {name}: bytes={bytes}, tools={tools}");
        stages.report();
        for (phase, name) in phases.iter_mut().zip(["pointer", "paint", "dispose"]) {
            phase.report(name);
        }
        let median = totals.report("event");
        medians.push((name, median));
    }
    medians
}

/// What preparing a window of messages costs when they are parsed one after
/// another, as a single parser does with a backlog: each message's parse,
/// syntax highlighting and installation, for sixteen exchanges whose answers
/// carry two Rust fences each.
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn preparing_a_window_one_message_after_another() {
    const CYCLES: usize = 12;
    let items = transcript(16);
    let mut prepare = Stage::default();
    for cycle in 0..CYCLES + 2 {
        let account = Account::system(Provider::Claude);
        let session = fresh_chat_session(
            Provider::Claude,
            TerminalId::new(),
            "/project".into(),
            &account,
            false,
        )
        .expect("a session");
        let snapshot = Snapshot {
            ready: true,
            items: items.iter().cloned().map(Arc::new).collect(),
            ..Snapshot::default()
        };
        let handle = Arc::new(ClientHandle::fixture(session.clone(), snapshot));
        let target = Target {
            card: CardId::new(),
            generation: 1,
        };
        let mut runtime = Runtime::new(
            target,
            session,
            Connection::Live(handle),
            true,
            crate::settings::EditorSyntaxTheme::default(),
        );
        let clock = Instant::now();
        preparation::drain_fixture(&mut runtime);
        let elapsed = clock.elapsed();
        assert!(runtime.cache.values().all(|cached| !cached.placeholder));
        if cycle >= 2 {
            prepare.0.push(elapsed);
        }
    }
    println!(
        "{} messages prepared one after another, {CYCLES} cycles:",
        items.len()
    );
    prepare.report("prepare");
}

/// Where the first shape of a face goes. Font matching walks every face the
/// system has for each new family, weight, style and stretch, and a fresh
/// font system, as each long paragraph's worker builds, starts that over.
/// Run alone, so no earlier test has matched the faces already.
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn first_shape_of_each_face() {
    use cosmic::iced::advanced::graphics::text::{self as graphics_text, cosmic_text};
    use cosmic::iced::advanced::text::{Paragraph as _, Span, Text};
    use cosmic::iced::font::{Style, Weight};
    type Paragraph = <cosmic::Renderer as cosmic::iced::advanced::text::Renderer>::Paragraph;
    let _renderer = crate::app::tests::headless_renderer();
    let body = "The parser now keeps its cursor across refreshes, so a streamed body costs \
                its new bytes rather than its whole length. "
        .repeat(5);
    let bold = iced::Font {
        weight: Weight::Bold,
        ..iced::Font::DEFAULT
    };
    let faces = [
        ("regular", iced::Font::DEFAULT),
        ("bold", bold),
        (
            "italic",
            iced::Font {
                style: Style::Italic,
                ..iced::Font::DEFAULT
            },
        ),
        ("monospace", iced::Font::MONOSPACE),
        (
            "monospace bold",
            iced::Font {
                weight: Weight::Bold,
                ..iced::Font::MONOSPACE
            },
        ),
    ];
    let shape = |font| {
        let spans = [Span::<'_, ()>::new(body.as_str()).font(font)];
        let clock = Instant::now();
        std::hint::black_box(Paragraph::with_spans(Text {
            content: &spans[..],
            bounds: Size::new(720.0, f32::INFINITY),
            size: 14.0.into(),
            line_height: Default::default(),
            font: iced::Font::DEFAULT,
            align_x: Default::default(),
            align_y: iced::alignment::Vertical::Top,
            shaping: iced::widget::text::Shaping::Advanced,
            wrapping: iced::widget::text::Wrapping::WordOrGlyph,
            ellipsize: Default::default(),
        }));
        clock.elapsed().as_secs_f64() * 1e3
    };
    let (faces_known, locale, db) = {
        let mut system = graphics_text::font_system().write().unwrap();
        let raw = system.raw();
        (raw.db().len(), raw.locale().to_owned(), raw.db().clone())
    };
    println!("{faces_known} faces known");
    for (name, font) in faces {
        let attrs = graphics_text::to_attributes(font);
        let mut fresh = cosmic_text::FontSystem::new_with_locale_and_db(locale.clone(), db.clone());
        let clock = Instant::now();
        std::hint::black_box(fresh.get_font_matches(&attrs));
        let fresh_matching = clock.elapsed().as_secs_f64() * 1e3;
        let matching = {
            let mut system = graphics_text::font_system().write().unwrap();
            let clock = Instant::now();
            std::hint::black_box(system.raw().get_font_matches(&attrs));
            clock.elapsed().as_secs_f64() * 1e3
        };
        let times: Vec<f64> = (0..4).map(|_| shape(font)).collect();
        println!(
            "{name:>15}: matching {matching:>8.3} ms (fresh system {fresh_matching:>8.3} ms), \
             then shapes {:>7.3} {:>7.3} {:>7.3} {:>7.3} ms",
            times[0], times[1], times[2], times[3]
        );
    }
    // The same face again in a fresh system, as the next long paragraph's
    // worker does.
    let attrs = graphics_text::to_attributes(bold);
    let mut fresh = cosmic_text::FontSystem::new_with_locale_and_db(locale.clone(), db.clone());
    let clock = Instant::now();
    std::hint::black_box(fresh.get_font_matches(&attrs));
    println!(
        "bold again, fresh system: matching {:.3} ms",
        clock.elapsed().as_secs_f64() * 1e3
    );
    // End to end in a system of its own, as a Flow worker shapes: matching,
    // fallback reading the faces it reaches, and shaping, for each face's
    // first paragraph and the next. What that system then holds is what a
    // kept worker system keeps.
    let resident_mib = || {
        let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
        let pages: f64 = statm.split_whitespace().nth(1).unwrap().parse().unwrap();
        pages * 4096.0 / (1024.0 * 1024.0)
    };
    let before = resident_mib();
    let mut worker = cosmic_text::FontSystem::new_with_locale_and_db(locale, db);
    let mut shape_in_worker = |font| {
        let attrs = graphics_text::to_attributes(font);
        let mut buffer = cosmic_text::Buffer::new_empty(cosmic_text::Metrics::new(14.0, 20.0));
        buffer.set_size(Some(720.0), None);
        let clock = Instant::now();
        buffer.set_text(&body, &attrs, cosmic_text::Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut worker, false);
        std::hint::black_box(&buffer);
        clock.elapsed().as_secs_f64() * 1e3
    };
    for (name, font) in faces {
        let first = shape_in_worker(font);
        let next = shape_in_worker(font);
        println!("{name:>15}: worker system, first paragraph {first:>8.3} ms, next {next:>7.3} ms");
    }
    println!(
        "a worker system after all five faces holds {:.1} MiB more resident memory",
        resident_mib() - before
    );
}

/// Returning to a chat that was hidden: what the interface spends between the
/// reveal and the first frame that draws the transcript instead of
/// placeholders, for the store's whole window.
///
/// Each cycle hides the settled pane, as switching channel does, then shows
/// it again. The client asks the daemon for what changed since the
/// generation it still holds, or for everything when it kept no body; the
/// daemon answers nothing when the conversation did not change and a full
/// snapshot otherwise. The two cases are a conversation that did not change
/// while hidden and one whose answer grew by a paragraph.
///
/// The stages are timed in sequence: `hide`; `wire`, the postcard encoding
/// and decoding of any snapshot sent (the daemon and the client's reader
/// thread); `install`, the runtime taking it on the UI thread; `prepare`, the
/// parsing and highlighting its workers run; `frame`, the first view, layout
/// and draw once preparation is done; and `settle`, background shaping and the
/// frames until no paragraph is still waiting. `ready` is their sum: the CPU a
/// reveal costs before the reader sees the transcript, not its scheduling
/// latency.
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn a_reveal_of_a_hidden_full_window() {
    const CYCLES: usize = 12;
    for changed in [false, true] {
        let mut pane = Pane::new(transcript(16));
        pane.settle_geometry();
        pane.frame();
        let [
            mut hide,
            mut wire,
            mut install,
            mut prepare,
            mut frame,
            mut settle,
            mut ready,
        ] = std::array::from_fn(|_| Stage::default());
        let mut sent = 0;
        let mut again = Vec::new();
        let mut show = Stage::default();
        for cycle in 0..CYCLES + 2 {
            let revisions: HashMap<String, u64> = pane
                .runtime
                .cache
                .iter()
                .map(|(id, cached)| (id.clone(), cached.revision))
                .collect();
            let clock = Instant::now();
            pane.runtime.set_visible(false).expect("hide");
            // Unmounted: the hidden pane's widget state goes with the view.
            pane.cache = Cache::new();
            let hidden = clock.elapsed();

            let kept = pane.handle.resident_snapshot_with_clock().is_some();
            // What the daemon holds: the whole window, whatever the hidden
            // client kept of it.
            let mut current = pane.handle.snapshot().as_ref().clone();
            if changed {
                pane.tail()
                    .push_str("A paragraph the answer gained while hidden.\n\n");
                pane.generation += 1;
            }
            current.generation = pane.generation;
            current.items = pane.items.iter().cloned().map(Arc::new).collect();
            let clock = Instant::now();
            let reply = (!kept || changed).then(|| {
                let encoded = postcard::to_stdvec(&current).expect("a snapshot");
                sent = encoded.len();
                postcard::from_bytes::<Snapshot>(&encoded).expect("a snapshot")
            });
            let transferred = clock.elapsed();

            let clock = Instant::now();
            pane.runtime.set_visible(true).expect("show");
            let shown = clock.elapsed();
            if let Some(reply) = reply {
                pane.handle.deliver_snapshot_for_test(reply);
            }
            pane.runtime.refresh();
            let installed = clock.elapsed();

            let clock = Instant::now();
            preparation::drain_fixture(&mut pane.runtime);
            let prepared = clock.elapsed();
            let prepared_again = pane
                .runtime
                .cache
                .iter()
                .filter(|(id, cached)| revisions.get(*id) != Some(&cached.revision))
                .count();

            let first = pane.frame();
            let first: Duration = first.iter().sum();

            let clock = Instant::now();
            pane.settle_geometry();
            pane.frame();
            let settled = clock.elapsed();

            if cycle >= 2 {
                again.push(prepared_again);
                show.0.push(shown);
                hide.0.push(hidden);
                wire.0.push(transferred);
                install.0.push(installed);
                prepare.0.push(prepared);
                frame.0.push(first);
                settle.0.push(settled);
                ready
                    .0
                    .push(transferred + installed + prepared + first + settled);
            }
        }
        println!(
            "{} items, {} while hidden, {sent} bytes sent per reveal, {CYCLES} cycles:",
            pane.items.len(),
            if changed { "answer grew" } else { "unchanged" },
        );
        again.sort_unstable();
        println!(
            "    messages prepared again: median {} of {}, max {}",
            again[again.len() / 2],
            pane.items.len(),
            again[again.len() - 1]
        );
        hide.report("hide");
        wire.report("wire");
        install.report("install");
        show.report("  of it showing");
        prepare.report("prepare");
        frame.report("frame");
        settle.report("settle");
        ready.report("ready");
    }
}

/// What a warm hidden chat really holds, against what its budget counts.
/// Each workload is shown and settled, then hidden while it stays warm; the
/// heap that cooling it releases is what keeping it warm cost. Run it alone:
/// the heap count is process-wide.
#[cfg(not(feature = "integrated-browser"))]
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn what_a_warm_hidden_chat_holds() {
    let megabyte = |atom: &str, fence: bool| {
        let mut body = atom.repeat((1024 * 1024usize).div_ceil(atom.len()));
        body.truncate(1024 * 1024);
        if fence {
            body = format!("```text\n{body}\n```\n");
        }
        vec![
            item(
                "huge-prompt".into(),
                chat::Role::User,
                prose("Write a long answer.".into(), false, chat::Phase::Final),
            ),
            item(
                "huge-answer".into(),
                chat::Role::Assistant,
                prose(body, false, chat::Phase::Final),
            ),
        ]
    };
    let workloads = [
        ("window of 16 exchanges", transcript(16)),
        (
            "1 MiB answer of paragraphs",
            megabyte("A measured **plain** paragraph with `code`.\n\n", false),
        ),
        (
            "1 MiB answer in one fence",
            megabyte("let measured = fence_line(1);\n", true),
        ),
    ];
    for (name, items) in workloads {
        let mut pane = Pane::new(items);
        pane.settle_geometry();
        for _ in 0..4 {
            pane.frame();
        }
        pane.cache = Cache::new();
        preparation::retirement_barrier();
        // What the budget would charge; a chat over a chat's share goes cold
        // as it hides, so what it frees is measured either way.
        let counted = pane.runtime.warm_bytes();
        let transcript = pane.runtime.snapshot.transcript_bytes();
        let census = pane
            .runtime
            .cache
            .values()
            .filter_map(|cached| cached.document.as_ref())
            .map(prose_document::Document::census)
            .fold([0; 3], |sum, one| std::array::from_fn(|i| sum[i] + one[i]));
        crate::test_heap::start();
        let before = crate::test_heap::live();
        pane.runtime.set_visible(false).expect("hide");
        preparation::retirement_barrier();
        let kept = pane.runtime.warm_stamp().is_some();
        pane.runtime.cool();
        preparation::retirement_barrier();
        let freed = before - crate::test_heap::live();
        crate::test_heap::stop();
        let mib = |bytes: f64| bytes / f64::from(1u32 << 20);
        println!(
            "{name}: budget counts {:.2} MiB ({:.2} MiB transcript), {}, cooling frees {:.2} MiB, \
             {:.1}x; documents hold {} text bytes in {} nodes and {} code rows",
            mib(counted as f64),
            mib(transcript as f64),
            if kept { "kept warm" } else { "cold as it hid" },
            mib(freed as f64),
            freed as f64 / counted.max(1) as f64,
            census[0],
            census[1],
            census[2],
        );
    }
}

/// How soon a chat opened cold shows what its reader sees first, and what
/// installing its messages costs the frames on the way. Every message of the
/// window waits for a parser at once, as the subscriptions start them; a
/// person at the latest edge sees the newest exchange, so what matters is
/// when the frame showing it is drawn, not when the whole history is.
///
/// Each policy runs on its own thread, so it gets its own parser pool:
/// arrival order with two parsers is what main shipped; ranking, then the
/// parser count with ranking, are varied.
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn a_cold_open_parses_what_is_read_first() {
    const CYCLES: usize = 12;
    for (workload, items) in [
        ("16 exchanges", transcript(16)),
        ("16 exchanges delegating to agents", delegating(16)),
    ] {
        for (parsers, ranked) in [(2, false), (2, true), (4, true), (8, true)] {
            let items = items.clone();
            std::thread::Builder::new()
                .stack_size(32 << 20)
                .spawn(move || {
                    preparation::POLICY.set(Some((parsers, ranked)));
                    println!("{workload}:");
                    cold_open(items, CYCLES, parsers, ranked);
                })
                .expect("a measuring thread")
                .join()
                .expect("the measurement finished");
        }
    }
}

/// [`transcript`], where each exchange also starts two agents with a brief
/// and gets their reports back, so installs regroup the turns.
fn delegating(turns: usize) -> Vec<chat::Item> {
    let brief =
        "# Task\n\nRead the parser and report **every** caller.\n\n- one\n- two\n\n".repeat(8);
    let report =
        "## Report\n\nThe parser has three callers; `cache::digest` is one.\n\n".repeat(12);
    let mut items = Vec::new();
    for entry in transcript(turns) {
        let turn = entry.id.split('-').next().expect("a turn").to_owned();
        if entry.id.ends_with("-answer") {
            for agent in 0..2 {
                items.push(item(
                    format!("{turn}-agent-{agent}"),
                    chat::Role::Assistant,
                    ItemContent::Tool {
                        name: "Agent".into(),
                        input: serde_json::json!({
                            "prompt": brief,
                            "subagent_type": "Explore",
                            "run_in_background": false,
                        })
                        .to_string(),
                        output: report.clone(),
                        status: chat::ToolStatus::Succeeded,
                    },
                ));
            }
        }
        items.push(entry);
    }
    items
}

fn cold_open(items: Vec<chat::Item>, cycles: usize, parsers: usize, ranked: bool) {
    let newest = items.last().expect("an item").id.clone();
    let screen: Vec<String> = items[items.len() - 8..]
        .iter()
        .map(|item| item.id.clone())
        .collect();
    let [
        mut first,
        mut read,
        mut shown,
        mut all,
        mut opening,
        mut stall,
        mut burst,
    ] = std::array::from_fn(|_| Stage::default());
    let mut largest = 0;
    // The installs and frame of each update, by how many outputs it installed.
    let mut by_outputs = std::collections::BTreeMap::<usize, Stage>::new();
    for cycle in 0..cycles + 2 {
        let mut pane = Pane::cold(items.clone());
        // The first paint, of placeholders, before any parser is done.
        let opened = pane.frame().iter().sum::<Duration>();
        let drained = preparation::drain_concurrently(
            &mut pane,
            |pane| &mut pane.runtime,
            |pane| {
                pane.frame();
            },
        );
        assert!(
            pane.runtime
                .cache
                .values()
                .all(|cached| !cached.placeholder)
        );
        let installed = &drained.installed;
        let at = |id: &str| {
            installed
                .iter()
                .rposition(|(installed, _)| installed == id)
                .map_or(Duration::ZERO, |place| installed[place].1)
        };
        // The frame that first shows `id`'s last install.
        let drawn = |id: &str| {
            let place = installed
                .iter()
                .rposition(|(installed, _)| installed == id)
                .expect("installed");
            let mut seen = 0;
            drained
                .updates
                .iter()
                .find(|update| {
                    seen += update.outputs;
                    seen > place
                })
                .expect("an update")
                .drawn
        };
        if cycle == cycles + 1 {
            for id in &screen {
                let places: Vec<String> = installed
                    .iter()
                    .enumerate()
                    .filter(|(_, (installed, _))| installed == id)
                    .map(|(place, (_, at))| format!("#{place} at {:.1} ms", at.as_secs_f64() * 1e3))
                    .collect();
                println!("    {id}: installed {}", places.join(", "));
            }
            println!(
                "    {} installs of {} messages in {} updates",
                installed.len(),
                items.len(),
                drained.updates.len()
            );
        }
        if cycle >= 2 {
            opening.0.push(opened);
            first.0.push(at(&newest));
            read.0
                .push(screen.iter().map(|id| at(id)).max().unwrap_or_default());
            shown.0.push(drawn(&newest));
            all.0.push(
                installed
                    .iter()
                    .map(|(_, at)| *at)
                    .max()
                    .unwrap_or_default(),
            );
            for update in &drained.updates {
                stall.0.push(update.installing + update.framing);
                burst.0.push(update.installing);
                largest = largest.max(update.outputs);
                by_outputs
                    .entry(update.outputs)
                    .or_default()
                    .0
                    .push(update.installing + update.framing);
            }
        }
    }
    println!(
        "{} items opened cold, {cycles} cycles, {} cores, {parsers} parsers in {} order:",
        items.len(),
        std::thread::available_parallelism().map_or(0, usize::from),
        if ranked { "rank" } else { "arrival" },
    );
    opening.report("first paint, placeholders");
    first.report("newest message ready");
    shown.report("newest message drawn");
    read.report("newest exchange ready");
    all.report("whole window ready");
    burst.report("installs per UI update");
    stall.report("installs + frame per UI update");
    println!("    at most {largest} outputs installed in one update");
    for (outputs, stage) in &mut by_outputs {
        stage.report(&format!(
            "installs + frame of {} updates installing {outputs}",
            stage.0.len()
        ));
    }
}

/// Pull request links in each finished answer of the full window.
const LINKS_PER_ANSWER: u64 = 3;

/// The full window, each answer ending with links to the pull requests it
/// made: forty-eight links across sixteen exchanges.
pub(in crate::app::chat_ui::view) fn linked_transcript(turns: usize) -> Vec<chat::Item> {
    let mut items = transcript(turns);
    for (turn, item) in items
        .iter_mut()
        .filter(|item| item.id.ends_with("-answer"))
        .enumerate()
    {
        let ItemContent::Text { text, .. } = &mut item.content else {
            unreachable!("an answer is prose");
        };
        let first = 1_000 + turn as u64 * LINKS_PER_ANSWER;
        text.push_str(&format!(
            "\nOpened https://github.com/acme/widgets/pull/{first}, rebased \
             https://github.com/acme/widgets/pull/{} onto it, and closed \
             https://github.com/acme/widgets/pull/{} as superseded.\n",
            first + 1,
            first + 2,
        ));
    }
    items
}

/// The full window, each answer ending with the pull requests it made named
/// by number, as agents name them in prose: forty-eight references across
/// sixteen exchanges, and a number no pull request has.
fn referenced_transcript(turns: usize) -> Vec<chat::Item> {
    let mut items = transcript(turns);
    for (turn, item) in items
        .iter_mut()
        .filter(|item| item.id.ends_with("-answer"))
        .enumerate()
    {
        let ItemContent::Text { text, .. } = &mut item.content else {
            unreachable!("an answer is prose");
        };
        let first = 1_000 + turn as u64 * LINKS_PER_ANSWER;
        text.push_str(&format!(
            "\nOpened #{first}, rebased #{} onto it, and closed #{} as \
             superseded by issue #{}.\n",
            first + 1,
            first + 2,
            first + 9_000,
        ));
    }
    items
}

/// What the window knows of the transcript's pull requests, with the state of
/// `flipped` changed, as a poll that saw it merge would report it.
fn known_links(turns: usize, flipped: Option<u64>) -> Arc<pull_request_links::Labels> {
    use crate::work::PullRequestState;
    let numbers = 1_000..1_000 + turns as u64 * LINKS_PER_ANSWER;
    let list = crate::work::ConversationPullRequests {
        issues: Vec::new(),
        generated_at_unix_ms: 0,
        repository: Some(pull_request_links::fixture::repository("acme", "widgets")),
        pull_requests: numbers
            .map(|number| {
                let state = if Some(number) == flipped {
                    PullRequestState::Merged
                } else {
                    PullRequestState::Open
                };
                pull_request_links::fixture::row(
                    "acme",
                    "widgets",
                    number,
                    Some(("Keep the parser cursor across refreshes", state, false)),
                )
            })
            .collect(),
        transcript: crate::work::TranscriptCoverage::Complete,
        forge_error: None,
        worktrees: Vec::new(),
    };
    Arc::new(pull_request_links::fixture::of(&list))
}

/// A frame of the full window with forty-eight pull request links, before
/// and after their labels are known, and what a change to one label costs
/// the update that delivers it.
///
/// The labels are applied on the UI thread; preparing the one message whose
/// link reads otherwise happens on a worker and is reported apart.
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn a_frame_of_a_window_of_pull_request_links() {
    measure_pull_request_labels(linked_transcript, "links");
}

/// The same with each pull request named by number rather than linked.
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn a_frame_of_a_window_of_pull_request_references() {
    measure_pull_request_labels(referenced_transcript, "references");
}

fn measure_pull_request_labels(transcript: fn(usize) -> Vec<chat::Item>, named: &str) {
    const TURNS: usize = 16;
    let mut pane = Pane::new(transcript(TURNS));
    println!(
        "{} items, {} pull request {named}:",
        pane.items.len(),
        TURNS as u64 * LINKS_PER_ANSWER
    );
    pane.sample(|_, _| {}).row("steady, unlabelled");
    pane.runtime
        .set_pull_request_labels(known_links(TURNS, None));
    pane.settle_geometry();
    let markdown::Item::Paragraph(text) = pane.runtime.cache["0-answer"]
        .markdown
        .items()
        .last()
        .expect("the answer's last paragraph")
    else {
        panic!("the links close the answer in a paragraph");
    };
    assert!(
        text.plain().contains("#1000\u{a0}Keep"),
        "{:?}",
        text.plain()
    );
    pane.sample(|_, _| {}).row("steady, labelled");

    // A label that changes, and labels that arrive unchanged.
    let mut relabel = Stage::default();
    let mut unchanged = Stage::default();
    let mut prepare = Stage::default();
    for round in 0..WARMUP + SAMPLES {
        let flipped =
            (round % 2 == 0).then_some(1_000 + round as u64 % (TURNS as u64 * LINKS_PER_ANSWER));
        let labels = known_links(TURNS, flipped);
        let clock = Instant::now();
        pane.runtime.set_pull_request_labels(labels);
        let relabelled = clock.elapsed();
        let clock = Instant::now();
        pane.settle_geometry();
        let prepared = clock.elapsed();
        let labels = known_links(TURNS, flipped);
        let clock = Instant::now();
        pane.runtime.set_pull_request_labels(labels);
        let same = clock.elapsed();
        if round >= WARMUP {
            relabel.0.push(relabelled);
            prepare.0.push(prepared);
            unchanged.0.push(same);
        }
    }
    relabel.report("one label changed (update)");
    prepare.report("one label changed (fixture preparation and install)");
    unchanged.report("labels unchanged (update)");
    pane.stream_prose().row("streaming, labelled");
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

/// Selecting a subagent and returning to a parent whose finished answer is
/// long. Each switch replaces the transcript's rows, so the first frame after
/// it is the one a person waits on.
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn a_switch_between_a_subagent_and_a_parent_with_a_long_answer() {
    const CYCLES: usize = 6;
    let sections: usize = std::env::var("CAGENTS_SWITCH_SECTIONS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1_499);
    let report = rich_report(sections);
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
            prose(report.clone(), false, chat::Phase::Final),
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
    println!(
        "a {} byte answer, {CYCLES} switches each way:",
        report.len()
    );
    let mut to_child = Stages::default();
    let mut to_parent = Stages::default();
    let mut settle_child = Stage::default();
    let mut settle_parent = Stage::default();
    for cycle in 0..CYCLES + 1 {
        for (selected, stages, settle) in [
            (Some("scout"), &mut to_child, &mut settle_child),
            (None, &mut to_parent, &mut settle_parent),
        ] {
            pane.select(selected.map(str::to_owned));
            let frame = pane.frame();
            let clock = Instant::now();
            pane.settle_geometry();
            pane.frame();
            let settled = clock.elapsed();
            if cycle > 0 {
                stages.record(frame);
                settle.0.push(settled);
            }
        }
    }
    println!("  select the subagent, first frame:");
    to_child.report();
    settle_child.report("settle");
    println!("  return to the parent, first frame:");
    to_parent.report();
    settle_parent.report("settle");
}

/// One preview arrives near the end of a conversation with 64 page cards.
#[test]
#[ignore = "a measurement, not a check; see the module documentation"]
fn page_preview_arrival() {
    use super::super::{PAGE_CARD_VIEWS, page_preview_tests::shown_page};
    use uuid::Uuid;

    let ids: Vec<_> = (1..=64).map(Uuid::from_u128).collect();
    let items: Vec<_> = ids.iter().copied().map(shown_page).collect();
    let dark = cosmic::theme::is_dark();
    let mut stages = Stages::default();
    let mut built = Vec::new();
    for _ in 0..SAMPLES {
        let mut pane = Pane::new(items.clone());
        let id = ids[ids.len() - 2];
        let size = (120, 40);
        let ready = || page_previews::Outcome::Ready {
            handle: iced::widget::image::Handle::from_rgba(
                size.0,
                size.1,
                vec![0xff; (size.0 * size.1 * 4) as usize],
            ),
            size,
        };
        // Give the card the same room before and after its preview arrives.
        assert!(pane.runtime.page_previews.begin_for_test(id, !dark));
        drop(page_previews::complete(
            &mut pane.runtime,
            id,
            !dark,
            ready(),
        ));
        assert!(pane.runtime.page_previews.begin_for_test(id, dark));
        for _ in 0..WARMUP {
            pane.frame();
        }
        let before = PAGE_CARD_VIEWS.with(std::cell::Cell::get);
        drop(page_previews::complete(
            &mut pane.runtime,
            id,
            dark,
            ready(),
        ));
        stages.record(pane.frame());
        built.push(PAGE_CARD_VIEWS.with(std::cell::Cell::get) - before);
    }
    assert!(built.iter().all(|count| *count > 0), "{built:?}");
    println!("page cards rebuilt per arrival: {built:?}");
    stages.report();
}
